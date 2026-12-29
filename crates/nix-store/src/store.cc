#include "store.hh"
#include "nix-store/src/lib.rs"
#include <nix/store/build-result.hh>
#include <nix/store/build.hh>
#include <nix/store/content-address.hh>
#include <nix/store/derivations.hh>
#include <nix/store/derived-path.hh>
#include <nix/store/local-fs-store.hh>
#include <nix/store/outputs-spec.hh>
#include <nix/store/parsed-derivations.hh>
#include <nix/store/path-info.hh>
#include <nix/store/profiles.hh>
#include <nix/store/realisation.hh>
#include <nix/store/store-api.hh>
#include <nix/util/config-global.hh>
#include <nix/util/file-system.hh>
#include <nix/util/hash.hh>
#include <nix/util/ref.hh>
#include <nix/util/serialise.hh>
#include <nix/util/signature/local-keys.hh>
#include <nix/util/signature/signer.hh>
#include <nix/util/source-accessor.hh>
#include <nix/util/source-path.hh>
#include <nix/util/users.hh>
#include <nix_api_store_internal.h>
#include <sstream>
#ifdef __linux__
#include <nix/util/linux-namespaces.hh>
#endif

// LocalStore::makeStoreWritable() remounts a read-only /nix/store rw when
// running as root, and nix's remountReadOnlyWritable() (libutil/linux/
// linux-namespaces.cc) now hard-errors unless the process already unshared
// its mount namespace. Nix only does that in its own main() (src/nix/main.cc),
// so embedders have to do it themselves.
void enter_private_mount_namespace() {
#ifdef __linux__
  if (nix::isRootUser())
    nix::tryEnterPrivateMountNamespace();
#endif
}

rust::String switch_profile(Store *store, rust::Str profile,
                            rust::Str store_path) {
  try {
    auto nixStore = store->ptr;
    auto *lfs = dynamic_cast<nix::LocalFSStore *>(&*nixStore);
    if (!lfs)
      return rust::String("destination is not a local-fs store");
    auto path = nixStore->parseStorePath(std::string(store_path));
    std::filesystem::path prof = std::string(profile);
    auto gen = nix::createGeneration(*lfs, prof, path);
    nix::switchLink(prof, gen);
    return rust::String();
  } catch (const std::exception &e) {
    return rust::String(e.what());
  }
}

rust::String add_perm_root(Store *store, rust::Str store_path, rust::Str link) {
  try {
    auto nixStore = store->ptr;
    auto *lfs = dynamic_cast<nix::LocalFSStore *>(&*nixStore);
    if (!lfs)
      return rust::String("destination is not a local-fs store");
    auto path = nixStore->parseStorePath(std::string(store_path));
    lfs->addPermRoot(path, std::string(link));
    return rust::String();
  } catch (const std::exception &e) {
    return rust::String(e.what());
  }
}

// https://github.com/DeterminateSystems/nix-src/blob/v3.24.2/src/nix/develop.cc#L234
rust::String show_config() {
  return rust::String(nix::globalConfig.toKeyValue());
}

CxxEnvDerivation env_derivation(Store *store, rust::Str drv_path,
                                rust::Str script) {
  CxxEnvDerivation out{rust::String(), rust::String()};
  try {
    auto nixStore = store->ptr;
    auto drv = nixStore->derivationFromPath(
        nixStore->parseStorePath(std::string(drv_path)));
    if (nix::baseNameOf(drv.builder) != "bash")
      throw nix::Error("the environment of %s cannot be captured, its builder "
                       "is not bash",
                       std::string(drv_path));
    nix::StringSource source{std::string_view(script.data(), script.size())};
    auto getEnvSh = nixStore->addToStoreFromDump(
        source, "env-dump.sh", nix::FileSerialisationMethod::Flat,
        nix::ContentAddressMethod::Raw::Text, nix::HashAlgorithm::SHA256, {});
    drv.args = {nixStore->printStorePath(getEnvSh)};
    if (drv.structuredAttrs) {
      drv.structuredAttrs->structuredAttrs.erase("outputChecks");
      drv.structuredAttrs->verbatim.reset();
    } else {
      drv.env.erase("allowedReferences");
      drv.env.erase("allowedRequisites");
      drv.env.erase("disallowedReferences");
      drv.env.erase("disallowedRequisites");
    }
    drv.env.erase("name");
    drv.name += "-env";
    drv.env.emplace("name", drv.name);
    drv.inputs.insert(nix::SingleDerivedPath::Opaque{std::move(getEnvSh)});
    for (auto &[name, output] : drv.outputs) {
      if (std::holds_alternative<nix::DerivationOutput::InputAddressed>(
              output.raw) ||
          std::holds_alternative<nix::DerivationOutput::CAFixed>(output.raw)) {
        output = nix::DerivationOutput::Deferred{};
        drv.env[name] = "";
      }
    }
    nix::derivation::fillInOutputPaths(drv, *nixStore);
    out.drv_path =
        rust::String(nixStore->printStorePath(nixStore->writeDerivation(drv)));
  } catch (const std::exception &e) {
    out.error = rust::String(e.what());
  }
  return out;
}

