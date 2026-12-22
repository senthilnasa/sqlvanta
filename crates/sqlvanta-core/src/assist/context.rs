//! The part of the schema that goes with a request: the tables it is most
//! likely about first, within a fixed size.

use std::collections::BTreeMap;

use crate::db::meta::{ColumnInfo, ForeignKeyInfo};
use crate::db::{Cell, ResultSet};

pub const MAX_SCHEMA_CHARS: usize = 12_000;
const MAX_TABLES: usize = 60;
const MAX_COLUMNS: usize = 80;
const MAX_VALUE: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableFk {
    pub columns: Vec<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableInfo {
    pub name: String,
    pub is_view: bool,
    /// Name, type and whether it is part of the primary key.
    pub columns: Vec<(String, String, bool)>,
    pub foreign_keys: Vec<TableFk>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schema {
    pub tables: Vec<TableInfo>,
}

impl Schema {
    /// Put together what the engines report. Comments, defaults and view
    /// definitions are left out.
    pub fn new(tables: &[String], views: &[String], columns: &BTreeMap<String, Vec<ColumnInfo>>, foreign_keys: &[ForeignKeyInfo]) -> Self {
        let named = tables.iter().map(|n| (n, false)).chain(views.iter().map(|n| (n, true)));
        let tables = named
            .map(|(name, is_view)| TableInfo {
                name: name.clone(),
                is_view,
                columns: columns
                    .get(name)
                    .map(|c| c.iter().map(|c| (c.name.clone(), c.column_type.clone(), c.key == "PRI")).collect())
                    .unwrap_or_default(),
                foreign_keys: foreign_keys
                    .iter()
                    .filter(|f| &f.table == name)
                    .map(|f| TableFk { columns: f.columns.clone(), ref_table: f.ref_table.clone(), ref_columns: f.ref_columns.clone() })
                    .collect(),
            })
            .collect();
        Self { tables }
    }
}

/// The schema text of a request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaContext {
    pub text: String,
    /// Tables the request seems to be about (named, or one key away), in the
    /// order they were put in.
    pub relevant: Vec<String>,
    pub included: usize,
    pub total: usize,
}

/// A name as one line of plain text.
fn plain(name: &str) -> String {
    name.chars().map(|c| if c.is_control() { ' ' } else { c }).take(128).collect()
}

fn mentioned(words: &std::collections::HashSet<String>, name: &str) -> bool {
    let n = name.to_lowercase();
    let singular = n.strip_suffix("ies").map(|s| format!("{s}y")).or_else(|| n.strip_suffix('s').map(str::to_string));
    words.contains(&n) || words.contains(&format!("{n}s")) || singular.is_some_and(|s| words.contains(&s))
}

fn describe(t: &TableInfo) -> String {
    let mut out = format!("{} {} (", if t.is_view { "view" } else { "table" }, plain(&t.name));
    let columns: Vec<String> = t
        .columns
        .iter()
        .take(MAX_COLUMNS)
        .map(|(n, ty, pk)| format!("{} {}{}", plain(n), plain(ty), if *pk { " pk" } else { "" }))
        .collect();
    out.push_str(&columns.join(", "));
    if t.columns.len() > MAX_COLUMNS {
        out.push_str(&format!(", … {} more columns", t.columns.len() - MAX_COLUMNS));
    }
    out.push_str(")\n");
    for f in &t.foreign_keys {
        let list = |v: &[String]| v.iter().map(|s| plain(s)).collect::<Vec<_>>().join(", ");
        out.push_str(&format!("  fk ({}) -> {}({})\n", list(&f.columns), plain(&f.ref_table), list(&f.ref_columns)));
    }
    out
}

/// Choose and describe tables: `focus` first, then the ones named in any of
/// `mentions` (the request and the editor), then their foreign key
/// neighbours, then the rest while there is room. `text` never exceeds
/// `limit` bytes.
pub fn build_schema(schema: &Schema, mentions: &[&str], focus: Option<&str>, limit: usize) -> SchemaContext {
    let words: std::collections::HashSet<String> = mentions
        .iter()
        .flat_map(|m| m.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$'))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let mut rank: Vec<u8> = schema
        .tables
        .iter()
        .map(|t| {
            if focus == Some(t.name.as_str()) {
                0
            } else if mentioned(&words, &t.name) {
                1
            } else {
                3
            }
        })
        .collect();
    let named: Vec<usize> = (0..rank.len()).filter(|&i| rank[i] < 2).collect();
    for i in 0..rank.len() {
        let t = &schema.tables[i];
        let neighbour = named.iter().any(|&n| {
            let other = &schema.tables[n];
            t.foreign_keys.iter().any(|f| f.ref_table == other.name) || other.foreign_keys.iter().any(|f| f.ref_table == t.name)
        });
        if neighbour && rank[i] == 3 {
            rank[i] = 2;
        }
    }
    let mut order: Vec<usize> = (0..schema.tables.len()).collect();
    order.sort_by_key(|&i| (rank[i], schema.tables[i].name.to_lowercase()));

    let mut out = SchemaContext { total: schema.tables.len(), ..Default::default() };
    // Room for the closing note.
    let room = limit.saturating_sub(400);
    let mut left_out = Vec::new();
    for i in order {
        let t = &schema.tables[i];
        let text = describe(t);
        if out.included < MAX_TABLES && out.text.len() + text.len() <= room {
            out.text.push_str(&text);
            out.included += 1;
            if rank[i] < 3 {
                out.relevant.push(t.name.clone());
            }
        } else {
            left_out.push(plain(&t.name));
        }
    }
    if !left_out.is_empty() {
        let mut note = format!("{} more table(s) are not described", left_out.len());
        let mut names = String::new();
        for n in &left_out {
            if out.text.len() + note.len() + names.len() + n.len() + 8 > limit {
                names.push_str(", …");
                break;
            }
            names.push_str(if names.is_empty() { ": " } else { ", " });
            names.push_str(n);
        }
        note.push_str(&names);
        note.push('\n');
        if out.text.len() + note.len() <= limit {
            out.text.push_str(&note);
        }
    }
    out
}

fn value(cell: &Cell) -> String {
    match cell {
        Cell::Null => "NULL".into(),
        Cell::Bytes(b) => format!("<{} bytes>", b.len()),
        other => {
            let text = other.as_text().unwrap_or_default();
            let mut v: String = plain(&text).chars().take(MAX_VALUE).collect();
            if text.chars().count() > MAX_VALUE {
                v.push('…');
            }
            v
        }
    }
}

/// A few rows of a table. Call only when the user allows sample rows.
pub fn render_samples(table: &str, rows: &ResultSet) -> String {
    let mut out = format!("sample rows of {}:\n", plain(table));
    out.push_str(&rows.columns.iter().map(|c| plain(&c.name)).collect::<Vec<_>>().join(" | "));
    out.push('\n');
    for row in rows.rows.iter().take(3) {
        out.push_str(&row.iter().map(value).collect::<Vec<_>>().join(" | "));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::value::ColumnMeta;

    fn table(name: &str, refs: &[&str]) -> TableInfo {
        TableInfo {
            name: name.into(),
            is_view: false,
            columns: vec![("id".into(), "int".into(), true), ("note".into(), "varchar(200)".into(), false)],
            foreign_keys: refs
                .iter()
                .map(|r| TableFk { columns: vec![format!("{r}_id")], ref_table: r.to_string(), ref_columns: vec!["id".into()] })
                .collect(),
        }
    }

    #[test]
    fn named_tables_first_then_their_neighbours() {
        let s = Schema {
            tables: vec![table("audit", &[]), table("customer", &[]), table("invoice", &["customer"]), table("orders", &["customer"])],
        };
        let c = build_schema(&s, &["all orders of last week"], None, MAX_SCHEMA_CHARS);
        assert_eq!(c.relevant, ["orders", "customer"]);
        let at = |n: &str| c.text.find(&format!("table {n} ")).unwrap();
        assert!(at("orders") < at("customer") && at("customer") < at("audit"));
        assert!(c.text.contains("fk (customer_id) -> customer(id)"));
        // Singular and plural, and the table being asked about.
        assert_eq!(build_schema(&s, &["SELECT * FROM x -- the order"], None, 5000).relevant[0], "orders");
        assert_eq!(build_schema(&s, &[], Some("audit"), 5000).relevant, ["audit"]);
    }

    #[test]
    fn stays_within_the_limit() {
        let s = Schema { tables: (0..500).map(|i| table(&format!("table_number_{i}"), &[])).collect() };
        for limit in [500, 1000, 4000, MAX_SCHEMA_CHARS] {
            let c = build_schema(&s, &["table_number_499"], None, limit);
            assert!(c.text.len() <= limit, "{} > {limit}", c.text.len());
            assert!(c.included < 500 && c.total == 500);
            assert!(c.text.contains("more table(s) are not described"));
        }
        assert!(build_schema(&s, &["table_number_499"], None, 1000).text.starts_with("table table_number_499 "));
        let mut wide = table("wide", &[]);
        wide.columns = (0..1000).map(|i| (format!("c{i}"), "int".into(), false)).collect();
        let c = build_schema(&Schema { tables: vec![wide] }, &[], None, MAX_SCHEMA_CHARS);
        assert!(c.text.contains("920 more columns") && c.text.len() <= MAX_SCHEMA_CHARS);
    }

    #[test]
    fn samples_are_short() {
        let mut rs = ResultSet::default();
        rs.columns.push(ColumnMeta {
            name: "c".into(),
            org_name: String::new(),
            table: String::new(),
            org_table: String::new(),
            schema: String::new(),
            type_name: "text".into(),
            numeric: false,
            binary: false,
            primary_key: false,
            not_null: false,
            auto_increment: false,
            unsigned: false,
        });
        rs.rows = (0..10).map(|_| vec![Cell::Text("x\ny".repeat(100))]).collect();
        let text = render_samples("t", &rs);
        assert_eq!(text.lines().count(), 5);
        assert!(text.len() < 300);
    }
}
