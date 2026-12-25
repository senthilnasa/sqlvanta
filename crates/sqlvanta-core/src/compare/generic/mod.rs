//! Schema comparison for PostgreSQL, SQL Server, Oracle and SQLite, and the entry
//! point that serves every engine.
//!
//! Each engine module reads both sides from its catalog and feeds a
//! [`Builder`]. Statements carry a rank, so the script is ordered across
//! objects (types before tables, foreign keys last...), and the items that
//! need them, so a partial selection still gets every statement it depends on.

mod mssql;
mod oracle;
mod postgres;
mod sqlite;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::Hash;

use super::schema::{
    compare_schemas, ApplyReport, ChildDiff, DiffItem, DiffKind, DiffStatus, SchemaCompareOptions, SchemaDiff, SyncOptions,
};
use crate::db::CancelToken;
use crate::engine::{Dialect, Session};
use crate::profile::EngineKind;
use crate::sql::comment_text;
use crate::{Error, Result};

/// One statement of a synchronisation script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Step {
    /// Phase, then position inside the phase.
    pub rank: (u16, u32),
    pub sql: String,
    /// Items (indices) that need this statement.
    pub owners: Vec<usize>,
    /// Why running it can lose data.
    pub loss: Option<String>,
}

/// The ordered statements of a comparison, without and with drops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub(crate) dialect: Dialect,
    pub(crate) safe: Vec<Step>,
    pub(crate) full: Vec<Step>,
}

impl Plan {
    fn steps(&self, include_drops: bool) -> &[Step] {
        if include_drops {
            &self.full
        } else {
            &self.safe
        }
    }

    /// The statements needed by the chosen items, in execution order.
    fn chosen(&self, items: &[usize], include_drops: bool) -> Vec<&Step> {
        self.steps(include_drops).iter().filter(|s| s.owners.iter().any(|o| items.contains(o))).collect()
    }

    /// Data-losing changes of one item.
    pub(crate) fn losses(&self, item: usize, include_drops: bool) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for s in self.steps(include_drops).iter().filter(|s| s.owners.contains(&item)) {
            if let Some(l) = s.loss.as_deref() {
                if !out.contains(&l) {
                    out.push(l);
                }
            }
        }
        out
    }
}

/// Which script a statement belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Both,
    Safe,
    Full,
}

impl Mode {
    /// Statements only the drop script needs, or both.
    pub fn when(full_only: bool) -> Self {
        if full_only {
            Mode::Full
        } else {
            Mode::Both
        }
    }
}

/// Collects the items and statements of one comparison.
#[derive(Default)]
pub(crate) struct Builder {
    pub items: Vec<DiffItem>,
    safe: Vec<Step>,
    full: Vec<Step>,
    pub warnings: Vec<String>,
    refused: BTreeMap<usize, (Mode, String)>,
}

fn push_step(list: &mut Vec<Step>, rank: (u16, u32), item: usize, sql: &str, loss: Option<&str>) {
    if let Some(s) = list.iter_mut().find(|s| s.rank.0 == rank.0 && s.sql == sql) {
        if !s.owners.contains(&item) {
            s.owners.push(item);
        }
        return;
    }
    list.push(Step { rank, sql: sql.to_string(), owners: vec![item], loss: loss.map(str::to_string) });
}

impl Builder {
    /// A new item, identical until told otherwise.
    pub fn item(&mut self, kind: DiffKind, name: &str, source: Option<String>, target: Option<String>) -> usize {
        let status = match (&source, &target) {
            (Some(_), None) => DiffStatus::OnlyInSource,
            (None, Some(_)) => DiffStatus::OnlyInTarget,
            _ => DiffStatus::Same,
        };
        self.items.push(DiffItem {
            kind,
            name: name.to_string(),
            status,
            statements: Vec::new(),
            with_drops: Vec::new(),
            destructive: status == DiffStatus::OnlyInTarget,
            summary: String::new(),
            source_sql: source,
            target_sql: target,
            children: Vec::new(),
        });
        self.items.len() - 1
    }