rust::String sign_closure(Store *store, rust::Str store_path,
                          rust::Str key_file) {
  try {
    auto nixStore = store->ptr;
    nix::LocalSigner signer(
        nix::SecretKey::parse(nix::readFile(std::string(key_file))));
    auto root = nixStore->parseStorePath(std::string(store_path));
    nix::StorePathSet closure;
    nixStore->computeFSClosure(root, closure);
    for (auto &p : closure) {
      auto info = nixStore->queryPathInfo(p);
      nix::ValidPathInfo info2(*info);
      info2.sign(*nixStore, signer);
      nixStore->addSignatures(p, info2.sigs);
    }
    return rust::String();
  } catch (const std::exception &e) {
    return rust::String(e.what());
  }
}

CxxListGenerationsResult list_generations(rust::Str profile_path) {
  CxxListGenerationsResult out{rust::String(), {}};
  try {
    auto [gens, current] =
        nix::findGenerations(std::filesystem::path(std::string(profile_path)));
    for (auto &g : gens) {
      CxxProfileGeneration cg{};
      cg.id = g.number;
      cg.store_path = rust::String(g.path.string());
      cg.creation_time_unix = static_cast<int64_t>(g.creationTime);
      cg.current = current.has_value() && *current == g.number;
      out.generations.push_back(cg);
    }
  } catch (const std::exception &e) {
    out.error = rust::String(e.what());
  }
  return out;
}

static std::vector<std::string> split_lines(rust::Str joined) {
  std::vector<std::string> out;
  std::string buf;
  std::istringstream iss((std::string(joined)));
  while (std::getline(iss, buf)) {
    if (!buf.empty())
      out.push_back(buf);
  }
  return out;
}

CxxBuildResult build_drv_outputs(Store *store, rust::Str drv_path,
                                 // TODO: Vec<str>
                                 rust::Str output_names_joined) {
  CxxBuildResult res{rust::String(), {}};
  try {
    auto nixStore = store->ptr;
    auto sp = nixStore->parseStorePath(std::string(drv_path));

    nix::DerivedPath::Built built{
        .drvPath = nix::makeConstantStorePathRef(sp),
        .outputs = nix::OutputsSpec{nix::OutputsSpec::All{}},
    };
    auto names = split_lines(output_names_joined);
    if (!names.empty()) {
      std::set<nix::OutputName, std::less<>> nameSet;
      for (auto &n : names)
        nameSet.insert(n);
      built.outputs =
          nix::OutputsSpec{nix::OutputsSpec::Names{std::move(nameSet)}};
    }

    std::vector<nix::DerivedPath> reqs;
    reqs.push_back(built);

    auto results = nixStore->getBuilder()->buildPathsWithResults(reqs);
    for (auto &r : results) {
      if (auto *failure = r.tryGetFailure()) {
        res.error = rust::String(failure->what());
        return res;
      }
    }
    for (auto &r : results) {
      if (auto *success = r.tryGetSuccess()) {
        for (auto &[name, real] : success->builtOutputs) {
          res.outputs.push_back(
              rust::String(nixStore->printStorePath(real.outPath)));
        }
      }
    }
  } catch (const std::exception &e) {
    res.error = rust::String(e.what());
  }
  return res;
}

