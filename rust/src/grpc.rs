use crate::{
    application::telemetry_resource, Application, ApplicationConfig, DeliveryConfig, InitError,
    Namer,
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

impl Application {
    /// Build owned OTLP/gRPC providers using the resolved collector endpoint.
    ///
    /// The SDK uses bounded trace and log queues. A separate Tokio driver serves
    /// the network connections, including when the host has no Tokio runtime.
    /// The HTTP protobuf byte-splitting option is unavailable for gRPC.
    pub fn otlp_grpc(
        config: ApplicationConfig,
        delivery: DeliveryConfig,
    ) -> Result<Self, InitError> {
        delivery.validate()?;
        if delivery.max_request_bytes.is_some() {
            return Err("OTLP request byte splitting requires the HTTP protobuf transport".into());
        }
        let names = Namer::new(config.service_name.clone())?;
        let resource = telemetry_resource(config.service_name, config.resources);
        let runtime = Arc::new(Driver::new()?);
        let (traces, metrics, logs) = {
            let _entered = runtime.handle().enter();
            let mut traces = opentelemetry_otlp::SpanExporter::builder().with_tonic();
            let mut metrics = opentelemetry_otlp::MetricExporter::builder().with_tonic();
            let mut logs = opentelemetry_otlp::LogExporter::builder().with_tonic();
            if let Some(endpoint) = config.endpoint {
                traces = traces.with_endpoint(endpoint.clone());
                metrics = metrics.with_endpoint(endpoint.clone());
                logs = logs.with_endpoint(endpoint);
            }
            if let Some(timeout) = delivery.request_timeout {
                traces = traces.with_timeout(timeout);
                metrics = metrics.with_timeout(timeout);
                logs = logs.with_timeout(timeout);
            }
            (
                config.signals.traces.then(|| traces.build()).transpose()?,
                config
                    .signals
                    .metrics
                    .then(|| metrics.build())
                    .transpose()?,
                config.signals.logs.then(|| logs.build()).transpose()?,
            )
        };
        Ok(Self::with_otlp_exporters(
            names,
            resource,
            delivery,
            None,
            (
                traces.map(|exporter| GrpcExporter::new(exporter, Arc::clone(&runtime))),
                metrics.map(|exporter| GrpcExporter::new(exporter, Arc::clone(&runtime))),
                logs.map(|exporter| GrpcExporter::new(exporter, runtime)),
            ),
        ))
    }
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
struct GrpcExporter<E> {
    inner: E,
    driver: Arc<Driver>,
}

impl<E> GrpcExporter<E> {
    fn new(inner: E, driver: Arc<Driver>) -> Self {
        Self { inner, driver }
    }

    async fn export_on_driver(
        &self,
        operation: impl Future<Output = OTelSdkResult>,
    ) -> OTelSdkResult {
        let mut pinned = std::pin::pin!(operation);
        poll_fn(|cx| {
            // Enter only while polling. The guard must not cross an await,
            // and callers do not get attached to this runtime.
            let _entered = self.driver.handle().enter();
            pinned.as_mut().poll(cx)
        })
        .await
    }
}

impl<E: SpanExporter> SpanExporter for GrpcExporter<E> {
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

impl<E: LogExporter> LogExporter for GrpcExporter<E> {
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

impl<E: PushMetricExporter> PushMetricExporter for GrpcExporter<E> {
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