    /// The script cannot make this change: leave the item's statements out of
    /// the scripts of `mode` and say why.
    pub fn refuse(&mut self, mode: Mode, item: usize, reason: impl Into<String>) {
        let reason = reason.into();
        let entry = self.refused.entry(item).or_insert((mode, reason));
        if entry.0 != mode {
            entry.0 = Mode::Both;
        }
    }

    pub fn step(&mut self, mode: Mode, rank: (u16, u32), item: usize, sql: impl AsRef<str>) {
        self.lossy_step(mode, rank, item, sql, None);
    }

    pub fn lossy_step(&mut self, mode: Mode, rank: (u16, u32), item: usize, sql: impl AsRef<str>, loss: Option<&str>) {
        let sql = sql.as_ref();
        if mode != Mode::Full {
            push_step(&mut self.safe, rank, item, sql, loss);
        }
        if mode != Mode::Safe {
            push_step(&mut self.full, rank, item, sql, loss);
        }
    }

    /// Fill in statuses, statements and summaries and order everything.
    pub fn finish(mut self, dialect: Dialect, source_db: &str, target_db: &str) -> SchemaDiff {
        self.safe.sort_by_key(|s| s.rank);
        self.full.sort_by_key(|s| s.rank);
        for (&i, (mode, _)) in &self.refused {
            for (list, skip) in [(&mut self.safe, Mode::Full), (&mut self.full, Mode::Safe)] {
                if *mode != skip {
                    list.iter_mut().for_each(|s| s.owners.retain(|o| *o != i));
                    list.retain(|s| !s.owners.is_empty());
                }
            }
        }
        for (i, item) in self.items.iter_mut().enumerate() {
            let own = |l: &[Step]| l.iter().filter(|s| s.owners.contains(&i)).map(|s| s.sql.clone()).collect::<Vec<_>>();
            item.statements = own(&self.safe);
            item.with_drops = own(&self.full);
            let noun = item.kind.keyword().to_lowercase();
            match item.status {
                DiffStatus::OnlyInSource => item.summary = format!("missing in target: create {noun}"),
                DiffStatus::OnlyInTarget => {
                    item.summary = format!("only in target: drop {noun}");
                    item.statements.clear();
                }
                DiffStatus::Same | DiffStatus::Different => {
                    if let Some((_, reason)) = self.refused.get(&i) {
                        item.status = DiffStatus::Different;
                        item.summary = format!("cannot be synchronised: {reason}");
                    } else if item.with_drops.is_empty() && item.statements.is_empty() {
                        item.status = DiffStatus::Same;
                        item.summary = "identical".into();
                    } else {
                        item.status = DiffStatus::Different;
                        item.summary = describe(&item.children);
                    }
                }
            }
        }
        for (i, (mode, reason)) in &self.refused {
            let item = &self.items[*i];
            let when = if *mode == Mode::Full { " with drops" } else { "" };
            let warning = format!("{} {} cannot be synchronised{when}: {reason}", item.kind.keyword(), item.name);
            self.warnings.push(warning);
        }
        SchemaDiff {
            source_db: source_db.to_string(),
            target_db: target_db.to_string(),
            items: self.items,
            warnings: self.warnings,
            plan: Some(Plan { dialect, safe: self.safe, full: self.full }),
        }
    }
}

/// "2 column(s) differ, 1 index(es) differ".
fn describe(children: &[ChildDiff]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for c in children.iter().filter(|c| c.status != DiffStatus::Same) {
        *counts.entry(c.kind.as_str()).or_default() += 1;
    }
    if counts.is_empty() {
        return "definition differs".into();
    }
    counts.iter().map(|(k, n)| format!("{n} {} difference(s)", k.to_lowercase())).collect::<Vec<_>>().join(", ")
}

