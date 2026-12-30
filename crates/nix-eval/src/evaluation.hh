#pragma once
#include "rust/cxx.h"
#include <memory>
#include <nix/expr/eval.hh>
#include <nix_api_expr.h>

struct Counter;

/// While it exists, what this thread evaluates, and what nix evaluates for it
/// on other threads, belongs to one counter.
class Counted {
  std::shared_ptr<const nix::Provenance> outside;

public:
  explicit Counted(rust::Box<Counter> counter);
  Counted(const Counted &) = delete;
  Counted &operator=(const Counted &) = delete;
  ~Counted();
};

std::unique_ptr<Counted> count_here(rust::Box<Counter> counter);
const Counter *current_counter();
void count_derivations(EvalState *state);
