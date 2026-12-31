#include "nix-eval/src/lib.rs"
#include "lib.hh"
#include <nix/expr/eval.hh>
#include <nix/expr/parallel-eval.hh>
#include <nix/fetchers/fetch-settings.hh>
#include <nix_api_expr_internal.h>
#include <nix_api_fetchers.h>
#include <nix_api_flake_internal.hh>

#include <cstdlib>

struct nix_fetchers_settings {
  nix::ref<nix::fetchers::Settings> settings;
};

extern "C" {
void set_fetcher_setting(nix_fetchers_settings *settings_struct,
                         const char *setting, const char *value) {
  auto &settings_ref = settings_struct->settings;
  bool result = settings_ref->set(setting, value);
}

void set_lock_flags_use_registries(nix_flake_lock_flags *flags,
                                   bool follow_setting, bool value) {
  flags->lockFlags->useRegistries =
      follow_setting ? std::nullopt : std::optional<bool>(value);
}
}

bool on_eval_worker() { return nix::Executor::amWorkerThread; }

void shut_down_executor(EvalState *state) {
  state->state.executor->shutdown();
}

void stop_at_exit() { std::atexit(stop_evaluator_at_exit); }
