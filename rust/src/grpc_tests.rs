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
use std::{
    net::TcpListener,
    sync::{mpsc, Arc, Mutex},
    thread,
    time::Duration,
};
use tokio::sync::oneshot;
use tonic::{transport::Server, Request, Response, Status};

enum Received {
    Trace(ExportTraceServiceRequest),
    Log(ExportLogsServiceRequest),
    Metric(ExportMetricsServiceRequest),
}

#[derive(Clone)]
struct Collector {
    recorded: mpsc::Sender<Received>,
    resume_traces: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
}

#[tonic::async_trait]
impl TraceService for Collector {
    async fn export(
        &self,
        request: Request<ExportTraceServiceRequest>,
    ) -> Result<Response<ExportTraceServiceResponse>, Status> {
        self.recorded
            .send(Received::Trace(request.into_inner()))
            .map_err(|_| Status::cancelled("test receiver closed"))?;
        let resume = self.resume_traces.lock().unwrap().take();
        if let Some(resume) = resume {
            let _ = resume.await;
        }
        Ok(Response::new(ExportTraceServiceResponse::default()))
    }
}

#[tonic::async_trait]
impl LogsService for Collector {
    async fn export(
        &self,
        request: Request<ExportLogsServiceRequest>,
    ) -> Result<Response<ExportLogsServiceResponse>, Status> {
        self.recorded
            .send(Received::Log(request.into_inner()))
            .map_err(|_| Status::cancelled("test receiver closed"))?;
        Ok(Response::new(ExportLogsServiceResponse::default()))
    }
}

#[tonic::async_trait]
impl MetricsService for Collector {
    async fn export(
        &self,
        request: Request<ExportMetricsServiceRequest>,
    ) -> Result<Response<ExportMetricsServiceResponse>, Status> {
        self.recorded
            .send(Received::Metric(request.into_inner()))
            .map_err(|_| Status::cancelled("test receiver closed"))?;
        Ok(Response::new(ExportMetricsServiceResponse::default()))
    }
}

struct TestCollector {
    endpoint: String,
    received: mpsc::Receiver<Received>,
    shutdown: oneshot::Sender<()>,
    worker: thread::JoinHandle<()>,
}

impl TestCollector {
    fn start(resume_traces: Option<oneshot::Receiver<()>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (recorded, received) = mpsc::channel();
        let (shutdown, stop) = oneshot::channel::<()>();
        let collector = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let socket = tokio::net::TcpListener::from_std(listener).unwrap();
                let collector = Collector {
                    recorded,
                    resume_traces: Arc::new(Mutex::new(resume_traces)),
                };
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

        Self {
            endpoint: format!("http://{address}"),
            received,
            shutdown,
            worker: collector,
        }
    }

    fn stop(self) -> mpsc::Receiver<Received> {
        self.shutdown.send(()).unwrap();
        self.worker.join().unwrap();
        self.received
    }
}

#[test]
fn sends_all_signals_and_preserves_remote_parent_without_a_host_runtime() {
    let collector = TestCollector::start(None);
    let mut config = ApplicationConfig::new("embedded-host");
    config.endpoint = Some(collector.endpoint.clone());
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
    let mut counts = [0; 3];
    for event in collector.stop().try_iter() {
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

#[test]
fn drains_completed_and_panicking_operations_after_the_producer_exits() {
    use opentelemetry_proto::tonic::{common::v1::any_value::Value, trace::v1::status};

    let collector = TestCollector::start(None);
    let mut config = ApplicationConfig::new("panicking-producer");
    config.endpoint = Some(collector.endpoint.clone());
    let app = Application::otlp_grpc(config, DeliveryConfig::default()).unwrap();
    thread::scope(|scope| {
        let producer = scope.spawn(|| {
            let context = opentelemetry::Context::new();
            app.operation(&context, "completed", SpanKind::Internal)
                .unwrap()
                .finish(Outcome::Success, None);
            let _operation = app
                .operation(&context, "unwinding", SpanKind::Internal)
                .unwrap();
            panic!("test panic payload");
        });
        assert!(producer.join().is_err());
    });

    app.begin_shutdown()
        .unwrap()
        .wait(Duration::from_secs(10))
        .unwrap();
    let mut spans = Vec::new();
    for exported in collector.stop().try_iter() {
        if let Received::Trace(batch) = exported {
            for resource in batch.resource_spans {
                for scope in resource.scope_spans {
                    spans.extend(scope.spans);
                }
            }
        }
    }
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0].name, "panicking-producer.completed");
    let failed = &spans[1];
    assert_eq!(failed.name, "panicking-producer.unwinding");
    let status = failed.status.as_ref().unwrap();
    assert_eq!(status.code, status::StatusCode::Error as i32);
    assert!(status.message.is_empty());
    let error_type = failed
        .attributes
        .iter()
        .find(|field| field.key == "error.type")
        .unwrap();
    assert_eq!(
        error_type.value.as_ref().unwrap().value,
        Some(Value::StringValue("panic".into()))
    );
}

