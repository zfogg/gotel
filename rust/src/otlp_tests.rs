//! Exercise real OTLP exporters against local collectors.
use super::*;
use opentelemetry::{
    logs::{LogRecord, Logger, LoggerProvider},
    metrics::MeterProvider,
    Context,
};
use prost::Message;
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub(crate) struct TestHttpCollector {
    pub(crate) endpoint: String,
    done: Arc<AtomicBool>,
    worker: std::thread::JoinHandle<Vec<(String, Vec<u8>)>>,
}

impl TestHttpCollector {
    pub(crate) fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let stopped = done.clone();
        let worker = std::thread::spawn(move || {
            let mut requests = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !stopped.load(Ordering::Relaxed) && Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("collector accept: {e}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    assert!(header.len() < 65536);
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    header.push(byte[0]);
                }
                let header = String::from_utf8(header).unwrap();
                let path = header
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .to_owned();
                let length: usize = header
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap();
                assert!(length <= 8 * 1024 * 1024);
                let mut body = vec![0; length];
                stream.read_exact(&mut body).unwrap();
                requests.push((path, body));
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
            requests
        });
        Self {
            endpoint: format!("http://{address}"),
            done,
            worker,
        }
    }

    pub(crate) fn stop(self) -> Vec<(String, Vec<u8>)> {
        self.done.store(true, Ordering::Relaxed);
        self.worker.join().unwrap()
    }
}

