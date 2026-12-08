use opentelemetry::{
    propagation::{Extractor, TextMapPropagator},
    Context,
};
use opentelemetry_sdk::propagation::TraceContextPropagator;

/// Read a W3C parent from an HTTP header or an embedded host's job envelope.
///
/// The returned context owns its identifiers and trace state. Pass it to the
/// queued work, including when the work runs on a different thread. Invalid
/// or missing parents return an empty context. Global propagation is unchanged.
pub fn extract_trace_context(traceparent: Option<&str>, tracestate: Option<&str>) -> Context {
    TraceContextPropagator::new().extract_with_context(
        &Context::new(),
        &TraceHeaders {
            traceparent,
            tracestate,
        },
    )
}

struct TraceHeaders<'a> {
    traceparent: Option<&'a str>,
    tracestate: Option<&'a str>,
}

impl Extractor for TraceHeaders<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        match key {
            "traceparent" => self.traceparent,
            "tracestate" => self.tracestate,
            _ => None,
        }
    }

    fn keys(&self) -> Vec<&str> {
        ["traceparent", "tracestate"]
            .into_iter()
            .filter(|key| self.get(key).is_some())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::TraceContextExt;

    #[test]
    fn owns_the_remote_parent_and_preserves_sampling() {
        let context = {
            let parent = "00-112233445566778899aabbccddeeff01-1122334455667788-00".to_owned();
            let state = "vendor=opaque".to_owned();
            extract_trace_context(Some(&parent), Some(&state))
        };
        std::thread::spawn(move || {
            let span = context.span();
            let parent = span.span_context();
            assert!(parent.is_valid());
            assert!(parent.is_remote());
            assert!(!parent.is_sampled());
            assert_eq!(
                parent.trace_id().to_string(),
                "112233445566778899aabbccddeeff01"
            );
            assert_eq!(parent.span_id().to_string(), "1122334455667788");
            assert_eq!(parent.trace_state().header(), "vendor=opaque");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn ignores_trace_state_without_a_valid_parent() {
        for header in [
            None,
            Some("broken"),
            Some("00-00000000000000000000000000000000-1122334455667788-01"),
        ] {
            let context = extract_trace_context(header, Some("vendor=opaque"));
            assert!(!context.has_active_span());
        }
    }
}
