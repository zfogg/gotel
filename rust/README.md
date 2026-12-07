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
# #[cfg(feature = "otlp")]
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
(the default), `http/json` or `grpc`, and supports PEM files for custom trust and
client authentication through `CERTIFICATE`, `CLIENT_CERTIFICATE` and
`CLIENT_KEY`. A programmatic `ApplicationConfig::endpoint` overrides endpoint
environment variables. Set `OTEL_EXPORTER_OTLP_METRICS_DEFAULT_HISTOGRAM_AGGREGATION`
to `base2_exponential_bucket_histogram` for exponential histograms.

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
take precedence. Use `gotel::process::Span` for unprefixed, explicitly
parented operation spans with optional correlated error records.

`gotel::propagation::TraceHeaders` carries W3C trace context across application
boundaries. `gotel::metrics::WindowGauge` publishes a pending observation once.
After recording a complete group of windows, `gotel::process::export_completed_windows`
requests a collection off the application thread.
