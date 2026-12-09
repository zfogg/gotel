use std::collections::BTreeMap;

use opentelemetry::{
    propagation::{Extractor, Injector, TextMapPropagator},
    Context,
};
use opentelemetry_sdk::propagation::TraceContextPropagator;

/// Only W3C trace context is propagated. Baggage and application headers stay local.
#[derive(Default)]
pub struct TraceHeaders(BTreeMap<String, String>);

impl TraceHeaders {
    /// Build headers from a local or remote span context.
    pub fn from_context(context: &Context) -> Self {
        let mut headers = Self::default();
        TraceContextPropagator::new().inject_context(context, &mut headers);
        headers
    }

    /// Insert one carrier header, for example after crossing a process boundary.
    pub fn insert(&mut self, key: &str, value: String) {
        self.0.insert(key.to_owned(), value);
    }

    /// Return the encoded traceparent when one was supplied.
    pub fn traceparent(&self) -> Option<&str> {
        self.0.get("traceparent").map(String::as_str)
    }

    /// Extract a remote context, ignoring invalid trace headers.
    pub fn context(&self) -> Context {
        TraceContextPropagator::new().extract_with_context(&Context::new(), self)
    }
}

impl IntoIterator for TraceHeaders {
    type Item = (String, String);
    type IntoIter = std::collections::btree_map::IntoIter<String, String>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl Injector for TraceHeaders {
    fn set(&mut self, key: &str, value: String) {
        self.insert(key, value);
    }
}

impl Extractor for TraceHeaders {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::TraceContextExt;

    #[test]
    fn trace_carrier_round_trips_context_and_rejects_invalid_ids() {
        let mut headers = TraceHeaders::default();
        headers.insert(
            "traceparent",
            "00-0123456789abcdef0123456789abcdef-1234567890abcdef-01".into(),
        );
        headers.insert("tracestate", "acme=opaque".into());
        let context = headers.context();
        assert!(context.span().span_context().is_remote());
        let output = TraceHeaders::from_context(&context);
        assert_eq!(output.traceparent(), headers.traceparent());
        assert_eq!(output.get("tracestate"), Some("acme=opaque"));
        headers.insert(
            "traceparent",
            "00-00000000000000000000000000000000-1234567890abcdef-01".into(),
        );
        assert!(TraceHeaders::from_context(&headers.context())
            .traceparent()
            .is_none());
    }
}
