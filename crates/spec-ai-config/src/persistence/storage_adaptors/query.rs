//! Query helpers for DuckDB storage adapter.
//!
//! Provides generic query execution utilities to reduce boilerplate in repository implementations.

use anyhow::{Context, Result};
use duckdb::{Connection, Params, Row, Statement};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Helper for executing queries with a shared connection.
#[derive(Clone)]
pub struct QueryExecutor {
    conn: Arc<Mutex<Connection>>,
}

impl QueryExecutor {
    /// Create a new query executor from a shared connection.
    pub fn new(conn: Arc<Mutex<Connection>>) -> Self {
        Self { conn }
    }

    fn record_query_duration(op: &str, start: Instant, outcome: spec_ai_otel::Outcome) {
        spec_ai_otel::instrument::record_db_query(
            op,
            start.elapsed().as_secs_f64() * 1000.0,
            outcome,
        );
    }

    fn query_op_label(sql: &str) -> &'static str {
        let token = sql.split_whitespace().next().unwrap_or("query");
        match token.to_ascii_uppercase().as_str() {
            "SELECT" => "select",
            "INSERT" => "insert",
            "UPDATE" => "update",
            "DELETE" => "delete",
            "CREATE" => "create",
            "ALTER" => "alter",
            _ => "query",
        }
    }

    /// Execute a statement that returns no rows (INSERT, UPDATE, DELETE, DDL).
    pub fn execute<P: Params>(&self, sql: &str, params: P) -> Result<usize> {
        let op = Self::query_op_label(sql);
        let start = Instant::now();
        let conn = self
            .conn
            .lock()
            .expect("database connection mutex poisoned");
        let mut stmt = conn.prepare(sql).context("preparing statement")?;
        let result = stmt.execute(params).context("executing statement");
        match &result {
            Ok(_) => Self::record_query_duration(op, start, spec_ai_otel::Outcome::Success),
            Err(_) => Self::record_query_duration(op, start, spec_ai_otel::Outcome::Error),
        }
        result
    }

    /// Execute a batch of SQL statements (no parameters).
    pub fn execute_batch(&self, sql: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .expect("database connection mutex poisoned");
        conn.execute_batch(sql).context("executing batch")?;
        Ok(())
    }

    /// Query a single row and map it using the provided function.
    pub fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> Result<T>
    where
        P: Params,
        F: FnOnce(&Row) -> Result<T>,
    {
        let conn = self
            .conn
            .lock()
            .expect("database connection mutex poisoned");
        let mut stmt = conn.prepare(sql).context("preparing statement")?;
        let result = stmt
            .query_row(params, |row| {
                f(row).map_err(|e| duckdb::Error::ToSqlConversionFailure(e.into()))
            })
            .context("querying row")?;
        Ok(result)
    }

    /// Query a single row and map it using the provided function, returning None if no row found.
    pub fn query_row_optional<T, P, F>(&self, sql: &str, params: P, f: F) -> Result<Option<T>>
    where
        P: Params,
        F: FnOnce(&Row) -> Result<T>,
    {
        let conn = self
            .conn
            .lock()
            .expect("database connection mutex poisoned");
        let mut stmt = conn.prepare(sql).context("preparing statement")?;
        match stmt.query_row(params, |row| {
            f(row).map_err(|e| duckdb::Error::ToSqlConversionFailure(e.into()))
        }) {
            Ok(result) => Ok(Some(result)),
            Err(duckdb::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e).context("querying optional row"),
        }
    }

    /// Query multiple rows and collect them using the provided function.
    pub fn query_all<T, P, F>(&self, sql: &str, params: P, f: F) -> Result<Vec<T>>
    where
        P: Params,
        F: Fn(&Row) -> Result<T>,
    {
        let conn = self
            .conn
            .lock()
            .expect("database connection mutex poisoned");
        let mut stmt = conn.prepare(sql).context("preparing statement")?;
        let mut rows = stmt.query(params).context("querying rows")?;
        let mut results = Vec::new();
        while let Some(row) = rows.next().context("advancing row")? {
            results.push(f(row)?);
        }
        Ok(results)
    }

    /// Query multiple rows with a limit, collecting them using the provided function.
    pub fn query_all_limit<T, P, F>(
        &self,
        sql: &str,
        params: P,
        limit: usize,
        f: F,
    ) -> Result<Vec<T>>
    where
        P: Params,
        F: Fn(&Row) -> Result<T>,
    {
        let conn = self
            .conn
            .lock()
            .expect("database connection mutex poisoned");
        let mut stmt = conn.prepare(sql).context("preparing statement")?;
        let mut rows = stmt.query(params).context("querying rows")?;
        let mut results = Vec::new();
        while let Some(row) = rows.next().context("advancing row")? {
            results.push(f(row)?);
            if results.len() >= limit {
                break;
            }
        }
        Ok(results)
    }

    /// Get the underlying connection for advanced operations (e.g., transactions).
    pub fn connection(&self) -> Arc<Mutex<Connection>> {
        self.conn.clone()
    }
}

