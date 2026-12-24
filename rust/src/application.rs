#[cfg(feature = "otlp-core")]
use crate::{
    otlp_env::{self, EndpointDefaults, Signal},
    payload::{PayloadClient, PayloadCounters, Signal as PayloadSignal},
    DeliveryConfig, PayloadStats,
};
use crate::{Flush, Namer, NamingError, Operation, OperationTracker, Shutdown};
#[cfg(feature = "sql")]
use opentelemetry::metrics::MeterProvider;
#[cfg(feature = "otlp-core")]
use opentelemetry::KeyValue;
use opentelemetry::{
    trace::{SpanKind, TraceContextExt, Tracer, TracerProvider},
    Context,
};
#[cfg(feature = "otlp-core")]
use opentelemetry_otlp::Protocol;
use opentelemetry_sdk::{
    logs::SdkLoggerProvider, metrics::SdkMeterProvider, trace::SdkTracerProvider,
};
#[cfg(feature = "otlp-core")]
use opentelemetry_sdk::{
    logs::{BatchLogProcessor, LogExporter},
    metrics::{exporter::PushMetricExporter, PeriodicReader},
    trace::{BatchSpanProcessor, Sampler, SpanExporter},
    Resource,
};
#[cfg(feature = "otlp-core")]
use std::sync::Arc;

#[cfg(feature = "otlp-core")]
#[derive(Clone, Debug)]
struct CriticalSampler {
    names: Vec<String>,
    delegate: Box<dyn opentelemetry_sdk::trace::ShouldSample>,
}

// Match Go's case-insensitive critical-name policy without allocating on the
// common ASCII operation names. Empty fragments never select a span.
#[cfg(feature = "otlp-core")]
fn matches_critical_name(name: &str, fragment: &str) -> bool {
    if fragment.is_empty() {
        return false;
    }
    if name.is_ascii() && fragment.is_ascii() {
        return name
            .as_bytes()
            .windows(fragment.len())
            .any(|window| window.eq_ignore_ascii_case(fragment.as_bytes()));
    }
    name.to_lowercase().contains(&fragment.to_lowercase())
}

#[cfg(feature = "otlp-core")]
impl opentelemetry_sdk::trace::ShouldSample for CriticalSampler {
    fn should_sample(
        &self,
        parent: Option<&Context>,
        trace_id: opentelemetry::trace::TraceId,
        name: &str,
        kind: &SpanKind,
        attributes: &[KeyValue],
        links: &[opentelemetry::trace::Link],
    ) -> opentelemetry_sdk::trace::SamplingResult {
        let retained = attributes.iter().any(|attribute| {
            attribute.key.as_str() == "gotel.observation.retained"
                && matches!(&attribute.value, opentelemetry::Value::Bool(true))
        });
        if retained
            || self
                .names
                .iter()
                .any(|part| matches_critical_name(name, part))
        {
            opentelemetry_sdk::trace::ShouldSample::should_sample(
                &Sampler::AlwaysOn,
                parent,
                trace_id,
                name,
                kind,
                attributes,
                links,
            )
        } else {
            self.delegate
                .should_sample(parent, trace_id, name, kind, attributes, links)
        }
    }
}

#[cfg(all(test, feature = "otlp-core"))]
mod sampling_tests {
    use super::*;
    use opentelemetry_sdk::trace::{SamplingDecision, ShouldSample};