/// Pair the parts of two objects by key. Each side is `(key, name, text,
/// comparable text)`.
pub(crate) struct Part {
    pub key: String,
    pub name: String,
    pub text: String,
    pub cmp: String,
}

impl Part {
    pub fn new(name: impl Into<String>, text: impl Into<String>) -> Self {
        let (name, text) = (name.into(), text.into());
        Self { key: name.clone(), cmp: text.clone(), name, text }
    }
}

pub(crate) fn children(out: &mut Vec<ChildDiff>, kind: &str, source: &[Part], target: &[Part]) {
    let child = |name: &str, status, source: Option<&Part>, target: Option<&Part>| ChildDiff {
        kind: kind.into(),
        name: name.into(),
        status,
        source: source.map(|p| p.text.clone()),
        target: target.map(|p| p.text.clone()),
    };
    for s in source {
        match target.iter().find(|t| t.key == s.key) {
            Some(t) => {
                let status = if s.cmp == t.cmp { DiffStatus::Same } else { DiffStatus::Different };
                out.push(child(&s.name, status, Some(s), Some(t)));
            }
            None => out.push(child(&s.name, DiffStatus::OnlyInSource, Some(s), None)),
        }
    }
    for t in target.iter().filter(|t| !source.iter().any(|s| s.key == t.key)) {
        out.push(child(&t.name, DiffStatus::OnlyInTarget, None, Some(t)));
    }
}

/// `nodes` ordered so that each comes after the nodes it depends on.
/// `edges` are `(dependent, dependency)`; cycles are broken in input order.
pub(crate) fn topo<K: Clone + Eq + Hash>(nodes: &[K], edges: &[(K, K)]) -> HashMap<K, u32> {
    let mut deps: HashMap<&K, Vec<&K>> = HashMap::new();
    for (a, b) in edges {
        if a != b {
            deps.entry(a).or_default().push(b);
        }
    }
    let known: std::collections::HashSet<&K> = nodes.iter().collect();
    let mut order: HashMap<K, u32> = HashMap::new();
    let mut visiting: std::collections::HashSet<&K> = Default::default();
    // Depth first without recursion: (node, dependencies already pushed).
    for n in nodes {
        let mut stack = vec![(n, false)];
        while let Some((n, done)) = stack.pop() {
            if order.contains_key(n) {
                continue;
            }
            if done {
                let next = order.len() as u32;
                order.insert(n.clone(), next);
                continue;
            }
            if !visiting.insert(n) {
                continue;
            }
            stack.push((n, true));
            for d in deps.get(n).into_iter().flatten().rev() {
                if known.contains(d) && !order.contains_key(*d) {
                    stack.push((d, false));
                }
            }
        }
    }
    order
}

/// Everything that depends, directly or not, on one of `roots`.
pub(crate) fn dependents<K: Clone + Eq + Hash + Ord>(roots: &[K], edges: &[(K, K)], accept: impl Fn(&K) -> bool) -> BTreeSet<K> {
    let mut out = BTreeSet::new();
    let mut todo: Vec<K> = roots.to_vec();
    while let Some(n) = todo.pop() {
        for (a, b) in edges {
            if *b == n && *a != n && accept(a) && out.insert(a.clone()) {
                todo.push(a.clone());
            }
        }
    }
    out
}

