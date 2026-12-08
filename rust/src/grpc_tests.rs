//! Verify Gotel's gRPC pipelines against a localhost collector.
use super::*;
use opentelemetry::{
    logs::{LogRecord, Logger, LoggerProvider},
    metrics::MeterProvider,
    trace::SpanKind,
};
use opentelemetry_proto::tonic::collector::{
    logs::v1::{
        logs_service_server::{LogsService, LogsServiceServer},
        ExportLogsServiceRequest, ExportLogsServiceResponse,
    },
    metrics::v1::{
        metrics_service_server::{MetricsService, MetricsServiceServer},
        ExportMetricsServiceRequest, ExportMetricsServiceResponse,
    },
    trace::v1::{
        trace_service_server::{TraceService, TraceServiceServer},
        ExportTraceServiceRequest, ExportTraceServiceResponse,
    },
};
use std::{net::TcpListener, sync::mpsc, thread, time::Duration};
use tonic::{transport::Server, Request, Response, Status};

enum Received {
    Trace(ExportTraceServiceRequest),
    Log(ExportLogsServiceRequest),
    Metric(ExportMetricsServiceRequest),
}

#[derive(Clone)]
struct Collector(mpsc::Sender<Received>);

#[tonic::async_trait]
impl TraceService for Collector {
    async fn export(
        &self,
        request: Request<ExportTraceServiceRequest>,
    ) -> Result<Response<ExportTraceServiceResponse>, Status> {
        self.0.send(Received::Trace(request.into_inner())).unwrap();
        Ok(Response::new(ExportTraceServiceResponse::default()))
    }
}

#[tonic::async_trait]
impl LogsService for Collector {
    async fn export(
        &self,
        request: Request<ExportLogsServiceRequest>,
    ) -> Result<Response<ExportLogsServiceResponse>, Status> {
        self.0.send(Received::Log(request.into_inner())).unwrap();
        Ok(Response::new(ExportLogsServiceResponse::default()))
    }
}

#[tonic::async_trait]
impl MetricsService for Collector {
    async fn export(
        &self,
        request: Request<ExportMetricsServiceRequest>,
    ) -> Result<Response<ExportMetricsServiceResponse>, Status> {
        self.0.send(Received::Metric(request.into_inner())).unwrap();
        Ok(Response::new(ExportMetricsServiceResponse::default()))
    }
}

#[test]
fn sends_all_signals_and_preserves_remote_parent_without_a_host_runtime() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let (recorded, received) = mpsc::channel();
    let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
    let collector = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let socket = tokio::net::TcpListener::from_std(listener).unwrap();
            let collector = Collector(recorded);
            Server::builder()
                .add_service(TraceServiceServer::new(collector.clone()))
                .add_service(LogsServiceServer::new(collector.clone()))
                .add_service(MetricsServiceServer::new(collector))
                .serve_with_incoming_shutdown(
                    tokio_stream::wrappers::TcpListenerStream::new(socket),
                    async {
                        let _ = stop.await;
                    },
                )
                .await
                .unwrap();
        });
    });

    let mut config = ApplicationConfig::new("embedded-host");
    config.endpoint = Some(format!("http://{address}"));
    let app = Application::otlp_grpc(
        config,
        DeliveryConfig {
            request_timeout: Some(Duration::from_secs(3)),
            ..DeliveryConfig::default()
        },
    )
    .unwrap();
    let producer = thread::spawn(move || {
        let parent = extract_trace_context(
            Some("00-112233445566778899aabbccddeeff01-1122334455667788-01"),
            Some("vendor=opaque"),
        );
        app.operation(&parent, "replay", SpanKind::Internal)
            .unwrap()
            .finish(Outcome::Success, None);
        app.meter_provider()
            .meter("test")
            .u64_counter("native.jobs")
            .build()
            .add(1, &[]);
        let logger = app.logger_provider().logger("test");
        let mut record = logger.create_log_record();
        record.set_body("replay completed".into());
        logger.emit(record);
        app
    });

    producer
        .join()
        .unwrap()
        .begin_shutdown()
        .unwrap()
        .wait(Duration::from_secs(10))
        .unwrap();
    shutdown.send(()).unwrap();
    collector.join().unwrap();
    let mut counts = [0; 3];
    for event in received.try_iter() {
        match event {
            Received::Trace(trace) => {
                let span = &trace.resource_spans[0].scope_spans[0].spans[0];
                assert_eq!(span.name, "embedded-host.replay");
                assert_eq!(
                    span.trace_id,
                    [
                        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc,
                        0xdd, 0xee, 0xff, 0x01
                    ]
                );
                assert_eq!(
                    span.parent_span_id,
                    [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]
                );
                assert_eq!(span.trace_state, "vendor=opaque");
                counts[0] += 1;
            }
            Received::Log(log) => {
                assert_eq!(log.resource_logs[0].scope_logs[0].log_records.len(), 1);
                counts[1] += 1;
            }
            Received::Metric(metric) => {
                assert_eq!(
                    metric.resource_metrics[0].scope_metrics[0].metrics[0].name,
                    "native.jobs"
                );
                counts[2] += 1;
            }
        }
    }
    assert_eq!(counts, [1, 1, 1]);
}
