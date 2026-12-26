//! Reading from the database what a request may need. Reading sends nothing;
//! what is sent is decided by [`super::compose`].

use std::sync::Arc;

use super::{plan_text, read_collections, read_key_samples, read_keys, read_mongo_samples, render_samples, Language, Schema};
use crate::db::meta::IndexInfo;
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
    let comments: std::collections::BTreeMap<String, String> = objects.tables.iter().map(|t| (t.name.clone(), t.comment.clone())).collect();
    let tables: Vec<String> = objects.tables.into_iter().map(|t| t.name).collect();
    let mut schema = Schema::new(&tables, &objects.views, &columns, &keys);
    for t in &mut schema.tables {
        t.comment = comments.get(&t.name).cloned().unwrap_or_default();
    }
    Ok(Arc::new(schema))
}

/// The indexes of each table besides its primary key, by table; none for one
/// that cannot be read.
pub async fn read_indexes(session: Arc<Session>, db: String, tables: Vec<String>) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = tables.into_iter().map(|t| (t, Vec::new())).collect();
    let Ok(mut c) = session.conn().await else { return out };
    if c.use_database(&db).await.is_err() {
        return out;
    }
    for (table, found) in &mut out {
        let indexes = c.indexes(&db, table).await.unwrap_or_default();
        *found = indexes.iter().filter(|i| !i.is_primary()).map(index_text).collect();
    }
    out
}

fn index_text(i: &IndexInfo) -> String {
    let columns: Vec<&str> = i.columns.iter().map(|c| c.name.as_str()).collect();
    format!("{}index {} ({})", if i.unique { "unique " } else { "" }, i.name, columns.join(", "))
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

/// What is described of a database, whatever kind it is.
pub async fn read_outline(session: Arc<Session>, db: String) -> Result<Arc<Schema>, String> {
    match Language::of(session.kind()) {
        Language::Sql => read_schema(session, db).await,
        Language::Mongo => read_collections(session, db).await,
        Language::Redis => read_keys(session, db).await,
    }
}

/// Sample data of the named entries of `outline`: rows, documents or keys.
/// Call only when the user allows sample rows.
pub async fn read_rows(session: Arc<Session>, db: String, outline: Arc<Schema>, names: Vec<String>) -> Vec<(String, String)> {
    match Language::of(session.kind()) {
        Language::Sql => read_samples(session, db, names).await,
        Language::Mongo => read_mongo_samples(session, db, names).await,
        Language::Redis => {
            let examples = |n: &String| outline.tables.iter().find(|t| t.name == *n).map(|t| t.examples.clone()).unwrap_or_default();
            let patterns = names.iter().map(|n| (n.clone(), examples(n))).collect();
            read_key_samples(session, db, patterns).await
        }
    }
}

/// The execution plan of `sql`, which must have passed
/// [`super::explainable`].
pub async fn read_plan(c: &mut Connection, sql: &str) -> Result<String, String> {
    c.explain(sql).await.map(|p| plan_text(&p)).map_err(|e| e.to_string())
}