/// Whether every value of type `old` fits type `new`, so changing a column
/// from one to the other cannot lose data.
pub(crate) fn widens(old: &str, new: &str) -> bool {
    fn parts(t: &str) -> (String, Vec<i64>) {
        let t = t.to_ascii_lowercase().replace('"', "");
        let (mut base, mut args) = (t.clone(), Vec::new());
        if let (Some(a), Some(b)) = (t.find('('), t.find(')')) {
            args = t[a + 1..b].split(',').map(|n| if n.trim() == "max" { i64::MAX } else { n.trim().parse().unwrap_or(0) }).collect();
            base = format!("{}{}", &t[..a], &t[b + 1..]);
        }
        (base.trim().to_string(), args)
    }
    let ((ob, oa), (nb, na)) = (parts(old), parts(new));
    let arg = |a: &[i64], i: usize, or: i64| a.get(i).copied().unwrap_or(or);
    let rank = |b: &str| ["tinyint", "smallint", "integer", "int", "bigint"].iter().position(|x| *x == b).map(|p| p.min(3) + p / 4);
    if let (Some(a), Some(b)) = (rank(&ob), rank(&nb)) {
        return b >= a;
    }
    let text = |b: &str| matches!(b, "character varying" | "varchar" | "nvarchar" | "character" | "char" | "nchar" | "text" | "ntext");
    if text(&ob) && text(&nb) {
        // Unicode text does not fit a byte string.
        if ob.starts_with('n') && !nb.starts_with('n') && nb != "text" {
            return false;
        }
        let unbounded = |b: &str, a: &[i64]| matches!(b, "text" | "ntext") || (a.is_empty() && b == "character varying");
        return unbounded(&nb, &na) || (!unbounded(&ob, &oa) && arg(&na, 0, 1) >= arg(&oa, 0, 1));
    }
    match (ob.as_str(), nb.as_str()) {
        ("numeric" | "decimal", "numeric" | "decimal") => {
            na.is_empty() && nb == "numeric"
                || !oa.is_empty()
                    && arg(&na, 1, 0) >= arg(&oa, 1, 0)
                    && arg(&na, 0, 18) - arg(&na, 1, 0) >= arg(&oa, 0, 18) - arg(&oa, 1, 0)
        }
        ("real", "double precision" | "float") => true,
        (a, b) if a == b => na.iter().zip(&oa).all(|(n, o)| n >= o) && (na.len() == oa.len()),
        _ => false,
    }
}

/// A lexical token of an SQL definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tok {
    /// Keyword, identifier or number; `quoted` identifiers lose their quotes.
    Word {
        text: String,
        quoted: bool,
    },
    Str(String),
    Sym(char),
    Comment(String),
}

/// Split SQL text into tokens with their byte ranges.
pub(crate) fn tokens(sql: &str) -> Vec<(Tok, usize, usize)> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    // End of the quoted run starting at `i` and ending with `close`.
    let quoted = |i: usize, close: u8| {
        let mut j = i + 1;
        while j < b.len() {
            if b[j] == close {
                if b.get(j + 1) == Some(&close) {
                    j += 2;
                    continue;
                }
                return j + 1;
            }
            j += 1;
        }
        b.len()
    };
    while i < b.len() {
        let c = b[i];
        let start = i;
        let tok = if c.is_ascii_whitespace() {
            i += 1;
            continue;
        } else if c == b'-' && b.get(i + 1) == Some(&b'-') {
            i = sql[i..].find('\n').map_or(b.len(), |p| i + p);
            Tok::Comment(sql[start..i].trim_end().to_string())
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i = sql[i + 2..].find("*/").map_or(b.len(), |p| i + 4 + p);
            Tok::Comment(sql[start..i].to_string())
        } else if c == b'\'' {
            i = quoted(i, b'\'');
            Tok::Str(sql[start..i].to_string())
        } else if matches!(c, b'"' | b'`' | b'[') {
            let close = if c == b'[' { b']' } else { c };
            i = quoted(i, close);
            let inner = sql.get(start + 1..i.saturating_sub(1)).unwrap_or("");
            let close = close as char;
            Tok::Word { text: inner.replace(&format!("{close}{close}"), &close.to_string()), quoted: true }
        } else if c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80 || matches!(c, b'@' | b'#' | b'$') {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] >= 0x80 || matches!(b[i], b'_' | b'@' | b'#' | b'$')) {
                i += 1;
            }
            Tok::Word { text: sql[start..i].to_string(), quoted: false }
        } else {
            i += 1;
            Tok::Sym(c as char)
        };
        out.push((tok, start, i));
    }
    out
}

