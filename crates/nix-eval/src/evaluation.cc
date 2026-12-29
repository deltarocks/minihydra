#include "evaluation.hh"
#include "nix-eval/src/evaluation.rs"
#include <nix/store/async-path-writer.hh>
#include <nix_api_expr_internal.h>

namespace {

struct CountingWriter : nix::AsyncPathWriter {
  nix::ref<nix::AsyncPathWriter> next;

  CountingWriter(nix::ref<nix::AsyncPathWriter> next) : next(next) {}

  nix::StorePath
  addPath(std::string contents, std::string name, nix::StorePathSet references,
          nix::RepairFlag repair,
          std::shared_ptr<const nix::Provenance> provenance) override {
    auto path =
        next->addPath(std::move(contents), std::move(name),
                      std::move(references), repair, std::move(provenance));
    if (path.isDerivation()) {
      auto s = path.to_string();
      derivation_added(
          {reinterpret_cast<const unsigned char *>(s.data()), s.size()});
    }
    return path;
  }

  void waitForPath(const nix::StorePath &path) override {
    next->waitForPath(path);
  }

  void waitForAllPaths() override { next->waitForAllPaths(); }
};

} // namespace

void count_derivations(EvalState *state) {
  auto &writer = state->state.asyncPathWriter;
  writer = nix::make_ref<CountingWriter>(writer);
}
