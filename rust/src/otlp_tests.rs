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
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[test]
fn exports_all_signals_to_prefixed_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let received = Arc::new(Mutex::new(Vec::new()));
    let stopped = done.clone();
    let requests = received.clone();
    let collector = std::thread::spawn(move || {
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
            let (header, body) = read_http_request(&mut stream);
            let path = header
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            requests.lock().unwrap().push((path.to_owned(), body));
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        }
    });
    let mut config = ApplicationConfig::new("rust-export-test");
    config.endpoint = Some(format!("http://{address}/collector"));
    config.bypass_proxy = true;
    let app = Application::otlp(config).unwrap();
    let db = app
        .database("storage.sqlite", sequel::Dialect::Sqlite, "test")
        .unwrap();
    db.query(
        &Context::new(),
        Query::new("Read", "SELECT 'PRIVATE_LITERAL'"),
        || Ok::<_, ()>(()),
    )
    .unwrap();
    app.meter_provider()
        .meter("test")
        .u64_counter("test.counter")
        .build()
        .add(1, &[]);
    let logger = app.logger_provider().logger("test");
    let mut record = logger.create_log_record();
    record.set_body("safe structured log".into());
    logger.emit(record);
    app.force_flush().unwrap();
    app.shutdown().unwrap();
    done.store(true, Ordering::Relaxed);
    collector.join().unwrap();
    let requests = received.lock().unwrap();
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
    assert_eq!(spans[0].name, "storage.sqlite.Read");
    assert!(spans[0].attributes.iter().any(|a| a.key == "db.query.text"));
    assert!(spans[0]
        .attributes
        .iter()
        .any(|a| a.key == "db.query.diagnostics"));
    assert!(!format!("{traces:?}").contains("PRIVATE_LITERAL"));
    let metrics = ExportMetricsServiceRequest::decode(body("metrics")).unwrap();
    assert!(metrics
        .resource_metrics
        .iter()
        .flat_map(|r| &r.scope_metrics)
        .flat_map(|s| &s.metrics)
        .any(|m| m.name == "gotel.db.query.count"));
    let logs = ExportLogsServiceRequest::decode(body("logs")).unwrap();
    assert_eq!(logs.resource_logs[0].scope_logs[0].log_records.len(), 1);
}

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

#[cfg(feature = "process")]
#[test]
#[ignore = "invoked in a subprocess with a controlled OTLP environment"]
fn env_export_worker() {
    let config = ApplicationConfig::new("env-export-test");
    let runtime = match std::env::var("GOTEL_TEST_DEFAULT_ENDPOINT") {
        Ok(endpoint) => process::Runtime::start_with_default_endpoint(config, &endpoint),
        Err(_) => process::Runtime::start(config),
    }
    .unwrap()
    .unwrap();
    process::Span::start("test.operation").finish("ok", None);
    process::meter("test")
        .unwrap()
        .f64_histogram("test.histogram")
        .build()
        .record(42.0, &[]);
    assert!(runtime.shutdown(Duration::from_secs(10)));
}

#[cfg(feature = "process")]
#[tokio::test]
async fn env_selects_independent_http_json_and_grpc_pipelines() {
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
    let http_endpoint = format!("http://{}/custom-traces", http.local_addr().unwrap());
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
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("OTEL_")
            {
                child.env_remove(key);
            }
        }
        child
            .args([
                "--exact",
                "otlp_tests::env_export_worker",
                "--ignored",
                "--nocapture",
            ])
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")
            .env("OTEL_EXPORTER_OTLP_INSECURE", "false")
            .env("OTEL_EXPORTER_OTLP_HEADERS", "x-scope=generic")
            .env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", http_endpoint)
            .env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/json")
            .env("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-scope=traces")
            .env("GOTEL_TEST_DEFAULT_ENDPOINT", grpc_address.to_string())
            .env("OTEL_LOGS_EXPORTER", "none")
            .env("OTEL_EXPORTER_OTLP_METRICS_INSECURE", "true")
            .env("OTEL_EXPORTER_OTLP_METRICS_COMPRESSION", "gzip")
            .env("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE", "delta")
            .env(
                "OTEL_EXPORTER_OTLP_METRICS_DEFAULT_HISTOGRAM_AGGREGATION",
                "base2_exponential_bucket_histogram",
            )
            .env("OTEL_EXPORTER_OTLP_TIMEOUT", "2000")
            .env("NO_PROXY", "127.0.0.1")
            .output()
            .unwrap()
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
    assert!(headers.starts_with("post /custom-traces http/1.1"));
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
    collector.abort();
}
