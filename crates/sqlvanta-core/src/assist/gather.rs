//! Reading from the database what a request may need. Reading sends nothing;
//! what is sent is decided by [`super::compose`].

use std::sync::Arc;

use super::{plan_text, render_samples, Schema};
use crate::db::{CancelToken, ExecOptions};
use crate::engine::{Connection, Session};

const SAMPLE_ROWS: u64 = 3;

/// Table and column names and keys of one database.
pub async fn read_schema(session: Arc<Session>, db: String) -> Result<Arc<Schema>, String> {
    let e = |e: crate::Error| e.to_string();
    let mut c = session.conn().await.map_err(e)?;
    let objects = c.list_objects(&db).await.map_err(e)?;
    let columns = c.all_columns(&db).await.map_err(e)?;
    let keys = c.all_foreign_keys(&db).await.unwrap_or_default();
    let tables: Vec<String> = objects.tables.into_iter().map(|t| t.name).collect();
    Ok(Arc::new(Schema::new(&tables, &objects.views, &columns, &keys)))
}

/// A few rows of each table, by table. One that cannot be read, or is empty,
/// gives empty text.
pub async fn read_samples(session: Arc<Session>, db: String, tables: Vec<String>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = tables.into_iter().map(|t| (t, String::new())).collect();
    let Ok(mut c) = session.conn().await else { return out };
    // SQL Server names tables relative to the current database.
    if c.use_database(&db).await.is_err() {
        return out;
    }
    let opts = ExecOptions { row_limit: SAMPLE_ROWS as usize, stop_on_error: true, read_only: true };
    for (table, rows) in &mut out {
        let sql = session.dialect().select_limit(&db, table, SAMPLE_ROWS);
        let done = c.execute_script(&sql, &opts, &CancelToken::new(), |_, _| {}).await;
        if let Some(set) = done.into_iter().next().and_then(|o| o.result_sets.into_iter().next()) {
            if !set.rows.is_empty() {
                *rows = render_samples(table, &set);
            }
        }
    }
    out
}

/// The execution plan of `sql`, which must have passed
/// [`super::explainable`].
pub async fn read_plan(c: &mut Connection, sql: &str) -> Result<String, String> {
    c.explain(sql).await.map(|p| plan_text(&p)).map_err(|e| e.to_string())
}
