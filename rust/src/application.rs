#[cfg(feature = "otlp")]
use crate::{
    payload::{PayloadClient, PayloadCounters, Signal},
    DeliveryConfig, PayloadStats,
};
use crate::{Namer, NamingError, Operation, Shutdown};
#[cfg(feature = "sql")]
use opentelemetry::metrics::MeterProvider;
#[cfg(feature = "otlp")]
use opentelemetry::KeyValue;
use opentelemetry::{
    trace::{SpanKind, TraceContextExt, Tracer, TracerProvider},
    Context,
};
use opentelemetry_sdk::{
    logs::SdkLoggerProvider, metrics::SdkMeterProvider, trace::SdkTracerProvider,
};
#[cfg(feature = "otlp")]
use opentelemetry_sdk::{
    logs::{BatchLogProcessor, LogExporter},
    metrics::{exporter::PushMetricExporter, PeriodicReader},
    trace::{BatchSpanProcessor, Sampler, SpanExporter},
    Resource,
};
#[cfg(feature = "otlp")]
use std::sync::Arc;

/// Owned SDK providers. Cloning provider handles is safe; shutdown is explicit.
/// Construction never replaces OpenTelemetry's global providers or propagator.
pub struct Application {
    tracer: SdkTracerProvider,
    meter: SdkMeterProvider,
    logger: SdkLoggerProvider,
    names: Namer,
    #[cfg(feature = "otlp")]
    payload: Option<Arc<PayloadCounters>>,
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
            payload: None,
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
    #[cfg(feature = "sql")]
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
    /// Shut down all owned signals concurrently so a slow exporter cannot delay
    /// the other signals' final export. Stop application work before calling.
    pub fn shutdown(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        std::thread::scope(|scope| {
            let metrics = scope.spawn(|| self.meter.shutdown());
            let logs = scope.spawn(|| self.logger.shutdown());
            let traces = self.tracer.shutdown();
            let metrics = metrics.join().unwrap_or_else(|_| {
                Err(opentelemetry_sdk::error::OTelSdkError::InternalFailure(
                    "metrics shutdown panicked".into(),
                ))
            });
            let logs = logs.join().unwrap_or_else(|_| {
                Err(opentelemetry_sdk::error::OTelSdkError::InternalFailure(
                    "logs shutdown panicked".into(),
                ))
            });
            traces.and(metrics).and(logs)
        })
    }

    /// Start draining owned providers on a coordinator thread. Stop producers
    /// before calling this method, including operations using cloned providers.
    /// Waiting is optional and can have a deadline independent of the exporter.
    pub fn begin_shutdown(self) -> std::io::Result<Shutdown> {
        Shutdown::start(self)
    }
}

/// Signals for which Gotel starts exporter workers.
#[cfg(feature = "otlp")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtlpSignals {
    /// Export completed spans.
    pub traces: bool,
    /// Collect and export metrics.
    pub metrics: bool,
    /// Export log records.
    pub logs: bool,
}

#[cfg(feature = "otlp")]
impl Default for OtlpSignals {
    fn default() -> Self {
        Self {
            traces: true,
            metrics: true,
            logs: true,
        }
    }
}

#[cfg(feature = "otlp")]
impl OtlpSignals {
    pub(crate) fn any(self) -> bool {
        self.traces || self.metrics || self.logs
    }
}

/// OTLP configuration. Exporters also honor the standard OTEL environment.
#[cfg(feature = "otlp")]
pub struct ApplicationConfig {
    /// Source-owned service identity and operation prefix.
    pub service_name: String,
    /// Optional collector endpoint. HTTP appends signal paths and keeps the
    /// prefix. For gRPC this is the collector authority, including its port.
    pub endpoint: Option<String>,
    /// Explicit resources override detected attributes. Do not include secrets.
    pub resources: Vec<KeyValue>,
    /// Bypass environment proxies for HTTP, useful for a localhost collector.
    /// The gRPC transport makes a direct connection.
    pub bypass_proxy: bool,
    /// Signals enabled by the host. All three are enabled by default.
    pub signals: OtlpSignals,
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
            signals: OtlpSignals::default(),
        }
    }
}

/// Configuration/build failure; underlying errors are returned to the caller,
/// never recorded as telemetry exception messages.
#[cfg(feature = "otlp")]
pub type InitError = Box<dyn std::error::Error + Send + Sync>;

#[cfg(feature = "otlp")]
impl Application {
    /// Build owned HTTP/protobuf trace, metric and log pipelines. No Tokio runtime
    /// is required: batch/periodic exporters use SDK workers and a blocking client.
    pub fn otlp(config: ApplicationConfig) -> Result<Self, InitError> {
        Self::otlp_with_delivery(config, DeliveryConfig::default())
    }

    /// Build the same background workers with explicit delivery overrides.
    /// Settings left unset are taken from the OpenTelemetry SDK environment.
    pub fn otlp_with_delivery(
        config: ApplicationConfig,
        delivery: DeliveryConfig,
    ) -> Result<Self, InitError> {
        delivery.validate()?;
        let (exporters, payload) = http_exporters(&config, delivery, config.signals)?;
        let names = Namer::new(config.service_name.clone())?;
        let resource = telemetry_resource(config.service_name, config.resources);
        Ok(Self::with_otlp_exporters(
            names, resource, delivery, payload, exporters,
        ))
    }