/// Comparable form of a definition: no layout, keywords and identifiers in
/// lower case without quotes, strings as written.
pub(crate) fn canonical(sql: &str, comments: bool) -> String {
    let mut words: Vec<String> = Vec::new();
    for (t, ..) in tokens(sql) {
        words.push(match t {
            Tok::Word { text, .. } => text.to_lowercase(),
            Tok::Str(s) => s,
            Tok::Sym(c) => c.to_string(),
            Tok::Comment(c) if comments => c.split_whitespace().collect::<Vec<_>>().join(" "),
            Tok::Comment(_) => continue,
        });
    }
    while words.last().is_some_and(|w| w == ";") {
        words.pop();
    }
    words.join(" ")
}

/// Compare database `src_db` on `src` with `dst_db` on `dst`, whatever the
/// engine. A "database" is what the explorer shows at the top level: a
/// PostgreSQL schema, or an SQLite attached database.
pub async fn compare_databases(
    src: &Session,
    src_db: &str,
    dst: &Session,
    dst_db: &str,
    opts: &SchemaCompareOptions,
) -> Result<SchemaDiff> {
    let (a, b) = (src.kind(), dst.kind());
    if a != b {
        return Err(Error::invalid(format!(
            "Schemas can only be compared between servers of the same engine, not {} and {}",
            a.label(),
            b.label()
        )));
    }
    match a {
        EngineKind::MySql => {
            let (Some(s), Some(t)) = (src.as_mysql(), dst.as_mysql()) else {
                return Err(Error::invalid("Not a MySQL connection"));
            };
            compare_schemas(s, src_db, t, dst_db, opts).await
        }
        EngineKind::Postgres => postgres::compare(src, src_db, dst, dst_db, opts).await,
        EngineKind::SqlServer => mssql::compare(src, src_db, dst, dst_db, opts).await,
        EngineKind::Sqlite => sqlite::compare(src, src_db, dst, dst_db, opts).await,
        EngineKind::Oracle => oracle::compare(src, src_db, dst, dst_db, opts).await,
        EngineKind::MongoDb | EngineKind::Redis => Err(crate::engine::unsupported(a, "schema comparison")),
    }
}

/// The script of the chosen items of a PostgreSQL, SQL Server or SQLite diff.
pub(crate) fn script(diff: &SchemaDiff, plan: &Plan, chosen: &[usize], include_drops: bool) -> String {
    let steps = plan.chosen(chosen, include_drops);
    let dialect = plan.dialect;
    let mut s = format!(
        "-- SQLvanta schema synchronisation\n-- Source: {}\n-- Target: {}\n\n",
        comment_text(&diff.source_db),
        comment_text(&diff.target_db)
    );
    if steps.is_empty() {
        s.push_str(if diff.is_identical() {
            "-- Nothing to do: the schemas are identical.\n"
        } else {
            "-- Nothing to do: nothing of what differs can be or was chosen to be run.\n"
        });
        return s;
    }
    let end = if dialect == Dialect::SqlServer { "\nGO\n" } else { ";\n" };
    if dialect == Dialect::Oracle {
        s.push_str("-- Oracle commits every DDL statement at once: after a failure, what ran before stays.\n\n");
    }
    for p in prologue(dialect, &diff.source_db, &diff.target_db) {
        s.push_str(&p);
        s.push_str(end);
    }
    let mut last = usize::MAX;
    for step in steps {
        let owner = step.owners.iter().copied().find(|o| chosen.contains(o)).unwrap_or(step.owners[0]);
        if owner != last {
            let it = &diff.items[owner];
            let line = format!("{} {}: {}", it.kind.keyword(), dialect.quote_ident(&it.name), it.summary);
            s.push_str(&format!("\n-- {}\n", comment_text(&line)));
            last = owner;
        }
        if let Some(l) = &step.loss {
            s.push_str(&format!("-- DATA LOSS: {}\n", comment_text(l)));
        }
        // A PL/SQL unit keeps its `END;` and ends with a `/` line.
        if dialect == Dialect::Oracle && crate::engine::oracle::is_plsql(&step.sql) {
            s.push_str(step.sql.trim_end());
            s.push_str("\n/\n");
        } else {
            s.push_str(step.sql.trim_end().trim_end_matches(';'));
            s.push_str(end);
        }
        if dialect == Dialect::SqlServer {
            s.push_str(GUARD);
            s.push_str(end);
        }
    }
    s.push('\n');
    for p in epilogue(dialect) {
        s.push_str(&p);
        s.push_str(end);
    }
    s
}

