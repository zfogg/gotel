#include <gotel/gotel.hpp>

#include <cctype>
#include <chrono>
#include <condition_variable>
#include <cstdlib>
#include <mutex>
#include <shared_mutex>
#include <thread>
#include <utility>

#if defined(__linux__)
#include <fstream>
#include <unistd.h>
#elif defined(__APPLE__)
#include <mach/mach.h>
#elif defined(_WIN32)
#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef PSAPI_VERSION
#define PSAPI_VERSION 2
#endif
// clang-format off
#include <windows.h>
#include <psapi.h>
// clang-format on
#endif

namespace gotel {

namespace {

bool env_nonempty(const char *name) noexcept {
  if (!name || !name[0])
    return false;
  const char *value = std::getenv(name);
  return value != nullptr && value[0] != '\0';
}

bool env_truthy(const char *name) noexcept {
  if (!name || !name[0])
    return false;
  const char *value = std::getenv(name);
  if (!value || !value[0])
    return false;
  std::string lower;
  for (const char *p = value; *p; ++p)
    lower.push_back(static_cast<char>(std::tolower(static_cast<unsigned char>(*p))));
  return lower == "1" || lower == "true" || lower == "yes" || lower == "on";
}

bool should_activate(const session_config &config) noexcept {
  if (env_truthy("OTEL_SDK_DISABLED"))
    return false;
  return config.enable_default_endpoint ||
         (!config.enable_env_var.empty() && env_truthy(config.enable_env_var.c_str())) ||
         env_nonempty("OTEL_EXPORTER_OTLP_ENDPOINT") || env_nonempty("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") ||
         env_nonempty("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT") || env_nonempty("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT");
}

} // namespace

namespace detail {

struct scope_state {
  std::shared_ptr<void> keepalive;
  gotel_scope_t native{};
  bool active = false;

  ~scope_state() noexcept {
    if (active) {
      gotel_end(&native);
      active = false;
    }
  }
};

struct session_state {
  gotel_host_t *host = nullptr;
  std::size_t rss_metric_index = session_config::npos;
  std::uint32_t rss_interval_ms = 5000;
  std::uint32_t tick_interval_ms = 100;
  std::mutex tick_mutex;
  std::mutex owner_mutex;
  std::condition_variable tick_cv;
  bool stopping = false;
  bool drained = false;
  std::thread tick_thread;

  void sample_rss_locked() noexcept {
    if (!host || rss_metric_index == session_config::npos)
      return;
    const auto rss = process_rss_bytes();
    if (rss > 0)
      (void)gotel_metric_record(host, rss_metric_index, static_cast<double>(rss));
  }

  void start_tick_thread() {
    tick_thread = std::thread([this] {
      std::unique_lock lock(tick_mutex);
      const auto rss_period = std::chrono::milliseconds(rss_interval_ms > 0 ? rss_interval_ms : 5000);
      auto last_rss = std::chrono::steady_clock::now() - rss_period;
      while (!stopping) {
        lock.unlock();
        {
          std::lock_guard owner_lock(owner_mutex);
          if (host && !drained) {
            const auto now = std::chrono::steady_clock::now();
            if (rss_metric_index != session_config::npos && now - last_rss >= rss_period) {
              sample_rss_locked();
              last_rss = now;
            }
            (void)gotel_tick(host);
          }
        }
        lock.lock();
        if (stopping)
          break;
        tick_cv.wait_for(lock, std::chrono::milliseconds(tick_interval_ms > 0 ? tick_interval_ms : 100),
                         [this] { return stopping; });
      }
    });
  }

  bool flush_now() noexcept {
    if (!host)
      return false;
    std::lock_guard owner_lock(owner_mutex);
    if (drained)
      return true;
    sample_rss_locked();
    return gotel_drain(host) == OTLP_OK;
  }

  void stop_and_drain() noexcept {
    {
      std::lock_guard lock(tick_mutex);
      if (stopping)
        return;
      stopping = true;
    }
    tick_cv.notify_all();
    if (tick_thread.joinable())
      tick_thread.join();
    std::lock_guard owner_lock(owner_mutex);
    if (host && !drained) {
      sample_rss_locked();
      (void)gotel_drain(host);
      drained = true;
    }
  }

