# Gotel for Rust

[API documentation](https://zfogg.github.io/gotel/rust/)

For native HTTP, database and Redis integrations, see the
[adapter guide](https://zfogg.github.io/gotel/rust/gotel/tracers/index.html): Axum, reqwest, SQLx, rusqlite, DuckDB, ClickHouse and redis-rs are
available as optional Cargo features under `gotel::tracers`.

Install from this repository (the Rust crate is in `rust/`):

```toml
[dependencies]
gotel = { git = "https://github.com/zfogg/gotel" }
```

Commit your Cargo.lock to pin the exact revision. Historical Gotel releases before
the Rust bindings were added do not contain this crate. Future release archives
include `gotel-rust-vVERSION.zip`; extract it and use a Cargo path dependency.

The crate uses the native OpenTelemetry Rust SDK, rather than the Gotel C library.
Sequel compiles its bundled C engine using a C compiler. You can instead link a
matching prebuilt Sequel SDK with `SEQUEL_LIB_DIR` and `SEQUEL_LINK_KIND`, as
described in [Sequel's Rust installation guide](https://github.com/zfogg/sequel/blob/main/rust/README.md).

```no_run
# fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
# #[cfg(all(feature = "otlp", feature = "sql"))]
# {
use gotel::{Application, ApplicationConfig, Query};
use gotel::opentelemetry::Context;
use gotel::sequel::Dialect;

let app = Application::otlp(ApplicationConfig::new("example"))?;
let database = app.database("storage.postgres", Dialect::PostgreSql, "example")?;
let result = database.query(
    &Context::new(),
    Query::new("ReadWidget", "SELECT * FROM widgets WHERE id = $1")
        .with_bind_count(1),
    || Ok::<_, std::io::Error>(42), // Execute your real driver call here.
)?;
assert_eq!(result, 42);
app.shutdown()?;
# }
# Ok(())
# }
```

`Application::otlp` owns trace, metric and log providers. It honors
`OTEL_SDK_DISABLED` and `OTEL_TRACES_EXPORTER`, `OTEL_METRICS_EXPORTER` and
`OTEL_LOGS_EXPORTER` set to `none`. Initialize and shut it down outside an
async runtime. It never installs global providers.

Use the standard `OTEL_EXPORTER_OTLP_*` settings for each pipeline. Per-signal
settings override the shared settings. The SDK handles endpoint paths, headers,
timeouts, compression and metric temporality. Gotel selects `http/protobuf`
(the default), `http/json` or `grpc` with the `otlp-grpc` feature. It supports
PEM files for custom trust and
client authentication through `CERTIFICATE`, `CLIENT_CERTIFICATE` and
`CLIENT_KEY`. The existing `otlp`, `otlp-grpc`, and `process` features select AWS-LC.
With default features disabled, their `otlp-ring`, `otlp-grpc-ring`, and
`process-ring` counterparts select Ring instead, avoiding a second provider
for applications already using Ring. Ring does not support post-quantum key
exchange. Select one provider family consistently across features. A programmatic `ApplicationConfig::endpoint` overrides endpoint
environment variables. Set `OTEL_EXPORTER_OTLP_METRICS_DEFAULT_HISTOGRAM_AGGREGATION`
to `base2_exponential_bucket_histogram` for exponential histograms.

Disable default features to supply your own providers through
`Application::with_providers`. Programs that already link a SQL engine can disable
default features and enable only `otlp` or `otlp-grpc`. The `sql` feature gates
Sequel and SQL helpers. Database adapters enable it automatically.

For an executable using the `process` feature, `process::Instrumentation`
binds source-owned operation names and metric dimensions to the process
runtime. Use its operation guard for explicit parents, its scoped measurement
helper for synchronous work, and its event helper for timestamped structured
logs correlated with the active span. The lazy instruments in
`process::metrics` initialize after provider startup. The optional
`process-metrics` feature registers uptime and supported operating-system CPU
and peak memory measurements under caller-supplied instrument names.
`propagation::inject_trace_context` with `http-headers` supports native
HTTP clients and WebSocket upgrades that use `http::HeaderMap`.

For an embedded host that resolves telemetry settings once, use `Application::otlp_with_delivery`
with a `DeliveryConfig`. Set trace and log queue capacity, record count per export,
and export interval independently. Unset options retain SDK environment defaults.
Full queues drop incoming records so application threads can continue. Consider
sampling and keeping records small when choosing limits. Hosts that configure
signals independently can set ApplicationConfig::signals so disabled signals
start no exporter workers. Enabled signals continue to export independently.
Hosts may set `ApplicationConfig::critical_span_names` to sample matching
spans case-insensitively regardless of the SDK sampler; other spans retain the SDK environment
policy. When this policy is enabled, a span with the boolean attribute
`gotel.observation.retained` is sampled as well. Empty name fragments are ignored.

Use `DeliveryConfig::with_default_request_timeout(duration)` to set a fallback
for each signal without an OTLP timeout setting. A signal-specific timeout
wins over the global OTLP timeout; either takes precedence over the fallback.
An explicit `request_timeout` in `DeliveryConfig` overrides those settings.
The fallback applies to HTTP and gRPC exporters. Both timeout values must be
positive. When constructing `DeliveryConfig` with a struct literal, include
`default_request_timeout` or use `..DeliveryConfig::default()`.

Set `DeliveryConfig::max_request_bytes` to split large uncompressed OTLP/HTTP
protobuf requests on the export worker. Each emitted request preserves resource
and scope metadata. Individual records that exceed the cap are skipped and
counted by `Application::payload_stats`. A transport failure after some parts
have succeeded stops that split export without replaying its accepted prefix.
The SDK keeps its own upper bound on the original serialized batch. Queue
capacity still counts records and does not bound their in-memory byte size.

Use `Application::otlp_with_transports` when the host selects different
protocols for individual signals. Each HTTP/protobuf exporter and each gRPC
exporter still uses its signal endpoint and header settings.

Enable `otlp-grpc` to use `Application::otlp_grpc(config, delivery)`. The endpoint
is the gRPC collector authority, such as `http://localhost:4317`. A dedicated
Tokio driver handles network I/O. The SDK uses the same background queues as
the HTTP setup, and the embedding application needs no Tokio runtime.
The encoded-request splitter applies to HTTP protobuf.

An embedded host can pass W3C `traceparent` and `tracestate` with each work
request. Call `extract_trace_context` and carry the resulting owned context
to the queued operation, including across threads. The receiver preserves
sampling and trace state from the parent.


Stop telemetry producers before shutdown. `Application::begin_shutdown` starts
a coordinator off the calling thread. Wait on its handle with your shutdown
budget if accepted telemetry needs to reach the collector. Traces, logs, and
metrics drain concurrently. Timing out leaves the drain running for as long as
the process stays up; retain the handle to wait again. A successful or failed
completion consumes its result. Abrupt process termination can lose in-memory
telemetry.

Hosts with work that may still be finishing can share an `OperationTracker`
across producers and start spans with `Application::tracked_operation`. It
acquires a permit before creating the span; `None` means admission has closed.
The permit is released after the operation finishes or unwinds. On a control
thread, call `tracker.close_and_wait()` before the final provider drain. Call
`tracker.close()` first if admission must close immediately on another thread;
it does not wait for operations to finish. `close_and_wait_timeout()` provides
a bounded control-thread wait; on timeout admission stays closed and the host
can retry before shutting down providers. `close_and_wait()`
closes admission and waits for admitted operations without making producer
threads wait for the exporter. Do not call it from an operation that holds a
permit, and keep the process alive until the drain finishes. It tracks only
operations created with that tracker; stop other telemetry producers separately.

For high-volume operation counters and duration histograms,
`OperationMetrics::buffered` creates a bounded lock-free producer queue and a
dedicated aggregation worker. Attach the returned metrics with
`Operation::with_metrics`. `OperationMetricBufferConfig` limits the number of
queued observations, batch size, attributes per observation and attribute bytes, including retained array capacity.
The worker drains a batch when the configured count is reached or the interval
elapses; an unwind requests an immediate drain, and shutdown drains all accepted
observations. Full, closed or oversized observations are dropped and counted. The worker
periodically records `gotel.operation.buffer.accepted` and
`gotel.operation.buffer.dropped`, tagged with `gotel.operation.metric`, so
buffer pressure is visible before shutdown. It also records final deltas after
producers drain. These limits do not bound allocator overhead or memory already
owned by caller-provided values.
The worker records the observations into the SDK; normal SDK batching still
controls network export. Stop producers and wait for their `OperationTracker`,
then call `OperationMetricWorker::finish` on a control thread before flushing
or shutting down the meter provider. `stats()` reports accepted and dropped
observations without waiting. Dropping the worker starts a best-effort drain
without waiting; keep the process alive and explicitly finish for a confirmed
drain. Span creation and ending remain governed by the configured SDK.
`begin_finish()` closes admission immediately and starts the drain on a
control thread. Its handle supports nonblocking polling and retryable timed
waits; finish the drain before flushing the provider. Use `try_begin_finish()`
to recover the worker through `DrainStartError::into_parts()` if the drain
thread cannot start. Admission stays closed, so retry or call `finish()` on a
control thread. The compatibility `begin_finish()` drops the worker on start
failure and cannot confirm that its best-effort drain has finished. An operation that unwinds
also requests a coalesced failure flush after its queued metric is recorded,
because the panic hook's earlier flush can run before the metric reaches the
SDK. A full or closed queue can still drop that metric.
If recording span attributes or operation metrics panics, completion still
attempts the remaining signals and span end. An explicit finish resumes the
first provider panic after those attempts; during an existing unwind the
application's original panic remains authoritative.

Use `Shutdown::try_wait` to poll without blocking, or `Shutdown::wait` to wait
for a bounded duration. A completed result is consumed; a timeout leaves the
same handle available for another wait.

For a non-final drain, `Application::begin_flush` starts a coordinator without
stopping the providers. A timed-out wait may be retried on the same handle.
Only records submitted before the flush starts are candidates for that flush;
stop producers before the final shutdown to drain accepted work.
For final shutdown, `Application::try_begin_shutdown` returns a
`ShutdownStartError` if the coordinator cannot start. Call `into_parts()` to
recover both the error and the application, then retry or call `shutdown()` on
a control thread. The older `begin_shutdown` returns only an I/O error and
drops its owned application on that failure.
Flush and shutdown attempt separate workers for traces, metrics, and logs. If
the OS cannot start a signal worker, that signal runs on the coordinator after
the other starts are attempted. Multiple failed spawns fall back serially, so a
stalled exporter can delay another fallback; none of this runs on a producer
when using the asynchronous APIs.

For rare failure paths, `FlushWorker::new(&app)` starts a dedicated worker with
a one-request queue. `request()` never waits for an exporter; `try_request()`
also reports `Queued`, `Coalesced`, or `Stopped`. A coalesced notification means
there is already a request waiting, not that a specific record was exported.
For a nonblocking notification from many producers, clone `worker.signal()` and
call `signal.request()`. An atomic flag coalesces requests; a nonblocking channel
wake prompts the worker immediately. If attachment is busy or no wake can be
queued, the worker checks the flag within 50 ms. The signal does not keep the
worker alive or confirm export.
To reuse a signal after a restart, finish the old worker before attaching the
signal to the replacement with `FlushWorker::with_signal`.
When `install_panic_flush_hook` is installed, an `Operation` requests another
flush after ending its span during unwinding. The hook's initial request can be
handled before that span ends; the later request closes that gap. Independently
managed spans still need a flush request after they end.
During orderly shutdown, stop producers and call `finish()` on a thread allowed
to wait before shutting down the providers. It drains queued requests and
returns any flush error. Neither a panic hook nor a background flush can
guarantee delivery after abrupt process termination.
Alternatively, `begin_finish()` starts the drain on a coordinator thread and
returns a handle that can be polled or waited on; finish that drain before
shutting down the providers. `try_begin_finish()` returns the flush worker on
coordinator spawn failure so it can be retried or finished on a control thread.
If an exporter unwinds during a flush, the worker records an error and stays
available for later requests. Its own panic does not enqueue another flush;
the previous panic hook still runs.


Query helpers return driver results and errors unchanged. SQL literals are
sanitized before export; malformed input omits query text and includes canonical
`db.query.diagnostics`. Diagnostics are always a string array, including an empty
array. Bind counts never include values. Optional source maps and bind descriptors
use bounded JSON attributes; native analysis budgets remain configurable.

For async drivers use `query_async`: context is attached only while polling, and
dropping unfinished work records cancellation. Explicit contexts preserve causal
parentage across concurrent tasks. `Operation` records success, error,
cancellation or deferred outcomes and ends exactly once. Error and panic messages
are never recorded automatically.

Use application-owned route templates and operation identifiers. HTTP client name
helpers remove URL credentials, query strings and fragments, and normalize common
numeric/UUID identifiers; arbitrary path segments must already be safe to export.

## Process telemetry

Enable `process` for executables that want an opt-in process registry. Start
`gotel::process::Runtime` at the synchronous entry point, before creating an
async runtime. It starts signals with a shared or signal-specific OTLP endpoint
or an explicit `OTEL_TRACES_EXPORTER=otlp`, `OTEL_METRICS_EXPORTER=otlp`, or
`OTEL_LOGS_EXPORTER=otlp` selection. Applications that ship with a collector
can use `Runtime::start_with_default_endpoint` so standard environment endpoints
take precedence. If the collector listens on different ports for HTTP and gRPC,
use `Runtime::start_with_transport_defaults` to select the fallback per signal
after resolving its protocol. Use `gotel::process::Span` for unprefixed, explicitly
parented operation spans with optional correlated error records.
A successful process startup installs a panic hook that chains the previous
hook and requests a nonblocking background flush for panics on any thread.
Operations also request a flush after ending during unwinding. This is a
best-effort drain; stop producers and shut down normally whenever possible.
Call `Runtime::begin_shutdown` after stopping producers to start the drain on a
dedicated thread and retain a `ProcessShutdown` handle. `wait(timeout)` returns
`None` while the drain continues, so callers can poll or wait again before
exiting. `Runtime::shutdown(timeout)` remains available when only a bounded
yes-or-no result is needed.

`gotel::propagation::TraceHeaders` carries W3C trace context across application
boundaries. `gotel::metrics::WindowGauge` publishes a pending observation once.
After recording a complete group of windows, `gotel::process::export_completed_windows`
requests a collection off the application thread.