#[test]
fn exports_all_signals_to_prefixed_endpoint() {
    let collector = TestHttpCollector::start();
    let mut config = ApplicationConfig::new("rust-export-test");
    config.endpoint = Some(format!("{}/collector", collector.endpoint));
    config.bypass_proxy = true;
    let batch = BatchDelivery {
        queue_records: 32,
        batch_records: 1,
        interval: Duration::from_secs(60),
    };
    let app = Application::otlp_with_delivery(
        config,
        DeliveryConfig {
            traces: Some(batch),
            logs: Some(batch),
            metric_interval: Some(Duration::from_secs(60)),
            request_timeout: Some(Duration::from_secs(5)),
            default_request_timeout: None,
            max_request_bytes: Some(1024 * 1024),
        },
    )
    .unwrap();
    #[cfg(feature = "sql")]
    {
        let db = app
            .database("storage.sqlite", sequel::Dialect::Sqlite, "test")
            .unwrap();
        db.query(
            &Context::new(),
            Query::new("Read", "SELECT 'PRIVATE_LITERAL'"),
            || Ok::<_, ()>(()),
        )
        .unwrap();
    }
    #[cfg(not(feature = "sql"))]
    app.operation(
        &Context::new(),
        "Read",
        opentelemetry::trace::SpanKind::Internal,
    )
    .unwrap()
    .finish(Outcome::Success, None);
    app.meter_provider()
        .meter("test")
        .u64_counter("test.counter")
        .build()
        .add(1, &[]);
    let logger = app.logger_provider().logger("test");
    for ordinal in 0..2 {
        let mut record = logger.create_log_record();
        record.set_body(format!("safe structured log {ordinal}").into());
        logger.emit(record);
    }
    app.begin_shutdown()
        .unwrap()
        .wait(Duration::from_secs(10))
        .unwrap();
    let mut config = ApplicationConfig::new("split-test");
    config.endpoint = Some(format!("{}/split", collector.endpoint));
    config.bypass_proxy = true;
    config.signals = OtlpSignals {
        traces: false,
        metrics: false,
        logs: true,
    };
    let split = Application::otlp_with_delivery(
        config,
        DeliveryConfig {
            logs: Some(BatchDelivery {
                queue_records: 16,
                batch_records: 8,
                interval: Duration::from_secs(60),
            }),
            max_request_bytes: Some(512),
            ..DeliveryConfig::default()
        },
    )
    .unwrap();
    split
        .operation(
            &Context::new(),
            "disabled",
            opentelemetry::trace::SpanKind::Internal,
        )
        .unwrap()
        .finish(Outcome::Success, None);
    split
        .meter_provider()
        .meter("test")
        .u64_counter("disabled")
        .build()
        .add(1, &[]);
    let logs = split.logger_provider().logger("test");
    for ordinal in 1..=4 {
        let mut record = logs.create_log_record();
        record.set_body("a".repeat(175).into());
        record.set_timestamp(std::time::UNIX_EPOCH + Duration::from_secs(ordinal));
        logs.emit(record);
    }
    split.force_flush().unwrap();
    let stats = split.payload_stats().unwrap();
    assert_eq!(stats.split_requests, 1);
    assert_eq!(stats.oversized_records, 0);
    split
        .begin_shutdown()
        .unwrap()
        .wait(Duration::from_secs(10))
        .unwrap();
    let requests = collector.stop();
    assert!(!requests
        .iter()
        .any(|(path, _)| { path == "/split/v1/traces" || path == "/split/v1/metrics" }));
    let body = |signal: &str| {
        requests
            .iter()
            .find(|(path, _)| path == &format!("/collector/v1/{signal}"))
            .unwrap()
            .1
            .as_slice()
    };
    use opentelemetry_proto::tonic::collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    };
    let traces = ExportTraceServiceRequest::decode(body("traces")).unwrap();
    let spans = &traces.resource_spans[0].scope_spans[0].spans;
    #[cfg(feature = "sql")]
    {
        assert_eq!(spans[0].name, "storage.sqlite.Read");
        assert!(spans[0].attributes.iter().any(|a| a.key == "db.query.text"));
        assert!(spans[0]
            .attributes
            .iter()
            .any(|a| a.key == "db.query.diagnostics"));
        assert!(!format!("{traces:?}").contains("PRIVATE_LITERAL"));
    }
    #[cfg(not(feature = "sql"))]
    assert_eq!(spans[0].name, "rust-export-test.Read");
    let metrics = ExportMetricsServiceRequest::decode(body("metrics")).unwrap();
    assert!(metrics
        .resource_metrics
        .iter()
        .flat_map(|r| &r.scope_metrics)
        .flat_map(|s| &s.metrics)
        .any(|m| m.name == "test.counter"));
    let batches = requests
        .iter()
        .filter(|(path, _)| path == "/collector/v1/logs")
        .map(|(_, body)| {
            let logs = ExportLogsServiceRequest::decode(body.as_slice()).unwrap();
            logs.resource_logs[0].scope_logs[0].log_records.len()
        })
        .collect::<Vec<_>>();
    assert_eq!(batches, [1, 1]);
    let split_requests = requests.iter().filter(|(path, _)| path == "/split/v1/logs");
    let mut split_times = Vec::new();
    for (_, body) in split_requests {
        assert!(body.len() <= 512);
        let logs = ExportLogsServiceRequest::decode(body.as_slice()).unwrap();
        for resource in logs.resource_logs {
            for scope in resource.scope_logs {
                split_times.extend(
                    scope
                        .log_records
                        .into_iter()
                        .map(|record| record.time_unix_nano),
                );
            }
        }
    }
    assert_eq!(
        split_times,
        [1_000_000_000, 2_000_000_000, 3_000_000_000, 4_000_000_000]
    );
}

#[test]
fn rejects_invalid_export_limits_before_creating_workers() {
    let batch = BatchDelivery {
        queue_records: 8,
        batch_records: 9,
        interval: Duration::from_secs(1),
    };
    let result = Application::otlp_with_delivery(
        ApplicationConfig::new("invalid-limits"),
        DeliveryConfig {
            traces: Some(batch),
            ..DeliveryConfig::default()
        },
    );
    let Err(error) = result else {
        panic!("invalid settings started telemetry workers");
    };
    assert!(error.to_string().contains("trace batch limits"));
}

#[cfg(all(feature = "process-core", feature = "otlp-grpc-core"))]
fn read_http_request(stream: &mut std::net::TcpStream) -> (String, Vec<u8>) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        assert!(header.len() < 65536);
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        header.push(byte[0]);
    }
    let header = String::from_utf8(header).unwrap();
    let length: usize = header
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap();
    assert!(length <= 8 * 1024 * 1024);
    let mut body = vec![0; length];
    stream.read_exact(&mut body).unwrap();
    (header, body)
}

