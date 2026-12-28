#pragma once

#include <gotel/gotel.h>

#include <cstddef>
#include <cstdint>
#include <string>
#include <string_view>
#include <type_traits>
#include <utility>
#include <variant>
#include <version>

#if defined(__cpp_lib_expected) && __cpp_lib_expected >= 202202L
#include <expected>
#endif

namespace gotel {

#if defined(__cpp_lib_expected) && __cpp_lib_expected >= 202202L

template <typename T, typename E> using expected = std::expected<T, E>;
template <typename E> using unexpected = std::unexpected<E>;

#else

template <typename E> class unexpected {
public:
  explicit unexpected(E error) noexcept(std::is_nothrow_move_constructible_v<E>) : error_(std::move(error)) {}
  [[nodiscard]] const E &error() const & noexcept { return error_; }
  [[nodiscard]] E &error() & noexcept { return error_; }
  [[nodiscard]] E &&error() && noexcept { return std::move(error_); }

private:
  E error_;
};

template <typename T, typename E> class expected {
public:
  expected(T value) noexcept(std::is_nothrow_move_constructible_v<T>)
      : storage_(std::in_place_index<0>, std::move(value)) {}
  expected(unexpected<E> error) noexcept(std::is_nothrow_move_constructible_v<E>)
      : storage_(std::in_place_index<1>, std::move(error).error()) {}

  [[nodiscard]] bool has_value() const noexcept { return storage_.index() == 0; }
  [[nodiscard]] explicit operator bool() const noexcept { return has_value(); }

  [[nodiscard]] T &value() & { return std::get<0>(storage_); }
  [[nodiscard]] const T &value() const & { return std::get<0>(storage_); }
  [[nodiscard]] T &&value() && { return std::get<0>(std::move(storage_)); }

  [[nodiscard]] T &operator*() & noexcept { return *std::get_if<0>(&storage_); }
  [[nodiscard]] const T &operator*() const & noexcept { return *std::get_if<0>(&storage_); }
  [[nodiscard]] T *operator->() noexcept { return std::get_if<0>(&storage_); }
  [[nodiscard]] const T *operator->() const noexcept { return std::get_if<0>(&storage_); }

  [[nodiscard]] E &error() & { return std::get<1>(storage_); }
  [[nodiscard]] const E &error() const & { return std::get<1>(storage_); }
  [[nodiscard]] E &&error() && { return std::get<1>(std::move(storage_)); }

private:
  std::variant<T, E> storage_;
};

#endif

struct GOTEL_CXX_API error {
  otlp_status_t code;
  [[nodiscard]] std::string message() const;
};

class context {
public:
  context() = default;
  explicit context(gotel_context_t value) : value_(value) {}
  [[nodiscard]] const gotel_context_t &native() const noexcept { return value_; }
  [[nodiscard]] static context current() noexcept { return context{gotel_current_context()}; }

private:
  gotel_context_t value_{};
};

class GOTEL_CXX_API scope {
public:
  scope() = default;
  ~scope() { reset(); }
  scope(const scope &) = delete;
  scope &operator=(const scope &) = delete;
  scope(scope &&other) noexcept : native_(other.native_), active_(other.active_) { other.active_ = false; }
  scope &operator=(scope &&other) noexcept {
    if (this != &other) {
      reset();
      native_ = other.native_;
      active_ = other.active_;
      other.active_ = false;
    }
    return *this;
  }
  void reset() noexcept {
    if (active_)
      gotel_end(&native_);
    active_ = false;
  }
  void end() noexcept { reset(); }
  void cancel() noexcept {
    if (active_)
      gotel_cancel(&native_);
    active_ = false;
  }
  [[nodiscard]] bool active() const noexcept { return active_; }
  [[nodiscard]] context span_context() const noexcept { return context{native_.context}; }
  void success() noexcept { gotel_outcome(&native_, GOTEL_OUTCOME_SUCCESS, nullptr); }
  void outcome(gotel_outcome_t result, std::string_view error_type = {}) noexcept;
  void fail(std::string_view type, std::string_view message) noexcept;
  void set(std::string_view key, const char *value) noexcept;
  void set(std::string_view key, std::string_view value) noexcept;
  void set(std::string_view key, std::int64_t value) noexcept;
  void set(std::string_view key, double value) noexcept;
  void set(std::string_view key, bool value) noexcept;

private:
  friend class host;
  gotel_scope_t native_{};
  bool active_ = false;
};

class GOTEL_CXX_API host {
public:
  static expected<host, error> create(const gotel_options_t &options);
  ~host() {
    if (native_)
      gotel_destroy(native_);
  }
  host(const host &) = delete;
  host &operator=(const host &) = delete;
  host(host &&other) noexcept : native_(other.native_) { other.native_ = nullptr; }
  host &operator=(host &&other) noexcept {
    if (this != &other) {
      if (native_)
        gotel_destroy(native_);
      native_ = other.native_;
      other.native_ = nullptr;
    }
    return *this;
  }
  [[nodiscard]] expected<scope, error> start(std::size_t operation, const context *parent = nullptr) noexcept;
  [[nodiscard]] scope start_retained(std::size_t operation, const context *parent = nullptr) noexcept;
  [[nodiscard]] gotel_host_t *native() const noexcept { return native_; }
  [[nodiscard]] otlp_status_t metric(std::size_t index, double value) noexcept {
    return gotel_metric_record(native_, index, value);
  }
  void log(otlp_severity_t severity, std::string_view body) noexcept;
  [[nodiscard]] otlp_status_t tick() noexcept { return gotel_tick(native_); }
  [[nodiscard]] otlp_status_t drain() noexcept { return gotel_drain(native_); }
  [[nodiscard]] otlp_status_t shutdown() noexcept { return gotel_shutdown(native_); }

private:
  explicit host(gotel_host_t *native) : native_(native) {}
  gotel_host_t *native_ = nullptr;
};

} // namespace gotel
