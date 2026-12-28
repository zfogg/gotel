#include <gotel/gotel.hpp>

#include <utility>

namespace gotel {

std::string error::message() const {
  return "Gotel operation failed (status " + std::to_string(static_cast<int>(code)) + ")";
}

void scope::outcome(gotel_outcome_t result, std::string_view error_type) noexcept {
  if (error_type.empty()) {
    gotel_outcome(&native_, result, nullptr);
    return;
  }
  try {
    std::string type_copy(error_type);
    gotel_outcome(&native_, result, type_copy.c_str());
  } catch (...) {
    gotel_outcome(&native_, result, nullptr);
  }
}

void scope::fail(std::string_view type, std::string_view message) noexcept {
  try {
    std::string type_copy(type), message_copy(message);
    gotel_error(&native_, type_copy.c_str(), message_copy.c_str());
  } catch (...) {
    gotel_error(&native_, "unknown", "");
  }
}

void scope::set(std::string_view key, const char *value) noexcept {
  if (!value)
    return;
  set(key, std::string_view(value));
}

void scope::set(std::string_view key, std::string_view value) noexcept {
  try {
    std::string key_copy(key), value_copy(value);
    gotel_attr_string(&native_, key_copy.c_str(), value_copy.c_str());
  } catch (...) {
  }
}

void scope::set(std::string_view key, std::int64_t value) noexcept {
  try {
    std::string key_copy(key);
    gotel_attr_int(&native_, key_copy.c_str(), value);
  } catch (...) {
  }
}

void scope::set(std::string_view key, double value) noexcept {
  try {
    std::string key_copy(key);
    gotel_attr_double(&native_, key_copy.c_str(), value);
  } catch (...) {
  }
}

void scope::set(std::string_view key, bool value) noexcept {
  try {
    std::string key_copy(key);
    gotel_attr_bool(&native_, key_copy.c_str(), value);
  } catch (...) {
  }
}

expected<host, error> host::create(const gotel_options_t &options) {
  gotel_host_t *native = nullptr;
  auto code = gotel_create(&options, &native);
  if (code != OTLP_OK)
    return unexpected<error>(error{code});
  return host(native);
}

expected<scope, error> host::start(std::size_t operation, const context *parent) noexcept {
  scope result;
  auto value = parent ? parent->native() : gotel_context_t{};
  gotel_begin(native_, &result.native_, operation, parent ? &value : nullptr);
  result.active_ = result.native_.active;
  return result;
}

scope host::start_retained(std::size_t operation, const context *parent) noexcept {
  scope result;
  auto value = parent ? parent->native() : gotel_context_t{};
  result.active_ = gotel_begin_retained(native_, &result.native_, operation, parent ? &value : nullptr);
  return result;
}

void host::log(otlp_severity_t severity, std::string_view body) noexcept {
  try {
    std::string body_copy(body);
    gotel_log_at(native_, severity, body_copy.c_str(), nullptr, 0, nullptr);
  } catch (...) {
  }
}

} // namespace gotel
