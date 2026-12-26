//! Optional adapters for native HTTP, SQL and Redis libraries.
//!
//! Enable only the Cargo features required by your application. Providers belong
//! to the supplied [`crate::Application`]; adapters never replace globals.
#![doc = include_str!("../../ADAPTERS.md")]
#[cfg(any(
    feature = "db-sqlx",
    feature = "db-sqlx-09",
    feature = "db-tokio-postgres",
    feature = "db-rusqlite",
    feature = "db-duckdb",
    feature = "db-clickhouse"
))]
mod policy;
#[cfg(any(
    feature = "db-sqlx",
    feature = "db-sqlx-09",
    feature = "db-tokio-postgres",
    feature = "db-rusqlite",
    feature = "db-duckdb",
    feature = "db-clickhouse"
))]
pub use policy::SqlPolicy;
#[cfg(feature = "http-axum")]
pub mod axum;
#[cfg(feature = "db-clickhouse")]
pub mod clickhouse;
#[cfg(all(test, feature = "db-clickhouse"))]
mod clickhouse_tests;
#[cfg(feature = "db-duckdb")]
pub mod duckdb;
#[cfg(all(test, feature = "db-duckdb"))]
mod duckdb_tests;
#[cfg(feature = "redis")]
pub mod redis;
#[cfg(all(test, feature = "redis"))]
mod redis_tests;
#[cfg(feature = "http-reqwest")]
pub mod reqwest;
#[cfg(feature = "db-rusqlite")]
pub mod rusqlite;
#[cfg(feature = "db-sqlx")]
pub mod sqlx;
#[cfg(feature = "db-sqlx-09")]
pub mod sqlx09;
#[cfg(feature = "db-sqlx-09")]
pub mod sqlx09_executor;
#[cfg(all(
    test,
    any(
        feature = "http-axum",
        feature = "http-reqwest",
        feature = "db-rusqlite",
        feature = "db-duckdb",
        feature = "db-clickhouse",
        feature = "db-sqlx-09",
        feature = "redis"
    )
))]
mod tests;
#[cfg(feature = "db-tokio-postgres")]
pub mod tokio_postgres;
#[cfg(feature = "tracing")]
pub mod tracing;
#[cfg(feature = "http-ureq")]
pub mod ureq;

#[cfg(any(
    feature = "http-axum",
    feature = "http-reqwest",
    feature = "http-ureq",
    feature = "redis"
))]
mod observer;

#[cfg(any(feature = "http-axum", feature = "http-reqwest", feature = "http-ureq"))]
fn method(method: &str) -> &'static str {
    match method {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        "CONNECT" => "CONNECT",
        "TRACE" => "TRACE",
        _ => "OTHER",
    }
}
