#include <gotel/gotel.hpp>
#include <gotel/testing.h>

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
};

} // namespace

int main() {
  gotel_test_clock_set(1000000000ULL, 1700000000000000000ULL);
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
  return 0;
}
