use crate::{
    application::{http_exporters, telemetry_resource, OtlpExporters},
    Application, ApplicationConfig, DeliveryConfig, InitError, Namer, OtlpSignals,
};
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::{
    error::OTelSdkResult,
    logs::{LogBatch, LogExporter},
    metrics::{data::ResourceMetrics, exporter::PushMetricExporter, Temporality},
    trace::{SpanData, SpanExporter},
    Resource,
};
use std::{
    future::{poll_fn, Future},
    sync::Arc,
    time::Duration,
};
use tokio::runtime::{Builder, Handle, Runtime};

/// Transport selected by the host for a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtlpTransport {
    /// OTLP over HTTP with protobuf request bodies.
    HttpProtobuf,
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

    fn signals(self, enabled: OtlpSignals, transport: OtlpTransport) -> OtlpSignals {
        OtlpSignals {
            traces: enabled.traces && self.traces == transport,
            metrics: enabled.metrics && self.metrics == transport,
            logs: enabled.logs && self.logs == transport,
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
    /// The HTTP payload limit applies only to HTTP exporters.
    pub fn otlp_with_transports(
        config: ApplicationConfig,
        delivery: DeliveryConfig,
        transports: OtlpTransports,
    ) -> Result<Self, InitError> {
        delivery.validate()?;
        let names = Namer::new(config.service_name.clone())?;
        let http_signals = transports.signals(config.signals, OtlpTransport::HttpProtobuf);
        let grpc_signals = transports.signals(config.signals, OtlpTransport::Grpc);
        let ((http_traces, http_metrics, http_logs), payload) =
            http_exporters(&config, delivery, http_signals)?;
        let driver = grpc_signals
            .any()
            .then(Driver::new)
            .transpose()?
            .map(Arc::new);
        let (grpc_traces, grpc_metrics, grpc_logs) = match driver.as_deref() {
            Some(driver) => grpc_exporters(&config, delivery, grpc_signals, driver)?,
            None => OtlpExporters::default(),
        };
        let resource = telemetry_resource(config.service_name, config.resources);
        Ok(Self::with_otlp_exporters(
            names,
            resource,
            delivery,
            payload,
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
    signals: OtlpSignals,
    driver: &Driver,
) -> Result<OtlpExporters, InitError> {
    let _entered = driver.handle().enter();
    let mut traces = opentelemetry_otlp::SpanExporter::builder().with_tonic();
    let mut metrics = opentelemetry_otlp::MetricExporter::builder().with_tonic();
    let mut logs = opentelemetry_otlp::LogExporter::builder().with_tonic();
    if let Some(endpoint) = &config.endpoint {
        traces = traces.with_endpoint(endpoint.clone());
        metrics = metrics.with_endpoint(endpoint.clone());
        logs = logs.with_endpoint(endpoint.clone());
    }
    if let Some(timeout) = delivery.request_timeout {
        traces = traces.with_timeout(timeout);
        metrics = metrics.with_timeout(timeout);
        logs = logs.with_timeout(timeout);
    }
    Ok((
        signals.traces.then(|| traces.build()).transpose()?,
        signals.metrics.then(|| metrics.build()).transpose()?,
        signals.logs.then(|| logs.build()).transpose()?,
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
