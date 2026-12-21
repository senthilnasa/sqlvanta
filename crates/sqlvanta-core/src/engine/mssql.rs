//! SQL Server driver (STUB: to be implemented).
//!
//! Contract: see `engine/mod.rs`. Every public method below must keep its
//! signature; return `Error::Unsupported` for operations the engine lacks.
#![allow(clippy::all, unused)]

use std::collections::BTreeMap;

use crate::db::data::{ApplyReport, BrowseRequest, Page, RowChange};
use crate::db::ddl::TableDesign;
use crate::db::meta::{CheckInfo, ColumnInfo, DatabaseInfo, DbObjects, ForeignKeyInfo, IndexInfo, ObjectKind};
use crate::db::{CancelToken, ExecOptions, ResultSet, ServerInfo, StatementOutcome, TestReport};
use crate::profile::{ConnectionProfile, EngineKind};
use crate::{Error, Result};

fn na() -> Error {
    super::unsupported(EngineKind::SqlServer, "this operation (driver not implemented yet)")
}

pub struct MsSession {
    pub profile: ConnectionProfile,
    pub info: ServerInfo,
}

impl MsSession {
    pub async fn test(profile: &ConnectionProfile, password: Option<&str>) -> Result<TestReport> {
        let _ = profile;
        Err(na())
    }
    pub async fn connect(profile: ConnectionProfile, password: Option<&str>) -> Result<Self> {
        let _ = profile;
        Err(na())
    }
    pub async fn conn(&self) -> Result<MsConn> {
        Err(na())
    }
    pub async fn dedicated(&self, timeout_secs: u64) -> Result<MsConn> {
        let _ = timeout_secs;
        Err(na())
    }
    pub async fn cancel(&self, id: u64) -> Result<()> {
        let _ = id;
        Err(na())
    }
    pub async fn disconnect(self) {}
}

pub struct MsConn {}

impl MsConn {
    pub fn id(&self) -> u64 {
        0
    }

    pub async fn execute_script(
        &mut self,
        script: &str,
        opts: &ExecOptions,
        cancel: &CancelToken,
        on_progress: impl FnMut(usize, usize) + Send,
    ) -> Vec<StatementOutcome> {
        let _ = (script, opts, cancel, on_progress);
        Vec::new()
    }
    pub async fn list_databases(&mut self) -> Result<Vec<DatabaseInfo>> { Err(na()) }
    pub async fn list_objects(&mut self, db: &str) -> Result<DbObjects> { let _ = db; Err(na()) }
    pub async fn columns(&mut self, db: &str, table: &str) -> Result<Vec<ColumnInfo>> { let _ = (db, table); Err(na()) }
    pub async fn all_columns(&mut self, db: &str) -> Result<BTreeMap<String, Vec<ColumnInfo>>> { let _ = db; Err(na()) }
    pub async fn indexes(&mut self, db: &str, table: &str) -> Result<Vec<IndexInfo>> { let _ = (db, table); Err(na()) }
    pub async fn foreign_keys(&mut self, db: &str, table: &str) -> Result<Vec<ForeignKeyInfo>> { let _ = (db, table); Err(na()) }
    pub async fn all_foreign_keys(&mut self, db: &str) -> Result<Vec<ForeignKeyInfo>> { let _ = db; Err(na()) }
    pub async fn check_constraints(&mut self, db: &str, table: &str) -> Result<Vec<CheckInfo>> { let _ = (db, table); Err(na()) }
    pub async fn show_create(&mut self, kind: ObjectKind, db: &str, name: &str) -> Result<String> { let _ = (kind, db, name); Err(na()) }
    pub async fn primary_key(&mut self, db: &str, table: &str) -> Result<Vec<String>> { let _ = (db, table); Err(na()) }
    pub async fn browse(&mut self, req: &BrowseRequest) -> Result<Page> { let _ = req; Err(na()) }
    pub async fn apply_changes(&mut self, db: &str, table: &str, changes: &[RowChange], whole_row: bool) -> Result<ApplyReport> { let _ = (db, table, changes, whole_row); Err(na()) }
    pub fn preview_changes(&self, db: &str, table: &str, changes: &[RowChange], whole_row: bool, numeric: &[String]) -> String { let _ = (db, table, changes, whole_row, numeric); String::new() }
    pub async fn use_database(&mut self, db: &str) -> Result<()> { let _ = db; Err(na()) }
    pub async fn current_database(&mut self) -> Result<Option<String>> { Err(na()) }
    pub async fn explain(&mut self, sql: &str) -> Result<ResultSet> { let _ = sql; Err(na()) }
    pub async fn explain_json(&mut self, sql: &str) -> Result<String> { let _ = sql; Err(na()) }
    pub async fn processlist(&mut self) -> Result<ResultSet> { Err(na()) }
    pub async fn kill(&mut self, id: u64, query_only: bool) -> Result<()> { let _ = (id, query_only); Err(na()) }
    pub async fn status(&mut self) -> Result<Vec<(String, String)>> { Err(na()) }
    pub async fn table_design(&mut self, db: &str, table: &str) -> Result<TableDesign> { let _ = (db, table); Err(na()) }
    pub fn design_sql(&self, db: &str, old: Option<&TableDesign>, new: &TableDesign) -> Result<Vec<String>> { let _ = (db, old, new); Err(na()) }
}
