use gotel::opentelemetry::{trace::SpanKind, Context, Value};
use gotel::{tracers, Application, Outcome};
use opentelemetry_sdk::{
    logs::SdkLoggerProvider,
    metrics::SdkMeterProvider,
    trace::{InMemorySpanExporter, SdkTracerProvider, SpanData},
};

fn fixture() -> (Application, InMemorySpanExporter) {
    let exporter = InMemorySpanExporter::default();
    let app = Application::with_providers(
        "adapter",
        SdkTracerProvider::builder()
            .with_batch_exporter(exporter.clone())
            .build(),
        SdkMeterProvider::builder().build(),
        SdkLoggerProvider::builder().build(),
    )
    .unwrap();
    (app, exporter)
}
fn attributes(span: &SpanData, key: &str) -> Value {
    span.attributes
        .iter()
        .find(|a| a.key.as_str() == key)
        .unwrap_or_else(|| panic!("missing {key} on {}", span.name))
        .value
        .clone()
}
fn assert_private(spans: &[SpanData]) {
    assert!(!format!("{spans:?}").contains("PRIVATE"));
}

#[tokio::test]
async fn sqlx_queries_typed_results_transactions_streams_and_cancellation() {
    use futures::StreamExt;
    use sqlx::{Executor as _, Row};
    let (app, exporter) = fixture();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let tracer =
        tracers::sqlx::Tracer::<sqlx::Sqlite>::new(&app, "storage.sqlite", "test").unwrap();
    let parent = app
        .operation(&Context::new(), "Parent", SpanKind::Internal)
        .unwrap();
    sqlx::query("CREATE TABLE items (value TEXT)")
        .execute(tracer.wrap(parent.context(), "Schema", &pool))
        .await
        .unwrap();
    let mut transaction = pool.begin().await.unwrap();
    let inserted = sqlx::query("INSERT INTO items VALUES (?)")
        .bind("PRIVATE_VALUE")
        .execute(tracer.wrap(parent.context(), "Insert", &mut *transaction))
        .await
        .unwrap();
    assert_eq!(inserted.rows_affected(), 1);
    transaction.commit().await.unwrap();
    let value: (String,) = sqlx::query_as("SELECT value FROM items WHERE value = ?")
        .bind("PRIVATE_VALUE")
        .fetch_one(tracer.wrap(parent.context(), "Read", &pool))
        .await
        .unwrap();
    assert_eq!(value.0, "PRIVATE_VALUE");
    let mut rows = sqlx::query("SELECT value FROM items").fetch(tracer.wrap(
        parent.context(),
        "Stream",
        &pool,
    ));
    assert_eq!(
        rows.next().await.unwrap().unwrap().get::<String, _>(0),
        "PRIVATE_VALUE"
    );
    assert!(rows.next().await.is_none());
    drop(rows);
    let rows = sqlx::query("SELECT value FROM items").fetch(tracer.wrap(
        parent.context(),
        "Dropped",
        &pool,
    ));
    drop(rows);
    let missing = sqlx::query("SELECT value FROM items WHERE 0")
        .fetch_one(tracer.wrap(parent.context(), "Missing", &pool))
        .await
        .err()
        .expect("missing row");
    assert!(matches!(missing, sqlx::Error::RowNotFound));
    let bad = tracer
        .wrap(parent.context(), "Malformed", &pool)
        .execute("SELECT 'PRIVATE_UNCLOSED")
        .await
        .unwrap_err();
    assert!(matches!(bad, sqlx::Error::Database(_)));
    let rows = tracer
        .wrap(parent.context(), "All", &pool)
        .fetch_all("SELECT value FROM items")
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(tracer
        .wrap(parent.context(), "Optional", &pool)
        .fetch_optional("SELECT value FROM items WHERE 0")
        .await
        .unwrap()
        .is_none());
    let mut statements = tracer
        .wrap(parent.context(), "Many", &pool)
        .execute_many("SELECT 1; SELECT 2");
    while let Some(result) = statements.next().await {
        result.unwrap();
    }
    drop(statements);
    let mut results = tracer
        .wrap(parent.context(), "Mixed", &pool)
        .fetch_many("SELECT 1");
    while let Some(result) = results.next().await {
        result.unwrap();
    }
    drop(results);
    let statement = tracer
        .wrap(parent.context(), "Prepare", &pool)
        .prepare("SELECT ?")
        .await
        .unwrap();
    drop(statement);
    let description = tracer
        .wrap(parent.context(), "Describe", &pool)
        .describe("SELECT 1")
        .await
        .unwrap();
    assert_eq!(description.columns().len(), 1);
    let hidden = tracer.clone().with_policy(tracers::SqlPolicy {
        omit_query_text: true,
        ..Default::default()
    });
    let row = hidden
        .wrap(parent.context(), "Hidden", &pool)
        .fetch_one("SELECT 'PRIVATE_LITERAL'")
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>(0), "PRIVATE_LITERAL");
    let bounded = tracer.with_policy(tracers::SqlPolicy {
        max_work_units: 1,
        ..Default::default()
    });
    bounded
        .wrap(parent.context(), "Budget", &pool)
        .execute("SELECT 'PRIVATE_LIMIT'")
        .await
        .unwrap();
    parent.finish(Outcome::Success, None);
    app.force_flush().unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    assert_private(&spans);
    for operation in ["Hidden", "Budget"] {
        let span = spans
            .iter()
            .find(|s| s.name == format!("storage.sqlite.{operation}"))
            .unwrap();
        assert!(!span
            .attributes
            .iter()
            .any(|a| a.key.as_str() == "db.query.text"));
        assert_eq!(
            attributes(span, "operation.outcome"),
            Value::from("success")
        );
    }
    assert_eq!(
        attributes(
            spans
                .iter()
                .find(|s| s.name == "storage.sqlite.Dropped")
                .unwrap(),
            "operation.outcome"
        ),
        Value::from("cancelled")
    );
    assert_eq!(
        attributes(
            spans
                .iter()
                .find(|s| s.name == "storage.sqlite.Missing")
                .unwrap(),
            "operation.outcome"
        ),
        Value::from("error")
    );
    let parent = spans.iter().find(|s| s.name == "adapter.Parent").unwrap();
    for span in spans
        .iter()
        .filter(|s| s.name.starts_with("storage.sqlite."))
    {
        assert_eq!(span.parent_span_id, parent.span_context.span_id());
    }
    pool.close().await;
    app.shutdown().unwrap();
}