    pub(crate) fn with_otlp_exporters(
        names: Namer,
        resource: Resource,
        delivery: DeliveryConfig,
        payload: Option<Arc<PayloadCounters>>,
        (trace_exporter, metric_exporter, log_exporter): (
            Option<impl SpanExporter + 'static>,
            Option<impl PushMetricExporter>,
            Option<impl LogExporter + 'static>,
        ),
    ) -> Self {
        let mut tracer = SdkTracerProvider::builder().with_resource(resource.clone());
        let mut meter = SdkMeterProvider::builder().with_resource(resource.clone());
        let mut logger = SdkLoggerProvider::builder().with_resource(resource);

        if let Some(exporter) = trace_exporter {
            let mut processor = BatchSpanProcessor::builder(exporter);
            if let Some(batch) = delivery.traces {
                processor = processor.with_batch_config(
                    opentelemetry_sdk::trace::BatchConfigBuilder::default()
                        .with_max_queue_size(batch.queue_records)
                        .with_max_export_batch_size(batch.batch_records)
                        .with_scheduled_delay(batch.interval)
                        .build(),
                );
            }
            tracer = tracer.with_span_processor(processor.build());
        } else {
            tracer = tracer.with_sampler(Sampler::AlwaysOff);
        }
        if let Some(exporter) = metric_exporter {
            let mut reader = PeriodicReader::builder(exporter);
            if let Some(interval) = delivery.metric_interval {
                reader = reader.with_interval(interval);
            }
            meter = meter.with_reader(reader.build());
        }
        if let Some(exporter) = log_exporter {
            let mut processor = BatchLogProcessor::builder(exporter);
            if let Some(batch) = delivery.logs {
                processor = processor.with_batch_config(
                    opentelemetry_sdk::logs::BatchConfigBuilder::default()
                        .with_max_queue_size(batch.queue_records)
                        .with_max_export_batch_size(batch.batch_records)
                        .with_scheduled_delay(batch.interval)
                        .build(),
                );
            }
            logger = logger.with_log_processor(processor.build());
        }
        Self {
            tracer: tracer.build(),
            meter: meter.build(),
            logger: logger.build(),
            names,
            payload,
        }
    }

    /// Check the payload limiter without emitting telemetry itself.
    pub fn payload_stats(&self) -> Option<PayloadStats> {
        self.payload.as_ref().map(|counters| counters.snapshot())
    }
}

#[cfg(feature = "otlp")]
pub(crate) type OtlpExporters = (
    Option<opentelemetry_otlp::SpanExporter>,
    Option<opentelemetry_otlp::MetricExporter>,
    Option<opentelemetry_otlp::LogExporter>,
);

#[cfg(feature = "otlp")]
pub(crate) fn http_exporters(
    config: &ApplicationConfig,
    delivery: DeliveryConfig,
    signals: OtlpSignals,
) -> Result<(OtlpExporters, Option<Arc<PayloadCounters>>), InitError> {
    use opentelemetry_otlp::{Protocol, WithExportConfig, WithHttpConfig};
    if !signals.any() {
        return Ok((OtlpExporters::default(), None));
    }
    let mut client = reqwest::blocking::Client::builder();
    if let Some(timeout) = delivery.request_timeout {
        client = client.timeout(timeout);
    }
    if config.bypass_proxy {
        client = client.no_proxy();
    }
    let client = client.build()?;
    let payload = Arc::new(PayloadCounters::default());
    let http_client = |signal| PayloadClient {
        inner: client.clone(),
        signal,
        max_bytes: delivery.max_request_bytes,
        counters: Arc::clone(&payload),
    };
    let mut traces = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpBinary)
        .with_http_client(http_client(Signal::Traces));
    let mut metrics = opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpBinary)
        .with_http_client(http_client(Signal::Metrics));
    let mut logs = opentelemetry_otlp::LogExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpBinary)
        .with_http_client(http_client(Signal::Logs));
    if let Some(base) = &config.endpoint {
        traces = traces.with_endpoint(signal_endpoint(base, "traces")?);
        metrics = metrics.with_endpoint(signal_endpoint(base, "metrics")?);
        logs = logs.with_endpoint(signal_endpoint(base, "logs")?);
    }
    // Build exporters before starting any provider workers; a configuration
    // failure cannot leave a half-created provider running in the background.
    let trace_exporter = signals.traces.then(|| traces.build()).transpose()?;
    let metric_exporter = signals.metrics.then(|| metrics.build()).transpose()?;
    let log_exporter = signals.logs.then(|| logs.build()).transpose()?;
    Ok((
        (trace_exporter, metric_exporter, log_exporter),
        delivery.max_request_bytes.map(|_| payload),
    ))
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

#[cfg(feature = "otlp")]
pub(crate) fn telemetry_resource(service_name: String, resources: Vec<KeyValue>) -> Resource {
    Resource::builder()
        .with_service_name(service_name)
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
        .with_attributes(resources)
        .build()
}
