use crate::{Namer, NamingError, Operation};
#[cfg(feature = "otlp")]
use opentelemetry::KeyValue;
use opentelemetry::{
    metrics::MeterProvider,
    trace::{SpanKind, TraceContextExt, Tracer, TracerProvider},
    Context,
};
use opentelemetry_sdk::{
    logs::SdkLoggerProvider, metrics::SdkMeterProvider, trace::SdkTracerProvider,
};

/// Owned SDK providers. Cloning provider handles is safe; shutdown is explicit.
/// Construction never replaces OpenTelemetry's global providers or propagator.
pub struct Application {
    tracer: SdkTracerProvider,
    meter: SdkMeterProvider,
    logger: SdkLoggerProvider,
    names: Namer,
    #[cfg(feature = "otlp")]
    _grpc_runtime: Option<GrpcRuntime>,
}
impl Application {
    /// Wrap application-supplied providers, including test/in-memory exporters.
    pub fn with_providers(
        name: impl Into<String>,
        tracer: SdkTracerProvider,
        meter: SdkMeterProvider,
        logger: SdkLoggerProvider,
    ) -> Result<Self, NamingError> {
        Ok(Self {
            tracer,
            meter,
            logger,
            names: Namer::new(name)?,
            #[cfg(feature = "otlp")]
            _grpc_runtime: None,
        })
    }
    /// Access this application's tracer provider.
    pub fn tracer_provider(&self) -> &SdkTracerProvider {
        &self.tracer
    }
    /// Access native meter APIs for counters, histograms and gauges.
    pub fn meter_provider(&self) -> &SdkMeterProvider {
        &self.meter
    }
    /// Access native structured logging APIs. Callers select safe log bodies.
    pub fn logger_provider(&self) -> &SdkLoggerProvider {
        &self.logger
    }
    /// Start a source-named operation with explicit causal parentage.
    pub fn operation(
        &self,
        parent: &Context,
        name: &'static str,
        kind: SpanKind,
    ) -> Result<Operation, NamingError> {
        let tracer = self.tracer.tracer("gotel");
        let span = tracer
            .span_builder(self.names.name(name)?)
            .with_kind(kind)
            .start_with_context(&tracer, parent);
        Ok(Operation::new(parent.with_span(span), None, Vec::new()))
    }
    /// Create a SQL tracer using these providers and a validated database namespace.
    pub fn database(
        &self,
        prefix: impl Into<String>,
        dialect: sequel::Dialect,
        namespace: impl Into<String>,
    ) -> Result<crate::SqlTracer, NamingError> {
        Ok(crate::SqlTracer::new(
            self.tracer.tracer("gotel/sql"),
            self.meter.meter("gotel/sql"),
            Namer::new(prefix)?,
            dialect,
            namespace.into(),
        ))
    }
    /// Flush all owned signals, even if one signal fails. No global state is changed.
    pub fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        let traces = self.tracer.force_flush();
        let metrics = self.meter.force_flush();
        let logs = self.logger.force_flush();
        traces.and(metrics).and(logs)
    }
    /// Shut down all owned signals. This application must no longer start work.
    pub fn shutdown(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        let traces = self.tracer.shutdown();
        let metrics = self.meter.shutdown();
        let logs = self.logger.shutdown();
        traces.and(metrics).and(logs)
    }
}

/// OTLP exporter configuration. Exporters also honor the standard OTEL environment.
#[cfg(feature = "otlp")]
pub struct ApplicationConfig {
    /// Source-owned service identity and operation prefix.
    pub service_name: String,
    /// Optional base endpoint. HTTP signal paths are appended, preserving prefixes.
    pub endpoint: Option<String>,
    /// Explicit resources override detected attributes. Do not include secrets.
    pub resources: Vec<KeyValue>,
    /// Bypass environment proxies, useful for an explicitly local collector.
    pub bypass_proxy: bool,
}
#[cfg(feature = "otlp")]
impl ApplicationConfig {
    /// Start from SDK environment defaults without altering process environment.
    pub fn new(service_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
            endpoint: None,
            resources: Vec::new(),
            bypass_proxy: false,
        }
    }
}

/// Configuration/build failure; underlying errors are returned to the caller,
/// never recorded as telemetry exception messages.
#[cfg(feature = "otlp")]
pub type InitError = Box<dyn std::error::Error + Send + Sync>;

#[cfg(feature = "otlp")]
struct GrpcRuntime(Option<tokio::runtime::Runtime>);

#[cfg(feature = "otlp")]
impl Drop for GrpcRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(feature = "otlp")]
impl Application {
    /// Build owned OTLP pipelines using the standard exporter environment.
    ///
    /// Call outside a Tokio runtime. Gotel retains a reactor only when one or
    /// more signals select gRPC. HTTP/protobuf remains the default.
    pub fn otlp(config: ApplicationConfig) -> Result<Self, InitError> {
        Self::otlp_selected(config, false, None)
    }