/// A script runs batch after batch whatever happens: after a failure, undo
/// the transaction and run nothing more.
const GUARD: &str = "IF @@ERROR <> 0 OR @@TRANCOUNT = 0 BEGIN IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION; SET NOEXEC ON END";

/// Statements around a script: session settings and the transaction.
fn prologue(dialect: Dialect, source: &str, db: &str) -> Vec<String> {
    let v: &[&str] = match dialect {
        Dialect::Postgres => &["BEGIN", "", "SET LOCAL check_function_bodies = off"],
        Dialect::Sqlite => &["PRAGMA foreign_keys=OFF", "PRAGMA legacy_alter_table=ON", "BEGIN"],
        Dialect::Oracle => &["SET DEFINE OFF", "SET SQLBLANKLINES ON", ""],
        _ => &[
            "",
            "SET ANSI_NULLS ON",
            "SET QUOTED_IDENTIFIER ON",
            "SET ANSI_PADDING ON",
            "SET ANSI_WARNINGS ON",
            "SET XACT_ABORT ON",
            "BEGIN TRANSACTION",
        ],
    };
    v.iter()
        .map(|s| match (dialect, s.is_empty()) {
            (Dialect::Postgres, true) => {
                // Definitions read from `public` name extension types without
                // a schema.
                let public = if source == "public" && db != "public" { ", public" } else { "" };
                format!("SET LOCAL search_path TO {}{public}", dialect.quote_ident(db))
            }
            (Dialect::Oracle, true) => format!("ALTER SESSION SET CURRENT_SCHEMA = {}", dialect.quote_ident(db)),
            (_, true) => format!("USE {}", dialect.quote_ident(db)),
            _ => s.to_string(),
        })
        .collect()
}

fn epilogue(dialect: Dialect) -> Vec<String> {
    let v: &[&str] = match dialect {
        Dialect::Postgres => &["COMMIT"],
        Dialect::Sqlite => &["COMMIT", "PRAGMA legacy_alter_table=OFF", "PRAGMA foreign_keys=ON"],
        Dialect::Oracle => &[],
        _ => &["IF @@TRANCOUNT > 0 COMMIT TRANSACTION", "SET NOEXEC OFF"],
    };
    v.iter().map(|s| s.to_string()).collect()
}

