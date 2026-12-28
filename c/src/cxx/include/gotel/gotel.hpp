#pragma once

#include <gotel/gotel.h>

#include <cstddef>
#include <cstdint>
#include <memory>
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
  scope(scope &&other) noexcept
      : keepalive_(std::move(other.keepalive_)), native_(other.native_), active_(other.active_) {
    other.active_ = false;
  }
  scope &operator=(scope &&other) noexcept {
    if (this != &other) {
      reset();
      keepalive_ = std::move(other.keepalive_);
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
    keepalive_.reset();
  }
  void end() noexcept { reset(); }
  void cancel() noexcept {
    if (active_)
      gotel_cancel(&native_);
    active_ = false;
    keepalive_.reset();
  }
  [[nodiscard]] bool active() const noexcept { return active_; }
  [[nodiscard]] context span_context() const noexcept { return context{native_.context}; }
  [[nodiscard]] std::uint64_t elapsed_ns() const noexcept { return active_ ? gotel_scope_elapsed_ns(&native_) : 0; }
  [[nodiscard]] double elapsed_ms() const noexcept { return GOTEL_NS_TO_MS(elapsed_ns()); }
  [[nodiscard]] double elapsed_s() const noexcept { return GOTEL_NS_TO_S(elapsed_ns()); }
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
  friend GOTEL_CXX_API scope start_span(std::size_t operation, const context *parent) noexcept;
  friend GOTEL_CXX_API scope start_retained_span(std::size_t operation, const context *parent) noexcept;
  std::shared_ptr<void> keepalive_;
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

/** Configuration for a process-wide RAII telemetry session with background tick thread. */
struct session_config {
  static constexpr std::size_t npos = static_cast<std::size_t>(-1);

  std::string service_name;
  std::string service_version;
  std::string application_name;
  std::string command_name;
  std::string default_endpoint{"http://127.0.0.1:4318"};
  /** Optional app-specific opt-in environment variable (e.g. "BEATGLASS_OTEL"). */
  std::string enable_env_var;

  const gotel_operation_t *operations = nullptr;
  std::size_t operation_count = 0;
  const gotel_metric_t *metrics = nullptr;
  std::size_t metric_count = 0;

  int argc = 0;
  const char *const *argv = nullptr;
  bool redact_command_args = true;
  const gotel_command_rule_t *command_rules = nullptr;
  std::size_t command_rule_count = 0;

  bool enable_default_endpoint = false;
  unsigned signals = GOTEL_ALL;
  double realtime_sample_rate = 0.10;
  std::uint32_t realtime_max_per_second = 20;
  std::uint32_t metrics_interval_ms = 5000;
  std::uint32_t tick_interval_ms = 100;
  std::uint32_t flush_timeout_ms = 2000;

  /** Optional GAUGE metric index for periodic process RSS sampling by the tick owner. */
  std::size_t rss_metric_index = npos;
  std::uint32_t rss_interval_ms = 5000;

  /** Optional nonblocking deadlock/stall watchdog configuration. */
  gotel_watchdog_options_t watchdog{};
};

namespace detail {
struct session_state;
} // namespace detail

/** Lightweight monotonic nanosecond stopwatch built on gotel_monotonic_now_ns. */
class timer {
public:
  timer() noexcept : start_ns_(GOTEL_NOW_MONOTONIC_NS()) {}
  [[nodiscard]] std::uint64_t start_ns() const noexcept { return start_ns_; }
  [[nodiscard]] std::uint64_t elapsed_ns() const noexcept { return GOTEL_ELAPSED_NS(start_ns_); }
  [[nodiscard]] double elapsed_us() const noexcept { return GOTEL_ELAPSED_US(start_ns_); }
  [[nodiscard]] double elapsed_ms() const noexcept { return GOTEL_ELAPSED_MS(start_ns_); }
  [[nodiscard]] double elapsed_s() const noexcept { return GOTEL_ELAPSED_S(start_ns_); }
  void reset() noexcept { start_ns_ = GOTEL_NOW_MONOTONIC_NS(); }

private:
  std::uint64_t start_ns_;
};

/**
 * Process-wide RAII telemetry session managing a gotel host, standard OTEL_*
 * environment activation, redacted command args, and a single background tick
 * thread. Destruction stops the tick thread, drains pending telemetry, and
 * uninstalls the active session cleanly.
 */
class GOTEL_CXX_API session {
public:
  explicit session(const session_config &config);
  ~session() noexcept;
  session(const session &) = delete;
  session &operator=(const session &) = delete;
  session(session &&) noexcept;
  session &operator=(session &&) noexcept;

  [[nodiscard]] bool is_active() const noexcept;
  [[nodiscard]] bool flush() noexcept;
  void shutdown() noexcept;
  [[nodiscard]] gotel_host_t *native_host() const noexcept;

private:
  std::shared_ptr<detail::session_state> state_;
};

/** Return current process resident set size in bytes, or 0 if unavailable. */
[[nodiscard]] GOTEL_CXX_API std::uint64_t process_rss_bytes() noexcept;

/** Return whether a process-wide gotel::session is currently installed and active. */
[[nodiscard]] GOTEL_CXX_API bool session_active() noexcept;

/** Return the active thread's trace context, or an invalid context when inactive. */
[[nodiscard]] GOTEL_CXX_API context current_context() noexcept;

/** Start a span on the active session (no-op scope when inactive). */
[[nodiscard]] GOTEL_CXX_API scope start_span(std::size_t operation, const context *parent = nullptr) noexcept;

/** Start a retained diagnostic span on the active session (no-op scope when inactive). */
[[nodiscard]] GOTEL_CXX_API scope start_retained_span(std::size_t operation, const context *parent = nullptr) noexcept;

/** Record a metric on the active session (thread-safe, allocation-free, no-op when inactive). */
GOTEL_CXX_API void record_metric(std::size_t metric, double value) noexcept;

/** Emit a trace-correlated log on the active session (no-op when inactive). */
GOTEL_CXX_API void log(otlp_severity_t severity, std::string_view body, const char *file = nullptr, int line = 0,
                       const char *function = nullptr) noexcept;

/**
 * Acquire a shared lifetime token keeping the active session's gotel_host_t*
 * alive until released (for example, for SQLite trace attachments).
 */
[[nodiscard]] GOTEL_CXX_API std::shared_ptr<void> retain_session_host(gotel_host_t **out_host) noexcept;

} // namespace gotel