    #[test]
    fn configured_sampler_applies_with_critical_names() {
        use opentelemetry_sdk::trace::InMemorySpanExporter;
        let exporter = InMemorySpanExporter::default();
        let application = Application::with_otlp_exporters(
            Namer::new("fixture").unwrap(),
            Resource::builder_empty().build(),
            DeliveryConfig::default(),
            None,
            vec!["critical".into()],
            Some(Sampler::AlwaysOff),
            (
                Some(exporter.clone()),
                None::<opentelemetry_otlp::MetricExporter>,
                None::<opentelemetry_otlp::LogExporter>,
            ),
        );
        for name in ["normal", "critical"] {
            application
                .operation(&Context::new(), name, SpanKind::Internal)
                .unwrap()
                .finish(crate::Outcome::Success, None);
        }
        application.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1);
        assert!(spans[0].name.contains("critical"));
        application.shutdown().unwrap();
    }

    #[test]
    fn critical_names_override_delegate_and_other_names_keep_it() {
        let sampler = CriticalSampler {
            names: vec!["tradingkernel.".into()],
            delegate: Box::new(Sampler::AlwaysOff),
        };
        let sample = |name| {
            sampler
                .should_sample(None, 1u128.into(), name, &SpanKind::Internal, &[], &[])
                .decision
        };
        assert_eq!(
            sample("stonkpile.tradingkernel.native"),
            SamplingDecision::RecordAndSample
        );
        assert_eq!(sample("stonkpile.other"), SamplingDecision::Drop);
        assert_eq!(
            sample("Stonkpile.TRADINGKERNEL.Native"),
            SamplingDecision::RecordAndSample
        );
        assert!(!matches_critical_name("any operation", ""));
        assert!(matches_critical_name("EXÉCUTION.operation", "exécution"));
        assert!(!matches_critical_name("operation", "longer operation"));
        let retained = [KeyValue::new("gotel.observation.retained", true)];
        assert_eq!(
            sampler
                .should_sample(
                    None,
                    1u128.into(),
                    "stonkpile.other",
                    &SpanKind::Internal,
                    &retained,
                    &[]
                )
                .decision,
            SamplingDecision::RecordAndSample
        );
    }

    #[test]
    fn critical_span_keeps_unsampled_remote_trace_state() {
        let sampler = CriticalSampler {
            names: vec!["tradingkernel.".into()],
            delegate: Box::new(Sampler::AlwaysOff),
        };
        let parent = crate::extract_trace_context(
            Some("00-112233445566778899aabbccddeeff01-1122334455667788-00"),
            Some("vendor=opaque"),
        );
        let result = sampler.should_sample(
            Some(&parent),
            1u128.into(),
            "tradingkernel.native",
            &SpanKind::Internal,
            &[],
            &[],
        );
        assert_eq!(result.decision, SamplingDecision::RecordAndSample);
        assert_eq!(result.trace_state.header(), "vendor=opaque");
    }
}

