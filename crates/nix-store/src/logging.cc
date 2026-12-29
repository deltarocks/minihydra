#include "logging.hh"
#include <nix/util/logging.hh>
#include <nix/util/position.hh>
#include <span>
#include <utility>

using namespace nix;

rust::Box<ErrorInfoBuilder> copy_error_info(const ErrorInfo &ei) {
  auto s = ei.msg.str();
  rust::Slice<const unsigned char> str(
      reinterpret_cast<const unsigned char *>(s.data()), s.size());
  auto b = new_error_info(std::to_underlying(ei.level), str);
  if (!ei.traces.empty()) {
    for (auto iter = ei.traces.rbegin(); iter != ei.traces.rend(); ++iter) {
      auto msg = iter->hint.str();

      rust::Slice<const unsigned char> msgv(
          reinterpret_cast<const unsigned char *>(msg.data()), msg.size());

      std::ostringstream oss;
      if (iter->pos) {
        iter->pos->print(oss, true);
      }
      std::string pos = oss.str();

      rust::Slice<const unsigned char> posv(
          reinterpret_cast<const unsigned char *>(pos.data()), pos.size());

      b->push_stack_frame(msgv, posv);
    }
  }
  return b;
}

static rust::Slice<const unsigned char> bytes(std::string_view s) {
  return {reinterpret_cast<const unsigned char *>(s.data()), s.size()};
}

static void add_fields(StartActivityBuilder &b,
                       std::span<const Logger::Field> fields) {
  for (auto &f : fields) {
    if (auto i = std::get_if<uint64_t>(&f)) {
      b.add_int_field(*i);
    } else if (auto s = std::get_if<std::string>(&f)) {
      rust::Slice<const unsigned char> str(
          reinterpret_cast<const unsigned char *>(s->data()), s->size());
      b.add_string_field(str);
    } else {
      unreachable();
    }
  }
}

struct TracingLogger : Logger {
  TracingLogger() {}

  bool isVerbose() override { return true; }
  void log(Verbosity lvl, std::string_view s) noexcept override {
    rust::Slice<const unsigned char> str(
        reinterpret_cast<const unsigned char *>(s.data()), s.size());
    emit_log(std::to_underlying(lvl), str);
  }
  void logEI(const ErrorInfo &ei) noexcept override {
    auto b = copy_error_info(ei);
    b->emit_error_info();
  }

  void startActivity(ActivityId act, Verbosity lvl, ActivityType type,
                     const std::string &s, std::span<const Field> fields,
                     ActivityId parent) noexcept override {
    auto b = new_start_activity(act, std::to_underlying(lvl), type);
    add_fields(*b, fields);
    b->emit(parent, s);
  };

  void startActivity(ActivityId act, Verbosity lvl, std::string_view name,
                     Metadata metadata, std::string_view s,
                     ActivityId parent) noexcept override {
    auto b = new_start_activity(act, std::to_underlying(lvl), actStringly);
    b->set_name(bytes(name));
    for (auto &[key, value] : metadata) {
      if (auto v = std::get_if<std::string>(&value))
        b->add_metadata(bytes(key), bytes(*v));
    }
    b->emit(parent, std::string(s));
  };

  void stopActivity(ActivityId act) noexcept override { emit_stop(act); };

  void result(ActivityId act, ResultType type,
              std::span<const Field> fields) noexcept override {
    auto b = new_start_activity(act, 0, type);
    add_fields(*b, fields);
    b->emit_result(type);
  };

  void writeToStdout(std::string_view s) override {
    emit_warn("writeToStdout() called, but unsupported");
  }
  void warn(const std::string &msg) noexcept override { emit_warn(msg); }

  virtual std::optional<char> ask(std::string_view s) {
    emit_warn("ask() called, but unsupported");
    return {};
  }
};

extern "C" {
void apply_tracing_logger() {
  auto old = logger;
  logger = new TracingLogger();
  delete old;
}
void set_nix_verbosity(uint32_t lvl) { verbosity = (Verbosity)lvl; }
rust::Box<ErrorInfoBuilder>
extract_error_info(const nix_c_context *read_context) {
  return copy_error_info(read_context->info.value());
}
}
