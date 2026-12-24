use crate::{
    Application, ApplicationConfig, DeliveryConfig, InitError, Namer,
    application::{OtlpExporters, http_exporters, telemetry_resource},
    otlp_env::{EndpointDefaults, Signal},
};
use opentelemetry_otlp::{Protocol, WithExportConfig, WithTonicConfig};
use opentelemetry_sdk::{
    Resource,
    error::OTelSdkResult,
    logs::{LogBatch, LogExporter},
    metrics::{Temporality, data::ResourceMetrics, exporter::PushMetricExporter},
    trace::{SpanData, SpanExporter},
};
use std::{
    future::{Future, poll_fn},
    sync::Arc,
    time::Duration,
};
use tokio::runtime::{Builder, Handle, Runtime};

/// Transport selected by the host for a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtlpTransport {
    /// OTLP over HTTP with protobuf request bodies.
    HttpProtobuf,
    /// OTLP over HTTP with JSON request bodies.
    HttpJson,
    /// OTLP over gRPC.
    Grpc,
}

/// Independent protocol choices for the application's three signals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtlpTransports {
    /// Transport for traces.
    pub traces: OtlpTransport,
    /// Transport for metrics.
    pub metrics: OtlpTransport,
    /// Transport for logs.
    pub logs: OtlpTransport,
}

impl OtlpTransports {
    /// Select the same protocol for every exporter.
    pub const fn uniform(transport: OtlpTransport) -> Self {
        Self {
            traces: transport,
            metrics: transport,
            logs: transport,
        }
    }
}

impl Application {
    /// Build owned OTLP/gRPC providers with a dedicated Tokio driver.
    /// The HTTP protobuf byte-splitting option is unavailable for gRPC.
    pub fn otlp_grpc(
        config: ApplicationConfig,
        delivery: DeliveryConfig,
    ) -> Result<Self, InitError> {
        if delivery.max_request_bytes.is_some() {
            return Err("OTLP request byte splitting requires the HTTP protobuf transport".into());
        }
        Self::otlp_with_transports(
            config,
            delivery,
            OtlpTransports::uniform(OtlpTransport::Grpc),
        )
    }

    /// Build enabled signals with independent OTLP transports. Endpoint and
    /// header overrides still follow the SDK's per-signal environment rules.
    /// The payload byte limit applies only to HTTP/protobuf exporters. JSON
    /// exporters reject a configured byte limit; a gRPC-only configuration
    /// rejects it because the limit cannot be enforced.
    pub fn otlp_with_transports(
        config: ApplicationConfig,
        delivery: DeliveryConfig,
        transports: OtlpTransports,
    ) -> Result<Self, InitError> {
        let requested = [transports.traces, transports.metrics, transports.logs];
        let protocols = std::array::from_fn(|index| {
            Signal::ALL[index]
                .enabled(&config, false)
                .then(|| match requested[index] {
                    OtlpTransport::HttpProtobuf => Protocol::HttpBinary,
                    OtlpTransport::HttpJson => Protocol::HttpJson,
                    OtlpTransport::Grpc => Protocol::Grpc,
                })
        });
        Self::otlp_mixed(config, delivery, protocols, EndpointDefaults::default())
    }

    pub(crate) fn otlp_mixed(
        config: ApplicationConfig,
        delivery: DeliveryConfig,
        protocols: [Option<Protocol>; 3],
        defaults: EndpointDefaults<'_>,
    ) -> Result<Self, InitError> {
        delivery.validate()?;
        if delivery.max_request_bytes.is_some()
            && protocols.contains(&Some(Protocol::Grpc))
            && !protocols.contains(&Some(Protocol::HttpBinary))
        {
            return Err("OTLP request byte splitting requires an HTTP/protobuf exporter".into());
        }
        let names = Namer::new(
            config
                .span_namespace
                .as_ref()
                .unwrap_or(&config.service_name)
                .clone(),
        )?;
        let ((http_traces, http_metrics, http_logs), payload) =
            http_exporters(&config, delivery, protocols, defaults)?;
        let driver = protocols
            .contains(&Some(Protocol::Grpc))
            .then(Driver::new)
            .transpose()?
            .map(Arc::new);
        let (grpc_traces, grpc_metrics, grpc_logs) = match driver.as_deref() {
            Some(driver) => grpc_exporters(
                &config,
                delivery,
                protocols,
                defaults.for_protocol(Protocol::Grpc),
                driver,
            )?,
            None => OtlpExporters::default(),
        };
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
            (
                TransportExporter::select(http_traces, grpc_traces, &driver),
                TransportExporter::select(http_metrics, grpc_metrics, &driver),
                TransportExporter::select(http_logs, grpc_logs, &driver),
            ),
        ))
    }
}