#[cfg(feature = "process-core")]
#[test]
#[ignore = "invoked in a subprocess with a controlled OTLP environment"]
fn env_export_worker() {
    let config = ApplicationConfig::new("env-export-test");
    if std::env::var_os("GOTEL_TEST_NO_EXPORT").is_some() {
        let runtime =
            process::Runtime::start_with_default_endpoint(config, "invalid-endpoint").unwrap();
        assert!(runtime.is_none());
        assert!(process::application().is_none());
        return;
    }
    let http_default = std::env::var("GOTEL_TEST_HTTP_FALLBACK");
    let grpc_default = std::env::var("GOTEL_TEST_GRPC_FALLBACK");
    let runtime = match (http_default, grpc_default) {
        (Ok(http), Ok(grpc)) => process::Runtime::start_with_transport_defaults(
            config,
            DeliveryConfig::default(),
            &http,
            &grpc,
        ),
        _ => process::Runtime::start(config),
    }
    .unwrap()
    .unwrap();
    process::Span::start("test.operation").finish("ok", None);
    process::meter("test")
        .unwrap()
        .f64_histogram("test.histogram")
        .build()
        .record(42.0, &[]);
    let logger = process::application()
        .unwrap()
        .logger_provider()
        .logger("test");
    let mut record = logger.create_log_record();
    record.set_body("test.log".into());
    logger.emit(record);
    assert!(runtime.shutdown(Duration::from_secs(10)));
}

#[cfg(feature = "process-core")]
fn env_export_child() -> std::process::Command {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    for (key, _) in std::env::vars_os() {
        let normalized = key.to_string_lossy().to_ascii_uppercase();
        if normalized.starts_with("OTEL_")
            || normalized.starts_with("GOTEL_TEST_")
            || matches!(
                normalized.as_str(),
                "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY"
            )
        {
            child.env_remove(key);
        }
    }
    child.args([
        "--exact",
        "otlp_tests::env_export_worker",
        "--ignored",
        "--nocapture",
    ]);
    child
}

#[cfg(feature = "process-core")]
#[test]
fn disabled_process_export_skips_invalid_collector_config() {
    let all_none = [
        ("OTEL_TRACES_EXPORTER", "none"),
        ("OTEL_METRICS_EXPORTER", "none"),
        ("OTEL_LOGS_EXPORTER", "none"),
    ];
    let sdk_disabled = [("OTEL_SDK_DISABLED", "true")];
    for disable in [all_none.as_slice(), sdk_disabled.as_slice()] {
        let output = env_export_child()
            .envs(disable.iter().copied())
            .env("GOTEL_TEST_NO_EXPORT", "1")
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "invalid-protocol")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(all(feature = "process-core", feature = "otlp-grpc-core"))]
#[derive(Clone, Copy)]
enum EndpointSelection {
    TransportDefaults,
    SharedGrpc,
    SharedHttp,
}

#[cfg(all(feature = "process-core", feature = "otlp-grpc-core"))]
#[tokio::test]
async fn env_selects_independent_http_json_and_grpc_pipelines() {
    verify_mixed_endpoints(EndpointSelection::TransportDefaults).await;
}

#[cfg(all(feature = "process-core", feature = "otlp-grpc-core"))]
#[tokio::test]
async fn env_endpoints_override_protocol_defaults_and_signal_overrides_shared() {
    verify_mixed_endpoints(EndpointSelection::SharedGrpc).await;
    verify_mixed_endpoints(EndpointSelection::SharedHttp).await;
}