    pub(crate) fn otlp_selected(
        config: ApplicationConfig,
        explicit_only: bool,
        default_endpoint: Option<&str>,
    ) -> Result<Self, InitError> {
        use crate::otlp_env::Signal;
        use opentelemetry_otlp::{Protocol, WithExportConfig, WithHttpConfig, WithTonicConfig};

        let names = Namer::new(config.service_name.clone())?;
        let disabled = std::env::var("OTEL_SDK_DISABLED")
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("true"));
        let protocol = |signal: Signal| {
            if disabled || !signal.enabled(&config, explicit_only) {
                Ok(None)
            } else {
                signal.protocol().map(Some)
            }
        };
        let [trace_protocol, metric_protocol, log_protocol] = Signal::ALL.map(protocol);
        let trace_protocol = trace_protocol?;
        let metric_protocol = metric_protocol?;
        let log_protocol = log_protocol?;
        let grpc_runtime =
            if [trace_protocol, metric_protocol, log_protocol].contains(&Some(Protocol::Grpc)) {
                Some(GrpcRuntime(Some(
                    tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .enable_all()
                        .build()?,
                )))
            } else {
                None
            };
        let resource = opentelemetry_sdk::Resource::builder()
            .with_service_name(config.service_name)
            .with_attributes([
                KeyValue::new("process.pid", i64::from(std::process::id())),
                KeyValue::new(
                    "os.type",
                    match std::env::consts::OS {
                        "macos" => "darwin",
                        other => other,
                    },
                ),
                KeyValue::new(
                    "host.arch",
                    match std::env::consts::ARCH {
                        "x86_64" => "amd64",
                        "aarch64" => "arm64",
                        other => other,
                    },
                ),
            ])
            .with_attributes(config.resources)
            .build();
        let tracer = SdkTracerProvider::builder().with_resource(resource.clone());
        let meter = SdkMeterProvider::builder().with_resource(resource.clone());
        let logger = SdkLoggerProvider::builder().with_resource(resource);
        // The SDK handles environment endpoint paths, headers, compression, and
        // timeouts. Gotel only supplies client TLS material or an explicit override.
        macro_rules! exporter {
            ($signal:ident, $protocol:ident, $exporter:ident) => {{
                let endpoint =
                    Signal::$signal.endpoint_override(config.endpoint.as_deref(), default_endpoint);
                match $protocol {
                    None => None,
                    Some(Protocol::Grpc) => {
                        let builder = opentelemetry_otlp::$exporter::builder()
                            .with_tonic()
                            .with_protocol(Protocol::Grpc);
                        let builder = match endpoint {
                            Some(endpoint) => builder.with_endpoint(endpoint.to_owned()),
                            None => builder,
                        };
                        let builder = match Signal::$signal.grpc_tls(endpoint)? {
                            Some(tls) => builder.with_tls_config(tls),
                            None => builder,
                        };
                        let _reactor = grpc_runtime
                            .as_ref()
                            .and_then(|runtime| runtime.0.as_ref())
                            .expect("gRPC selects a reactor")
                            .enter();
                        Some(builder.build()?)
                    }
                    Some(protocol) => {
                        let builder = opentelemetry_otlp::$exporter::builder()
                            .with_http()
                            .with_protocol(protocol);
                        let builder = match endpoint {
                            Some(base) => builder
                                .with_endpoint(signal_endpoint(base, Signal::$signal.path())?),
                            None => builder,
                        };
                        let builder = match Signal::$signal.http_client(config.bypass_proxy)? {
                            Some(client) => builder.with_http_client(client),
                            None => builder,
                        };
                        Some(builder.build()?)
                    }
                }
            }};
        }

        let traces = exporter!(Traces, trace_protocol, SpanExporter);
        let metrics = exporter!(Metrics, metric_protocol, MetricExporter);
        let logs = exporter!(Logs, log_protocol, LogExporter);
        let tracer = if let Some(traces) = traces {
            tracer.with_batch_exporter(traces).build()
        } else {
            tracer
                .with_sampler(opentelemetry_sdk::trace::Sampler::AlwaysOff)
                .build()
        };
        let meter = if let Some(metrics) = metrics {
            use opentelemetry_sdk::metrics::{Aggregation, InstrumentKind, Stream};
            let mut meter = meter.with_periodic_exporter(metrics);
            if crate::otlp_env::use_exponential_histogram() {
                meter = meter.with_view(|instrument| {
                    (instrument.kind() == InstrumentKind::Histogram).then(|| {
                        Stream::builder()
                            .with_aggregation(Aggregation::Base2ExponentialHistogram {
                                max_size: 160,
                                max_scale: 20,
                                record_min_max: true,
                            })
                            .build()
                            .expect("valid exponential histogram aggregation")
                    })
                });
            }
            meter.build()
        } else {
            meter.build()
        };
        let logger = if let Some(logs) = logs {
            logger.with_batch_exporter(logs).build()
        } else {
            logger.build()
        };
        Ok(Self {
            tracer,
            meter,
            logger,
            names,
            _grpc_runtime: grpc_runtime,
        })
    }
}

#[cfg(feature = "otlp")]
fn signal_endpoint(base: &str, signal: &str) -> Result<String, InitError> {
    let mut endpoint = url::Url::parse(base)?;
    if !matches!(endpoint.scheme(), "http" | "https")
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err("OTLP base endpoint must be HTTP(S) without a query or fragment".into());
    }
    endpoint.set_path(&format!(
        "{}/v1/{signal}",
        endpoint.path().trim_end_matches('/')
    ));
    Ok(endpoint.into())
}
