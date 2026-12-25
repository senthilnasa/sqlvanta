//! Table maintenance of PostgreSQL, SQL Server, SQLite and Oracle: the
//! statements each engine has in place of MySQL's `ANALYZE` / `CHECK` /
//! `OPTIMIZE TABLE`, and their results as text. (MySQL and MariaDB use
//! [`super::ops::Diagnostic`].)

use super::{CancelToken, ExecOptions, ResultSet};
use crate::engine::{Connection, Dialect};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Maintenance {
    PgVacuum,
    PgVacuumAnalyze,
    PgAnalyze,
    PgReindex,
    MsUpdateStatistics,
    MsRebuildIndexes,
    MsReorganizeIndexes,
    MsCheckTable,
    LiteAnalyze,
    LiteReindex,
    LiteVacuum,
    LiteIntegrityCheck,
    LiteForeignKeyCheck,
    OraGatherStatistics,
    OraRebuildIndexes,
}

impl Maintenance {
    /// What the engine offers; nothing for MySQL.
    pub fn for_dialect(dialect: Dialect) -> &'static [Maintenance] {
        use Maintenance::*;
        match dialect {
            Dialect::MySql => &[],
            Dialect::Postgres => &[PgVacuum, PgVacuumAnalyze, PgAnalyze, PgReindex],
            Dialect::SqlServer => &[MsUpdateStatistics, MsRebuildIndexes, MsReorganizeIndexes, MsCheckTable],
            Dialect::Sqlite => &[LiteAnalyze, LiteReindex, LiteVacuum, LiteIntegrityCheck, LiteForeignKeyCheck],
            Dialect::Oracle => &[OraGatherStatistics, OraRebuildIndexes],
        }
    }

    pub fn label(self) -> &'static str {
        use Maintenance::*;
        match self {
            PgVacuum => "Vacuum",
            PgVacuumAnalyze => "Vacuum and analyze",
            PgAnalyze | LiteAnalyze => "Analyze",
            PgReindex | LiteReindex => "Reindex",
            MsUpdateStatistics => "Update statistics",
            MsRebuildIndexes | OraRebuildIndexes => "Rebuild indexes",
            MsReorganizeIndexes => "Reorganize indexes",
            MsCheckTable => "Check table",
            LiteVacuum => "Vacuum database",
            LiteIntegrityCheck => "Integrity check",
            LiteForeignKeyCheck => "Foreign key check",
            OraGatherStatistics => "Gather statistics",
        }
    }

    /// What to know before running a long or locking operation.
    pub fn warning(self) -> Option<&'static str> {
        use Maintenance::*;
        match self {
            PgVacuum | PgVacuumAnalyze => Some("Can take a long time on large tables. Reading and writing go on meanwhile."),
            PgReindex => Some("Blocks writes to the table, and reads that use its indexes, until the indexes are rebuilt."),
            MsRebuildIndexes => Some("Locks the table until all of its indexes are rebuilt. This can take a long time."),
            MsReorganizeIndexes => Some("Can take a long time on large tables. The table stays usable."),
            MsCheckTable => Some("Reads every page of the table; this can take a long time on large tables."),
            LiteReindex => Some("Locks the database against writes while the indexes are rebuilt."),
            LiteVacuum => Some(
                "Rewrites the whole database file and locks it meanwhile. Needs free disk space of up to twice its size, \
                 and no open transaction.",
            ),
            LiteIntegrityCheck | LiteForeignKeyCheck => Some("Reads the whole table; this can take a long time on large tables."),
            OraGatherStatistics => Some("Can take a long time on large tables. It commits the current transaction."),
            OraRebuildIndexes => Some("Blocks changes to the table while each index is rebuilt."),
            PgAnalyze | MsUpdateStatistics | LiteAnalyze => None,
        }
    }

    /// Only reads, so read-only connections may run it.
    pub fn reads_only(self) -> bool {
        matches!(self, Maintenance::MsCheckTable | Maintenance::LiteIntegrityCheck | Maintenance::LiteForeignKeyCheck)
    }

    /// `false` when the statement works on the whole database.
    pub fn per_table(self) -> bool {
        self != Maintenance::LiteVacuum
    }

    fn dialect(self) -> Dialect {
        [Dialect::Postgres, Dialect::SqlServer, Dialect::Sqlite, Dialect::Oracle]
            .into_iter()
            .find(|d| Self::for_dialect(*d).contains(&self))
            .unwrap_or_default()
    }

    /// The statement for one table. [`Maintenance::OraRebuildIndexes`] has one
    /// per index instead: see [`oracle_rebuild_sql`].
    pub fn sql(self, db: &str, table: &str) -> String {
        use Maintenance::*;
        let d = self.dialect();
        let t = d.qualified(db, table);
        match self {
            PgVacuum => format!("VACUUM {t}"),
            PgVacuumAnalyze => format!("VACUUM (ANALYZE) {t}"),
            PgAnalyze => format!("ANALYZE {t}"),
            PgReindex => format!("REINDEX TABLE {t}"),
            MsUpdateStatistics => format!("UPDATE STATISTICS {t}"),
            MsRebuildIndexes => format!("ALTER INDEX ALL ON {t} REBUILD"),
            MsReorganizeIndexes => format!("ALTER INDEX ALL ON {t} REORGANIZE"),
            MsCheckTable => {
                // DBCC looks in the current database: run it there without
                // changing the database of the pooled connection.
                let (schema, name) = table.split_once('.').unwrap_or(("dbo", table));
                let object = d.quote_literal(&format!("{}.{}", d.quote_ident(schema), d.quote_ident(name)));
                let dbcc = format!("DBCC CHECKTABLE (N{object}) WITH TABLERESULTS");
                format!("EXEC {}.sys.sp_executesql N{}", d.quote_ident(db), d.quote_literal(&dbcc))
            }
            LiteAnalyze => format!("ANALYZE {t}"),
            LiteReindex => format!("REINDEX {t}"),
            LiteVacuum => format!("VACUUM {}", d.quote_ident(db)),
            LiteIntegrityCheck => format!("PRAGMA {}.integrity_check({})", d.quote_ident(db), d.quote_ident(table)),
            LiteForeignKeyCheck => format!("PRAGMA {}.foreign_key_check({})", d.quote_ident(db), d.quote_ident(table)),
            // Quoted inside the string, so that the case of the names is kept.
            OraGatherStatistics => format!(
                "BEGIN DBMS_STATS.GATHER_TABLE_STATS(ownname => {}, tabname => {}, cascade => TRUE); END;",
                d.quote_literal(&d.quote_ident(db)),
                d.quote_literal(&d.quote_ident(table))
            ),
            OraRebuildIndexes => String::new(),
        }
    }
}