fn grpc_exporters(
    config: &ApplicationConfig,
    delivery: DeliveryConfig,
    protocols: [Option<Protocol>; 3],
    default_endpoint: Option<&str>,
    driver: &Driver,
) -> Result<OtlpExporters, InitError> {
    let _entered = driver.handle().enter();
    macro_rules! exporter {
        ($signal:ident, $protocol:expr, $exporter:ident) => {{
            if $protocol == Some(Protocol::Grpc) {
                let signal = Signal::$signal;
                let endpoint = signal.grpc_endpoint(
                    signal.endpoint_override(config.endpoint.as_deref(), default_endpoint),
                );
                let mut builder = opentelemetry_otlp::$exporter::builder().with_tonic();
                if let Some(tls) = signal.grpc_tls(endpoint.as_deref())? {
                    builder = builder.with_tls_config(tls);
                }
                if let Some(endpoint) = endpoint {
                    builder = builder.with_endpoint(endpoint);
                }
                if let Some(timeout) = delivery.request_timeout_for(signal) {
                    builder = builder.with_timeout(timeout);
                }
                Some(builder.build()?)
            } else {
                None
            }
        }};
    }
    let [traces, metrics, logs] = protocols;
    Ok((
        exporter!(Traces, traces, SpanExporter),
        exporter!(Metrics, metrics, MetricExporter),
        exporter!(Logs, logs, LogExporter),
    ))
}

#[derive(Debug)]
struct Driver {
    runtime: Option<Runtime>,
    handle: Handle,
}

impl Driver {
    fn new() -> std::io::Result<Self> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("gotel-otlp-grpc")
            .enable_all()
            .build()?;
        Ok(Self {
            handle: runtime.handle().clone(),
            runtime: Some(runtime),
        })
    }

    fn handle(&self) -> &Handle {
        &self.handle
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            // The host may be inside a Tokio runtime when it releases its
            // last provider handle. Dropping a runtime would block that host.
            runtime.shutdown_background();
        }
    }
}

#[derive(Debug)]
struct TransportExporter<E> {
    inner: E,
    driver: Option<Arc<Driver>>,
}

impl<E> TransportExporter<E> {
    fn select(http: Option<E>, grpc: Option<E>, driver: &Option<Arc<Driver>>) -> Option<Self> {
        if let Some(inner) = grpc {
            return Some(Self {
                inner,
                driver: driver.clone(),
            });
        }
        http.map(|inner| Self {
            inner,
            driver: None,
        })
    }

    async fn export_on_driver(
        &self,
        operation: impl Future<Output = OTelSdkResult>,
    ) -> OTelSdkResult {
        let Some(driver) = &self.driver else {
            return operation.await;
        };
        let mut pinned = std::pin::pin!(operation);
        poll_fn(|cx| {
            // Enter only while polling. The guard must not cross an await,
            // and callers do not get attached to this runtime.
            let _entered = driver.handle().enter();
            pinned.as_mut().poll(cx)
        })
        .await
    }
}

impl<E: SpanExporter> SpanExporter for TransportExporter<E> {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.export_on_driver(self.inner.export(batch)).await
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

impl<E: LogExporter> LogExporter for TransportExporter<E> {
    async fn export(&self, batch: LogBatch<'_>) -> OTelSdkResult {
        self.export_on_driver(self.inner.export(batch)).await
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

impl<E: PushMetricExporter> PushMetricExporter for TransportExporter<E> {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        self.export_on_driver(self.inner.export(metrics)).await
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn temporality(&self) -> Temporality {
        self.inner.temporality()
    }
}