/// Owned SDK providers. Cloning provider handles is safe; shutdown is explicit.
/// Construction never replaces OpenTelemetry's global providers or propagator.
pub struct Application {
    tracer: SdkTracerProvider,
    meter: SdkMeterProvider,
    logger: SdkLoggerProvider,
    names: Namer,
    #[cfg(feature = "otlp-core")]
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
            #[cfg(feature = "otlp-core")]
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
    /// Qualify a source-owned operation or adapter namespace.
    pub fn span_name(&self, name: &'static str) -> Result<String, NamingError> {
        self.names.name(name)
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

    /// Start an admitted operation, or return `None` once the tracker closes.
    /// Admission precedes span creation so a concurrent drain cannot miss it.
    pub fn tracked_operation(
        &self,
        tracker: &OperationTracker,
        parent: &Context,
        name: &'static str,
        kind: SpanKind,
    ) -> Result<Option<Operation>, NamingError> {
        let Some(permit) = tracker.try_acquire() else {
            return Ok(None);
        };
        self.operation(parent, name, kind)
            .map(|operation| Some(operation.with_permit(permit)))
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
    #[cfg(feature = "sql")]
    /// Create a database tracer under this application's span namespace.
    pub fn application_database(
        &self,
        dialect: sequel::Dialect,
        namespace: impl Into<String>,
    ) -> Result<crate::SqlTracer, NamingError> {
        Ok(crate::SqlTracer::new(
            self.tracer.tracer("gotel/sql"),
            self.meter.meter("gotel/sql"),
            self.names.clone(),
            dialect,
            namespace.into(),
        ))
    }
    /// Flush owned signals concurrently when workers can be started. A failed
    /// spawn runs on this control thread; multiple fallback drains are serial.
    /// This method waits for all flushes. No global state is changed.
    pub fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        std::thread::scope(|scope| {
            let traces = std::thread::Builder::new()
                .name("gotel-traces-flush".into())
                .spawn_scoped(scope, || {
                    crate::delivery::guarded_delivery("traces flush", || self.tracer.force_flush())
                });
            let metrics = std::thread::Builder::new()
                .name("gotel-metrics-flush".into())
                .spawn_scoped(scope, || {
                    crate::delivery::guarded_delivery("metrics flush", || self.meter.force_flush())
                });
            let logs = std::thread::Builder::new()
                .name("gotel-logs-flush".into())
                .spawn_scoped(scope, || {
                    crate::delivery::guarded_delivery("logs flush", || self.logger.force_flush())
                });
            // Execute failed spawns before joining any worker: a stalled
            // exporter must not prevent another signal's fallback starting.
            let trace_fallback = traces.is_err().then(|| {
                crate::delivery::guarded_delivery("traces flush", || self.tracer.force_flush())
            });
            let metric_fallback = metrics.is_err().then(|| {
                crate::delivery::guarded_delivery("metrics flush", || self.meter.force_flush())
            });
            let log_fallback = logs.is_err().then(|| {
                crate::delivery::guarded_delivery("logs flush", || self.logger.force_flush())
            });
            let traces = crate::delivery::join_or_deliver(traces, "traces flush", || {
                trace_fallback.expect("failed spawn has a fallback")
            });
            let metrics = crate::delivery::join_or_deliver(metrics, "metrics flush", || {
                metric_fallback.expect("failed spawn has a fallback")
            });
            let logs = crate::delivery::join_or_deliver(logs, "logs flush", || {
                log_fallback.expect("failed spawn has a fallback")
            });
            traces.and(metrics).and(logs)
        })
    }

    /// Start a flush on a coordinator thread without stopping the providers.
    /// Keep the returned handle to wait or retry after a timeout. Producers may
    /// continue, but records created after the flush starts are not guaranteed
    /// to be included. Stop producers before final shutdown.
    pub fn begin_flush(&self) -> std::io::Result<Flush> {
        Flush::start(self.background_copy())
    }

    pub(crate) fn background_copy(&self) -> Self {
        Self {
            tracer: self.tracer.clone(),
            meter: self.meter.clone(),
            logger: self.logger.clone(),
            names: self.names.clone(),
            #[cfg(feature = "otlp-core")]
            payload: self.payload.clone(),
        }
    }
    /// Shut down owned signals concurrently when workers can be started. A
    /// failed spawn runs on this control thread; multiple fallbacks are serial.
    /// Stop application work before calling.
    pub fn shutdown(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        std::thread::scope(|scope| {
            let traces = std::thread::Builder::new()
                .name("gotel-traces-shutdown".into())
                .spawn_scoped(scope, || {
                    crate::delivery::guarded_delivery("traces shutdown", || self.tracer.shutdown())
                });
            let metrics = std::thread::Builder::new()
                .name("gotel-metrics-shutdown".into())
                .spawn_scoped(scope, || {
                    crate::delivery::guarded_delivery("metrics shutdown", || self.meter.shutdown())
                });
            let logs = std::thread::Builder::new()
                .name("gotel-logs-shutdown".into())
                .spawn_scoped(scope, || {
                    crate::delivery::guarded_delivery("logs shutdown", || self.logger.shutdown())
                });
            let trace_fallback = traces.is_err().then(|| {
                crate::delivery::guarded_delivery("traces shutdown", || self.tracer.shutdown())
            });
            let metric_fallback = metrics.is_err().then(|| {
                crate::delivery::guarded_delivery("metrics shutdown", || self.meter.shutdown())
            });
            let log_fallback = logs.is_err().then(|| {
                crate::delivery::guarded_delivery("logs shutdown", || self.logger.shutdown())
            });
            let traces = crate::delivery::join_or_deliver(traces, "traces shutdown", || {
                trace_fallback.expect("failed spawn has a fallback")
            });
            let metrics = crate::delivery::join_or_deliver(metrics, "metrics shutdown", || {
                metric_fallback.expect("failed spawn has a fallback")
            });
            let logs = crate::delivery::join_or_deliver(logs, "logs shutdown", || {
                log_fallback.expect("failed spawn has a fallback")
            });
            traces.and(metrics).and(logs)
        })
    }

    /// Start draining owned providers on a coordinator thread. Stop producers
    /// before calling this method, including operations using cloned providers.
    /// Waiting is optional and can have a deadline independent of the exporter.
    /// On spawn failure this compatibility method drops the owned application;
    /// use `try_begin_shutdown` to recover it and retry.
    pub fn begin_shutdown(self) -> std::io::Result<Shutdown> {
        Shutdown::start(self)
    }

    /// Start a drain without waiting, returning the application on thread
    /// creation failure. Stop producers before starting either drain method.
    pub fn try_begin_shutdown(self) -> Result<Shutdown, crate::ShutdownStartError> {
        Shutdown::try_start(self)
    }
}

/// Signals for which Gotel starts exporter workers.
#[cfg(feature = "otlp-core")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtlpSignals {
    /// Export completed spans.
    pub traces: bool,
    /// Collect and export metrics.
    pub metrics: bool,
    /// Export log records.
    pub logs: bool,
}

