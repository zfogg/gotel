//! Instrument SQLx 0.9 at the SQL construction boundary. Its executor consumes
//! query objects to acquire SQL text, so the 0.8 executor wrapper remains separate.
use std::future::Future;

use crate::{Application, NamingError, Outcome, Query, SqlTracer};
use opentelemetry::Context;
use sequel::Dialect;
use sqlx09::{Error, SqlSafeStr, SqlStr};

/// SQLx 0.9 observes the same SQL string passed into the driver closure.
pub struct Tracer(SqlTracer);

impl Tracer {
    /// Construct the adapter for one database namespace and SQL dialect.
    pub fn new(
        app: &Application,
        prefix: &str,
        dialect: Dialect,
        namespace: &str,
    ) -> Result<Self, NamingError> {
        app.database(prefix, dialect, namespace).map(Self)
    }

    /// Observe an explicitly named operation. Bind values stay in the driver.
    /// The driver future is constructed with the same SQL text as the span and
    /// its result is returned unchanged.
    pub async fn query<T, F: Future<Output = Result<T, Error>>>(
        &self,
        parent: &Context,
        name: &'static str,
        sql: impl SqlSafeStr,
        bind_count: usize,
        driver: impl FnOnce(SqlStr) -> F,
    ) -> Result<T, Error> {
        let sql = sql.into_sql_str();
        let driver_sql = sql.clone();
        self.0
            .query_async_with(
                parent,
                Query::new(name, sql.as_str()).with_bind_count(bind_count),
                move || driver(driver_sql),
                |error| {
                    if matches!(error, Error::RowNotFound) {
                        Outcome::Success
                    } else {
                        Outcome::Error
                    }
                },
            )
            .await
    }
}
