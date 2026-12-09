//! Synchronous HTTP instrumentation for ureq 3 with explicit W3C propagation.
use super::observer::Observer;
use crate::{Application, NamingError, Outcome};
use opentelemetry::{
    propagation::{Injector, TextMapPropagator},
    trace::{SpanKind, TraceContextExt},
    Context, KeyValue,
};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use ureq::{http::StatusCode, RequestBuilder};

/// Populate W3C trace headers. Use an agent with redirects disabled unless the
/// caller has ensured that the receiving origin may see this context.
pub fn inject<B>(request: RequestBuilder<B>, parent: &Context) -> RequestBuilder<B> {
    struct Request<'a>(&'a mut ureq::http::HeaderMap);
    impl Injector for Request<'_> {
        fn set(&mut self, key: &str, value: String) {
            let name = ureq::http::HeaderName::from_bytes(key.as_bytes());
            let value = ureq::http::HeaderValue::try_from(value);
            if let (Ok(name), Ok(value)) = (name, value) {
                self.0.insert(name, value);
            }
        }
    }
    let mut request = request;
    if let Some(headers) = request.headers_mut() {
        TraceContextPropagator::new().inject_context(parent, &mut Request(headers));
    }
    request
}

/// Records client spans and latency for a caller-owned ureq agent.
#[derive(Clone)]
pub struct Tracer(Observer);

impl Tracer {
    /// Construct an observer with the application-owned SDK providers.
    pub fn new(app: &Application) -> Result<Self, NamingError> {
        Observer::new(
            app,
            "http.client",
            "http.client.request.duration",
            "gotel.http.client.request.count",
        )
        .map(Self)
    }

    /// Execute and optionally decode a response inside the span. Method and
    /// route are fixed application labels. The caller supplies the actual
    /// status on success and receives the same result, including ureq errors.
    pub fn request<B, T>(
        &self,
        parent: &Context,
        method: &'static str,
        route: &'static str,
        request: RequestBuilder<B>,
        send: impl FnOnce(RequestBuilder<B>) -> Result<(StatusCode, T), ureq::Error>,
    ) -> Result<(StatusCode, T), ureq::Error> {
        let method = super::method(method);
        let labels = vec![
            KeyValue::new("http.request.method", method),
            KeyValue::new("url.template", route),
        ];
        let operation = self.0.start(
            parent,
            format!(
                "{} {route}",
                self.0.names.name(method).expect("known method")
            ),
            SpanKind::Client,
            labels.clone(),
            labels,
        );
        let result = {
            let context = operation.context();
            let _attached = context.clone().attach();
            send(inject(request, context))
        };
        let status = match &result {
            Ok((status, _)) => Some(status.as_u16()),
            Err(ureq::Error::StatusCode(code)) => Some(*code),
            Err(_) => None,
        };
        if let Some(status) = status {
            operation.context().span().set_attribute(KeyValue::new(
                "http.response.status_code",
                i64::from(status),
            ));
        }
        let error = if status.is_some_and(|code| code >= 400) {
            Some("http.status")
        } else if result.is_err() {
            Some("http.exchange")
        } else {
            None
        };
        operation.finish(
            if error.is_some() {
                Outcome::Error
            } else {
                Outcome::Success
            },
            error,
        );
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::{SpanContext, SpanId, TraceFlags, TraceId, TraceState};
    use opentelemetry_sdk::{
        logs::SdkLoggerProvider,
        metrics::SdkMeterProvider,
        trace::{InMemorySpanExporter, SdkTracerProvider},
    };

    #[test]
    fn observes_status_and_replaces_trace_headers_with_the_child_context() {
        let exporter = InMemorySpanExporter::default();
        let app = Application::with_providers(
            "test",
            SdkTracerProvider::builder()
                .with_simple_exporter(exporter.clone())
                .build(),
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let trace_id = TraceId::from(0x1234);
        let parent_id = SpanId::from(0x5678);
        let parent = Context::new().with_remote_span_context(SpanContext::new(
            trace_id,
            parent_id,
            TraceFlags::SAMPLED,
            true,
            TraceState::default(),
        ));
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .max_redirects(0)
            .build()
            .into();
        let request = agent
            .get("http://127.0.0.1/queue?private=value")
            .header("traceparent", "obsolete")
            .header("Authorization", "private");
        let result = Tracer::new(&app)
            .unwrap()
            .request(&parent, "GET", "/queue", request, |request| {
                let headers = request.headers_ref().unwrap();
                assert_eq!(headers.get_all("traceparent").iter().count(), 1);
                assert!(headers["traceparent"]
                    .to_str()
                    .unwrap()
                    .contains(&trace_id.to_string()));
                assert_eq!(headers["authorization"], "private");
                Ok((StatusCode::OK, 17))
            })
            .unwrap();
        assert_eq!(result, (StatusCode::OK, 17));
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].parent_span_id, parent_id);
        assert_eq!(spans[0].name, "http.client.GET /queue");
        assert!(!format!("{:?}", spans[0].attributes).contains("private"));
    }
}
