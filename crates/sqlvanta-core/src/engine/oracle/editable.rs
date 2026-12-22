//! Which table a query result can be edited in. The driver names no source
//! columns, so a plain single-table `SELECT` is read here; anything else stays
//! read-only.

use ::oracle::Connection as Client;

use super::{query, s, text};
use crate::db::ResultSet;
use crate::sql::text::{pieces, Kind, Piece};
use crate::Result;

/// One entry of the select list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    /// `*` or `t.*`.
    Star,
    Column(String),
    Expression,
}

#[derive(Debug, PartialEq, Eq)]
struct Select {
    owner: Option<String>,
    table: String,
    items: Vec<Item>,
}

/// The name a word or quoted identifier stands for.
fn name(sql: &str, p: &Piece) -> Option<String> {
    let t = p.text(sql);
    match p.kind {
        Kind::Quoted => t.strip_prefix('"')?.strip_suffix('"').map(str::to_string),
        // `@` names a database link.
        Kind::Word if !t.starts_with(|c: char| c.is_ascii_digit()) && !t.contains('@') => Some(t.to_uppercase()),
        _ => None,
    }
}

fn item(sql: &str, part: &[Piece]) -> Item {
    let is = |p: &Piece, t: &str| p.text(sql).eq_ignore_ascii_case(t);
    let n = part.len();
    if n > 0 && is(&part[n - 1], "*") && (n == 1 || (n == 3 && is(&part[1], "."))) {
        return Item::Star;
    }
    // `[table.]column [[AS] alias]`
    let mut rest = part;
    if rest.len() >= 3 && is(&rest[1], ".") {
        rest = &rest[2..];
    }
    let column = rest.first().and_then(|p| name(sql, p));
    let tail_is_alias = match rest.get(1..).unwrap_or_default() {
        [] => true,
        [a] => name(sql, a).is_some(),
        [kw, a] => is(kw, "AS") && name(sql, a).is_some(),
        _ => false,
    };
    match column {
        Some(c) if tail_is_alias => Item::Column(c),
        _ => Item::Expression,
    }
}

/// `sql` when it reads exactly one table, row for row.
fn parse(sql: &str) -> Option<Select> {
    let all: Vec<Piece> = pieces(sql).into_iter().filter(|p| p.kind != Kind::Comment).collect();
    let word = |p: &Piece| if p.kind == Kind::Word { p.text(sql).to_ascii_uppercase() } else { String::new() };
    if word(all.first()?) != "SELECT" || matches!(word(all.get(1)?).as_str(), "DISTINCT" | "UNIQUE") {
        return None;
    }
    let mut depth = 0;
    let mut from = None;
    let mut commas = Vec::new();
    for (i, p) in all.iter().enumerate().skip(1) {
        match p.text(sql) {
            "(" => depth += 1,
            ")" => depth -= 1,
            "," if depth == 0 && from.is_none() => commas.push(i),
            _ if depth == 0 => match word(p).as_str() {
                "FROM" if from.is_none() => from = Some(i),
                "JOIN" | "GROUP" | "HAVING" | "CONNECT" | "START" | "UNION" | "INTERSECT" | "MINUS" | "EXCEPT" | "PIVOT" | "UNPIVOT"
                | "MODEL" | "MATCH_RECOGNIZE" => return None,
                _ => {}
            },
            _ => {}
        }
    }
    let from = from?;
    let mut items = Vec::new();
    let mut start = 1;
    for end in commas.into_iter().chain([from]) {
        items.push(item(sql, all.get(start..end)?));
        start = end + 1;
    }

    let mut at = from + 1;
    let first = name(sql, all.get(at)?)?;
    at += 1;
    let (mut owner, mut table) = (None, first);
    if all.get(at).is_some_and(|p| p.text(sql) == ".") {
        owner = Some(table);
        table = name(sql, all.get(at + 1)?)?;
        at += 2;
    }
    let ends = |p: &Piece| p.text(sql) == ";" || matches!(word(p).as_str(), "WHERE" | "ORDER" | "OFFSET" | "FETCH" | "FOR");
    // An alias, then nothing that adds rows from elsewhere.
    if all.get(at).is_some_and(|p| !ends(p) && name(sql, p).is_some()) {
        at += 1;
    }
    if all.get(at).is_some_and(|p| !ends(p)) {
        return None;
    }
    Some(Select { owner, table, items })
}

/// Name the source of each result column of an editable query.
pub(super) fn annotate(c: &Client, sql: &str, rs: &mut ResultSet) -> Result<()> {
    let Some(select) = parse(sql) else { return Ok(()) };
    let owner = match &select.owner {
        Some(o) => o.clone(),
        None => s(&query(c, "SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM dual", &[])?[0], 0),
    };
    let binds = [text(&owner), text(&select.table)];
    // Views and synonyms are not found, and so not edited.
    let columns: Vec<String> = query(
        c,
        "SELECT c.column_name FROM all_tab_cols c JOIN all_tables t ON t.owner = c.owner AND t.table_name = c.table_name \
         WHERE c.owner = :1 AND c.table_name = :2 AND c.hidden_column = 'NO' ORDER BY c.column_id",
        &binds,
    )?
    .iter()
    .map(|r| s(r, 0))
    .collect();
    let keys: Vec<String> = query(
        c,
        "SELECT k.column_name FROM all_constraints p JOIN all_cons_columns k ON k.owner = p.owner AND \
         k.constraint_name = p.constraint_name WHERE p.owner = :1 AND p.table_name = :2 AND p.constraint_type = 'P'",
        &binds,
    )?
    .iter()
    .map(|r| s(r, 0))
    .collect();
    let mut sources: Vec<Option<&String>> = Vec::new();
    for item in &select.items {
        match item {
            Item::Star => sources.extend(columns.iter().map(Some)),
            Item::Column(n) => sources.push(columns.iter().find(|c| *c == n)),
            Item::Expression => sources.push(None),
        }
    }
    if sources.len() != rs.columns.len() {
        return Ok(());
    }
    for (meta, source) in rs.columns.iter_mut().zip(sources) {
        let Some(column) = source else { continue };
        meta.schema = owner.clone();
        meta.table = select.table.clone();
        meta.org_table = select.table.clone();
        meta.org_name = column.clone();
        meta.primary_key = keys.contains(column);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(n: &str) -> Item {
        Item::Column(n.into())
    }

    #[test]
    fn plain_selects() {
        let p = parse(
            "select id, t.name as n, \"Mixed\" m, upper(name), id + 1 from shop.items t where id in (select 1 from dual) order by 1;",
        )
        .unwrap();
        assert_eq!((p.owner.as_deref(), p.table.as_str()), (Some("SHOP"), "ITEMS"));
        assert_eq!(p.items, [column("ID"), column("NAME"), column("Mixed"), Item::Expression, Item::Expression]);
        assert_eq!(parse("SELECT /*+ x */ i.*, rowid FROM items i").unwrap().items, [Item::Star, column("ROWID")]);
        assert_eq!(parse("select * from items fetch first 5 rows only").unwrap().items, [Item::Star]);
    }

    #[test]
    fn others_are_read_only() {
        for sql in [
            "select distinct a from t",
            "select a from t, u",
            "select a from t join u using (a)",
            "select a from t x natural join u",
            "select a from (select a from t)",
            "select a from t union select a from u",
            "select a, count(*) from t group by a",
            "select a from t connect by prior a = b",
            "select a from t@remote",
            "with x as (select 1 a from dual) select a from x",
            "update t set a = 1",
        ] {
            assert_eq!(parse(sql), None, "{sql}");
        }
    }
}