/// Trait for converting a DuckDB row into a domain type.
pub trait FromRow: Sized {
    fn from_row(row: &Row) -> Result<Self>;
}

/// Extension trait for `QueryExecutor` to work with `FromRow` types.
pub trait QueryExecutorExt {
    fn query_row_row<T: FromRow, P: Params>(&self, sql: &str, params: P) -> Result<T>;
    fn query_row_optional_row<T: FromRow, P: Params>(
        &self,
        sql: &str,
        params: P,
    ) -> Result<Option<T>>;
    fn query_all_row<T: FromRow, P: Params>(&self, sql: &str, params: P) -> Result<Vec<T>>;
}

impl QueryExecutorExt for QueryExecutor {
    fn query_row_row<T: FromRow, P: Params>(&self, sql: &str, params: P) -> Result<T> {
        self.query_row(sql, params, T::from_row)
    }

    fn query_row_optional_row<T: FromRow, P: Params>(
        &self,
        sql: &str,
        params: P,
    ) -> Result<Option<T>> {
        self.query_row_optional(sql, params, T::from_row)
    }

    fn query_all_row<T: FromRow, P: Params>(&self, sql: &str, params: P) -> Result<Vec<T>> {
        self.query_all(sql, params, T::from_row)
    }
}

/// Helper to create a prepared statement for reuse.
pub struct PreparedStatement {
    stmt: Statement<'static>,
}

impl PreparedStatement {
    /// Prepare a statement from SQL.
    pub fn prepare(conn: &Arc<Mutex<Connection>>, sql: &str) -> Result<Self> {
        let conn_guard = conn.lock().expect("database connection mutex poisoned");
        // SAFETY: We extend the lifetime because the connection is kept alive by the Arc.
        // The statement must not outlive the QueryExecutor that owns the connection.
        let stmt = conn_guard.prepare(sql).context("preparing statement")?;
        Ok(Self {
            stmt: unsafe { std::mem::transmute::<Statement<'_>, Statement<'static>>(stmt) },
        })
    }

    /// Execute the prepared statement with parameters.
    pub fn execute<P: Params>(&mut self, params: P) -> Result<usize> {
        self.stmt
            .execute(params)
            .context("executing prepared statement")
    }

    /// Query a single row with the prepared statement.
    pub fn query_row<T, P, F>(&mut self, params: P, f: F) -> Result<T>
    where
        P: Params,
        F: FnOnce(&Row) -> Result<T>,
    {
        Ok(self.stmt.query_row(params, |row| {
            f(row).map_err(|e| duckdb::Error::ToSqlConversionFailure(e.into()))
        })?)
    }

    /// Query multiple rows with the prepared statement.
    pub fn query<P: Params>(&mut self, params: P) -> Result<duckdb::Rows<'_>> {
        self.stmt
            .query(params)
            .context("querying with prepared statement")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckdb::Connection;
    use std::sync::Arc;

    #[derive(Debug, PartialEq)]
    struct TestRow {
        id: i64,
        name: String,
    }

    impl FromRow for TestRow {
        fn from_row(row: &Row) -> Result<Self> {
            Ok(TestRow {
                id: row.get(0)?,
                name: row.get(1)?,
            })
        }
    }