#[cfg(feature = "otlp-core")]
impl Default for OtlpSignals {
    fn default() -> Self {
        Self {
            traces: true,
            metrics: true,
            logs: true,
        }
    }
}

/// OTLP configuration. Exporters also honor the standard OTEL environment.
#[cfg(feature = "otlp-core")]
pub struct ApplicationConfig {
    /// Source-owned service identity.
    pub service_name: String,
    /// Optional application span namespace. Defaults to the service name.
    pub span_namespace: Option<String>,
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
    /// Case-insensitive span-name fragments that are always sampled; other
    /// spans use the SDK's configured sampler. Empty fragments are ignored.
    pub critical_span_names: Vec<String>,
    /// Optional resolved SDK sampler. When absent, standard OTEL environment
    /// configuration determines the sampler as before.
    pub sampler: Option<opentelemetry_sdk::trace::Sampler>,
}
#[cfg(feature = "otlp-core")]
impl ApplicationConfig {
    /// Start from SDK environment defaults without altering process environment.
    pub fn new(service_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
            span_namespace: None,
            endpoint: None,
            resources: Vec::new(),
            bypass_proxy: false,
            signals: OtlpSignals::default(),
            critical_span_names: Vec::new(),
            sampler: None,
        }
    }
}

/// Configuration/build failure; underlying errors are returned to the caller,
/// never recorded as telemetry exception messages.
#[cfg(feature = "otlp-core")]
pub type InitError = Box<dyn std::error::Error + Send + Sync>;

#[cfg(feature = "otlp-core")]
impl Application {
    /// Build owned OTLP trace, metric and log pipelines from the standard OTEL
    /// environment. No async runtime is required. HTTP/protobuf is the default.
    pub fn otlp(config: ApplicationConfig) -> Result<Self, InitError> {
        Self::otlp_with_delivery(config, DeliveryConfig::default())
    }

    /// Build the same background workers with explicit delivery overrides.
    /// Settings left unset are taken from the OpenTelemetry SDK environment.
    pub fn otlp_with_delivery(
        config: ApplicationConfig,
        delivery: DeliveryConfig,
    ) -> Result<Self, InitError> {
        Self::otlp_selected(config, delivery, false, EndpointDefaults::default())
    }

    pub(crate) fn otlp_selected(
        config: ApplicationConfig,
        delivery: DeliveryConfig,
        explicit_only: bool,
        defaults: EndpointDefaults<'_>,
    ) -> Result<Self, InitError> {
        let [traces, metrics, logs] = Signal::ALL.map(|signal| {
            if signal.enabled(&config, explicit_only) {
                signal.protocol().map(Some)
            } else {
                Ok(None)
            }
        });
        let protocols = [traces?, metrics?, logs?];
        #[cfg(feature = "otlp-grpc-core")]
        if protocols.contains(&Some(Protocol::Grpc)) {
            return Self::otlp_mixed(config, delivery, protocols, defaults);
        }
        delivery.validate()?;
        let (exporters, payload) = http_exporters(&config, delivery, protocols, defaults)?;
        let names = Namer::new(
            config
                .span_namespace
                .as_ref()
                .unwrap_or(&config.service_name)
                .clone(),
        )?;
        let critical_span_names = config.critical_span_names;
        let sampler = config.sampler;
        let resource = telemetry_resource(config.service_name, config.resources);
        Ok(Self::with_otlp_exporters(
            names,
            resource,
            delivery,
            payload,
            critical_span_names,
            sampler,
            exporters,
        ))
    }

