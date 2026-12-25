//! Sessions, server status and execution plans.
//!
//! The session list, the dashboard and killing read the `V$` views, which
//! need `SELECT_CATALOG_ROLE` (or grants on them) and `ALTER SYSTEM`.

use serde_json::{json, Value};

use super::{execute, num, query, s, text, OraConn};
use crate::db::{Cell, ColumnMeta, ResultSet};
use crate::{Error, Result};

/// What to say when the dictionary views are out of reach.
pub const NO_V_VIEWS: &str =
    "This user may not read the V$ views. Ask a DBA for SELECT_CATALOG_ROLE (or SELECT on V_$SESSION, V_$SYSSTAT, V_$INSTANCE).";

/// ORA-00942 / ORA-01031 on the `V$` views mean missing grants.
fn permission(e: Error) -> Error {
    match e {
        Error::Server { code: 942 | 1031, .. } => Error::invalid(NO_V_VIEWS),
        other => other,
    }
}

fn column(name: &str, numeric: bool) -> ColumnMeta {
    ColumnMeta {
        name: name.to_string(),
        org_name: String::new(),
        table: String::new(),
        org_table: String::new(),
        schema: String::new(),
        type_name: if numeric { "NUMBER" } else { "VARCHAR2" }.into(),
        numeric,
        binary: false,
        primary_key: false,
        not_null: false,
        auto_increment: false,
        unsigned: false,
    }
}

fn table(headers: &[(&str, bool)], rows: Vec<Vec<Option<String>>>) -> ResultSet {
    ResultSet {
        columns: headers.iter().map(|(n, num)| column(n, *num)).collect(),
        total_rows: rows.len() as u64,
        rows: rows.into_iter().map(|r| r.into_iter().map(|v| v.map(Cell::Text).unwrap_or(Cell::Null)).collect()).collect(),
        ..Default::default()
    }
}

/// One line of `PLAN_TABLE`.
struct Step {
    id: u64,
    parent: Option<u64>,
    node: Value,
}

/// The plan as the JSON the plan view reads: `[{"Plan": {...}}]`.
fn tree(steps: &[Step], parent: Option<u64>) -> Vec<Value> {
    steps
        .iter()
        .filter(|s| s.parent == parent)
        .map(|s| {
            let mut n = s.node.clone();
            let children = tree(steps, Some(s.id));
            if !children.is_empty() {
                n["Plans"] = Value::Array(children);
            }
            n
        })
        .collect()
}

