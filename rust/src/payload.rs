use async_trait::async_trait;
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::{ExportLogsPartialSuccess, ExportLogsServiceRequest, ExportLogsServiceResponse},
        metrics::v1::{
            ExportMetricsPartialSuccess, ExportMetricsServiceRequest, ExportMetricsServiceResponse,
        },
        trace::v1::{
            ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
        },
    },
    logs::v1::{ResourceLogs, ScopeLogs},
    metrics::v1::{metric::Data, Metric, ResourceMetrics, ScopeMetrics},
    trace::v1::{ResourceSpans, ScopeSpans},
};
use prost::Message;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

/// Counts from Gotel's OTLP/HTTP byte limiter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PayloadStats {
    /// Requests that exceeded the threshold and entered the splitter.
    pub split_requests: u64,
    /// Individual records too big to send, including their resource and scope.
    pub oversized_records: u64,
    /// Requests whose encoding cannot be handled under the configured limit.
    pub unsupported_requests: u64,
    /// Successful split responses that were not valid OTLP protobuf replies.
    pub invalid_responses: u64,
    /// Split requests that stopped after at least one part reached the collector.
    pub interrupted_requests: u64,
}

#[derive(Debug, Default)]
pub(crate) struct PayloadCounters {
    split_requests: AtomicU64,
    oversized_records: AtomicU64,
    unsupported_requests: AtomicU64,
    invalid_responses: AtomicU64,
    interrupted_requests: AtomicU64,
}

