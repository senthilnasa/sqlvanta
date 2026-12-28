//! Running scripts: rows, affected counts, `DBMS_OUTPUT`, compile errors and
//! the client-side autocommit.

use std::time::{Duration, Instant};

use ::oracle::sql_type::{OracleType, ToSql};
use ::oracle::{Connection as Client, SqlValue, StatementType};

use super::client::{is_cancel, message_of};
use super::{editable, map_err, query, serialize, split, text, OraConn};
use crate::db::{CancelToken, Cell, ColumnMeta, ExecOptions, ResultSet, StatementOutcome};
use crate::sql::splitter::Statement;
use crate::sql::text::words;
use crate::{Error, Result};

/// Lines of `DBMS_OUTPUT` shown per statement.
const OUTPUT_LINES: usize = 5_000;

pub(super) fn type_name(t: &OracleType) -> String {
    t.to_string()
}

fn is_numeric(t: &OracleType) -> bool {
    matches!(
        t,
        OracleType::Number(..)
            | OracleType::Float(_)
            | OracleType::BinaryFloat
            | OracleType::BinaryDouble
            | OracleType::Int64
            | OracleType::UInt64
    )
}

fn is_binary(t: &OracleType) -> bool {
    matches!(t, OracleType::Raw(_) | OracleType::LongRaw | OracleType::BLOB)
}

/// A fetched value, exactly as the server formats it.
pub(super) fn cell(v: &SqlValue, t: &OracleType) -> Result<Cell> {
    value(v, t).map_err(map_err)
}

fn value(v: &SqlValue, t: &OracleType) -> ::oracle::Result<Cell> {
    if v.is_null()? {
        return Ok(Cell::Null);
    }
    Ok(if is_binary(t) { Cell::Bytes(v.get::<Vec<u8>>()?) } else { Cell::Text(v.get::<String>()?) })
}

/// Every row of a query, one at a time, until `f` returns false.
pub(crate) fn for_each_row(c: &Client, sql: &str, mut f: impl FnMut(&[Cell]) -> bool) -> Result<()> {
    let mut stmt = c.statement(sql).fetch_array_size(100).build().map_err(map_err)?;
    let none: &[&dyn ToSql] = &[];
    let rows = stmt.query(none).map_err(map_err)?;
    let types: Vec<OracleType> = rows.column_info().iter().map(|i| i.oracle_type().clone()).collect();
    for row in rows {
        let row = row.map_err(map_err)?;
        let cells = row.sql_values().iter().zip(&types).map(|(v, t)| cell(v, t)).collect::<Result<Vec<_>>>()?;
        if !f(&cells) {
            break;
        }
    }
    Ok(())
}

/// Words that start a statement which changes data and therefore has to be
/// committed when autocommit is on.
fn changes_data(kind: StatementType) -> bool {
    matches!(
        kind,
        StatementType::Insert
            | StatementType::Update
            | StatementType::Delete
            | StatementType::Merge
            | StatementType::Begin
            | StatementType::Declare
            | StatementType::Call
    )
}

/// What one statement did.
#[derive(Default)]
struct Ran {
    sets: Vec<ResultSet>,
    affected: u64,
    warning: Option<String>,
    kind: Option<StatementType>,
}