impl OraConn {
    /// Fill `PLAN_TABLE` for `sql` without running it, then read and clear it.
    async fn plan<T: Send + 'static>(
        &mut self,
        sql: &str,
        read: impl FnOnce(&::oracle::Connection, &str) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let statements = super::split(sql);
        let [only] = statements.as_slice() else { return Err(Error::invalid("Explain one statement at a time")) };
        let sql = only.sql.clone();
        let id = format!("sqlvanta_{}", self.id());
        let commit = self.autocommit && !self.explicit;
        self.call(move |c| {
            execute(c, &format!("EXPLAIN PLAN SET STATEMENT_ID = '{id}' FOR {sql}"), &[])?;
            let out = read(c, &id);
            execute(c, "DELETE FROM plan_table WHERE statement_id = :1", &[text(&id)])?;
            if commit {
                c.commit().map_err(super::map_err)?;
            }
            out
        })
        .await
    }

    /// The plan as `DBMS_XPLAN` prints it.
    pub async fn explain(&mut self, sql: &str) -> Result<ResultSet> {
        let rows = self
            .plan(sql, |c, id| {
                query(c, "SELECT plan_table_output FROM TABLE(DBMS_XPLAN.DISPLAY('PLAN_TABLE', :1, 'TYPICAL'))", &[text(id)])
            })
            .await?;
        Ok(table(&[("PLAN_TABLE_OUTPUT", false)], rows))
    }

    /// The plan as a tree (the statement is not run).
    pub async fn explain_json(&mut self, sql: &str) -> Result<String> {
        let rows = self
            .plan(sql, |c, id| {
                query(
                    c,
                    "SELECT id, parent_id, operation, options, object_name, object_owner, cost, cardinality, bytes, \
                     access_predicates, filter_predicates FROM plan_table WHERE statement_id = :1 ORDER BY id",
                    &[text(id)],
                )
            })
            .await?;
        let steps: Vec<Step> = rows
            .iter()
            .map(|r| {
                let mut node = json!({ "Node Type": format!("{} {}", s(r, 2), s(r, 3)).trim() });
                for (key, i) in [("Relation Name", 4), ("Schema", 5), ("Access Predicates", 9), ("Filter Predicates", 10)] {
                    if let Some(v) = &r[i] {
                        node[key] = json!(v);
                    }
                }
                for (key, i) in [("Total Cost", 6), ("Plan Rows", 7), ("Bytes", 8)] {
                    if r[i].is_some() {
                        node[key] = json!(num(r, i));
                    }
                }
                Step { id: num(r, 0), parent: r[1].as_ref().map(|_| num(r, 1)), node }
            })
            .collect();
        let root = tree(&steps, None).into_iter().next().ok_or_else(|| Error::invalid("EXPLAIN PLAN returned nothing"))?;
        Ok(json!([{ "Plan": root }]).to_string())
    }

    pub async fn processlist(&mut self) -> Result<ResultSet> {
        let rows = self
            .rows(
                "SELECT s.sid, s.username, s.machine, s.schemaname, s.status, s.last_call_et, \
                 s.event, q.sql_text, s.serial#, s.program \
                 FROM v$session s LEFT JOIN v$sql q ON q.sql_id = s.sql_id AND q.child_number = s.sql_child_number \
                 WHERE s.type = 'USER' AND s.sid <> TO_NUMBER(SYS_CONTEXT('USERENV', 'SID')) \
                 ORDER BY CASE s.status WHEN 'ACTIVE' THEN 0 ELSE 1 END, s.last_call_et DESC",
                Vec::new(),
            )
            .await
            .map_err(permission)?;
        Ok(table(
            &[
                ("Id", true),
                ("User", false),
                ("Host", false),
                ("db", false),
                ("Command", false),
                ("Time", true),
                ("State", false),
                ("Info", false),
                ("Serial", true),
                ("Program", false),
            ],
            rows,
        ))
    }

    /// `query_only`: cancel the running statement (18c+); otherwise end the
    /// session.
    pub async fn kill(&mut self, id: u64, query_only: bool) -> Result<()> {
        if query_only && self.major < 18 {
            return Err(Error::invalid("Cancelling another session's statement needs Oracle 18c or newer; kill the session instead"));
        }
        let sid = id.to_string();
        let serial = self
            .rows("SELECT serial# FROM v$session WHERE sid = :1", vec![text(&sid)])
            .await
            .map_err(permission)?
            .first()
            .map(|r| num(r, 0))
            .ok_or_else(|| Error::invalid(format!("Session {id} no longer exists")))?;
        // Numbers only, so nothing can be added to the statement.
        let sql = if query_only {
            format!("ALTER SYSTEM CANCEL SQL '{id}, {serial}'")
        } else {
            format!("ALTER SYSTEM KILL SESSION '{id},{serial}' IMMEDIATE")
        };
        self.call(move |c| match execute(c, &sql, &[]) {
            Ok(_) => Ok(()),
            Err(Error::Server { code: 1031, .. }) => Err(Error::invalid("Ending sessions needs the ALTER SYSTEM privilege")),
            // "Session marked for kill": it ends as soon as it can.
            Err(Error::Server { code: 31, .. }) => Ok(()),
            Err(e) => Err(e),
        })
        .await
    }

    /// The instance parameters, which needs the `V$` views.
    pub async fn variables(&mut self) -> Result<Vec<(String, String)>> {
        self.call(|c| {
            let rows = query(c, "SELECT name, value FROM v$parameter ORDER BY name", &[]).map_err(permission)?;
            Ok(rows.iter().map(|r| (s(r, 0), s(r, 1))).collect())
        })
        .await
    }

    /// Counters under the names the dashboard knows.
    pub async fn status(&mut self) -> Result<Vec<(String, String)>> {
        self.call(|c| {
            let mut out: Vec<(String, String)> = Vec::new();
            let head = query(
                c,
                "SELECT ROUND((SYSDATE - startup_time) * 86400), \
                 (SELECT COUNT(*) FROM v$session WHERE type = 'USER'), \
                 (SELECT COUNT(*) FROM v$session WHERE type = 'USER' AND status = 'ACTIVE'), \
                 (SELECT value FROM v$parameter WHERE name = 'sessions'), instance_name, version FROM v$instance",
                &[],
            )
            .map_err(permission)?;
            if let Some(r) = head.first() {
                for (i, name) in
                    ["Uptime", "Threads_connected", "Threads_running", "max_connections", "instance_name", "version"].iter().enumerate()
                {
                    out.push((name.to_string(), s(r, i)));
                }
            }
            let stats = query(
                c,
                "SELECT name, value FROM v$sysstat WHERE name IN ('execute count', 'user commits', 'user rollbacks', \
                 'physical reads', 'db block gets from cache', 'consistent gets from cache', 'physical reads cache', \
                 'bytes sent via SQL*Net to client', 'bytes received via SQL*Net from client', 'parse count (hard)', \
                 'parse count (total)', 'redo size', 'logons cumulative', 'sorts (disk)', 'sorts (memory)') ORDER BY name",
                &[],
            )
            .map_err(permission)?;
            out.extend(stats.iter().map(|r| (s(r, 0), s(r, 1))));
            // The dashboard's names for the shared figures.
            let get = |n: &str| out.iter().find(|(k, _)| k == n).and_then(|(_, v)| v.parse::<u64>().ok()).unwrap_or(0);
            let mut shared = vec![
                ("Questions", get("execute count")),
                ("Com_commit", get("user commits")),
                ("Com_rollback", get("user rollbacks")),
                ("Bytes_sent", get("bytes sent via SQL*Net to client")),
                ("Bytes_received", get("bytes received via SQL*Net from client")),
                ("Innodb_buffer_pool_read_requests", get("db block gets from cache") + get("consistent gets from cache")),
                ("Innodb_buffer_pool_reads", get("physical reads cache")),
            ];
            out.extend(shared.drain(..).map(|(k, v)| (k.to_string(), v.to_string())));
            Ok(out)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_tree() {
        let step = |id, parent, name: &str| Step { id, parent, node: json!({ "Node Type": name }) };
        let steps = [step(0, None, "SELECT STATEMENT"), step(1, Some(0), "HASH JOIN"), step(2, Some(1), "TABLE ACCESS FULL")];
        let t = tree(&steps, None);
        assert_eq!(t[0]["Plans"][0]["Plans"][0]["Node Type"], "TABLE ACCESS FULL");
    }
}