impl PayloadCounters {
    pub(crate) fn snapshot(&self) -> PayloadStats {
        PayloadStats {
            split_requests: self.split_requests.load(Ordering::Relaxed),
            oversized_records: self.oversized_records.load(Ordering::Relaxed),
            unsupported_requests: self.unsupported_requests.load(Ordering::Relaxed),
            invalid_responses: self.invalid_responses.load(Ordering::Relaxed),
            interrupted_requests: self.interrupted_requests.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Signal {
    Traces,
    Logs,
    Metrics,
}

#[derive(Debug)]
pub(crate) struct PayloadClient<C> {
    pub(crate) inner: C,
    pub(crate) signal: Signal,
    pub(crate) max_bytes: Option<usize>,
    pub(crate) counters: Arc<PayloadCounters>,
}

#[async_trait]
impl<C: HttpClient> HttpClient for PayloadClient<C> {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let Some(max_bytes) = self.max_bytes else {
            return self.inner.send_bytes(request).await;
        };
        // A compressed body can be smaller than the limit even when its
        // uncompressed protobuf is too large. Reject it before the length
        // fast path so the configured uncompressed limit cannot be bypassed.
        if request
            .headers()
            .get_all("content-encoding")
            .iter()
            .any(|encoding| !encoding.as_bytes().eq_ignore_ascii_case(b"identity"))
        {
            self.counters
                .unsupported_requests
                .fetch_add(1, Ordering::Relaxed);
            return Err("OTLP request byte limit requires uncompressed protobuf".into());
        }
        if request.body().len() <= max_bytes {
            return self.inner.send_bytes(request).await;
        }
        if request
            .headers()
            .get_all("content-type")
            .iter()
            .any(|header| header != "application/x-protobuf")
        {
            self.counters
                .unsupported_requests
                .fetch_add(1, Ordering::Relaxed);
            return Err("over-limit OTLP payload must be uncompressed protobuf to split".into());
        }

        match self.signal {
            Signal::Traces => {
                self.send_split::<ExportTraceServiceRequest>(request, max_bytes)
                    .await
            }
            Signal::Logs => {
                self.send_split::<ExportLogsServiceRequest>(request, max_bytes)
                    .await
            }
            Signal::Metrics => {
                self.send_split::<ExportMetricsServiceRequest>(request, max_bytes)
                    .await
            }
        }
    }
}

impl<C: HttpClient> PayloadClient<C> {
    async fn send_split<T: Split + Send>(
        &self,
        mut request: Request<Bytes>,
        max_bytes: usize,
    ) -> Result<Response<Bytes>, HttpError> {
        let original = match T::decode(std::mem::take(request.body_mut())) {
            Ok(decoded) => decoded,
            Err(error) => {
                self.counters
                    .unsupported_requests
                    .fetch_add(1, Ordering::Relaxed);
                return Err(error.into());
            }
        };
        self.counters.split_requests.fetch_add(1, Ordering::Relaxed);
        request.headers_mut().remove("content-length");
        let mut pending = vec![original];
        let mut response = None;
        let mut combined = T::Reply::default();
        let mut invalid_reply = false;
        let mut dropped = false;
        while let Some(mut batch) = pending.pop() {
            if batch.encoded_len() > max_bytes {
                if let Some(tail) = batch.split_off() {
                    pending.push(tail);
                    pending.push(batch);
                } else {
                    self.counters
                        .oversized_records
                        .fetch_add(1, Ordering::Relaxed);
                    combined.add_oversized();
                    dropped = true;
                }
                continue;
            }
            let mut part = request.clone();
            *part.body_mut() = Bytes::from(batch.encode_to_vec());
            let sent = self.inner.send_bytes(part).await;
            match sent {
                Ok(received) if received.status().is_success() => {
                    match T::Reply::decode(received.body().clone()) {
                        Ok(reply) if reply.valid() => combined.accumulate(reply),
                        _ => {
                            self.counters
                                .invalid_responses
                                .fetch_add(1, Ordering::Relaxed);
                            invalid_reply = true;
                        }
                    }
                    if response.is_none() {
                        response = Some(received);
                    }
                }
                _ if response.is_some() => {
                    // The SDK retries from the original encoded body. Once
                    // a prefix was accepted, retrying the same batch would
                    // send those records again.
                    self.counters
                        .interrupted_requests
                        .fetch_add(1, Ordering::Relaxed);
                    return Ok(Response::builder().status(422).body(Bytes::new())?);
                }
                failure => return failure,
            }
        }
        if invalid_reply {
            // Parts may already have been accepted. Do not cause the SDK to
            // retry the original batch and duplicate them; report a permanent
            // export failure instead of disguising a malformed reply as 200.
            return Ok(Response::builder().status(422).body(Bytes::new())?);
        }
        let mut response = match response {
            Some(response) => response,
            // Retrying an individually oversized record cannot make it fit.
            // Return OTLP partial success so the SDK reports the rejection
            // without resending an impossible payload indefinitely.
            None if dropped => Response::builder()
                .status(200)
                .header("content-type", "application/x-protobuf")
                .body(Bytes::new())?,
            None => return Err("split OTLP request produced no records".into()),
        };
        *response.body_mut() = Bytes::from(combined.encode_to_vec());
        response.headers_mut().remove("content-length");
        Ok(response)
    }
}

trait Reply: Message + Default {
    fn valid(&self) -> bool;
    fn accumulate(&mut self, next: Self);
    fn add_oversized(&mut self);
}

// Preserve a bounded diagnostic while summing every rejected count. OTLP
// treats a zero count with a message as a warning, so retain that too.
fn bounded_diagnostic(message: String) -> String {
    const MAX_BYTES: usize = 1024;
    if message.len() <= MAX_BYTES {
        return message;
    }
    let mut end = MAX_BYTES;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_owned()
}

macro_rules! combine_reply {
    ($response:ty, $partial:ty, $count:ident) => {
        impl Reply for $response {
            fn valid(&self) -> bool {
                self.partial_success
                    .as_ref()
                    .is_none_or(|partial| partial.$count >= 0)
            }
            fn add_oversized(&mut self) {
                let partial = self.partial_success.get_or_insert_with(<$partial>::default);
                partial.$count = partial.$count.saturating_add(1);
                if partial.error_message.is_empty() {
                    partial.error_message = "record exceeded the OTLP request byte limit".into();
                }
            }
            fn accumulate(&mut self, next: Self) {
                if let Some(mut next) = next.partial_success {
                    if let Some(current) = &mut self.partial_success {
                        current.$count = current.$count.saturating_add(next.$count);
                        if current.error_message.is_empty() {
                            current.error_message = bounded_diagnostic(next.error_message);
                        }
                    } else {
                        next.error_message = bounded_diagnostic(next.error_message);
                        self.partial_success = Some(next);
                    }
                }
            }
        }
    };
}
combine_reply!(
    ExportTraceServiceResponse,
    ExportTracePartialSuccess,
    rejected_spans
);
combine_reply!(
    ExportLogsServiceResponse,
    ExportLogsPartialSuccess,
    rejected_log_records
);
combine_reply!(
    ExportMetricsServiceResponse,
    ExportMetricsPartialSuccess,
    rejected_data_points
);

trait Split: Message + Default {
    type Reply: Reply;
    fn split_off(&mut self) -> Option<Self>;
}

fn second_half<T>(items: &mut Vec<T>) -> Option<Vec<T>> {
    (items.len() > 1).then(|| items.split_off(items.len() / 2))
}

// Divide at the resource or scope boundary when possible. When splitting within
// a scope, repeat its metadata so collectors interpret each record identically.
macro_rules! split_request {
    ($request:ty, $reply:ty, $resources:ident, $resource:ident, $scopes:ident,
     $scope:ident, $records:ident, $split_record:expr) => {
        impl Split for $request {
            type Reply = $reply;
            fn split_off(&mut self) -> Option<Self> {
                if let Some(tail) = second_half(&mut self.$resources) {
                    return Some(Self { $resources: tail });
                }
                let resource = self.$resources.first_mut()?;
                let scopes = if let Some(tail) = second_half(&mut resource.$scopes) {
                    tail
                } else {
                    let scope = resource.$scopes.first_mut()?;
                    let records = if let Some(tail) = second_half(&mut scope.$records) {
                        tail
                    } else {
                        vec![($split_record)(scope.$records.first_mut()?)?]
                    };
                    vec![$scope {
                        scope: scope.scope.clone(),
                        schema_url: scope.schema_url.clone(),
                        $records: records,
                    }]
                };
                Some(Self {
                    $resources: vec![$resource {
                        resource: resource.resource.clone(),
                        schema_url: resource.schema_url.clone(),
                        $scopes: scopes,
                    }],
                })
            }
        }
    };
}

split_request!(
    ExportTraceServiceRequest,
    ExportTraceServiceResponse,
    resource_spans,
    ResourceSpans,
    scope_spans,
    ScopeSpans,
    spans,
    |_: &mut opentelemetry_proto::tonic::trace::v1::Span| None
);
split_request!(
    ExportLogsServiceRequest,
    ExportLogsServiceResponse,
    resource_logs,
    ResourceLogs,
    scope_logs,
    ScopeLogs,
    log_records,
    |_: &mut opentelemetry_proto::tonic::logs::v1::LogRecord| None
);
split_request!(
    ExportMetricsServiceRequest,
    ExportMetricsServiceResponse,
    resource_metrics,
    ResourceMetrics,
    scope_metrics,
    ScopeMetrics,
    metrics,
    split_metric
);

fn split_metric(metric: &mut Metric) -> Option<Metric> {
    macro_rules! split_points {
        ($series:expr, $variant:ident) => {{
            let tail = second_half(&mut $series.data_points)?;
            // Keep aggregation settings with the moved data points.
            let points = std::mem::take(&mut $series.data_points);
            let mut other = $series.clone();
            $series.data_points = points;
            other.data_points = tail;
            Data::$variant(other)
        }};
    }

    let data = match metric.data.as_mut()? {
        Data::Gauge(series) => split_points!(series, Gauge),
        Data::Sum(series) => split_points!(series, Sum),
        Data::Histogram(series) => split_points!(series, Histogram),
        Data::ExponentialHistogram(series) => split_points!(series, ExponentialHistogram),
        Data::Summary(series) => split_points!(series, Summary),
    };
    Some(Metric {
        name: metric.name.clone(),
        description: metric.description.clone(),
        unit: metric.unit.clone(),
        metadata: metric.metadata.clone(),
        data: Some(data),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::{
        common::v1::{any_value::Value, AnyValue, InstrumentationScope},
        logs::v1::LogRecord,
        metrics::v1::{AggregationTemporality, NumberDataPoint, Sum},
        resource::v1::Resource,
    };
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct RecordingClient {
        requests: Mutex<Vec<Request<Bytes>>>,
        fail_part: Option<usize>,
    }

    #[async_trait]
    impl HttpClient for RecordingClient {
        async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request);
            let status = if self.fail_part == Some(requests.len()) {
                503
            } else {
                200
            };
            // An empty protobuf response represents full success.
            Ok(Response::builder().status(status).body(Bytes::new())?)
        }
    }

    fn log_request(sizes: &[usize]) -> ExportLogsServiceRequest {
        ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    dropped_attributes_count: 2,
                    ..Resource::default()
                }),
                schema_url: "resource-schema".into(),
                scope_logs: vec![ScopeLogs {
                    scope: Some(InstrumentationScope {
                        name: "test".into(),
                        ..InstrumentationScope::default()
                    }),
                    schema_url: "scope-schema".into(),
                    log_records: sizes
                        .iter()
                        .enumerate()
                        .map(|(id, size)| LogRecord {
                            time_unix_nano: id as u64 + 1,
                            body: Some(AnyValue {
                                value: Some(Value::StringValue("x".repeat(*size))),
                            }),
                            ..LogRecord::default()
                        })
                        .collect(),
                }],
            }],
        }
    }

    fn request(payload: ExportLogsServiceRequest) -> Request<Bytes> {
        Request::builder()
            .method("POST")
            .uri("http://localhost:4318/prefix/events")
            .header("content-type", "application/x-protobuf")
            .header("content-length", payload.encoded_len())
            .header("x-test", "preserved")
            .body(payload.encode_to_vec().into())
            .unwrap()
    }

    fn client(max_bytes: usize, fail_part: Option<usize>) -> PayloadClient<RecordingClient> {
        PayloadClient {
            inner: RecordingClient {
                requests: Mutex::default(),
                fail_part,
            },
            signal: Signal::Logs,
            max_bytes: Some(max_bytes),
            counters: Arc::new(PayloadCounters::default()),
        }
    }

    #[test]
    fn splits_to_byte_limit_without_losing_small_records_or_metadata() {
        let max_bytes = log_request(&[160]).encoded_len();
        let client = client(max_bytes, None);
        let original = log_request(&[140, 8024, 160, 60]);
        let response =
            futures::executor::block_on(client.send_bytes(request(original.clone()))).unwrap();
        assert!(response.status().is_success());

        let requests = client.inner.requests.lock().unwrap();
        let mut records = Vec::new();
        for request in requests.iter() {
            assert!(request.body().len() <= max_bytes);
            assert!(!request.headers().contains_key("content-length"));
            assert_eq!(request.headers()["x-test"], "preserved");
            assert_eq!(request.uri().path(), "/prefix/events");
            let batch = ExportLogsServiceRequest::decode(request.body().clone()).unwrap();
            let resource = &batch.resource_logs[0];
            assert_eq!(resource.resource, original.resource_logs[0].resource);
            assert_eq!(resource.schema_url, "resource-schema");
            let scope = &resource.scope_logs[0];
            assert_eq!(scope.scope, original.resource_logs[0].scope_logs[0].scope);
            assert_eq!(scope.schema_url, "scope-schema");
            records.extend(scope.log_records.iter().map(|record| record.time_unix_nano));
        }
        assert_eq!(records, [1, 3, 4]);
        assert_eq!(
            client.counters.snapshot(),
            PayloadStats {
                split_requests: 1,
                oversized_records: 1,
                ..PayloadStats::default()
            }
        );
    }

    #[test]
    fn only_retries_before_any_part_reaches_the_collector() {
        let source = log_request(&[160, 160, 160]);
        let max_bytes = log_request(&[160]).encoded_len();
        let first_fails = client(max_bytes, Some(1));
        let response =
            futures::executor::block_on(first_fails.send_bytes(request(source.clone()))).unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(first_fails.inner.requests.lock().unwrap().len(), 1);
        assert_eq!(first_fails.counters.snapshot().interrupted_requests, 0);

        let second_fails = client(max_bytes, Some(2));
        let response =
            futures::executor::block_on(second_fails.send_bytes(request(source))).unwrap();
        assert_eq!(response.status(), 422);
        assert_eq!(second_fails.inner.requests.lock().unwrap().len(), 2);
        assert_eq!(second_fails.counters.snapshot().interrupted_requests, 1);
    }

    #[test]
    fn leaves_small_payloads_untouched_and_rejects_compressed_payloads() {
        let small = log_request(&[160]);
        let size = small.encoded_len();
        let client = client(size, None);
        let original = request(small);
        let result = futures::executor::block_on(client.send_bytes(original.clone())).unwrap();
        assert!(result.status().is_success());
        let mut compressed_small = request(log_request(&[1]));
        compressed_small
            .headers_mut()
            .insert("content-encoding", "gzip".parse().unwrap());
        assert!(futures::executor::block_on(client.send_bytes(compressed_small)).is_err());
        let mut repeated = request(log_request(&[1]));
        repeated
            .headers_mut()
            .append("content-encoding", "identity".parse().unwrap());
        repeated
            .headers_mut()
            .append("content-encoding", "gzip".parse().unwrap());
        assert!(futures::executor::block_on(client.send_bytes(repeated)).is_err());
        let mut large = request(log_request(&[size * 8]));
        large
            .headers_mut()
            .insert("content-encoding", "gzip".parse().unwrap());
        assert!(futures::executor::block_on(client.send_bytes(large)).is_err());
        let mut mixed_type = request(log_request(&[size * 8]));
        mixed_type
            .headers_mut()
            .append("content-type", "application/json".parse().unwrap());
        assert!(futures::executor::block_on(client.send_bytes(mixed_type)).is_err());
        assert_eq!(
            client.inner.requests.lock().unwrap()[0].body(),
            original.body()
        );
        assert_eq!(client.counters.snapshot().unsupported_requests, 4);
    }

    #[test]
    fn reports_oversized_records_without_retrying_them() {
        let source = log_request(&[4096]);
        let client = client(128, None);
        let response = futures::executor::block_on(client.send_bytes(request(source))).unwrap();
        assert_eq!(response.status(), 200);
        let body = ExportLogsServiceResponse::decode(response.body().clone()).unwrap();
        let partial = body.partial_success.unwrap();
        assert_eq!(partial.rejected_log_records, 1);
        assert!(partial.error_message.contains("byte limit"));
        assert_eq!(client.counters.snapshot().oversized_records, 1);
        assert!(client.inner.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn malformed_successful_split_reply_is_reported_without_retry() {
        #[derive(Debug, Default)]
        struct MalformedClient(std::sync::atomic::AtomicU64);
        #[async_trait]
        impl HttpClient for MalformedClient {
            async fn send_bytes(&self, _: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(Response::builder()
                    .status(200)
                    .body(Bytes::from_static(b"not protobuf"))?)
            }
        }
        let client = PayloadClient {
            inner: MalformedClient::default(),
            signal: Signal::Logs,
            max_bytes: Some(log_request(&[160]).encoded_len()),
            counters: Arc::new(PayloadCounters::default()),
        };
        let response =
            futures::executor::block_on(client.send_bytes(request(log_request(&[160, 160]))))
                .unwrap();
        assert_eq!(response.status(), 422);
        assert_eq!(client.inner.0.load(Ordering::Relaxed), 2);
        assert_eq!(client.counters.snapshot().invalid_responses, 2);
    }

    #[test]
    fn negative_split_rejection_cannot_cancel_valid_rejections() {
        #[derive(Debug, Default)]
        struct InvalidCountClient(std::sync::atomic::AtomicU64);
        #[async_trait]
        impl HttpClient for InvalidCountClient {
            async fn send_bytes(&self, _: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
                let index = self.0.fetch_add(1, Ordering::Relaxed);
                let body = ExportLogsServiceResponse {
                    partial_success: Some(ExportLogsPartialSuccess {
                        rejected_log_records: if index == 0 { 1 } else { -1 },
                        error_message: String::new(),
                    }),
                }
                .encode_to_vec();
                Ok(Response::builder().status(200).body(body.into())?)
            }
        }
        let client = PayloadClient {
            inner: InvalidCountClient::default(),
            signal: Signal::Logs,
            max_bytes: Some(log_request(&[160]).encoded_len()),
            counters: Arc::new(PayloadCounters::default()),
        };
        let response =
            futures::executor::block_on(client.send_bytes(request(log_request(&[160, 160]))))
                .unwrap();
        assert_eq!(response.status(), 422);
        assert_eq!(client.counters.snapshot().invalid_responses, 1);
        assert_eq!(client.inner.0.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn split_transport_combines_collector_partial_successes() {
        #[derive(Debug, Default)]
        struct PartialClient(std::sync::atomic::AtomicU64);
        #[async_trait]
        impl HttpClient for PartialClient {
            async fn send_bytes(&self, _: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
                let index = self.0.fetch_add(1, Ordering::Relaxed) + 1;
                let body = ExportLogsServiceResponse {
                    partial_success: Some(ExportLogsPartialSuccess {
                        rejected_log_records: index as i64,
                        error_message: format!("part {index}"),
                    }),
                }
                .encode_to_vec();
                Ok(Response::builder()
                    .status(200)
                    .header("content-length", body.len())
                    .body(body.into())?)
            }
        }
        let client = PayloadClient {
            inner: PartialClient::default(),
            signal: Signal::Logs,
            max_bytes: Some(log_request(&[160]).encoded_len()),
            counters: Arc::new(PayloadCounters::default()),
        };
        let response =
            futures::executor::block_on(client.send_bytes(request(log_request(&[160, 160]))))
                .unwrap();
        assert!(response.headers().get("content-length").is_none());
        let partial = ExportLogsServiceResponse::decode(response.body().clone())
            .unwrap()
            .partial_success
            .unwrap();
        assert_eq!(partial.rejected_log_records, 3);
        assert_eq!(partial.error_message, "part 1");
        assert_eq!(client.inner.0.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn negative_rejection_counts_are_invalid_for_all_signals() {
        let logs = ExportLogsServiceResponse {
            partial_success: Some(ExportLogsPartialSuccess {
                rejected_log_records: -1,
                error_message: String::new(),
            }),
        };
        let traces = ExportTraceServiceResponse {
            partial_success: Some(ExportTracePartialSuccess {
                rejected_spans: -1,
                error_message: String::new(),
            }),
        };
        let metrics = ExportMetricsServiceResponse {
            partial_success: Some(ExportMetricsPartialSuccess {
                rejected_data_points: -1,
                error_message: String::new(),
            }),
        };
        assert!(!logs.valid());
        assert!(!traces.valid());
        assert!(!metrics.valid());
        assert!(ExportLogsServiceResponse::default().valid());
    }

    #[test]
    fn combined_diagnostics_are_bounded_on_utf8_boundaries() {
        let message = format!("{}é{}", "a".repeat(1023), "b".repeat(100));
        for first_empty in [false, true] {
            let mut reply = ExportLogsServiceResponse::default();
            if first_empty {
                reply.accumulate(ExportLogsServiceResponse {
                    partial_success: Some(ExportLogsPartialSuccess {
                        rejected_log_records: 1,
                        error_message: String::new(),
                    }),
                });
            }
            reply.accumulate(ExportLogsServiceResponse {
                partial_success: Some(ExportLogsPartialSuccess {
                    rejected_log_records: 2,
                    error_message: message.clone(),
                }),
            });
            let partial = reply.partial_success.unwrap();
            assert_eq!(partial.error_message, "a".repeat(1023));
            assert_eq!(
                partial.rejected_log_records,
                if first_empty { 3 } else { 2 }
            );
        }
    }

    #[test]
    fn combines_rejections_and_warnings_from_every_split_response() {
        use opentelemetry_proto::tonic::collector::{
            logs::v1::ExportLogsPartialSuccess, metrics::v1::ExportMetricsPartialSuccess,
            trace::v1::ExportTracePartialSuccess,
        };
        let mut logs = ExportLogsServiceResponse::default();
        logs.accumulate(ExportLogsServiceResponse {
            partial_success: Some(ExportLogsPartialSuccess {
                rejected_log_records: 2,
                error_message: "first".into(),
            }),
        });
        logs.accumulate(ExportLogsServiceResponse {
            partial_success: Some(ExportLogsPartialSuccess {
                rejected_log_records: 3,
                error_message: "second".into(),
            }),
        });
        let logs = ExportLogsServiceResponse::decode(logs.encode_to_vec().as_slice()).unwrap();
        let partial = logs.partial_success.unwrap();
        assert_eq!(partial.rejected_log_records, 5);
        assert_eq!(partial.error_message, "first");

        let mut traces = ExportTraceServiceResponse::default();
        traces.accumulate(ExportTraceServiceResponse {
            partial_success: Some(ExportTracePartialSuccess {
                rejected_spans: 0,
                error_message: "warning".into(),
            }),
        });
        assert_eq!(traces.partial_success.unwrap().error_message, "warning");

        let mut metrics = ExportMetricsServiceResponse::default();
        metrics.accumulate(ExportMetricsServiceResponse {
            partial_success: Some(ExportMetricsPartialSuccess {
                rejected_data_points: i64::MAX,
                error_message: String::new(),
            }),
        });
        metrics.accumulate(ExportMetricsServiceResponse {
            partial_success: Some(ExportMetricsPartialSuccess {
                rejected_data_points: 1,
                error_message: "full".into(),
            }),
        });
        let partial = metrics.partial_success.unwrap();
        assert_eq!(partial.rejected_data_points, i64::MAX);
        assert_eq!(partial.error_message, "full");
    }

    #[test]
    fn splitting_metric_points_preserves_temporality_and_order() {
        let mut metric = Metric {
            name: "completed".into(),
            data: Some(Data::Sum(Sum {
                aggregation_temporality: AggregationTemporality::Delta as i32,
                is_monotonic: true,
                data_points: (1..=3)
                    .map(|time_unix_nano| NumberDataPoint {
                        time_unix_nano,
                        ..NumberDataPoint::default()
                    })
                    .collect(),
            })),
            ..Metric::default()
        };
        let split = split_metric(&mut metric).unwrap();
        assert_eq!(split.name, metric.name);
        for (metric, expected_times) in [(metric, &[1][..]), (split, &[2, 3][..])] {
            let Some(Data::Sum(sum)) = metric.data else {
                panic!("sum aggregation changed")
            };
            assert_eq!(
                sum.aggregation_temporality,
                AggregationTemporality::Delta as i32
            );
            assert!(sum.is_monotonic);
            assert_eq!(
                sum.data_points
                    .iter()
                    .map(|point| point.time_unix_nano)
                    .collect::<Vec<_>>(),
                expected_times
            );
        }
    }
}