/// The result of a query; `real` names the columns that were turned into text.
fn read_set(stmt: &mut ::oracle::Statement, row_limit: usize, real: &[Option<&'static str>]) -> ::oracle::Result<ResultSet> {
    let none: &[&dyn ToSql] = &[];
    let rows = stmt.query(none)?;
    let types: Vec<OracleType> = rows.column_info().iter().map(|i| i.oracle_type().clone()).collect();
    let columns = rows
        .column_info()
        .iter()
        .enumerate()
        .map(|(n, i)| ColumnMeta {
            name: i.name().to_string(),
            org_name: String::new(),
            table: String::new(),
            org_table: String::new(),
            schema: String::new(),
            type_name: real.get(n).copied().flatten().map_or_else(|| type_name(i.oracle_type()), str::to_string),
            numeric: is_numeric(i.oracle_type()),
            binary: is_binary(i.oracle_type()),
            primary_key: false,
            not_null: !i.nullable(),
            auto_increment: false,
            unsigned: false,
        })
        .collect();
    let mut set = ResultSet { columns, ..Default::default() };
    for row in rows {
        let row = row?;
        set.total_rows += 1;
        if row_limit > 0 && set.rows.len() >= row_limit {
            // Stop here: reading the rest could take arbitrarily long.
            set.truncated = true;
            break;
        }
        let values = row.sql_values();
        set.rows.push(values.iter().zip(&types).map(|(v, t)| value(v, t)).collect::<::oracle::Result<_>>()?);
    }
    Ok(set)
}

fn fetch(c: &Client, sql: &str, row_limit: usize) -> Result<Ran> {
    let mut stmt = c.statement(sql).fetch_array_size(200).build().map_err(map_err)?;
    let kind = stmt.statement_type();
    if stmt.bind_count() > 0 && !stmt.is_ddl() && !matches!(kind, StatementType::Create | StatementType::Alter) {
        return Err(Error::invalid(format!(
            "The statement has bind variables ({}); replace them with values",
            stmt.bind_names().join(", ")
        )));
    }
    let none: &[&dyn ToSql] = &[];
    let mut ran = Ran { kind: Some(kind), ..Default::default() };
    if stmt.is_query() {
        let set = match read_set(&mut stmt, row_limit, &[]) {
            // Run again with what the driver cannot read turned into text.
            Err(e) if serialize::needed(&e) => {
                let (again, types) = serialize::rewrite(c, sql)?;
                let mut wrapped = c.statement(&again).fetch_array_size(200).build().map_err(map_err)?;
                read_set(&mut wrapped, row_limit, &types).map_err(map_err)?
            }
            set => set.map_err(map_err)?,
        };
        let mut set = set;
        // Without it the result is only read-only.
        let _ = editable::annotate(c, sql, &mut set);
        ran.sets.push(set);
    } else {
        stmt.execute(none).map_err(map_err)?;
        if matches!(kind, StatementType::Insert | StatementType::Update | StatementType::Delete | StatementType::Merge) {
            ran.affected = stmt.row_count().map_err(map_err)?;
        }
        ran.warning = c.last_warning().map(|w| w.to_string());
    }
    Ok(ran)
}

/// What `DBMS_OUTPUT` collected.
fn output(c: &Client) -> Result<String> {
    let mut stmt = c
        .statement(&format!(
            "DECLARE l VARCHAR2(32767); s INTEGER; t CLOB; n PLS_INTEGER := 0; BEGIN \
             LOOP DBMS_OUTPUT.GET_LINE(l, s); EXIT WHEN s <> 0 OR n >= {OUTPUT_LINES}; t := t || l || CHR(10); n := n + 1; END LOOP; \
             :1 := t; END;"
        ))
        .build()
        .map_err(map_err)?;
    stmt.bind(1, &OracleType::CLOB).map_err(map_err)?;
    let none: &[&dyn ToSql] = &[];
    stmt.execute(none).map_err(map_err)?;
    let t: Option<String> = stmt.bind_value(1).map_err(map_err)?;
    Ok(t.unwrap_or_default().trim_end_matches('\n').to_string())
}

/// `(type, owner, name)` of the stored code a `CREATE` statement makes.
fn created_object(sql: &str) -> Option<(String, Option<String>, String)> {
    use crate::sql::text::{pieces, Kind};
    let mut it = pieces(sql).into_iter().filter(|p| !matches!(p.kind, Kind::Comment)).peekable();
    let name = |p: &crate::sql::text::Piece| match p.text(sql).strip_prefix('"') {
        Some(q) => q.trim_end_matches('"').to_string(),
        None => p.text(sql).to_uppercase(),
    };
    let upper = |p: &crate::sql::text::Piece| p.text(sql).to_uppercase();
    it.next().filter(|p| upper(p) == "CREATE")?;
    let mut kind = upper(&it.next()?);
    while matches!(kind.as_str(), "OR" | "REPLACE" | "EDITIONABLE" | "NONEDITIONABLE" | "FORCE" | "NOFORCE") {
        kind = upper(&it.next()?);
    }
    let mut first = it.next()?;
    if matches!(kind.as_str(), "PACKAGE" | "TYPE") && upper(&first) == "BODY" {
        kind = format!("{kind} BODY");
        first = it.next()?;
    }
    if it.peek().is_some_and(|p| p.text(sql) == ".") {
        it.next();
        let second = it.next()?;
        return Some((kind, Some(name(&first)), name(&second)));
    }
    Some((kind, None, name(&first)))
}

/// The lines of `ALL_ERRORS` for what `sql` created.
fn compile_errors(c: &Client, sql: &str) -> Result<String> {
    let Some((kind, owner, name)) = created_object(sql) else { return Ok(String::new()) };
    let rows = query(
        c,
        "SELECT line, position, text FROM all_errors WHERE owner = NVL(:1, SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')) \
         AND name = :2 AND type = :3 ORDER BY sequence",
        &[text(owner.as_deref().unwrap_or("")), text(&name), text(&kind)],
    )?;
    Ok(rows
        .iter()
        .map(|r| format!("Line {}:{} {}", super::s(r, 0), super::s(r, 1), super::s(r, 2).trim_end()))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Statements a read-only connection may run.
pub(super) fn allowed_read_only(sql: &str) -> bool {
    // Comments, q'[…]' strings and quoted names are not keywords.
    let w = crate::sql::classify::oracle_words(sql);
    let at = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
    let has = |x: &str| w.iter().any(|y| y == x);
    match at(0) {
        "SELECT" => !(has("FOR") && has("UPDATE")),
        // PL/SQL in a WITH clause could write through an autonomous transaction.
        "WITH" => !matches!(at(1), "FUNCTION" | "PROCEDURE") && !["INSERT", "UPDATE", "DELETE", "MERGE"].iter().any(|k| has(k)),
        "COMMIT" | "ROLLBACK" | "SAVEPOINT" => true,
        "SET" => at(1) == "TRANSACTION" && !has("WRITE"),
        "ALTER" => at(1) == "SESSION" && at(2) == "SET",
        _ => false,
    }
}

/// `SET AUTOCOMMIT ON|OFF`, which only the client knows.
fn autocommit_command(sql: &str) -> Option<bool> {
    let w = words(sql);
    let w: Vec<&str> = w.iter().map(String::as_str).filter(|w| *w != "=" && *w != ";").collect();
    match w.as_slice() {
        ["SET", "AUTOCOMMIT" | "AUTOC" | "AUTO", v] => match *v {
            "ON" | "1" | "TRUE" | "IMMEDIATE" => Some(true),
            "OFF" | "0" | "FALSE" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

impl OraConn {
    fn outcome(st: &Statement) -> StatementOutcome {
        StatementOutcome {
            sql: st.sql.clone(),
            line: st.line,
            start: st.start,
            end: st.end,
            duration: Duration::ZERO,
            result_sets: Vec::new(),
            affected_rows: 0,
            last_insert_id: None,
            warnings: 0,
            info: String::new(),
            error: None,
            error_code: None,
            warning_list: Vec::new(),
            transfer: Duration::ZERO,
        }
    }

    pub async fn execute_script(
        &mut self,
        script: &str,
        opts: &ExecOptions,
        cancel: &CancelToken,
        mut on_progress: impl FnMut(usize, usize) + Send,
    ) -> Vec<StatementOutcome> {
        let statements = split(script);
        let total = statements.len();
        let mut out = Vec::with_capacity(total);
        for (idx, st) in statements.into_iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            let started = Instant::now();
            let mut outcome = Self::outcome(&st);
            let res = self.run_statement(&st.sql, opts).await;
            outcome.duration = started.elapsed();
            let mut stop = false;
            match res {
                Ok((ran, printed, problems)) => {
                    outcome.result_sets = ran.sets;
                    outcome.affected_rows = ran.affected;
                    outcome.info = printed;
                    if let Some(w) = ran.warning {
                        outcome.warnings = 1;
                        outcome.warning_list.push(("Warning".into(), 0, w));
                    }
                    if !problems.is_empty() {
                        outcome.error = Some(format!("Created with compilation errors:\n{problems}"));
                        stop = opts.stop_on_error;
                    }
                }
                Err((e, printed)) => {
                    let cancelled = (is_cancel(&e) || e.is_connection_lost()) && cancel.is_cancelled();
                    outcome.info = printed;
                    outcome.error_code = e.server_code();
                    outcome.error = Some(if cancelled { "Query cancelled by user".into() } else { message_of(&e) });
                    stop = opts.stop_on_error || e.is_connection_lost() || cancelled;
                }
            }
            out.push(outcome);
            on_progress(idx + 1, total);
            if stop {
                break;
            }
        }
        out
    }

    /// One statement: its result, `DBMS_OUTPUT` and compile errors.
    async fn run_statement(&mut self, sql: &str, opts: &ExecOptions) -> std::result::Result<(Ran, String, String), (Error, String)> {
        let plain = |e: Error| (e, String::new());
        if let Some(on) = autocommit_command(sql) {
            self.autocommit = on;
            if on {
                self.explicit = false;
                self.call(|c| c.commit().map_err(map_err)).await.map_err(plain)?;
            }
            return Ok((Ran::default(), String::new(), String::new()));
        }
        if opts.read_only && !allowed_read_only(sql) {
            return Err(plain(Error::invalid("This connection is read-only: only SELECT and statements that change nothing are allowed")));
        }
        if !self.output_on {
            self.call(|c| super::execute(c, "BEGIN DBMS_OUTPUT.ENABLE(NULL); END;", &[]).map(drop)).await.map_err(plain)?;
            self.output_on = true;
        }
        let w = words(sql);
        let at = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
        let (first, second) = (at(0).to_string(), at(1).to_string());
        let commit = self.autocommit && !self.explicit;
        let (sql, limit) = (sql.to_string(), opts.row_limit);
        let plsql = super::split::is_plsql(&sql, 0);
        // A query of a read-only connection gets a read-only transaction, so
        // that the server refuses what a function in it tries to write.
        let guard = opts.read_only && !self.explicit && matches!(first.as_str(), "SELECT" | "WITH");
        let result = self
            .call(move |c| {
                if guard {
                    c.rollback().map_err(map_err)?;
                    super::execute(c, "SET TRANSACTION READ ONLY", &[])?;
                }
                let result = fetch(c, &sql, limit);
                let writes = result.as_ref().ok().and_then(|r| r.kind).is_some_and(changes_data) || result.is_err();
                if commit && writes {
                    let end = if result.is_ok() { c.commit() } else { c.rollback() };
                    end.map_err(map_err)?;
                }
                // Output of a failed block is what explains the failure.
                let printed = output(c).unwrap_or_default();
                let problems = match &result {
                    Ok(r) if plsql && r.warning.is_some() => compile_errors(c, &sql)?,
                    _ => String::new(),
                };
                if guard {
                    c.rollback().map_err(map_err)?;
                }
                Ok((result, printed, problems))
            })
            .await
            .map_err(plain)?;
        let (result, printed, problems) = result;
        let ran = match result {
            Ok(r) => r,
            Err(e) => return Err((e, printed)),
        };
        // Follow the transaction the statement opened or ended.
        match (first.as_str(), second.as_str()) {
            ("SET", "TRANSACTION") | ("SAVEPOINT", _) => self.explicit = true,
            ("COMMIT", _) => self.explicit = false,
            ("ROLLBACK", _) if !w.iter().any(|x| x == "TO") => self.explicit = false,
            // DDL commits by itself.
            _ if matches!(ran.kind, Some(StatementType::Create | StatementType::Alter | StatementType::Drop)) && second != "SESSION" => {
                self.explicit = false
            }
            _ => {}
        }
        // A successful compile needs no warning of its own when errors are listed.
        let ran = if problems.is_empty() { ran } else { Ran { warning: None, ..ran } };
        Ok((ran, printed, problems))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_statements() {
        for ok in ["select * from t", "with a as (select 1 from dual) select * from a", "commit", "alter session set current_schema = x"] {
            assert!(allowed_read_only(ok), "{ok}");
        }
        for no in [
            "begin delete from t; end;",
            "select * from t for update",
            "insert into t values (1)",
            "set transaction read write",
            "alter system kill session '1,2'",
            "with function f return number is begin return 1; end; select f from dual",
            "call p()",
        ] {
            assert!(!allowed_read_only(no), "{no}");
        }
    }

    #[test]
    fn created_objects() {
        let o = created_object("create or replace package body \"Shop\".pkg as end;").unwrap();
        assert_eq!(o, ("PACKAGE BODY".into(), Some("Shop".into()), "PKG".into()));
        assert_eq!(created_object("CREATE PROCEDURE p IS BEGIN NULL; END;").unwrap(), ("PROCEDURE".into(), None, "P".into()));
    }

    #[test]
    fn autocommit_words() {
        assert_eq!(autocommit_command("set autocommit off"), Some(false));
        assert_eq!(autocommit_command("SET AUTOCOMMIT = ON"), Some(true));
        assert_eq!(autocommit_command("set transaction read only"), None);
    }
}