    pub(crate) fn with_otlp_exporters(
        names: Namer,
        resource: Resource,
        delivery: DeliveryConfig,
        payload: Option<Arc<PayloadCounters>>,
        critical_span_names: Vec<String>,
        sampler: Option<Sampler>,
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
            let names: Vec<_> = critical_span_names
                .into_iter()
                .filter(|name| !name.is_empty())
                .collect();
            if !names.is_empty() {
                tracer = tracer.with_sampler(CriticalSampler {
                    names,
                    delegate: sampler.map_or_else(
                        || opentelemetry_sdk::trace::Config::default().sampler,
                        |value| Box::new(value),
                    ),
                });
            } else if let Some(sampler) = sampler {
                tracer = tracer.with_sampler(sampler);
            }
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
            if otlp_env::use_exponential_histogram() {
                use opentelemetry_sdk::metrics::{Aggregation, InstrumentKind, Stream};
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

#[cfg(feature = "otlp-core")]
pub(crate) type OtlpExporters = (
    Option<opentelemetry_otlp::SpanExporter>,
    Option<opentelemetry_otlp::MetricExporter>,
    Option<opentelemetry_otlp::LogExporter>,
);

#[cfg(feature = "otlp-core")]
pub(crate) fn http_exporters(
    config: &ApplicationConfig,
    delivery: DeliveryConfig,
    protocols: [Option<Protocol>; 3],
    defaults: EndpointDefaults<'_>,
) -> Result<(OtlpExporters, Option<Arc<PayloadCounters>>), InitError> {
    use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
    let payload = Arc::new(PayloadCounters::default());
    macro_rules! exporter {
        ($signal:ident, $protocol:expr, $exporter:ident) => {{
            let signal = Signal::$signal;
            match $protocol {
                Some(protocol @ (Protocol::HttpBinary | Protocol::HttpJson)) => {
                    if protocol == Protocol::HttpJson && delivery.max_request_bytes.is_some() {
                        return Err("OTLP request byte splitting requires HTTP/protobuf".into());
                    }
                    let endpoint = signal.endpoint_override(
                        config.endpoint.as_deref(),
                        defaults.for_protocol(protocol),
                    );
                    let bypass_proxy = config.bypass_proxy
                        || (config.endpoint.is_none()
                            && endpoint
                                .is_some_and(|fallback| defaults.bypass_http_proxy(fallback)));
                    let mut builder = opentelemetry_otlp::$exporter::builder()
                        .with_http()
                        .with_protocol(protocol)
                        .with_http_client(PayloadClient {
                            inner: signal
                                .http_client(bypass_proxy, delivery.request_timeout_for(signal))?,
                            signal: PayloadSignal::$signal,
                            max_bytes: delivery.max_request_bytes,
                            counters: Arc::clone(&payload),
                        });
                    if let Some(base) = endpoint {
                        builder = builder.with_endpoint(signal_endpoint(base, signal.path())?);
                    }
                    if let Some(timeout) = delivery.request_timeout_for(signal) {
                        builder = builder.with_timeout(timeout);
                    }
                    Some(builder.build()?)
                }
                _ => None,
            }
        }};
    }
    let [trace_protocol, metric_protocol, log_protocol] = protocols;
    let exporters = (
        exporter!(Traces, trace_protocol, SpanExporter),
        exporter!(Metrics, metric_protocol, MetricExporter),
        exporter!(Logs, log_protocol, LogExporter),
    );
    let split =
        delivery.max_request_bytes.is_some() && protocols.contains(&Some(Protocol::HttpBinary));
    Ok((exporters, split.then_some(payload)))
}

#[cfg(feature = "otlp-core")]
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

#[cfg(feature = "otlp-core")]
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
