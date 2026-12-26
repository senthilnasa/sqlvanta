//! Where imported rows come from, and reading them in the background.

use crate::i18n::tr;
use std::path::PathBuf;
use std::sync::Arc;

use sqlvanta_core::engine::{Dialect, Session};
use sqlvanta_core::io::import::{describe_table, query_source, select_sql, Detector, FileOptions, NewTable, Record, RowSource};
use sqlvanta_core::io::reader;

const PREVIEW_ROWS: usize = 50;

/// An ODBC table; empty on systems without ODBC support.
// ODBC sources exist on Windows only.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Default)]
pub struct OdbcRef {
    pub connection: String,
    #[cfg(windows)]
    pub table: Option<(sqlvanta_core::io::odbc::Source, sqlvanta_core::io::odbc::OdbcTable)>,
}

/// One table's worth of source rows.
#[derive(Clone)]
pub enum SourceSpec {
    File {
        path: PathBuf,
        opts: FileOptions,
    },
    /// A table of an open connection, or `query` when it is not empty.
    Db {
        session: Arc<Session>,
        db: String,
        table: String,
        where_clause: String,
        query: String,
    },
    // ODBC sources exist on Windows only.
    #[cfg_attr(not(windows), allow(dead_code))]
    Odbc {
        from: OdbcRef,
        where_clause: String,
        query: String,
    },
}

impl SourceSpec {
    /// Whether rows are read from a server table that can be changed
    /// afterwards.
    pub fn is_table(&self) -> bool {
        match self {
            SourceSpec::File { .. } => false,
            SourceSpec::Db { query, .. } => query.is_empty(),
            #[cfg(windows)]
            SourceSpec::Odbc { from, query, .. } => query.is_empty() && from.table.is_some(),
            #[cfg(not(windows))]
            SourceSpec::Odbc { .. } => false,
        }
    }
}

#[cfg(windows)]
fn odbc_sql(from: &OdbcRef, where_clause: &str, query: &str) -> Result<String, String> {
    if !query.trim().is_empty() {
        return Ok(query.trim().to_string());
    }
    let (source, table) = from.table.as_ref().ok_or(tr("No table chosen"))?;
    let mut sql = format!("SELECT * FROM {}", source.table_sql(table));
    if !where_clause.trim().is_empty() {
        sql.push_str(&format!(" WHERE {}", where_clause.trim()));
    }
    Ok(sql)
}

/// Columns and a stream of every row.
pub async fn open(spec: &SourceSpec) -> Result<(Vec<String>, RowSource), String> {
    let e = |e: sqlvanta_core::Error| e.to_string();
    match spec {
        SourceSpec::File { path, opts } => {
            let r = reader::open(path, opts).map_err(e)?;
            Ok((r.columns.clone(), r.into()))
        }
        SourceSpec::Db { session, db, table, where_clause, query } => {
            let sql = match query.trim() {
                "" => select_sql(session.dialect(), db, table, &[], where_clause),
                q => q.to_string(),
            };
            query_source(session.clone(), db.clone(), sql).await.map_err(e)
        }
        #[cfg(windows)]
        SourceSpec::Odbc { from, where_clause, query } => {
            let sql = odbc_sql(from, where_clause, query)?;
            sqlvanta_core::io::odbc::stream(from.connection.clone(), sql).await.map_err(e)
        }
        #[cfg(not(windows))]
        SourceSpec::Odbc { .. } => Err(tr("ODBC sources are available on Windows").into()),
    }
}

/// What a source looks like: its columns, first rows and the table it would
/// become.
#[derive(Clone)]
pub struct Loaded {
    pub columns: Vec<String>,
    pub preview: Vec<Record>,
    pub design: NewTable,
}

/// Read a source once, detecting column types (server tables keep their own).
pub async fn inspect(spec: &SourceSpec, dialect: Dialect) -> Result<Loaded, String> {
    let e = |e: sqlvanta_core::Error| e.to_string();
    let described = match spec {
        SourceSpec::Db { session, db, table, query, .. } if query.is_empty() => {
            let mut c = session.dedicated(0).await.map_err(e)?;
            Some(describe_table(&mut c, db, table, dialect).await.map_err(e)?)
        }
        #[cfg(windows)]
        SourceSpec::Odbc { from, query, .. } if query.is_empty() => match &from.table {
            Some((source, table)) => Some(sqlvanta_core::io::odbc::describe(&from.connection, source, table, dialect).map_err(e)?),
            None => None,
        },
        _ => None,
    };
    let (columns, mut rows) = open(spec).await?;
    let mut preview = Vec::new();
    let mut detectors = vec![Detector::default(); columns.len()];
    while let Some(r) = rows.next().await {
        let r = r.map_err(e)?;
        if described.is_none() {
            detectors.iter_mut().zip(&r.values).for_each(|(d, v)| d.add(v));
        }
        if preview.len() < PREVIEW_ROWS {
            preview.push(r);
        } else if described.is_some() {
            break;
        }
    }
    let design = match described {
        Some(d) if d.columns.len() == columns.len() => d,
        _ => NewTable::detect(&columns, &detectors, dialect),
    };
    Ok(Loaded { columns, preview, design })
}
