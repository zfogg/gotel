//! rusqlite 0.43 execute, batch, cached statement and typed single-row instrumentation.
//!
//! Parameter objects and row callbacks are passed directly to rusqlite. Native
//! errors are returned intact. Wrap `&*transaction` to keep native transaction
//! ownership and commit/rollback semantics with the application.
use super::SqlPolicy;
use crate::{Application, NamingError, SqlTracer};
use opentelemetry::Context;
use std::{borrow::Borrow, sync::Arc};

/// Shared instrumentation for independent connections and transactions.
#[derive(Clone)]
pub struct Tracer(Arc<SqlTracer>);

impl Tracer {
    /// Build SQLite instrumentation for a stable operation prefix and namespace.
    pub fn new(app: &Application, prefix: &str, namespace: &str) -> Result<Self, NamingError> {
        Ok(Self(Arc::new(app.database(
            prefix,
            sequel::Dialect::Sqlite,
            namespace,
        )?)))
    }

    /// Instrument an owned or borrowed native connection.
    pub fn wrap<C: Borrow<rusqlite::Connection>>(&self, inner: C) -> Connection<C> {
        Connection {
            inner,
            tracer: self.clone(),
            policy: SqlPolicy::default(),
        }
    }
}

/// An owned or borrowed SQLite connection using Gotel's shared SQL analysis.
pub struct Connection<C> {
    inner: C,
    tracer: Tracer,
    policy: SqlPolicy,
}
impl<C: Borrow<rusqlite::Connection>> Connection<C> {
    /// Create an adapter under the application's configured span namespace.
    pub fn for_application(
        inner: C,
        app: &Application,
        namespace: &str,
    ) -> Result<Self, NamingError> {
        Ok(Self {
            inner,
            tracer: Tracer(Arc::new(
                app.application_database(sequel::Dialect::Sqlite, namespace)?,
            )),
            policy: SqlPolicy::default(),
        })
    }
    /// Create an adapter with the SQLite dialect forced by the actual driver.
    pub fn new(
        inner: C,
        app: &Application,
        prefix: &str,
        namespace: &str,
    ) -> Result<Self, NamingError> {
        Ok(Tracer::new(app, prefix, namespace)?.wrap(inner))
    }
    /// Configure text collection, optional metadata and native resource budgets.
    pub fn with_policy(mut self, policy: SqlPolicy) -> Self {
        self.policy = policy;
        self
    }
    /// Execute once with original parameters and affected-row count.
    pub fn execute<P: rusqlite::Params>(
        &self,
        parent: &Context,
        operation: &'static str,
        sql: &str,
        params: P,
    ) -> rusqlite::Result<usize> {
        self.tracer
            .0
            .query(parent, self.policy.query(operation, sql), || {
                self.inner.borrow().execute(sql, params)
            })
    }
    /// Execute a native SQL batch once, retaining rusqlite's transaction behavior.
    pub fn execute_batch(
        &self,
        parent: &Context,
        operation: &'static str,
        sql: &str,
    ) -> rusqlite::Result<()> {
        self.tracer
            .0
            .query(parent, self.policy.query(operation, sql), || {
                self.inner.borrow().execute_batch(sql)
            })
    }
    /// Fetch and decode a native row; callback/driver errors are unchanged.
    pub fn query_row<
        T,
        P: rusqlite::Params,
        F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    >(
        &self,
        parent: &Context,
        operation: &'static str,
        sql: &str,
        params: P,
        row: F,
    ) -> rusqlite::Result<T> {
        self.tracer
            .0
            .query(parent, self.policy.query(operation, sql), || {
                self.inner.borrow().query_row(sql, params, row)
            })
    }
    /// Run a cached statement and keep its span open through row consumption.
    pub fn with_statement<T, E: From<rusqlite::Error>>(
        &self,
        parent: &Context,
        operation: &'static str,
        sql: &str,
        consume: impl FnOnce(&mut rusqlite::Statement<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.tracer
            .0
            .query(parent, self.policy.query(operation, sql), || {
                let mut stmt = self.inner.borrow().prepare_cached(sql)?;
                consume(&mut stmt)
            })
    }

    /// Return the original connection, without closing or committing it.
    pub fn into_inner(self) -> C {
        self.inner
    }
}
