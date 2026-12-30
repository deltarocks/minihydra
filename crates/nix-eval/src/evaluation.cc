#include "evaluation.hh"
#include "nix-eval/src/evaluation.rs"
#include <nix/expr/provenance.hh>
#include <nix/store/async-path-writer.hh>
#include <nix_api_expr_internal.h>
#include <nlohmann/json.hpp>

namespace {

// The evaluation context is the only thing nix hands on to the threads and
// fibers that evaluate for this one, and provenance is all it has.
struct EvaluationMark : nix::Provenance {
  rust::Box<Counter> counter;
  std::shared_ptr<const nix::Provenance> next;

  EvaluationMark(rust::Box<Counter> counter,
                 std::shared_ptr<const nix::Provenance> next)
      : counter(std::move(counter)), next(std::move(next)) {}

  nlohmann::json to_json() const override {
    return next ? next->to_json() : nlohmann::json{{"type", "evaluation"}};
  }
};

const EvaluationMark *current_mark() {
  return dynamic_cast<const EvaluationMark *>(
      nix::EvalState::evalContext.provenance.get());
}

std::shared_ptr<const nix::Provenance>
without_mark(std::shared_ptr<const nix::Provenance> provenance) {
  if (auto mark =
          std::dynamic_pointer_cast<const EvaluationMark>(provenance)) {
    return mark->next;
  }
  if (auto derivation =
          std::dynamic_pointer_cast<const nix::DerivationProvenance>(
              provenance)) {
    if (auto mark = std::dynamic_pointer_cast<const EvaluationMark>(
            derivation->next)) {
      return std::make_shared<const nix::DerivationProvenance>(
          mark->next, derivation->meta);
    }
  }
  return provenance;
}

struct CountingWriter : nix::AsyncPathWriter {
  nix::ref<nix::AsyncPathWriter> next;

  CountingWriter(nix::ref<nix::AsyncPathWriter> next) : next(next) {}

  nix::StorePath
  addPath(std::string contents, std::string name, nix::StorePathSet references,
          nix::RepairFlag repair,
          std::shared_ptr<const nix::Provenance> provenance) override {
    auto path = next->addPath(std::move(contents), std::move(name),
                              std::move(references), repair,
                              without_mark(std::move(provenance)));
    if (path.isDerivation()) {
      if (auto mark = current_mark()) {
        auto s = path.to_string();
        mark->counter->added(
            {reinterpret_cast<const unsigned char *>(s.data()), s.size()});
      }
    }
    return path;
  }

  void waitForPath(const nix::StorePath &path) override {
    next->waitForPath(path);
  }

  void waitForAllPaths() override { next->waitForAllPaths(); }
};

} // namespace

Counted::Counted(rust::Box<Counter> counter)
    : outside(nix::EvalState::evalContext.provenance) {
  nix::EvalState::evalContext.provenance =
      std::make_shared<const EvaluationMark>(std::move(counter), outside);
}

Counted::~Counted() {
  nix::EvalState::evalContext.provenance = std::move(outside);
}

std::unique_ptr<Counted> count_here(rust::Box<Counter> counter) {
  return std::make_unique<Counted>(std::move(counter));
}

const Counter *current_counter() {
  auto mark = current_mark();
  return mark ? &*mark->counter : nullptr;
}

void count_derivations(EvalState *state) {
  auto &writer = state->state.asyncPathWriter;
  writer = nix::make_ref<CountingWriter>(writer);
}
