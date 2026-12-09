use crate::*;
#[cfg(any(
    feature = "db-rusqlite",
    all(feature = "http-axum", feature = "http-reqwest")
))]
use opentelemetry::trace::SpanKind;
#[cfg(feature = "http-axum")]
use opentelemetry::trace::TraceContextExt;
#[cfg(any(
    feature = "db-rusqlite",
    feature = "db-sqlx-09",
    feature = "http-axum",
    feature = "http-reqwest"
))]
use opentelemetry::Context;
use opentelemetry::Value;
use opentelemetry_sdk::{
    logs::SdkLoggerProvider,
    metrics::SdkMeterProvider,
    trace::{InMemorySpanExporter, SdkTracerProvider, SpanData},
};

pub(super) fn fixture() -> (Application, InMemorySpanExporter) {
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
pub(super) fn attributes(span: &SpanData, key: &str) -> Value {
    span.attributes
        .iter()
        .find(|a| a.key.as_str() == key)
        .unwrap_or_else(|| panic!("missing {key} on {}", span.name))
        .value
        .clone()
}
pub(super) fn assert_private(spans: &[SpanData]) {
    assert!(!format!("{spans:?}").contains("PRIVATE"));
}

#[cfg(feature = "http-reqwest")]
#[tokio::test]
async fn reqwest_transport_timeout_and_dropped_future_keep_native_errors() {
    use std::{future::Future, time::Duration};
    let (app, exporter) = fixture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // Keep the listener alive without sending headers: the native request times out.
    let native = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(25))
        .build()
        .unwrap();
    let client = super::reqwest::Client::new(native.clone(), &app).unwrap();
    let request = native
        .get(format!("http://{address}/PRIVATE_PATH?key=PRIVATE_QUERY"))
        .build()
        .unwrap();
    let error = client.execute(&Context::new(), request).await.unwrap_err();
    assert!(error.is_timeout());
    assert!(error.url().unwrap().path().contains("PRIVATE_PATH"));
    let request = native
        .get(format!("http://{address}/PRIVATE_PATH"))
        .build()
        .unwrap();
    let parent = Context::new();
    let mut pending = Box::pin(client.execute(&parent, request));
    let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
    assert!(pending.as_mut().poll(&mut cx).is_pending());
    drop(pending);
    drop(listener);
    app.force_flush().unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    assert_private(&spans);
    assert_eq!(spans.len(), 2);
    assert_eq!(
        attributes(&spans[0], "operation.outcome"),
        Value::from("error")
    );
    assert_eq!(
        attributes(&spans[1], "operation.outcome"),
        Value::from("cancelled")
    );
    app.shutdown().unwrap();
}

#[cfg(feature = "http-axum")]
#[tokio::test]
async fn axum_unmatched_status_body_errors_and_dropped_streams() {
    use axum::{
        body::{Body, Bytes},
        http::Request,
        response::Response,
        routing::get,
        Router,
    };
    use tower::ServiceExt;
    let (app, exporter) = fixture();
    let router = Router::new()
        .route(
            "/failure",
            get(|| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "PRIVATE_BODY",
                )
            }),
        )
        .route(
            "/stream-error",
            get(|| async {
                Response::new(Body::from_stream(futures::stream::once(async {
                    Err::<Bytes, _>(std::io::Error::other("PRIVATE_STREAM_ERROR"))
                })))
            }),
        )
        .route(
            "/pending",
            get(|| async {
                Response::new(Body::from_stream(futures::stream::pending::<
                    Result<Bytes, std::io::Error>,
                >()))
            }),
        )
        .layer(axum::middleware::from_fn_with_state(
            super::axum::Tracer::new(&app).unwrap(),
            super::axum::trace,
        ));
    for (path, status) in [
        ("/PRIVATE_UNMATCHED?secret=PRIVATE_QUERY", 404),
        ("/failure", 500),
    ] {
        let response = router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
    }
    let response = router
        .clone()
        .oneshot(Request::get("/stream-error").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let error = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("PRIVATE_STREAM_ERROR"));
    let response = router
        .oneshot(Request::get("/pending").body(Body::empty()).unwrap())
        .await
        .unwrap();
    drop(response);
    assert!(!Context::current().span().span_context().is_valid());
    app.force_flush().unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    assert_private(&spans);
    for (name, outcome) in [
        ("http.server.GET unmatched", "success"),
        ("http.server.GET /failure", "error"),
        ("http.server.GET /stream-error", "error"),
        ("http.server.GET /pending", "cancelled"),
    ] {
        let span = spans.iter().find(|s| s.name == name).unwrap();
        assert_eq!(attributes(span, "operation.outcome"), Value::from(outcome));
    }
    app.shutdown().unwrap();
}