/// The indexes of an Oracle table that can be rebuilt (not LOB, domain or
/// index-organized ones).
fn oracle_index_query(db: &str, table: &str) -> String {
    let d = Dialect::Oracle;
    format!(
        "SELECT owner, index_name FROM all_indexes WHERE table_owner = {} AND table_name = {} \
         AND index_type IN ('NORMAL', 'NORMAL/REV', 'BITMAP', 'FUNCTION-BASED NORMAL', 'FUNCTION-BASED NORMAL/REV', \
         'FUNCTION-BASED BITMAP') ORDER BY owner, index_name",
        d.quote_literal(db),
        d.quote_literal(table)
    )
}

pub fn oracle_rebuild_sql(owner: &str, index: &str) -> String {
    format!("ALTER INDEX {} REBUILD", Dialect::Oracle.qualified(owner, index))
}

/// The outcome for one table (or for the database).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub table: String,
    pub ok: bool,
    pub text: String,
}

/// Run `op` on each table; one table's failure does not stop the others.
pub async fn run(c: &mut Connection, op: Maintenance, db: &str, tables: &[String], read_only: bool) -> Result<Vec<Report>> {
    if read_only && !op.reads_only() {
        return Err(Error::invalid(format!("This connection is read-only: {} changes the database", op.label())));
    }
    if c.dialect() != op.dialect() {
        return Err(crate::engine::unsupported(c.kind(), op.label()));
    }
    let whole = [db.to_string()];
    let targets = if op.per_table() { tables } else { &whole };
    let mut out = Vec::with_capacity(targets.len());
    for table in targets {
        let result = run_one(c, op, db, table).await;
        let (ok, text) = match result {
            Ok(r) => r,
            Err(e) => (false, e.to_string()),
        };
        out.push(Report { table: table.clone(), ok, text });
    }
    Ok(out)
}

