#include "nix-eval/src/watch.rs"
#include "watch.hh"
#include <nix/fetchers/input-cache.hh>
#include <nix/fetchers/registry.hh>
#include <nix/store/store-api.hh>
#include <nix/util/forwarding-source-accessor.hh>
#include <nix_api_expr_internal.h>
#include <nix_api_flake_internal.hh>
#include <nix_api_util_internal.h>

namespace fs = std::filesystem;
using nix::CanonPath;
using nix::fetchers::Input;
using nix::fetchers::UseRegistries;

static rust::Vec<uint8_t> path_bytes(const fs::path &path) {
  rust::Vec<uint8_t> out;
  for (auto c : path.native())
    out.push_back(static_cast<uint8_t>(c));
  return out;
}

void WatchLog::read(const fs::path &path, ReadKind kind) const {
  std::lock_guard lock(mutex);
  auto [it, inserted] = reads_.try_emplace(path, kind);
  if (!inserted && it->second < kind)
    it->second = kind;
}

void WatchLog::source(const fs::path &path, bool git) const {
  std::lock_guard lock(mutex);
  sources_.insert_or_assign(path, git);
}

rust::Vec<RawRead> WatchLog::reads() const {
  std::lock_guard lock(mutex);
  rust::Vec<RawRead> out;
  for (auto &[path, kind] : reads_)
    out.push_back(RawRead{path_bytes(path), kind});
  return out;
}

rust::Vec<RawSource> WatchLog::sources() const {
  std::lock_guard lock(mutex);
  rust::Vec<RawSource> out;
  for (auto &[path, git] : sources_)
    out.push_back(RawSource{path_bytes(path), git});
  return out;
}

std::shared_ptr<WatchLog> new_watch_log() {
  return std::make_shared<WatchLog>();
}

namespace {

struct WatchedAccessor : nix::ForwardingSourceAccessor {
  fs::path base;
  std::shared_ptr<WatchLog> log;

  WatchedAccessor(nix::ref<nix::SourceAccessor> next, fs::path base,
                  std::shared_ptr<WatchLog> log)
      : ForwardingSourceAccessor(next), base(std::move(base)),
        log(std::move(log)) {
    displayPrefix.clear();
  }

  void record(const CanonPath &path, ReadKind kind) const {
    log->read(path.isRoot() ? base : base / path.rel(), kind);
  }

  using nix::SourceAccessor::readFile;

  void readFile(const CanonPath &path, nix::Sink &sink,
                nix::fun<void(uint64_t)> sizeCallback) override {
    record(path, ReadKind::Contents);
    next->readFile(path, sink, sizeCallback);
  }

  std::string readLink(const CanonPath &path) override {
    record(path, ReadKind::Contents);
    return next->readLink(path);
  }

  DirEntries readDirectory(const CanonPath &path) override {
    record(path, ReadKind::Listing);
    return next->readDirectory(path);
  }

  bool pathExists(const CanonPath &path) override {
    record(path, ReadKind::Existence);
    return next->pathExists(path);
  }

  Stat lstat(const CanonPath &path) override {
    record(path, ReadKind::Existence);
    return next->lstat(path);
  }

  std::optional<Stat> maybeLstat(const CanonPath &path) override {
    record(path, ReadKind::Existence);
    return next->maybeLstat(path);
  }

  std::pair<CanonPath, std::optional<std::string>>
  getFingerprint(const CanonPath &path) override {
    record(path, ReadKind::Tree);
    return next->getFingerprint(path);
  }

  std::optional<time_t> getLastModified() override {
    return next->getLastModified();
  }

  std::shared_ptr<const nix::Provenance>
  getProvenance(const CanonPath &path) override {
    return next->getProvenance(path);
  }

  void invalidateCache() override { next->invalidateCache(); }
};

struct Watcher {
  nix::EvalState &state;
  std::shared_ptr<WatchLog> log;