#[cfg(all(feature = "process-core", feature = "otlp-grpc-core"))]
async fn verify_mixed_endpoints(selection: EndpointSelection) {
    use opentelemetry_proto::tonic::collector::metrics::v1::{
        metrics_service_server::{MetricsService, MetricsServiceServer},
        ExportMetricsServiceRequest, ExportMetricsServiceResponse,
    };
    use opentelemetry_proto::tonic::metrics::v1::{metric, AggregationTemporality};
    use tonic::{Request, Response, Status};

    struct Collector(tokio::sync::mpsc::UnboundedSender<ExportMetricsServiceRequest>);
    #[tonic::async_trait]
    impl MetricsService for Collector {
        async fn export(
            &self,
            request: Request<ExportMetricsServiceRequest>,
        ) -> Result<Response<ExportMetricsServiceResponse>, Status> {
            assert_eq!(request.metadata().get("x-scope").unwrap(), "generic");
            self.0.send(request.into_inner()).unwrap();
            Ok(Response::new(ExportMetricsServiceResponse::default()))
        }
    }

    let grpc = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_address = grpc.local_addr().unwrap();
    let incoming = futures::stream::unfold(grpc, |listener| async {
        let connection = listener.accept().await.map(|(stream, _)| stream);
        Some((connection, listener))
    });
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    let collector = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(
                MetricsServiceServer::new(Collector(sender))
                    .accept_compressed(tonic::codec::CompressionEncoding::Gzip),
            )
            .serve_with_incoming(incoming),
    );
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_endpoint = format!("http://{}", http.local_addr().unwrap());
    let proxy =
        matches!(selection, EndpointSelection::TransportDefaults).then(TestHttpCollector::start);
    let proxy_endpoint = proxy.as_ref().map(|proxy| proxy.endpoint.clone());
    let http_collector = tokio::task::spawn_blocking(move || {
        http.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut stream = loop {
            match http.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("HTTP collector accept: {error}"),
            }
        };
        let (header, body) = read_http_request(&mut stream);
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
        (header, body)
    });
    let worker = tokio::task::spawn_blocking(move || {
        let mut child = env_export_child();
        child
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")
            .env("OTEL_EXPORTER_OTLP_INSECURE", "false")
            .env("OTEL_EXPORTER_OTLP_HEADERS", "x-scope=generic")
            .env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/json")
            .env("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-scope=traces")
            .env("OTEL_LOGS_EXPORTER", "none")
            .env("OTEL_EXPORTER_OTLP_METRICS_INSECURE", "true")
            .env("OTEL_EXPORTER_OTLP_METRICS_COMPRESSION", "gzip")
            .env("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE", "delta")
            .env(
                "OTEL_EXPORTER_OTLP_METRICS_DEFAULT_HISTOGRAM_AGGREGATION",
                "base2_exponential_bucket_histogram",
            )
            .env("OTEL_EXPORTER_OTLP_TIMEOUT", "2000")
            .env("NO_PROXY", "127.0.0.1");
        child
            .env("GOTEL_TEST_HTTP_FALLBACK", "invalid-http-default")
            .env("GOTEL_TEST_GRPC_FALLBACK", "invalid-grpc-default");
        match selection {
            EndpointSelection::TransportDefaults => {
                child
                    .env("GOTEL_TEST_HTTP_FALLBACK", &http_endpoint)
                    .env("GOTEL_TEST_GRPC_FALLBACK", grpc_address.to_string())
                    .env("OTEL_LOGS_EXPORTER", "otlp")
                    .env("OTEL_EXPORTER_OTLP_LOGS_PROTOCOL", "http/protobuf")
                    .env(
                        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
                        "http://otel.example.invalid/remote-logs",
                    )
                    .env("HTTP_PROXY", proxy_endpoint.as_deref().unwrap())
                    .env_remove("NO_PROXY");
            }
            EndpointSelection::SharedGrpc => {
                child
                    .env("OTEL_EXPORTER_OTLP_ENDPOINT", grpc_address.to_string())
                    .env(
                        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                        format!("{http_endpoint}/custom-traces"),
                    );
            }
            EndpointSelection::SharedHttp => {
                child
                    .env("OTEL_EXPORTER_OTLP_ENDPOINT", &http_endpoint)
                    .env(
                        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
                        grpc_address.to_string(),
                    );
            }
        }
        child.output().unwrap()
    });
    let output = worker.await.unwrap();
    assert!(
        output.status.success(),
        "worker stdout: {}\nworker stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let (headers, body) = http_collector.await.unwrap();
    let headers = headers.to_ascii_lowercase();
    let expected_path = match selection {
        EndpointSelection::SharedGrpc => "/custom-traces",
        _ => "/v1/traces",
    };
    assert!(headers.starts_with(&format!("post {expected_path} http/1.1")));
    assert!(headers.contains("\r\ncontent-type: application/json"));
    assert!(headers.contains("\r\nx-scope: traces\r\n"));
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        body["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["name"],
        "test.operation"
    );

    let request = received.try_recv().unwrap();
    let metric = &request.resource_metrics[0].scope_metrics[0].metrics[0];
    assert_eq!(metric.name, "test.histogram");
    let Some(metric::Data::ExponentialHistogram(histogram)) = &metric.data else {
        panic!("expected exponential histogram, got {:?}", metric.data);
    };
    assert_eq!(
        histogram.aggregation_temporality,
        AggregationTemporality::Delta as i32
    );
    assert_eq!(histogram.data_points[0].count, 1);
    if let Some(proxy) = proxy {
        let requests = proxy.stop();
        assert!(requests
            .iter()
            .any(|(path, _)| path == "http://otel.example.invalid/remote-logs"));
    }
    collector.abort();
}
#[cfg(all(feature = "process-core", feature = "otlp-grpc-core"))]
#[tokio::test]
#[allow(deprecated)]
async fn otlp_tls_exports_http_and_grpc_with_custom_ca() {
    use opentelemetry_proto::tonic::collector::metrics::v1::{
        metrics_service_server::{MetricsService, MetricsServiceServer},
        ExportMetricsServiceRequest, ExportMetricsServiceResponse,
    };
    use tonic::{Request, Response, Status};

    struct Collector(tokio::sync::mpsc::UnboundedSender<()>);
    #[tonic::async_trait]
    impl MetricsService for Collector {
        async fn export(
            &self,
            _: Request<ExportMetricsServiceRequest>,
        ) -> Result<Response<ExportMetricsServiceResponse>, Status> {
            self.0.send(()).unwrap();
            Ok(Response::new(ExportMetricsServiceResponse::default()))
        }
    }
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let pem = cert.pem();
    let key = signing_key.serialize_pem();
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &pem).unwrap();
    // Tonic's test server uses rustls's process default. With both crypto
    // features enabled rustls cannot infer which provider to use.
    #[cfg(feature = "tls-aws-lc")]
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    #[cfg(not(feature = "tls-aws-lc"))]
    let provider = rustls::crypto::ring::default_provider();
    let _ = provider.clone().install_default();
    let grpc = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_address = grpc.local_addr().unwrap();
    let incoming = futures::stream::unfold(grpc, |listener| async {
        Some((listener.accept().await.map(|(stream, _)| stream), listener))
    });
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    let collector = tokio::spawn(
        tonic::transport::Server::builder()
            .tls_config(
                tonic::transport::ServerTlsConfig::new()
                    .identity(tonic::transport::Identity::from_pem(&pem, &key)),
            )
            .unwrap()
            .add_service(MetricsServiceServer::new(Collector(sender)))
            .serve_with_incoming(incoming),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_address = listener.local_addr().unwrap();
    let cert_der = cert.der().clone();
    let key_der = rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der());
    let server = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der.into())
        .unwrap();
    let http = tokio::task::spawn_blocking(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut tls = rustls::StreamOwned::new(
            rustls::ServerConnection::new(std::sync::Arc::new(server)).unwrap(),
            stream,
        );
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            tls.read_exact(&mut byte).unwrap();
            header.push(byte[0]);
        }
        let header = String::from_utf8(header).unwrap();
        let length = header
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap();
        let mut body = vec![0; length];
        tls.read_exact(&mut body).unwrap();
        tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        header
    });
    let worker = tokio::task::spawn_blocking(move || {
        env_export_child()
            .env("OTEL_EXPORTER_OTLP_CERTIFICATE", ca)
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")
            .env(
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                format!("https://localhost:{}", grpc_address.port()),
            )
            .env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/protobuf")
            .env(
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                format!("https://localhost:{}/v1/traces", http_address.port()),
            )
            .env("OTEL_LOGS_EXPORTER", "none")
            .env("NO_PROXY", "localhost")
            .output()
            .unwrap()
    });
    let output = worker.await.unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(http.await.unwrap().starts_with("POST /v1/traces "));
    assert!(received.try_recv().is_ok(), "no gRPC export received");
    collector.abort();
}
