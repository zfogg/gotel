//! Instrument `tokio-postgres` and `deadpool-postgres` queries using explicit
//! query names and SQL templates without inspecting bind values.
//!
//! All [`GenericClient`] helpers work with `tokio_postgres::Client`,
//! `tokio_postgres::Transaction`, `deadpool_postgres::Client`, and
//! `deadpool_postgres::Transaction`.
use std::future::Future;

use super::SqlPolicy;
use crate::{Application, NamingError, Outcome, SqlTracer};
use opentelemetry::Context;
use sequel::Dialect;
use tokio_postgres::{types::ToSql, Error, GenericClient, Row, ToStatement};

/// PostgreSQL tracer for `tokio-postgres` and `deadpool-postgres` clients.
///
/// The adapter records only source-owned query names, sanitized SQL templates,
/// and bind parameter counts. Parameter values are never read or exported.
pub struct Tracer {
    tracer: SqlTracer,
    policy: SqlPolicy,
}

impl Tracer {
    /// Construct the adapter for one PostgreSQL database namespace.
    pub fn new(app: &Application, prefix: &str, namespace: &str) -> Result<Self, NamingError> {
        Ok(Self {
            tracer: app.database(prefix, Dialect::PostgreSql, namespace)?,
            policy: SqlPolicy::default(),
        })
    }

