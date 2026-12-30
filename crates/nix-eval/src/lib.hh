#pragma once
#include "rust/cxx.h"
#include <nix_api_fetchers.h>
#include <nix_api_flake.h>

extern "C" {
void set_fetcher_setting(nix_fetchers_settings *settings, const char *setting,
                         const char *value);
void set_lock_flags_use_registries(nix_flake_lock_flags *flags,
                                   bool follow_setting, bool value);
}

bool on_eval_worker();
