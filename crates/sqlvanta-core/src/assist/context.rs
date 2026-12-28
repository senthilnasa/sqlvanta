//! The part of the schema that goes with a request: the tables it is most
//! likely about first, within a fixed size.

use std::collections::BTreeMap;

use super::Language;

use crate::db::meta::{ColumnInfo, ForeignKeyInfo};
use crate::db::{Cell, ResultSet};

pub const MAX_SCHEMA_CHARS: usize = 12_000;
const MAX_TABLES: usize = 60;
const MAX_COLUMNS: usize = 80;
const MAX_VALUE: usize = 60;
const MAX_COMMENT: usize = 100;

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
    /// Name, type (with NOT NULL) and whether it is part of the primary key.
    pub columns: Vec<(String, String, bool)>,
    pub foreign_keys: Vec<TableFk>,
    pub comment: String,
    /// Comments of the columns that have one.
    pub column_comments: BTreeMap<String, String>,
    /// The indexes besides the primary key, when they have been read.
    pub indexes: Option<Vec<String>>,
    /// A few real keys of a Redis pattern, to read sample values from. They
    /// stay here: only the pattern, in `name`, is described.
    pub examples: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schema {
    pub tables: Vec<TableInfo>,
}

impl Schema {
    /// Put together what the engines report. Defaults and view definitions
    /// are left out.
    pub fn new(tables: &[String], views: &[String], columns: &BTreeMap<String, Vec<ColumnInfo>>, foreign_keys: &[ForeignKeyInfo]) -> Self {
        let named = tables.iter().map(|n| (n, false)).chain(views.iter().map(|n| (n, true)));
        let tables = named
            .map(|(name, is_view)| TableInfo {
                name: name.clone(),
                is_view,
                columns: columns
                    .get(name)
                    .map(|c| {
                        c.iter()
                            .map(|c| {
                                let required = !c.nullable && c.key != "PRI";
                                let ty = format!("{}{}", c.column_type, if required { " not null" } else { "" });
                                (c.name.clone(), ty, c.key == "PRI")
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                column_comments: columns
                    .get(name)
                    .into_iter()
                    .flatten()
                    .filter(|c| !c.comment.is_empty())
                    .map(|c| (c.name.clone(), c.comment.clone()))
                    .collect(),
                foreign_keys: foreign_keys
                    .iter()
                    .filter(|f| &f.table == name)
                    .map(|f| TableFk { columns: f.columns.clone(), ref_table: f.ref_table.clone(), ref_columns: f.ref_columns.clone() })
                    .collect(),
                ..Default::default()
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

/// A name as it has to be written in SQL.
fn name(n: &str, style: &Style) -> String {
    let n = plain(n);
    let folded = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$';
    match style.quote_mixed_case && !n.chars().all(folded) {
        true => format!("\"{}\"", n.replace('"', "\"\"")),
        false => n,
    }
}

/// A database comment as a short quoted note.
fn note(comment: &str, clean: &dyn Fn(&str) -> String) -> String {
    if comment.is_empty() {
        return String::new();
    }
    let text = plain(&clean(comment)).replace('"', "'");
    let short: String = text.chars().take(MAX_COMMENT).collect();
    format!(" \"{short}{}\"", if short.len() < text.len() { "…" } else { "" })
}

/// Whether a table is named, with or without its schema (`sales.orders`).
fn mentioned(words: &std::collections::HashSet<String>, name: &str, language: Language) -> bool {
    // A key pattern is named by any of its fixed parts.
    if language == Language::Redis {
        return name.split([':', '/', '|']).any(|part| part != "*" && mentioned(words, part, Language::Sql));
    }
    let n = name.rsplit('.').next().unwrap_or(name).to_lowercase();
    let singular = n.strip_suffix("ies").map(|s| format!("{s}y")).or_else(|| n.strip_suffix('s').map(str::to_string));
    words.contains(&n) || words.contains(&format!("{n}s")) || singular.is_some_and(|s| words.contains(&s))
}

fn describe(t: &TableInfo, style: &Style) -> String {
    // A Redis entry is a key pattern with its types and counts.
    if style.language == Language::Redis {
        return format!("keys {}  ({})\n", plain(&t.name), plain(&t.comment));
    }
    let noun = match (t.is_view, style.language) {
        (true, _) => "view",
        (false, Language::Mongo) => "collection",
        (false, _) => "table",
    };
    let mut out = format!("{noun} {} (", name(&t.name, style));
    let columns: Vec<String> = t
        .columns
        .iter()
        .take(MAX_COLUMNS)
        .map(|(n, ty, pk)| {
            let comment = note(t.column_comments.get(n).map_or("", String::as_str), style.clean);
            format!("{} {}{}{comment}", name(n, style), plain(ty), if *pk { " pk" } else { "" })
        })
        .collect();
    out.push_str(&columns.join(", "));
    if t.columns.len() > MAX_COLUMNS {
        out.push_str(&format!(", … {} more columns", t.columns.len() - MAX_COLUMNS));
    }
    out.push(')');
    out.push_str(&note(&t.comment, style.clean));
    out.push('\n');
    for i in t.indexes.iter().flatten() {
        out.push_str(&format!("  {}\n", plain(i)));
    }
    for f in &t.foreign_keys {
        let list = |v: &[String]| v.iter().map(|s| name(s, style)).collect::<Vec<_>>().join(", ");
        out.push_str(&format!("  fk ({}) -> {}({})\n", list(&f.columns), name(&f.ref_table, style), list(&f.ref_columns)));
    }
    out
}

/// Choose and describe tables: `focus` first, then the ones named in any of
/// `mentions` (the request and the editor), then their foreign key
/// neighbours, then the rest while there is room. `text` never exceeds
/// `limit` bytes.
pub fn build_schema(schema: &Schema, mentions: &[&str], focus: Option<&str>, limit: usize) -> SchemaContext {
    build_styled(schema, mentions, focus, limit, &Style::default())
}

/// What else decides how tables are chosen and described.
pub(super) struct Style<'a> {
    /// Tables the user picked: they go first.
    pub picked: &'a [String],
    /// Applied to comments, which are free text.
    pub clean: &'a dyn Fn(&str) -> String,
    /// Write names that are not plain lower case in double quotes.
    pub quote_mixed_case: bool,
    /// What the entries are: tables, collections or key patterns.
    pub language: Language,
}

impl Default for Style<'_> {
    fn default() -> Self {
        Self { picked: &[], clean: &|s| s.to_string(), quote_mixed_case: false, language: Language::Sql }
    }
}

pub(super) fn build_styled(schema: &Schema, mentions: &[&str], focus: Option<&str>, limit: usize, style: &Style) -> SchemaContext {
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
            if focus == Some(t.name.as_str()) || style.picked.contains(&t.name) {
                0
            } else if mentioned(&words, &t.name, style.language) {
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
        let text = describe(t, style);
        // A larger budget takes more tables.
        if out.included < MAX_TABLES.max(limit / 200) && out.text.len() + text.len() <= room {
            out.text.push_str(&text);
            out.included += 1;
            if rank[i] < 3 {
                out.relevant.push(t.name.clone());
            }
        } else {
            left_out.push(name(&t.name, style));
        }
    }
    if !left_out.is_empty() {
        let mut note = format!("{} more {}(s) are not described", left_out.len(), style.language.noun());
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
            ..Default::default()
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
    fn a_table_is_found_without_its_schema_and_picked_ones_go_first() {
        let mut tables: Vec<TableInfo> = (0..80).map(|i| table(&format!("dbo_{i:02}"), &[])).collect();
        tables.push(table("sales.orders", &[]));
        let s = Schema { tables };
        for sql in ["SELECT * FROM orders", "SELECT * FROM sales.orders", "SELECT * FROM [sales].[orders]"] {
            let c = build_schema(&s, &[sql], None, MAX_SCHEMA_CHARS);
            assert_eq!(c.relevant, ["sales.orders"], "{sql}");
            assert!(c.text.starts_with("table sales.orders ("));
        }
        let picked = ["dbo_79".to_string()];
        let c = build_styled(&s, &[], None, 2000, &Style { picked: &picked, ..Default::default() });
        assert!(c.text.starts_with("table dbo_79 (") && c.relevant == ["dbo_79"]);
        assert!(build_schema(&s, &[], None, 40_000).included > MAX_TABLES);
    }

    #[test]
    fn nullability_comments_and_indexes_are_described() {
        let column = |name: &str, nullable, key: &str, comment: &str| ColumnInfo {
            name: name.into(),
            column_type: "int".into(),
            nullable,
            key: key.into(),
            comment: comment.into(),
            ..Default::default()
        };
        let columns = BTreeMap::from([(
            "t".to_string(),
            vec![column("id", false, "PRI", ""), column("a", false, "", "net \"total\" of acme_admin"), column("b", true, "", "")],
        )]);
        let mut s = Schema::new(&["t".into()], &[], &columns, &[]);
        s.tables[0].comment = "Ledger".into();
        s.tables[0].indexes = Some(vec!["unique index t_a (a, b)".into()]);
        let hide = |c: &str| c.replace("acme_admin", "<hidden>");
        let c = build_styled(&s, &[], None, 5000, &Style { clean: &hide, ..Default::default() });
        let want = "table t (id int pk, a int not null \"net 'total' of <hidden>\", b int) \"Ledger\"\n  unique index t_a (a, b)\n";
        assert_eq!(c.text, want);
    }

    #[test]
    fn mixed_case_names_are_quoted_for_postgres() {
        let mut t = table("OrderLine", &["Customer"]);
        t.columns[1].0 = "Unit Price".into();
        let s = Schema { tables: vec![t, table("plain_one", &[])] };
        let c = build_styled(&s, &[], None, 5000, &Style { quote_mixed_case: true, ..Default::default() });
        assert!(c.text.contains("table \"OrderLine\" (id int pk, \"Unit Price\" varchar(200))"), "{}", c.text);
        assert!(c.text.contains("fk (\"Customer_id\") -> \"Customer\"(id)") && c.text.contains("table plain_one (id int pk"));
        assert!(build_schema(&s, &[], None, 5000).text.contains("table OrderLine ("));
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