    #[test]
    fn query_executor_basic_operations() -> Result<()> {
        let conn = Arc::new(Mutex::new(Connection::open_in_memory()?));
        conn.lock().unwrap().execute_batch(
            "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT);
             INSERT INTO test (id, name) VALUES (1, 'Alice'), (2, 'Bob'), (3, 'Carol');",
        )?;

        let executor = QueryExecutor::new(conn.clone());

        // Test execute
        let changed = executor.execute("INSERT INTO test (id, name) VALUES (4, 'Dave')", [])?;
        assert_eq!(changed, 1);

        // Test query_row
        let row: TestRow = executor.query_row(
            "SELECT id, name FROM test WHERE id = ?",
            [2i64],
            TestRow::from_row,
        )?;
        assert_eq!(
            row,
            TestRow {
                id: 2,
                name: "Bob".to_string()
            }
        );

        // Test query_row_optional - found
        let row: Option<TestRow> = executor.query_row_optional(
            "SELECT id, name FROM test WHERE id = ?",
            [3i64],
            TestRow::from_row,
        )?;
        assert_eq!(
            row,
            Some(TestRow {
                id: 3,
                name: "Carol".to_string()
            })
        );

        // Test query_row_optional - not found
        let row: Option<TestRow> = executor.query_row_optional(
            "SELECT id, name FROM test WHERE id = ?",
            [99i64],
            TestRow::from_row,
        )?;
        assert_eq!(row, None);

        // Test query_all
        let rows = executor.query_all(
            "SELECT id, name FROM test ORDER BY id",
            [],
            TestRow::from_row,
        )?;
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows[0],
            TestRow {
                id: 1,
                name: "Alice".to_string()
            }
        );
        assert_eq!(
            rows[3],
            TestRow {
                id: 4,
                name: "Dave".to_string()
            }
        );

        // Test query_all_limit
        let rows = executor.query_all_limit(
            "SELECT id, name FROM test ORDER BY id",
            [],
            2,
            TestRow::from_row,
        )?;
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            TestRow {
                id: 1,
                name: "Alice".to_string()
            }
        );
        assert_eq!(
            rows[1],
            TestRow {
                id: 2,
                name: "Bob".to_string()
            }
        );

        // Test execute_batch
        executor.execute_batch("INSERT INTO test (id, name) VALUES (5, 'Eve'); INSERT INTO test (id, name) VALUES (6, 'Frank');")?;
        let rows = executor.query_all(
            "SELECT id, name FROM test ORDER BY id",
            [],
            TestRow::from_row,
        )?;
        assert_eq!(rows.len(), 6);

        // Test QueryExecutorExt
        let row: TestRow =
            executor.query_row_row("SELECT id, name FROM test WHERE id = ?", [1i64])?;
        assert_eq!(
            row,
            TestRow {
                id: 1,
                name: "Alice".to_string()
            }
        );

        let row: Option<TestRow> =
            executor.query_row_optional_row("SELECT id, name FROM test WHERE id = ?", [99i64])?;
        assert_eq!(row, None);

        let rows: Vec<TestRow> =
            executor.query_all_row("SELECT id, name FROM test ORDER BY id LIMIT 2", [])?;
        assert_eq!(rows.len(), 2);

        Ok(())
    }

    #[test]
    fn prepared_statement_works() -> Result<()> {
        let conn = Arc::new(Mutex::new(Connection::open_in_memory()?));
        conn.lock().unwrap().execute_batch(
            "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT);
             INSERT INTO test (id, name) VALUES (1, 'Alice'), (2, 'Bob');",
        )?;

        let mut stmt = PreparedStatement::prepare(&conn, "SELECT id, name FROM test WHERE id = ?")?;

        let row: TestRow = stmt.query_row([1i64], TestRow::from_row)?;
        assert_eq!(
            row,
            TestRow {
                id: 1,
                name: "Alice".to_string()
            }
        );

        let row: TestRow = stmt.query_row([2i64], TestRow::from_row)?;
        assert_eq!(
            row,
            TestRow {
                id: 2,
                name: "Bob".to_string()
            }
        );

        Ok(())
    }
}