impl SchemaDiff {
    /// Run the chosen items on the target of any engine. PostgreSQL, SQL
    /// Server and SQLite apply everything in one transaction, so a failure
    /// changes nothing. Oracle commits each statement.
    pub async fn apply_to(
        &self,
        target: &Session,
        selected: Option<&[usize]>,
        opts: SyncOptions,
        cancel: &CancelToken,
    ) -> Result<ApplyReport> {
        if target.profile().read_only {
            return Err(Error::invalid(format!("{} is a read-only connection", target.profile().name)));
        }
        let Some(plan) = &self.plan else {
            let Some(s) = target.as_mysql() else {
                return Err(Error::invalid("This comparison was made between MySQL servers"));
            };
            return self.apply(s, selected, opts, cancel).await;
        };
        if Dialect::of(target.kind()) != plan.dialect {
            return Err(Error::invalid("The target is not the engine this comparison was made with"));
        }
        let items: Vec<usize> = self.chosen(selected, opts.include_drops).iter().map(|(i, _)| *i).collect();
        let steps = plan.chosen(&items, opts.include_drops);
        if steps.is_empty() {
            return Ok(ApplyReport::default());
        }
        let before = prologue(plan.dialect, &self.source_db, &self.target_db);
        let mut report = match plan.dialect {
            Dialect::Postgres => postgres::apply(target, &before, &steps, cancel).await?,
            Dialect::Sqlite => sqlite::apply(target, &self.target_db, &steps, cancel).await?,
            Dialect::Oracle => oracle::apply(target, &self.target_db, &steps, opts.stop_on_error, cancel).await?,
            _ => mssql::apply(target, &before, &steps, cancel).await?,
        };
        report.items_applied = if report.rolled_back {
            0
        } else {
            let failed: BTreeSet<usize> = report.failures.iter().map(|f| f.item).collect();
            items.iter().filter(|i| !failed.contains(i)).count()
        };
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_ignores_layout_and_quoting() {
        assert_eq!(canonical("CREATE VIEW [dbo].[v]\r\nAS  SELECT 'A b' ;", true), canonical("create view dbo.v as select 'A b'", true));
        assert_ne!(canonical("select 'a'", true), canonical("select 'A'", true));
        assert_eq!(canonical("select 1 -- x", false), "select 1");
        assert_ne!(canonical("select 1 -- x", true), "select 1");
    }

    #[test]
    fn widening_types() {
        for (a, b) in [("integer", "bigint"), ("varchar(10)", "text"), ("character varying(10)", "character varying(20)")] {
            assert!(widens(a, b) && !widens(b, a), "{a} {b}");
        }
        assert!(widens("nvarchar(50)", "nvarchar(max)"));
        assert!(!widens("nvarchar(5)", "varchar(50)"));
        assert!(widens("numeric(8,2)", "numeric(10,2)") && !widens("numeric(10,2)", "numeric(10,4)"));
        assert!(!widens("text", "integer") && !widens("bigint", "text"));
    }

    #[test]
    fn dependencies_come_first() {
        let order = topo(&["view", "table", "type"], &[("view", "table"), ("table", "type")]);
        assert!(order["type"] < order["table"] && order["table"] < order["view"]);
        // A cycle must not loop for ever.
        assert_eq!(topo(&[1, 2], &[(1, 2), (2, 1)]).len(), 2);
        let d = dependents(&["type"], &[("view", "table"), ("table", "type")], |_| true);
        assert_eq!(d.into_iter().collect::<Vec<_>>(), ["table", "view"]);
    }

    #[test]
    fn shared_steps_follow_any_owner() {
        let mut b = Builder::default();
        let t = b.item(DiffKind::Table, "t", Some("a".into()), Some("b".into()));
        let v = b.item(DiffKind::View, "v", Some("x".into()), Some("y".into()));
        b.step(Mode::Both, (20, 0), t, "DROP VIEW v");
        b.step(Mode::Both, (20, 0), v, "DROP VIEW v");
        b.lossy_step(Mode::Full, (60, 0), t, "ALTER TABLE t DROP COLUMN c", Some("drops column c"));
        b.step(Mode::Both, (80, 0), v, "CREATE VIEW v AS SELECT 1");
        let d = b.finish(Dialect::Postgres, "a", "b");
        let safe = d.sync_script(false);
        assert!(!safe.contains("DROP COLUMN"), "{safe}");
        let full = d.sync_script(true);
        assert!(full.contains("-- DATA LOSS: drops column c"), "{full}");
        assert!(full.find("DROP VIEW").unwrap() < full.find("DROP COLUMN").unwrap());
        assert!(d.sync_script_for(Some(&[t]), false).contains("DROP VIEW v"));
        assert_eq!(d.data_loss(t, true), ["drops column c"]);
        assert!(d.data_loss(t, false).is_empty());
    }
}
