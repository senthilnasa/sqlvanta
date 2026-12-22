//! What the Profiler tab collects for a statement.

use sqlvanta_core::db::query::{explain_sections, profile_finish, profile_start, ProfileSection};
use sqlvanta_core::db::{CancelToken, ExecOptions, StatementOutcome};
use sqlvanta_core::engine::{Connection, Dialect};
use sqlvanta_core::sql::text::words;
use sqlvanta_core::sql::{classify, split_statements, StatementKind};

use crate::plan_view::Profile;

/// The single SELECT of `sql`, without its semicolon.
pub(super) fn single_select(sql: &str) -> Option<String> {
    let list = split_statements(sql);
    let [one] = list.as_slice() else { return None };
    let w = words(&one.sql);
    // INTO writes somewhere (a new table on PostgreSQL and SQL Server).
    let select = matches!(w.first().map(String::as_str), Some("SELECT" | "WITH" | "(")) && !w.iter().any(|x| x == "INTO");
    (select && classify(&one.sql).0 == StatementKind::Query).then(|| one.sql.trim().trim_end_matches(';').to_string())
}

/// Plan sections for a statement that is not run here. `analyze` adds the
/// measured plan on PostgreSQL, which executes the statement.
async fn plan_sections(c: &mut Connection, sql: &str, analyze: bool) -> Vec<ProfileSection> {
    if let Connection::MySql(m) = c {
        return explain_sections(m, sql).await;
    }
    let mut out = Vec::new();
    if analyze && matches!(c, Connection::Postgres(_)) {
        let title = "EXPLAIN ANALYZE";
        let opts = ExecOptions { row_limit: 0, stop_on_error: true, read_only: false };
        let explain = format!("EXPLAIN (ANALYZE, BUFFERS) {sql}");
        let done = c.execute_script(&explain, &opts, &CancelToken::new(), |_, _| {}).await;
        match done.into_iter().next() {
            Some(StatementOutcome { error: Some(e), .. }) => out.push(ProfileSection::note(title, &e)),
            Some(mut o) if !o.result_sets.is_empty() => {
                out.push(ProfileSection { title: title.into(), note: String::new(), table: o.result_sets.remove(0) })
            }
            _ => out.push(ProfileSection::note(title, "The server returned no plan.")),
        }
    }
    match c.explain(sql).await {
        Ok(table) => out.push(ProfileSection { title: "EXPLAIN Result".into(), note: String::new(), table }),
        Err(e) => out.push(ProfileSection::note("EXPLAIN Result", e.to_string())),
    }
    out
}

/// The plan of `sql`. `run` executes it too where that gives more to show
/// (timings and status counters), so pass it for a single SELECT only.
pub(super) async fn profile(c: &mut Connection, sql: &str, run: bool, opts: &ExecOptions) -> Profile {
    let sections = match c {
        Connection::MySql(m) if run => {
            let start = profile_start(m).await;
            let out = c.execute_script(sql, opts, &CancelToken::new(), |_, _| {}).await;
            match (out.into_iter().find_map(|o| o.error), &mut *c) {
                (None, Connection::MySql(m)) => profile_finish(m, sql, start).await,
                (error, _) => vec![ProfileSection::note("Query", error.unwrap_or_default())],
            }
        }
        _ => plan_sections(c, sql, run).await,
    };
    finish(c, sql, sections).await
}

/// Add the visual plan.
pub(super) async fn finish(c: &mut Connection, sql: &str, sections: Vec<ProfileSection>) -> Profile {
    let json = match c.dialect() {
        Dialect::MySql | Dialect::Postgres | Dialect::Oracle => c.explain_json(sql).await.ok(),
        _ => None,
    };
    Profile { sql: sql.to_string(), sections, json }
}

/// Sections for a statement that has just run on `c`.
pub(super) async fn after_run(c: &mut Connection, sql: &str, start: Option<sqlvanta_core::db::query::ProfileStart>) -> Profile {
    let sections = match (start, &mut *c) {
        (Some(s), Connection::MySql(m)) => profile_finish(m, sql, s).await,
        _ => plan_sections(c, sql, false).await,
    };
    finish(c, sql, sections).await
}

/// Called before the statement runs.
pub(super) async fn before_run(c: &mut Connection) -> Option<sqlvanta_core::db::query::ProfileStart> {
    match c {
        Connection::MySql(m) => Some(profile_start(m).await),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_single_selects_are_profiled() {
        assert_eq!(single_select("-- c\nselect 1;").as_deref().map(|s| s.ends_with("select 1")), Some(true));
        assert!(single_select("with a as (select 1) select * from a").is_some());
        for q in ["select 1; select 2", "update t set a = 1", "show tables", "select 1 into @x from t"] {
            assert!(single_select(q).is_none(), "{q}");
        }
    }
}