    /// Configure text collection, optional metadata and native resource budgets.
    pub fn with_policy(mut self, policy: SqlPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Set actual connection identity for cross-trace query grouping. Supply the
    /// hostname only, without credentials, a connection string or URL query.
    pub fn with_server(mut self, address: impl Into<String>, port: u16) -> Self {
        self.tracer = self.tracer.with_server(address, port);
        self
    }

    /// Observe an explicitly named async database operation returning a
    /// `tokio_postgres::Error` on failure. Bind values stay in the driver closure.
    ///
    /// This is useful for wrapping generated query builders (such as Cornucopia)
    /// that execute directly against a `tokio-postgres` or `deadpool-postgres`
    /// client or transaction.
    pub async fn run<T, F>(
        &self,
        parent: &Context,
        name: &'static str,
        sql: &str,
        bind_count: usize,
        driver: impl FnOnce() -> F,
    ) -> Result<T, Error>
    where
        F: Future<Output = Result<T, Error>>,
    {
        let query = self.policy.query(name, sql).with_bind_count(bind_count);
        self.tracer
            .query_async_with(parent, query, driver, classify_error)
            .await
    }

    /// Observe an explicitly named async database operation with custom error
    /// classification (for example, treating missing-row errors as
    /// [`Outcome::Success`]).
    pub async fn run_with<T, E, F>(
        &self,
        parent: &Context,
        name: &'static str,
        sql: &str,
        bind_count: usize,
        driver: impl FnOnce() -> F,
        classify: impl FnOnce(&E) -> Outcome,
    ) -> Result<T, E>
    where
        F: Future<Output = Result<T, E>>,
    {
        let query = self.policy.query(name, sql).with_bind_count(bind_count);
        self.tracer
            .query_async_with(parent, query, driver, classify)
            .await
    }

    /// Execute [`GenericClient::query`] with query telemetry.
    pub async fn query<C, S>(
        &self,
        parent: &Context,
        client: &C,
        name: &'static str,
        sql: &str,
        statement: &S,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, Error>
    where
        C: GenericClient + ?Sized,
        S: ToStatement + Sync + Send + ?Sized,
    {
        self.run(parent, name, sql, params.len(), || {
            client.query(statement, params)
        })
        .await
    }

    /// Execute [`GenericClient::query_one`] with query telemetry.
    pub async fn query_one<C, S>(
        &self,
        parent: &Context,
        client: &C,
        name: &'static str,
        sql: &str,
        statement: &S,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Row, Error>
    where
        C: GenericClient + ?Sized,
        S: ToStatement + Sync + Send + ?Sized,
    {
        self.run(parent, name, sql, params.len(), || {
            client.query_one(statement, params)
        })
        .await
    }

    /// Execute [`GenericClient::query_opt`] with query telemetry.
    ///
    /// A missing row returns `Ok(None)` and is recorded as [`Outcome::Success`].
    pub async fn query_opt<C, S>(
        &self,
        parent: &Context,
        client: &C,
        name: &'static str,
        sql: &str,
        statement: &S,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error>
    where
        C: GenericClient + ?Sized,
        S: ToStatement + Sync + Send + ?Sized,
    {
        self.run(parent, name, sql, params.len(), || {
            client.query_opt(statement, params)
        })
        .await
    }

    /// Execute [`GenericClient::execute`] with query telemetry.
    pub async fn execute<C, S>(
        &self,
        parent: &Context,
        client: &C,
        name: &'static str,
        sql: &str,
        statement: &S,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, Error>
    where
        C: GenericClient + ?Sized,
        S: ToStatement + Sync + Send + ?Sized,
    {
        self.run(parent, name, sql, params.len(), || {
            client.execute(statement, params)
        })
        .await
    }
}

fn classify_error(error: &Error) -> Outcome {
    if error.is_closed() {
        Outcome::Cancelled
    } else {
        Outcome::Error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::{
        trace::{SpanKind, TraceContextExt},
        KeyValue, Value,
    };
    use opentelemetry_sdk::{
        logs::SdkLoggerProvider,
        metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider},
        trace::{InMemorySpanExporter, SdkTracerProvider, SpanData},
    };
    use std::future::Future;

    fn fixture() -> (Application, InMemorySpanExporter, InMemoryMetricExporter) {
        let span_exporter = InMemorySpanExporter::default();
        let metric_exporter = InMemoryMetricExporter::default();
        let meter_provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(metric_exporter.clone()).build())
            .build();
        let app = Application::with_providers(
            "adapter",
            SdkTracerProvider::builder()
                .with_batch_exporter(span_exporter.clone())
                .build(),
            meter_provider,
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        (app, span_exporter, metric_exporter)
    }

    fn attr(span: &SpanData, key: &str) -> Value {
        span.attributes
            .iter()
            .find(|a| a.key.as_str() == key)
            .unwrap_or_else(|| panic!("missing {key} on {}", span.name))
            .value
            .clone()
    }

    fn assert_no_private(spans: &[SpanData]) {
        assert!(!format!("{spans:?}").contains("PRIVATE"));
    }

    #[tokio::test]
    async fn run_emits_query_name_metadata_bind_count_and_hides_values() {
        let (app, spans_out, metrics_out) = fixture();
        let tracer = Tracer::new(&app, "storage.postgres", "matchmaker")
            .unwrap()
            .with_server("db.internal", 5432);
        let parent = app
            .operation(&Context::new(), "Request", SpanKind::Internal)
            .unwrap();

        let secret = "PRIVATE_BIND_VALUE";
        let value = tracer
            .run(
                parent.context(),
                "GetAccount",
                "SELECT id FROM accounts WHERE email = $1 AND active = $2",
                2,
                || async move { Ok::<_, Error>(Some(secret)) },
            )
            .await
            .unwrap();
        assert_eq!(value, Some("PRIVATE_BIND_VALUE"));

        let missing: Option<String> = tracer
            .run(
                parent.context(),
                "FindAccount",
                "SELECT id FROM accounts WHERE id = $1",
                1,
                || async { Ok::<_, Error>(None) },
            )
            .await
            .unwrap();
        assert!(missing.is_none());

        parent.finish(Outcome::Success, None);
        app.force_flush().unwrap();

        let spans = spans_out.get_finished_spans().unwrap();
        assert_no_private(&spans);

        let parent_span = spans.iter().find(|s| s.name == "adapter.Request").unwrap();
        let get_span = spans
            .iter()
            .find(|s| s.name == "storage.postgres.GetAccount")
            .unwrap();
        assert_eq!(get_span.parent_span_id, parent_span.span_context.span_id());
        assert_eq!(attr(get_span, "db.system.name"), Value::from("postgresql"));
        assert_eq!(attr(get_span, "db.namespace"), Value::from("matchmaker"));
        assert_eq!(
            attr(get_span, "gotel.db.query.name"),
            Value::from("GetAccount")
        );
        assert_eq!(attr(get_span, "gotel.db.query.bind_count"), Value::I64(2));
        assert_eq!(attr(get_span, "server.address"), Value::from("db.internal"));
        assert_eq!(attr(get_span, "server.port"), Value::I64(5432));
        assert_eq!(attr(get_span, "operation.outcome"), Value::from("success"));
        assert!(attr(get_span, "gotel.db.query.fingerprint")
            .as_str()
            .starts_with("sequel:v1:postgresql:"));

        let find_span = spans
            .iter()
            .find(|s| s.name == "storage.postgres.FindAccount")
            .unwrap();
        assert_eq!(
            attr(find_span, "gotel.db.query.name"),
            Value::from("FindAccount")
        );
        assert_eq!(attr(find_span, "operation.outcome"), Value::from("success"));

        let metrics = metrics_out.get_finished_metrics().unwrap();
        let mut saw_query_name = false;
        for rm in metrics {
            for sm in rm.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() == "gotel.db.query.count" {
                        if let opentelemetry_sdk::metrics::data::AggregatedMetrics::U64(
                            opentelemetry_sdk::metrics::data::MetricData::Sum(sum),
                        ) = m.data()
                        {
                            for dp in sum.data_points() {
                                if dp.attributes().any(|kv: &KeyValue| {
                                    kv.key.as_str() == "gotel.db.query.name"
                                        && kv.value == Value::from("GetAccount")
                                }) {
                                    saw_query_name = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(saw_query_name, "missing gotel.db.query.name on metric");

        app.shutdown().unwrap();
    }

    #[tokio::test]
    async fn run_with_classifies_errors_and_cancellation() {
        let (app, spans_out, _metrics_out) = fixture();
        let tracer = Tracer::new(&app, "storage.postgres", "matchmaker").unwrap();
        let parent = Context::new();

        let err: Result<(), &str> = tracer
            .run_with(
                &parent,
                "MissingRow",
                "SELECT id FROM accounts WHERE id = $1",
                1,
                || async { Err("PRIVATE_NOT_FOUND") },
                |_| Outcome::Success,
            )
            .await;
        assert_eq!(err, Err("PRIVATE_NOT_FOUND"));

        let err: Result<(), &str> = tracer
            .run_with(
                &parent,
                "FailedQuery",
                "SELECT 'PRIVATE_UNCLOSED",
                0,
                || async { Err("PRIVATE_DB_ERR") },
                |_| Outcome::Error,
            )
            .await;
        assert_eq!(err, Err("PRIVATE_DB_ERR"));

        let mut pending =
            Box::pin(
                tracer.run(&parent, "CancelledQuery", "SELECT pg_sleep(10)", 0, || {
                    std::future::pending::<Result<(), Error>>()
                }),
            );
        let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
        assert!(pending.as_mut().poll(&mut cx).is_pending());
        drop(pending);

        app.force_flush().unwrap();
        let spans = spans_out.get_finished_spans().unwrap();
        assert_no_private(&spans);

        let missing = spans
            .iter()
            .find(|s| s.name == "storage.postgres.MissingRow")
            .unwrap();
        assert_eq!(attr(missing, "operation.outcome"), Value::from("success"));

        let failed = spans
            .iter()
            .find(|s| s.name == "storage.postgres.FailedQuery")
            .unwrap();
        assert_eq!(attr(failed, "operation.outcome"), Value::from("error"));
        assert!(!failed
            .attributes
            .iter()
            .any(|a| a.key.as_str() == "db.query.text"));

        let cancelled = spans
            .iter()
            .find(|s| s.name == "storage.postgres.CancelledQuery")
            .unwrap();
        assert_eq!(
            attr(cancelled, "operation.outcome"),
            Value::from("cancelled")
        );

        app.shutdown().unwrap();
    }

    #[tokio::test]
    async fn policy_omits_query_text_and_respects_parent_context() {
        let (app, spans_out, _metrics_out) = fixture();
        let tracer = Tracer::new(&app, "storage.postgres", "matchmaker")
            .unwrap()
            .with_policy(SqlPolicy {
                omit_query_text: true,
                ..Default::default()
            });
        let parent = app
            .operation(&Context::new(), "Outer", SpanKind::Internal)
            .unwrap();
        let mut saw_child_context = false;
        tracer
            .run(
                parent.context(),
                "Hidden",
                "SELECT 'PRIVATE_LITERAL'",
                0,
                || {
                    saw_child_context = Context::current().span().span_context().is_valid();
                    async { Ok::<_, Error>(1_u64) }
                },
            )
            .await
            .unwrap();
        assert!(saw_child_context);
        parent.finish(Outcome::Success, None);
        app.force_flush().unwrap();

        let spans = spans_out.get_finished_spans().unwrap();
        assert_no_private(&spans);
        let hidden = spans
            .iter()
            .find(|s| s.name == "storage.postgres.Hidden")
            .unwrap();
        assert!(!hidden
            .attributes
            .iter()
            .any(|a| a.key.as_str() == "db.query.text"));
        assert_eq!(
            attr(hidden, "gotel.db.query.text_reason"),
            Value::from("policy")
        );
        app.shutdown().unwrap();
    }

    #[test]
    fn generic_client_signatures_compile_for_tokio_postgres_types() {
        fn assert_client_methods<C: GenericClient + ?Sized>() {
            async fn _check<C2: GenericClient + ?Sized>(
                tracer: &Tracer,
                parent: &Context,
                client: &C2,
                sql: &str,
            ) -> Result<(), Error> {
                let _ = tracer.query(parent, client, "Q", sql, sql, &[]).await?;
                let _ = tracer
                    .query_one(parent, client, "Q1", sql, sql, &[])
                    .await?;
                let _ = tracer
                    .query_opt(parent, client, "QOpt", sql, sql, &[])
                    .await?;
                let _ = tracer
                    .execute(parent, client, "Exec", sql, sql, &[])
                    .await?;
                Ok(())
            }
            let _ = _check::<C>;
        }
        assert_client_methods::<tokio_postgres::Client>();
        assert_client_methods::<tokio_postgres::Transaction<'_>>();
    }
}