#[test]
fn exports_only_the_signals_selected_by_the_host() {
    let collector = TestCollector::start(None);
    for (traces, metrics, logs) in [
        (true, false, false),
        (false, true, true),
        (false, false, false),
    ] {
        let mut config = ApplicationConfig::new("selected-signals");
        config.endpoint = Some(collector.endpoint.clone());
        config.signals = OtlpSignals {
            traces,
            metrics,
            logs,
        };
        let app = Application::otlp_grpc(config, DeliveryConfig::default()).unwrap();
        app.operation(&opentelemetry::Context::new(), "replay", SpanKind::Internal)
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
        app.shutdown().unwrap();

        let mut sent = [0; 3];
        for event in collector.received.try_iter() {
            sent[match event {
                Received::Trace(_) => 0,
                Received::Metric(_) => 1,
                Received::Log(_) => 2,
            }] += 1;
        }
        assert_eq!(
            sent,
            [usize::from(traces), usize::from(metrics), usize::from(logs)]
        );
    }
    collector.stop();
}

#[test]
fn all_grpc_transports_reject_an_unenforceable_byte_limit() {
    let result = Application::otlp_mixed(
        ApplicationConfig::new("grpc-byte-limit"),
        DeliveryConfig {
            max_request_bytes: Some(4096),
            ..DeliveryConfig::default()
        },
        [Some(opentelemetry_otlp::Protocol::Grpc), None, None],
        crate::otlp_env::EndpointDefaults::default(),
    );
    assert!(result.is_err());
}

#[test]
fn explicit_http_json_rejects_protobuf_byte_splitting() {
    let mut config = ApplicationConfig::new("json-byte-limit");
    config.signals = OtlpSignals {
        traces: true,
        metrics: false,
        logs: false,
    };
    let result = Application::otlp_with_transports(
        config,
        DeliveryConfig {
            max_request_bytes: Some(4096),
            ..DeliveryConfig::default()
        },
        OtlpTransports::uniform(OtlpTransport::HttpJson),
    );
    assert!(result.is_err());
}

#[test]
fn explicit_http_json_exports_a_trace_to_localhost() {
    use crate::otlp_tests::TestHttpCollector;
    use std::process::Command;

    const CHILD: &str = "GOTEL_TEST_EXPLICIT_JSON_CHILD";
    if let Some(endpoint) = std::env::var_os(CHILD) {
        let mut config = ApplicationConfig::new("explicit-json");
        config.endpoint = Some(endpoint.to_string_lossy().into_owned());
        config.bypass_proxy = true;
        config.signals = OtlpSignals {
            traces: true,
            metrics: false,
            logs: false,
        };
        config.sampler = Some(Sampler::AlwaysOn);
        let app = Application::otlp_with_transports(
            config,
            DeliveryConfig {
                request_timeout: Some(Duration::from_secs(2)),
                ..DeliveryConfig::default()
            },
            OtlpTransports::uniform(OtlpTransport::HttpJson),
        )
        .unwrap();
        app.operation(
            &opentelemetry::Context::new(),
            "json-export",
            SpanKind::Internal,
        )
        .unwrap()
        .finish(Outcome::Success, None);
        app.begin_shutdown()
            .unwrap()
            .wait(Duration::from_secs(4))
            .unwrap();
        return;
    }

    let collector = TestHttpCollector::start();
    let mut child = Command::new(std::env::current_exe().unwrap());
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("OTEL_") {
            child.env_remove(name);
        }
    }
    let output = child
        .args([
            "--exact",
            "grpc_tests::explicit_http_json_exports_a_trace_to_localhost",
        ])
        .env(CHILD, &collector.endpoint)
        .output()
        .unwrap();
    let requests = collector.stop();
    assert!(
        output.status.success(),
        "JSON export child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "/v1/traces");
    let body: serde_json::Value = serde_json::from_slice(&requests[0].1).unwrap();
    assert!(body
        .get("resourceSpans")
        .and_then(|v| v.as_array())
        .is_some_and(|v| !v.is_empty()));
}

