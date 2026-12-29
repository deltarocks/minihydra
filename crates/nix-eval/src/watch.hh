#pragma once
#include "rust/cxx.h"
#include <cstdint>
#include <filesystem>
#include <map>
#include <memory>
#include <mutex>
#include <nix_api_expr.h>
#include <nix_api_flake.h>
#include <nix_api_util.h>

enum class ReadKind : uint8_t;
struct RawRead;
struct RawSource;

struct WatchLog {
  void read(const std::filesystem::path &path, ReadKind kind) const;
  void source(const std::filesystem::path &path, bool git) const;

  rust::Vec<RawRead> reads() const;
  rust::Vec<RawSource> sources() const;

private:
  mutable std::mutex mutex;
  mutable std::map<std::filesystem::path, ReadKind> reads_;
  mutable std::map<std::filesystem::path, bool> sources_;
};

std::shared_ptr<WatchLog> new_watch_log();

nix_locked_flake *lock_flake_watched(nix_c_context *context,
                                     nix_flake_settings *settings,
                                     EvalState *state,
                                     nix_flake_lock_flags *flags,
                                     nix_flake_reference *reference,
                                     std::shared_ptr<WatchLog> log);