async fn run_one(c: &mut Connection, op: Maintenance, db: &str, table: &str) -> Result<(bool, String)> {
    use Maintenance::*;
    match op {
        // The server only warns, and reports success, when it skips a table.
        PgVacuum | PgVacuumAnalyze | PgAnalyze if !pg_may_maintain(c, db, table).await? => {
            Ok((false, "Skipped: only the owner of the table or of the database may do this".into()))
        }
        OraRebuildIndexes => {
            let indexes = query(c, &oracle_index_query(db, table)).await?;
            let rows: Vec<Vec<String>> = indexes.iter().flat_map(texts).collect();
            for r in &rows {
                query(c, &oracle_rebuild_sql(&r[0], &r[1])).await?;
            }
            Ok((true, format!("Rebuilt {} indexes", rows.len())))
        }
        _ => {
            let sets = query(c, &op.sql(db, table)).await?;
            Ok(summarize(op, &sets))
        }
    }
}

async fn pg_may_maintain(c: &mut Connection, db: &str, table: &str) -> Result<bool> {
    let d = Dialect::Postgres;
    // MAINTAIN is a privilege of its own since PostgreSQL 17.
    let sql = format!(
        "SELECT CASE WHEN pg_has_role(c.relowner, 'USAGE') \
         OR pg_has_role((SELECT datdba FROM pg_database WHERE datname = current_database()), 'USAGE') THEN 'yes' \
         WHEN current_setting('server_version_num')::int >= 170000 AND has_table_privilege(c.oid, 'MAINTAIN') THEN 'yes' \
         ELSE 'no' END FROM pg_class c WHERE c.oid = {}::regclass",
        d.quote_literal(&d.qualified(db, table))
    );
    let sets = query(c, &sql).await?;
    Ok(sets.first().is_some_and(|s| texts(s).first().is_some_and(|r| r[0] == "yes")))
}

async fn query(c: &mut Connection, sql: &str) -> Result<Vec<ResultSet>> {
    let mut sets = Vec::new();
    for o in c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await {
        if let Some(e) = o.error {
            return Err(Error::invalid(e));
        }
        sets.extend(o.result_sets);
    }
    Ok(sets)
}

fn texts(set: &ResultSet) -> Vec<Vec<String>> {
    set.rows.iter().map(|r| r.iter().map(|c| c.as_text().unwrap_or_else(|| "NULL".into())).collect()).collect()
}