#[test]
fn routes_mixed_protocols_to_their_signal_endpoints() {
    use crate::otlp_tests::TestHttpCollector;
    use prost::Message;
    use std::process::Command;

    // Test in a child so the SDK's environment stays isolated from other tests.
    const CHILD: &str = "GOTEL_TEST_MIXED_TRANSPORT_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let mut config = ApplicationConfig::new("mixed");
        config.bypass_proxy = true;
        let app = Application::otlp_with_transports(
            config,
            DeliveryConfig {
                request_timeout: Some(Duration::from_secs(3)),
                max_request_bytes: Some(4096),
                ..DeliveryConfig::default()
            },
            OtlpTransports {
                traces: OtlpTransport::HttpProtobuf,
                metrics: OtlpTransport::Grpc,
                logs: OtlpTransport::HttpProtobuf,
            },
        )
        .unwrap();
        let meter = app.meter_provider().meter("test");
        let metrics = OperationMetrics::new(&meter, "native.jobs", "native.duration");
        let parent = opentelemetry::Context::new();
        let operation = || {
            app.operation(&parent, "replay", SpanKind::Internal)
                .unwrap()
                .with_metrics(
                    &metrics,
                    vec![opentelemetry::KeyValue::new("operation.name", "replay")],
                )
        };
        operation().finish(Outcome::Success, None);
        drop(operation());
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let _operation = operation();
                panic!("test producer unwind");
            });
            assert!(worker.join().is_err());
        });
        let logger = app.logger_provider().logger("test");
        let mut record = logger.create_log_record();
        record.set_body("completed".into());
        logger.emit(record);
        app.begin_shutdown()
            .unwrap()
            .wait(Duration::from_secs(10))
            .unwrap();
        return;
    }

    let http = TestHttpCollector::start();
    let grpc = TestCollector::start(None);
    let mut child = Command::new(std::env::current_exe().unwrap());
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("OTEL_") {
            child.env_remove(name);
        }
    }
    let output = child
        .args([
            "--exact",
            "grpc_tests::routes_mixed_protocols_to_their_signal_endpoints",
        ])
        .env(CHILD, "1")
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            format!("{}/test/traces", http.endpoint),
        )
        .env(
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
            format!("{}/test/logs", http.endpoint),
        )
        .env("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", &grpc.endpoint)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "mixed transport child failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let http_requests = http.stop();
    let mut http_counts = [0; 2];
    for (path, body) in http_requests {
        match path.as_str() {
            "/test/traces" => {
                http_counts[0] += 1;
                let request = ExportTraceServiceRequest::decode(body.as_slice()).unwrap();
                let span = &request.resource_spans[0].scope_spans[0].spans[0];
                assert_eq!(span.name, "mixed.replay");
            }
            "/test/logs" => {
                http_counts[1] += 1;
                let request = ExportLogsServiceRequest::decode(body.as_slice()).unwrap();
                assert_eq!(request.resource_logs[0].scope_logs[0].log_records.len(), 1);
            }
            _ => panic!("unexpected HTTP export to {path}"),
        }
    }
    assert_eq!(http_counts, [1, 1]);
    let mut received = grpc.stop().try_iter().collect::<Vec<_>>();
    let Some(Received::Metric(request)) = received.pop() else {
        panic!("expected a gRPC metrics export");
    };
    assert!(received.is_empty());
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    use opentelemetry_proto::tonic::metrics::v1::metric::Data;
    let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
    let sum = metrics
        .iter()
        .find(|metric| metric.name == "native.jobs")
        .unwrap();
    let Some(Data::Sum(sum)) = &sum.data else {
        panic!("expected a sum for recorded operations");
    };
    let mut outcomes = Vec::new();
    for point in &sum.data_points {
        assert_eq!(
            point.value,
            Some(opentelemetry_proto::tonic::metrics::v1::number_data_point::Value::AsInt(1))
        );
        let attributes = point
            .attributes
            .iter()
            .filter_map(
                |attribute| match attribute.value.as_ref()?.value.as_ref()? {
                    Value::StringValue(value) => Some((attribute.key.as_str(), value.as_str())),
                    _ => None,
                },
            )
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(attributes.get("operation.name"), Some(&"replay"));
        outcomes.push(*attributes.get("operation.outcome").unwrap());
    }
    outcomes.sort_unstable();
    assert_eq!(outcomes, ["cancelled", "error", "success"]);
    let duration = metrics
        .iter()
        .find(|metric| metric.name == "native.duration")
        .unwrap();
    assert_eq!(duration.unit, "s");
    let Some(Data::Histogram(duration)) = &duration.data else {
        panic!("expected a duration histogram");
    };
    assert_eq!(
        duration
            .data_points
            .iter()
            .map(|point| point.count)
            .sum::<u64>(),
        3
    );
}