#[cfg(feature = "db-rusqlite")]
#[test]
fn rusqlite_native_results_errors_and_diagnostics() {
    let (app, exporter) = fixture();
    let db = super::rusqlite::Connection::new(
        rusqlite::Connection::open_in_memory().unwrap(),
        &app,
        "storage.sqlite",
        "test",
    )
    .unwrap();
    let parent = app
        .operation(&Context::new(), "Parent", SpanKind::Internal)
        .unwrap();
    db.execute_batch(
        parent.context(),
        "Schema",
        "CREATE TABLE items (value TEXT)",
    )
    .unwrap();
    assert_eq!(
        db.execute(
            parent.context(),
            "Insert",
            "INSERT INTO items VALUES (?)",
            ["PRIVATE_VALUE"]
        )
        .unwrap(),
        1
    );
    let row: String = db
        .query_row(
            parent.context(),
            "Read",
            "SELECT value FROM items WHERE value = ?",
            ["PRIVATE_VALUE"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(row, "PRIVATE_VALUE");
    let error = db
        .execute(
            parent.context(),
            "Malformed",
            "SELECT 'PRIVATE_UNCLOSED",
            [],
        )
        .unwrap_err();
    assert!(matches!(error, rusqlite::Error::SqlInputError { .. }));
    let missing = db
        .query_row(
            parent.context(),
            "Missing",
            "SELECT value FROM items WHERE 0",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap_err();
    assert!(matches!(missing, rusqlite::Error::QueryReturnedNoRows));
    parent.finish(Outcome::Success, None);
    app.force_flush().unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    let read = spans
        .iter()
        .find(|s| s.name == "storage.sqlite.Read")
        .unwrap();
    let parent = spans.iter().find(|s| s.name == "adapter.Parent").unwrap();
    assert_eq!(read.parent_span_id, parent.span_context.span_id());
    assert_eq!(
        attributes(read, "db.query.diagnostics"),
        Value::Array(opentelemetry::Array::String(vec![]))
    );
    let bad = spans
        .iter()
        .find(|s| s.name == "storage.sqlite.Malformed")
        .unwrap();
    assert!(!bad
        .attributes
        .iter()
        .any(|a| a.key.as_str() == "db.query.text"));
    let Value::Array(opentelemetry::Array::String(diagnostics)) =
        attributes(bad, "db.query.diagnostics")
    else {
        panic!("typed diagnostics missing");
    };
    assert!(diagnostics[0].as_str().contains("unterminated_string"));
    assert_private(&spans);
    let native = db.into_inner();
    assert_eq!(
        native
            .query_row("SELECT count(*) FROM items", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    app.shutdown().unwrap();
}

#[cfg(feature = "db-sqlx-09")]
#[tokio::test]
async fn sqlx09_queries_preserve_native_results_and_hide_values() {
    let (app, exporter) = fixture();
    let pool = sqlx09::SqlitePool::connect("sqlite::memory:")
        .await
        .unwrap();
    let tracer =
        super::sqlx09::Tracer::new(&app, "storage.sqlite", sequel::Dialect::Sqlite, "test")
            .unwrap();
    let context = Context::new();
    let row: (String,) = tracer
        .query(&context, "Read", "SELECT ?", 1, |sql| {
            sqlx09::query_as(sql).bind("PRIVATE_VALUE").fetch_one(&pool)
        })
        .await
        .unwrap();
    assert_eq!(row.0, "PRIVATE_VALUE");
    let missing: Result<(String,), _> = tracer
        .query(&context, "Missing", "SELECT '' WHERE 0", 0, |sql| {
            sqlx09::query_as(sql).fetch_one(&pool)
        })
        .await;
    assert!(matches!(missing, Err(sqlx09::Error::RowNotFound)));
    let failed = tracer
        .query(
            &context,
            "Malformed",
            "SELECT 'PRIVATE_UNCLOSED",
            0,
            |sql| sqlx09::query(sql).execute(&pool),
        )
        .await;
    assert!(matches!(failed, Err(sqlx09::Error::Database(_))));

    app.force_flush().unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    assert_private(&spans);
    for (operation, outcome) in [
        ("Read", "success"),
        ("Missing", "success"),
        ("Malformed", "error"),
    ] {
        let span = spans
            .iter()
            .find(|span| span.name == format!("storage.sqlite.{operation}"))
            .unwrap();
        assert_eq!(attributes(span, "operation.outcome"), Value::from(outcome));
    }
    pool.close().await;
    app.shutdown().unwrap();
}

#[cfg(all(feature = "http-axum", feature = "http-reqwest"))]
#[tokio::test]
async fn http_client_server_propagation_route_privacy_and_native_body() {
    use axum::{routing::get, Router};
    let (app, exporter) = fixture();
    let state = super::axum::Tracer::new(&app).unwrap();
    let router = Router::new()
        .route("/users/{id}", get(|| async { "PRIVATE_RESPONSE" }))
        .layer(axum::middleware::from_fn_with_state(
            state,
            super::axum::trace,
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let native = reqwest::Client::builder().no_proxy().build().unwrap();
    let client = super::reqwest::Client::new(native.clone(), &app).unwrap();
    let parent = app
        .operation(&Context::new(), "Parent", SpanKind::Internal)
        .unwrap();
    let request = native
        .get(format!(
            "http://{address}/users/PRIVATE_ID?token=PRIVATE_QUERY"
        ))
        .header("authorization", "PRIVATE_CREDENTIAL")
        .build()
        .unwrap();
    let response = client.execute(parent.context(), request).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "PRIVATE_RESPONSE");
    parent.finish(Outcome::Success, None);
    stop.send(()).unwrap();
    server.await.unwrap();
    app.force_flush().unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    assert_private(&spans);
    let client = spans.iter().find(|s| s.name == "http.client.GET").unwrap();
    let server = spans
        .iter()
        .find(|s| s.name == "http.server.GET /users/{id}")
        .unwrap();
    assert_eq!(server.parent_span_id, client.span_context.span_id());
    assert_eq!(
        server.span_context.trace_id(),
        client.span_context.trace_id()
    );
    assert_eq!(
        attributes(server, "http.response.status_code"),
        Value::I64(200)
    );
    app.shutdown().unwrap();
}