/// The result rows of an operation as text, and whether all is well.
fn summarize(op: Maintenance, sets: &[ResultSet]) -> (bool, String) {
    let rows: Vec<Vec<String>> = sets.iter().flat_map(texts).collect();
    match op {
        Maintenance::LiteIntegrityCheck => {
            let lines: Vec<&str> = rows.iter().map(|r| r[0].as_str()).collect();
            (lines == ["ok"], lines.join("\n"))
        }
        // Columns: table, rowid, referenced table, foreign key number.
        Maintenance::LiteForeignKeyCheck if rows.is_empty() => (true, "No foreign key violations".into()),
        Maintenance::LiteForeignKeyCheck => {
            let lines: Vec<String> = rows.iter().map(|r| format!("Row {} has no matching row in {}", r[1], r[2])).collect();
            (false, lines.join("\n"))
        }
        Maintenance::MsCheckTable => {
            let mut ok = true;
            let mut lines = Vec::new();
            for set in sets {
                let col = |name: &str| set.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name));
                let (Some(message), level) = (col("MessageText"), col("Level")) else { continue };
                for r in texts(set) {
                    // Severity 10 and below is information.
                    ok &= level.and_then(|l| r[l].parse::<u32>().ok()).is_none_or(|l| l <= 10);
                    lines.push(r[message].clone());
                }
            }
            if lines.is_empty() {
                lines.push("No problems found".into());
            }
            (ok, lines.join("\n"))
        }
        _ => (true, "Done".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Maintenance::*;

    #[test]
    fn statements_of_each_engine() {
        assert_eq!(PgVacuum.sql("s", "a\"b"), "VACUUM \"s\".\"a\"\"b\"");
        assert_eq!(PgVacuumAnalyze.sql("s", "t"), "VACUUM (ANALYZE) \"s\".\"t\"");
        assert_eq!(PgAnalyze.sql("s", "t"), "ANALYZE \"s\".\"t\"");
        assert_eq!(PgReindex.sql("s", "t"), "REINDEX TABLE \"s\".\"t\"");
        assert_eq!(MsUpdateStatistics.sql("d", "t"), "UPDATE STATISTICS [d].[dbo].[t]");
        assert_eq!(MsRebuildIndexes.sql("d", "s.t"), "ALTER INDEX ALL ON [d].[s].[t] REBUILD");
        assert_eq!(MsReorganizeIndexes.sql("d", "t"), "ALTER INDEX ALL ON [d].[dbo].[t] REORGANIZE");
        assert_eq!(MsCheckTable.sql("d", "s.o'x"), "EXEC [d].sys.sp_executesql N'DBCC CHECKTABLE (N''[s].[o''''x]'') WITH TABLERESULTS'");
        assert_eq!(LiteAnalyze.sql("main", "t"), "ANALYZE \"main\".\"t\"");
        assert_eq!(LiteReindex.sql("main", "t"), "REINDEX \"main\".\"t\"");
        assert_eq!(LiteVacuum.sql("main", "t"), "VACUUM \"main\"");
        assert_eq!(LiteIntegrityCheck.sql("main", "t"), "PRAGMA \"main\".integrity_check(\"t\")");
        assert_eq!(LiteForeignKeyCheck.sql("main", "t"), "PRAGMA \"main\".foreign_key_check(\"t\")");
        assert_eq!(
            OraGatherStatistics.sql("APP", "Order's"),
            "BEGIN DBMS_STATS.GATHER_TABLE_STATS(ownname => '\"APP\"', tabname => '\"Order''s\"', cascade => TRUE); END;"
        );
        assert_eq!(oracle_rebuild_sql("APP", "IX"), "ALTER INDEX \"APP\".\"IX\" REBUILD");
        assert!(oracle_index_query("APP", "T").contains("table_owner = 'APP' AND table_name = 'T'"));
    }

    #[test]
    fn only_checks_run_on_read_only_connections() {
        let all = [Dialect::Postgres, Dialect::SqlServer, Dialect::Sqlite, Dialect::Oracle];
        let reading: Vec<_> = all.iter().flat_map(|d| Maintenance::for_dialect(*d)).filter(|m| m.reads_only()).collect();
        assert_eq!(reading, [&MsCheckTable, &LiteIntegrityCheck, &LiteForeignKeyCheck]);
        assert!(Maintenance::for_dialect(Dialect::MySql).is_empty());
    }

    #[test]
    fn locking_operations_warn() {
        for m in [PgReindex, MsRebuildIndexes, LiteVacuum, LiteReindex, OraRebuildIndexes] {
            assert!(m.warning().is_some(), "{m:?}");
        }
    }
}