#[test]
fn stalled_trace_export_does_not_block_producers_or_other_signal_drains() {
    use opentelemetry::trace::{Span, Tracer, TracerProvider};

    let (resume, paused) = oneshot::channel();
    let collector = TestCollector::start(Some(paused));
    let mut config = ApplicationConfig::new("saturation-test");
    config.endpoint = Some(collector.endpoint.clone());
    let app = Application::otlp_grpc(
        config,
        DeliveryConfig {
            traces: Some(BatchDelivery {
                queue_records: 2,
                batch_records: 1,
                interval: Duration::from_secs(60),
            }),
            logs: Some(BatchDelivery {
                queue_records: 8,
                batch_records: 8,
                interval: Duration::from_secs(60),
            }),
            metric_interval: Some(Duration::from_secs(60)),
            request_timeout: Some(Duration::from_secs(10)),
            ..DeliveryConfig::default()
        },
    )
    .unwrap();

    let tracer = app.tracer_provider().tracer("test");
    tracer.start("first").end();
    let wait = Duration::from_secs(3);
    assert!(matches!(
        collector.received.recv_timeout(wait),
        Ok(Received::Trace(_))
    ));

    let (produced, completed) = mpsc::channel();
    let producers: Vec<_> = (0..4)
        .map(|_| {
            let tracer = tracer.clone();
            let produced = produced.clone();
            thread::spawn(move || {
                for _ in 0..64 {
                    tracer.start("overflow").end();
                }
                produced.send(()).unwrap();
            })
        })
        .collect();
    for _ in &producers {
        completed
            .recv_timeout(wait)
            .expect("producer waited for the stalled trace export");
    }
    for producer in producers {
        producer.join().unwrap();
    }

    app.meter_provider()
        .meter("test")
        .u64_counter("native.jobs")
        .build()
        .add(1, &[]);
    let logger = app.logger_provider().logger("test");
    let mut record = logger.create_log_record();
    record.set_body("finish while traces are stalled".into());
    logger.emit(record);

    let draining = app.begin_shutdown().unwrap();
    let before_resume = [
        collector.received.recv_timeout(wait),
        collector.received.recv_timeout(wait),
    ];
    resume.send(()).unwrap();
    draining.wait(wait).unwrap();
    assert!(
        matches!(
            before_resume,
            [Ok(Received::Log(_)), Ok(Received::Metric(_))]
                | [Ok(Received::Metric(_)), Ok(Received::Log(_))]
        ),
        "the log and metric drains must reach the collector before traces resume"
    );
    let accepted = collector
        .stop()
        .try_iter()
        .map(|event| match event {
            Received::Trace(batch) => batch.resource_spans[0].scope_spans[0].spans.len(),
            _ => panic!("unexpected export after resuming traces"),
        })
        .sum::<usize>();
    assert_eq!(accepted, 2, "only the two queued spans should be drained");
}
