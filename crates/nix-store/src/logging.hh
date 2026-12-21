#pragma once
#include "nix-store/src/logging.rs"
#include "rust/cxx.h"
#include <nix_api_util.h>
#include <nix_api_util_internal.h>

struct ErrorInfoBuilder;

extern "C" {
void apply_tracing_logger();
void set_nix_verbosity(uint32_t lvl);
rust::Box<ErrorInfoBuilder> extract_error_info(const nix_c_context *ctx);
}