  std::optional<fs::path> local_tree(const Input &input) const {
    if (!input.isDirect() || input.isRelative())
      return std::nullopt;
    if (input.getType() != "path" && (input.getRev() || input.getRef()))
      return std::nullopt;
    auto path = input.getSourcePath();
    if (!path || state.store->isInStore(path->string()))
      return std::nullopt;
    return path;
  }

  bool is_watched(const Input &input) const {
    auto cached = state.inputCache->lookup(input);
    return cached && cached->accessor.dynamic_pointer_cast<WatchedAccessor>();
  }

  bool watch_at(const Input &input, const std::optional<fs::path> &known,
                UseRegistries registries) const {
    if (is_watched(input))
      return false;
    auto fetched = state.inputCache->getAccessor(
        state.fetchSettings, *state.store, input, registries);
    auto base = known ? known : local_tree(fetched.resolvedInput);
    if (!base)
      return false;
    log->source(*base, fetched.resolvedInput.getType() == "git");
    state.inputCache->upsert(input, {.lockedInput = fetched.lockedInput,
                                     .accessor = nix::make_ref<WatchedAccessor>(
                                         fetched.accessor, *base, log),
                                     .extraAttrs = fetched.extraAttrs});
    return true;
  }

  bool watch(const Input &input, UseRegistries registries) const {
    auto base = local_tree(input);
    if (input.isDirect() && !base)
      return false;
    try {
      return watch_at(input, base, registries);
    } catch (nix::Error &) {
      if (base)
        log->read(*base, ReadKind::Existence);
      return false;
    }
  }

  bool watch_self_attrs(const Input &top,
                        const nix::fetchers::Attrs &attrs) const {
    if (attrs.empty())
      return false;
    auto cached = state.inputCache->lookup(top);
    if (!cached)
      return false;
    auto watched = cached->accessor.dynamic_pointer_cast<WatchedAccessor>();
    if (!watched)
      return false;
    auto input = cached->lockedInput;
    for (auto &[name, value] : attrs)
      input.attrs.insert_or_assign(name, value);
    input.attrs.erase("narHash");
    return watch_at(input, watched->base, UseRegistries::No);
  }
};

} // namespace

nix_locked_flake *lock_flake_watched(nix_c_context *context,
                                     nix_flake_settings *settings,
                                     EvalState *eval_state,
                                     nix_flake_lock_flags *flags,
                                     nix_flake_reference *reference,
                                     std::shared_ptr<WatchLog> log) {
  nix_clear_err(context);
  try {
    auto &state = eval_state->state;
    auto &top = *reference->flakeRef;
    auto &lock_flags = *flags->lockFlags;
    auto registries =
        lock_flags.useRegistries.value_or(settings->settings->useRegistries);
    auto top_registries = registries ? UseRegistries::All : UseRegistries::No;
    auto input_registries =
        registries ? UseRegistries::Limited : UseRegistries::No;
    Watcher watcher{state, log};

    state.resetFileCache();
    watcher.watch(top.input, top_registries);
    for (auto &[_, ref] : lock_flags.inputOverrides)
      watcher.watch(ref.input, top_registries);

    while (true) {
      auto locked =
          nix::flake::lockFlake(*settings->settings, state, top, lock_flags);
      bool stale = watcher.watch_self_attrs(top.input, locked.flake.selfAttrs);
      for (auto &[_, edge] : locked.lockFile.getAllInputs()) {
        auto node = std::get_if<0>(&edge);
        if (!node)
          continue;
        if (locked.nodePaths.contains(*node)) {
          if (watcher.watch((*node)->originalRef.input, input_registries))
            stale = true;
          continue;
        }
        auto input = (*node)->lockedRef.input;
        if (input.getNarHash())
          input.attrs.insert_or_assign("__final", nix::Explicit<bool>(true));
        watcher.watch(input, UseRegistries::No);
      }
      if (!stale)
        return new nix_locked_flake{
            nix::make_ref<nix::flake::LockedFlake>(std::move(locked))};
    }
  }
  NIXC_CATCH_ERRS_NULL
}