CxxBuildResult substitute_paths(Store *store, rust::Str paths_joined) {
  CxxBuildResult res{rust::String(), {}};
  try {
    auto nixStore = store->ptr;
    auto paths = split_lines(paths_joined);

    std::vector<nix::DerivedPath> reqs;
    reqs.reserve(paths.size());
    for (auto &p : paths) {
      reqs.push_back(nix::DerivedPath::Opaque{nixStore->parseStorePath(p)});
    }

    // Substituter miss will cause scheduler to trigger build
    auto results = nixStore->getBuilder()->buildPathsWithResults(reqs);
    for (auto &r : results) {
      if (r.tryGetSuccess() == nullptr)
        continue;
      if (auto *opaque = std::get_if<nix::DerivedPath::Opaque>(&r.path.raw())) {
        res.outputs.push_back(
            rust::String(nixStore->printStorePath(opaque->path)));
      }
    }
  } catch (const std::exception &e) {
    res.error = rust::String(e.what());
  }
  return res;
}

bool is_valid_path(Store *store, rust::Str path) {
  try {
    auto nixStore = store->ptr;
    auto sp = nixStore->parseStorePath(std::string(path));
    return nixStore->isValidPath(sp);
  } catch (const std::exception &) {
    return false;
  }
}

CxxPathInfo query_path_info(Store *store, rust::Str path) {
  CxxPathInfo out{rust::String(), rust::String(), 0, {}, {}};
  try {
    auto nixStore = store->ptr;
    auto sp = nixStore->parseStorePath(std::string(path));
    auto info = nixStore->queryPathInfo(sp);
    out.nar_hash =
        rust::String(info->narHash.to_string(nix::HashFormat::Nix32, true));
    out.nar_size = info->narSize;
    for (auto &r : info->references)
      out.references.push_back(rust::String(nixStore->printStorePath(r)));
    for (auto &s : info->sigs)
      out.sigs.push_back(rust::String(s.to_string()));
  } catch (const std::exception &e) {
    out.error = rust::String(e.what());
  }
  return out;
}

rust::String add_temp_root(Store *store, rust::Str path) {
  try {
    auto nixStore = store->ptr;
    auto sp = nixStore->parseStorePath(std::string(path));
    nixStore->addTempRoot(sp);
    return rust::String();
  } catch (const std::exception &e) {
    return rust::String(e.what());
  }
}

CxxBuildResult compute_closure(Store *store, rust::Str path) {
  CxxBuildResult res{rust::String(), {}};
  try {
    auto nixStore = store->ptr;
    auto root = nixStore->parseStorePath(std::string(path));
    nix::StorePathSet closure;
    nixStore->computeFSClosure(root, closure);
    for (auto &p : closure)
      res.outputs.push_back(rust::String(nixStore->printStorePath(p)));
  } catch (const std::exception &e) {
    res.error = rust::String(e.what());
  }
  return res;
}

namespace {
struct RustFnSink : nix::Sink {
  size_t data;
  rust::Fn<bool(size_t, rust::Slice<const uint8_t>)> sink;
  RustFnSink(size_t data,
             rust::Fn<bool(size_t, rust::Slice<const uint8_t>)> sink)
      : data(data), sink(sink) {}
  void operator()(std::string_view chunk) override {
    bool ok = sink(data, rust::Slice<const uint8_t>(
                             reinterpret_cast<const uint8_t *>(chunk.data()),
                             chunk.size()));
    if (!ok)
      throw nix::Error("nar sink aborted");
  }
};
} // namespace

rust::String
nar_from_path(Store *store, rust::Str path, size_t sink_data,
              rust::Fn<bool(size_t, rust::Slice<const uint8_t>)> sink) {
  try {
    auto nixStore = store->ptr;
    auto sp = nixStore->parseStorePath(std::string(path));
    RustFnSink s(sink_data, sink);
    nixStore->narFromPath(sp, s);
    return rust::String();
  } catch (const std::exception &e) {
    return rust::String(e.what());
  }
}

AddFileToStoreResult add_file_to_store(Store *store, rust::Str name,
                                       rust::Str path) {
  AddFileToStoreResult out{rust::String(), rust::String(), rust::String()};
  try {
    auto nixStore = store->ptr;
    auto src = nix::SourcePath(
        nix::getFSSourceAccessor(),
        nix::CanonPath(
            nix::absPath(std::filesystem::path(std::string(path))).string()));
    auto info = nixStore->addToStoreSlow(std::string(name), src,
                                         nix::ContentAddressMethod::Raw::Flat,
                                         nix::HashAlgorithm::SHA256);
    out.store_path = rust::String(nixStore->printStorePath(info.path));
    if (info.ca.has_value()) {
      out.hash =
          rust::String(info.ca->hash.to_string(nix::HashFormat::SRI, true));
    }
  } catch (const std::exception &e) {
    out.error = rust::String(e.what());
  }
  return out;
}