  ~session_state() noexcept {
    stop_and_drain();
    if (host) {
      gotel_destroy(host);
      host = nullptr;
    }
  }
};

} // namespace detail

namespace {

std::shared_mutex g_session_mutex;
std::shared_ptr<detail::session_state> g_active_session;

std::shared_ptr<detail::session_state> acquire_active_session() noexcept {
  try {
    std::shared_lock lock(g_session_mutex);
    return g_active_session;
  } catch (...) {
    return {};
  }
}

} // namespace

std::string error::message() const {
  return "Gotel operation failed (status " + std::to_string(static_cast<int>(code)) + ")";
}

scope::scope() noexcept = default;
scope::~scope() noexcept { reset(); }
scope::scope(scope &&other) noexcept : state_(other.state_) { other.state_ = nullptr; }
scope &scope::operator=(scope &&other) noexcept {
  if (this != &other) {
    reset();
    state_ = other.state_;
    other.state_ = nullptr;
  }
  return *this;
}

void scope::reset() noexcept {
  if (state_ && state_->active) {
    gotel_end(&state_->native);
    state_->active = false;
  }
  delete state_;
  state_ = nullptr;
}

void scope::cancel() noexcept {
  if (state_ && state_->active) {
    gotel_cancel(&state_->native);
    state_->active = false;
  }
  delete state_;
  state_ = nullptr;
}

bool scope::active() const noexcept { return state_ && state_->active; }

context scope::span_context() const noexcept {
  return (state_ && state_->active) ? context{state_->native.context} : context{};
}

std::uint64_t scope::elapsed_ns() const noexcept {
  return (state_ && state_->active) ? gotel_scope_elapsed_ns(&state_->native) : 0;
}

void scope::success() noexcept {
  if (state_ && state_->active)
    gotel_outcome(&state_->native, GOTEL_OUTCOME_SUCCESS, nullptr);
}

void scope::outcome(gotel_outcome_t result, std::string_view error_type) noexcept {
  if (!state_ || !state_->active)
    return;
  if (error_type.empty()) {
    gotel_outcome(&state_->native, result, nullptr);
    return;
  }
  try {
    std::string type_copy(error_type);
    gotel_outcome(&state_->native, result, type_copy.c_str());
  } catch (...) {
    gotel_outcome(&state_->native, result, nullptr);
  }
}

void scope::fail(std::string_view type, std::string_view message) noexcept {
  if (!state_ || !state_->active)
    return;
  try {
    std::string type_copy(type), message_copy(message);
    gotel_error(&state_->native, type_copy.c_str(), message_copy.c_str());
  } catch (...) {
    gotel_error(&state_->native, "unknown", "");
  }
}

void scope::set(std::string_view key, const char *value) noexcept {
  if (!value)
    return;
  set(key, std::string_view(value));
}

void scope::set(std::string_view key, std::string_view value) noexcept {
  if (!state_ || !state_->active || key.empty())
    return;
  try {
    std::string key_copy(key), value_copy(value);
    gotel_attr_string(&state_->native, key_copy.c_str(), value_copy.c_str());
  } catch (...) {
  }
}

void scope::set(std::string_view key, std::int64_t value) noexcept {
  if (!state_ || !state_->active || key.empty())
    return;
  try {
    std::string key_copy(key);
    gotel_attr_int(&state_->native, key_copy.c_str(), value);
  } catch (...) {
  }
}

void scope::set(std::string_view key, double value) noexcept {
  if (!state_ || !state_->active || key.empty())
    return;
  try {
    std::string key_copy(key);
    gotel_attr_double(&state_->native, key_copy.c_str(), value);
  } catch (...) {
  }
}

void scope::set(std::string_view key, bool value) noexcept {
  if (!state_ || !state_->active || key.empty())
    return;
  try {
    std::string key_copy(key);
    gotel_attr_bool(&state_->native, key_copy.c_str(), value);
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
  try {
    auto st = std::make_unique<detail::scope_state>();
    auto value = parent ? parent->native() : gotel_context_t{};
    gotel_begin(native_, &st->native, operation, parent ? &value : nullptr);
    st->active = st->native.active;
    if (st->active)
      result.state_ = st.release();
  } catch (...) {
  }
  return result;
}

scope host::start_retained(std::size_t operation, const context *parent) noexcept {
  scope result;
  try {
    auto st = std::make_unique<detail::scope_state>();
    auto value = parent ? parent->native() : gotel_context_t{};
    st->active = gotel_begin_retained(native_, &st->native, operation, parent ? &value : nullptr);
    if (st->active)
      result.state_ = st.release();
  } catch (...) {
  }
  return result;
}

void host::log(otlp_severity_t severity, std::string_view body) noexcept {
  if (!native_ || body.empty())
    return;
  try {
    std::string body_copy(body);
    gotel_log_at(native_, severity, body_copy.c_str(), nullptr, 0, nullptr);
  } catch (...) {
  }
}

std::uint64_t process_rss_bytes() noexcept {
#if defined(__linux__)
  std::ifstream statm("/proc/self/statm");
  std::uint64_t total_pages = 0;
  std::uint64_t rss_pages = 0;
  if (statm >> total_pages >> rss_pages) {
    const long page_size = sysconf(_SC_PAGESIZE);
    if (page_size > 0)
      return rss_pages * static_cast<std::uint64_t>(page_size);
  }
  return 0;
#elif defined(__APPLE__)
  mach_task_basic_info info{};
  mach_msg_type_number_t count = MACH_TASK_BASIC_INFO_COUNT;
  if (task_info(mach_task_self(), MACH_TASK_BASIC_INFO, reinterpret_cast<task_info_t>(&info), &count) == KERN_SUCCESS)
    return static_cast<std::uint64_t>(info.resident_size);
  return 0;
#elif defined(_WIN32)
  PROCESS_MEMORY_COUNTERS pmc{};
  if (GetProcessMemoryInfo(GetCurrentProcess(), &pmc, sizeof(pmc)))
    return static_cast<std::uint64_t>(pmc.WorkingSetSize);
  return 0;
#else
  return 0;
#endif
}

session::session(const session_config &config) {
  if (!should_activate(config))
    return;
  auto st = std::make_shared<detail::session_state>();
  st->rss_metric_index =
      (config.rss_metric_index < config.metric_count) ? config.rss_metric_index : session_config::npos;
  st->rss_interval_ms = config.rss_interval_ms;
  st->tick_interval_ms = config.tick_interval_ms;

  gotel_options_t opts{};
  opts.exporter.service_name = config.service_name.empty() ? "gotel-app" : config.service_name.c_str();
  opts.exporter.flush_timeout_ms = config.flush_timeout_ms > 0 ? config.flush_timeout_ms : 2000;
  otlp_resource_attr_t version_attr{};
  if (!config.service_version.empty()) {
    version_attr.key = "service.version";
    version_attr.value.type = OTLP_VALUE_STRING;
    version_attr.value.v.string_val = config.service_version.c_str();
    opts.exporter.resource_attributes = &version_attr;
    opts.exporter.n_resource_attributes = 1;
  }
  opts.signals = config.signals;
  opts.realtime_sample_rate = config.realtime_sample_rate;
  opts.realtime_max_per_second = config.realtime_max_per_second;
  opts.metrics_interval_ms = config.metrics_interval_ms;
  opts.monotonic_ns = gotel_monotonic_now_ns;
  opts.realtime_ns = gotel_realtime_now_ns;
  opts.operations = config.operations;
  opts.operation_count = config.operation_count;
  opts.metrics = config.metrics;
  opts.metric_count = config.metric_count;
  opts.application_name = config.application_name.empty() ? nullptr : config.application_name.c_str();
  opts.watchdog = config.watchdog;

  gotel_command_args_t cmd_args{};
  bool has_cmd_args = false;
  if (config.argc > 0 && config.argv != nullptr) {
    const char *app_name = opts.application_name ? opts.application_name : opts.exporter.service_name;
    const char *cmd_name = config.command_name.empty() ? app_name : config.command_name.c_str();
    if (config.redact_command_args) {
      gotel_command_policy_t policy{};
      policy.mode = GOTEL_COMMAND_REDACT_ALL;
      policy.rules = config.command_rules;
      policy.rule_count = config.command_rule_count;
      if (gotel_command_args_init_policy(&cmd_args, app_name, cmd_name, config.argc, config.argv, &policy) == OTLP_OK) {
        has_cmd_args = true;
        opts.argc = cmd_args.argc;
        opts.argv = cmd_args.argv;
      }
    } else if (gotel_command_args_init_ex(&cmd_args, app_name, cmd_name, config.argc, config.argv, false) == OTLP_OK) {
      has_cmd_args = true;
      opts.argc = cmd_args.argc;
      opts.argv = cmd_args.argv;
    }
  } else {
    opts.omit_command_args = true;
  }

  gotel_env_storage_t env_storage{};
  const char *default_ep = config.default_endpoint.empty() ? "http://127.0.0.1:4318" : config.default_endpoint.c_str();
  const otlp_status_t env_status = gotel_options_apply_env(&opts, &env_storage, default_ep);
  if (env_status != OTLP_OK) {
    if (has_cmd_args)
      gotel_command_args_destroy(&cmd_args);
    return;
  }

  gotel_host_t *created = nullptr;
  const otlp_status_t create_status = gotel_create(&opts, &created);
  if (has_cmd_args)
    gotel_command_args_destroy(&cmd_args);
  if (create_status != OTLP_OK || !created)
    return;

  st->host = created;
  {
    std::unique_lock lock(g_session_mutex);
    g_active_session = st;
  }
  st->start_tick_thread();
  state_ = std::move(st);
}

session::~session() noexcept { shutdown(); }
session::session(session &&) noexcept = default;
session &session::operator=(session &&) noexcept = default;

bool session::is_active() const noexcept { return state_ && state_->host != nullptr; }

bool session::flush() noexcept { return state_ && state_->flush_now(); }

void session::shutdown() noexcept {
  if (!state_)
    return;
  {
    std::unique_lock lock(g_session_mutex);
    if (g_active_session == state_)
      g_active_session.reset();
  }
  state_->stop_and_drain();
  state_.reset();
}

gotel_host_t *session::native_host() const noexcept { return state_ ? state_->host : nullptr; }

bool session_active() noexcept {
  auto s = acquire_active_session();
  return s && s->host != nullptr;
}

context current_context() noexcept {
  if (!session_active())
    return {};
  return context{gotel_current_context()};
}

scope start_span(std::size_t operation, const context *parent) noexcept {
  scope result;
  auto s = acquire_active_session();
  if (!s || !s->host)
    return result;
  try {
    auto st = std::make_unique<detail::scope_state>();
    auto value = parent ? parent->native() : gotel_context_t{};
    gotel_begin(s->host, &st->native, operation, parent ? &value : nullptr);
    st->active = st->native.active;
    if (st->active) {
      st->keepalive = std::move(s);
      result.state_ = st.release();
    }
  } catch (...) {
  }
  return result;
}

scope start_retained_span(std::size_t operation, const context *parent) noexcept {
  scope result;
  auto s = acquire_active_session();
  if (!s || !s->host)
    return result;
  try {
    auto st = std::make_unique<detail::scope_state>();
    auto value = parent ? parent->native() : gotel_context_t{};
    st->active = gotel_begin_retained(s->host, &st->native, operation, parent ? &value : nullptr);
    if (st->active) {
      st->keepalive = std::move(s);
      result.state_ = st.release();
    }
  } catch (...) {
  }
  return result;
}

void record_metric(std::size_t metric, double value) noexcept {
  auto s = acquire_active_session();
  if (!s || !s->host)
    return;
  (void)gotel_metric_record(s->host, metric, value);
}

void log(otlp_severity_t severity, std::string_view body, const char *file, int line, const char *function) noexcept {
  auto s = acquire_active_session();
  if (!s || !s->host || body.empty())
    return;
  try {
    std::string body_copy(body);
    gotel_log_at(s->host, severity, body_copy.c_str(), file, line, function);
  } catch (...) {
  }
}

std::shared_ptr<void> retain_session_host(gotel_host_t **out_host) noexcept {
  auto s = acquire_active_session();
  if (!s || !s->host) {
    if (out_host)
      *out_host = nullptr;
    return {};
  }
  if (out_host)
    *out_host = s->host;
  return s;
}

} // namespace gotel
