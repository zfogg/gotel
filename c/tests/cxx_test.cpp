#include <gotel/gotel.hpp>
#include <gotel/testing.h>
#ifdef GOTEL_WITH_SQLITE
#include <gotel/sqlite.hpp>
#endif

#include <cassert>
#include <cstdint>
#include <string_view>

namespace {

const gotel_operation_t kOperations[] = {
    {"cxx.root", false},
    {"cxx.realtime", true},
    {"cxx.retained", false},
};

const gotel_metric_t kMetrics[] = {
    {"cxx.events", "{event}", OTLP_METRIC_COUNTER, nullptr, 0},
    {"cxx.rss", "By", OTLP_METRIC_GAUGE, nullptr, 0},
};

} // namespace

int main() {
  // Verify nanosecond timing macros, clocks, and gotel::timer.
  assert(GOTEL_US_TO_NS(5) == 5000ULL);
  assert(GOTEL_MS_TO_NS(2) == 2000000ULL);
  assert(GOTEL_S_TO_NS(3) == 3000000000ULL);
  assert(GOTEL_MIN_TO_NS(1) == 60000000000ULL);
  assert(GOTEL_NS_TO_MS(GOTEL_MS_TO_NS(42)) == 42.0);
  assert(GOTEL_NS_TO_S(GOTEL_S_TO_NS(2)) == 2.0);
  assert(GOTEL_NOW_MONOTONIC_NS() > 0);
  assert(GOTEL_NOW_REALTIME_NS() > 0);
  gotel::timer stopwatch;
  assert(stopwatch.start_ns() > 0);
  assert(stopwatch.elapsed_ns() < GOTEL_S_TO_NS(10));

  gotel_test_clock_set(GOTEL_S_TO_NS(1), 1700000000000000000ULL);
  gotel_options_t opts{};
  opts.exporter.service_name = "gotel-cxx-test";
  opts.exporter.endpoint = "http://127.0.0.1:4318/v1/traces";
  opts.exporter.flush_timeout_ms = 200;
  opts.signals = GOTEL_ALL;
  opts.realtime_sample_rate = 0.0;
  opts.realtime_max_per_second = 10;
  opts.monotonic_ns = gotel_test_monotonic_ns;
  opts.realtime_ns = gotel_test_realtime_ns;
  opts.operations = kOperations;
  opts.operation_count = sizeof(kOperations) / sizeof(kOperations[0]);
  opts.metrics = kMetrics;
  opts.metric_count = sizeof(kMetrics) / sizeof(kMetrics[0]);

  gotel_options_t invalid{};
  auto bad = gotel::host::create(invalid);
  assert(!bad.has_value());
  assert(!bad.error().message().empty());

  auto created = gotel::host::create(opts);
  assert(created.has_value());
  auto host = std::move(*created);

  assert(host.metric(0, 3.0) == OTLP_OK);

  {
    auto started = host.start(0);
    assert(started.has_value());
    auto scope = std::move(*started);
    assert(scope.active());
    scope.set("attr.literal", "hello");
    scope.set("attr.sv", std::string_view("world"));
    scope.set("attr.int", std::int64_t{42});
    scope.set("attr.double", 128.5);
    scope.set("attr.bool", true);
    scope.set("attr.null", static_cast<const char *>(nullptr));
    host.log(OTLP_SEVERITY_INFO, "cxx facade log");
    const auto parent = scope.span_context();
    assert(parent.native().valid);
    scope.outcome(GOTEL_OUTCOME_SUCCESS);
    scope.end();
    assert(!scope.active());

    auto retained = host.start_retained(2, &parent);
    assert(retained.active());
    retained.fail("cxx.error", "synthetic");
  }

  {
    auto started = host.start(0);
    assert(started.has_value());
    started->cancel();
    assert(!started->active());
  }

  assert(host.tick() == OTLP_OK);
  assert(host.shutdown() == OTLP_OK);

  // Verify inactive global session helpers are safe no-ops.
  assert(!gotel::session_active());
  assert(!gotel::current_context().native().valid);
  {
    auto noop_scope = gotel::start_span(0);
    assert(!noop_scope.active());
    noop_scope.set("noop", "value");
    noop_scope.set("noop_d", 1.5);
    noop_scope.set("noop_b", false);
    gotel::record_metric(0, 1.0);
    gotel::log(OTLP_SEVERITY_INFO, "noop log");
  }

  // Verify process-wide RAII gotel::session lifecycle and helpers.
  const char *fake_argv[] = {"gotel-cxx-test", "--secret", "top-secret", "/home/user/file.wav"};
  gotel::session_config cfg;
  cfg.service_name = "gotel-cxx-session";
  cfg.service_version = "0.1.0";
  cfg.application_name = "cxx";
  cfg.command_name = "gotel-cxx-test";
  cfg.default_endpoint = "http://127.0.0.1:1";
  cfg.enable_default_endpoint = true;
  cfg.operations = kOperations;
  cfg.operation_count = sizeof(kOperations) / sizeof(kOperations[0]);
  cfg.metrics = kMetrics;
  cfg.metric_count = sizeof(kMetrics) / sizeof(kMetrics[0]);
  cfg.argc = 4;
  cfg.argv = fake_argv;
  cfg.rss_metric_index = 1;
  cfg.flush_timeout_ms = 50;
  cfg.tick_interval_ms = 20;

  {
    gotel::session sess(cfg);
    assert(sess.is_active());
    assert(gotel::session_active());
    assert(sess.native_host() != nullptr);

    auto s = gotel::start_span(0);
    auto moved = std::move(s);
    assert(!s.active());
    assert(moved.active());
    const auto ctx = gotel::current_context();
    assert(ctx.native().valid && ctx.native().sampled);
    {
      auto child = gotel::start_span(2);
      assert(child.active());
      assert(gotel::current_context().native().valid);
      assert(child.elapsed_ns() >= 0);
    }
    const auto restored = gotel::current_context();
    assert(restored.native().valid && restored.native().sampled);
    moved.set("session.ok", true);
    moved.set("session.ratio", 0.75);
    gotel::record_metric(0, 2.0);
    gotel::log(OTLP_SEVERITY_INFO, "session correlated log");

#ifdef GOTEL_WITH_SQLITE
    sqlite3 *db = nullptr;
    assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
    static const gotel_query_t kQueries[] = {{"ping", "SELECT 1"}};
    gotel::sqlite_attachment attachment;
    assert(attachment.attach(db, "cxx.db", kQueries, 1));
    assert(attachment.attached());
    sqlite3_stmt *stmt = nullptr;
    assert(attachment.prepare_v2(db, "SELECT 1", -1, &stmt) == SQLITE_OK);
    assert(sqlite3_step(stmt) == SQLITE_ROW);
    sqlite3_finalize(stmt);
    attachment.detach();
    assert(!attachment.attached());
    sqlite3_close(db);
#endif

    moved.end();
    assert(!gotel::current_context().native().valid);
    sess.shutdown();
    assert(!sess.is_active());
    assert(!gotel::session_active());
  }

  return 0;
}
