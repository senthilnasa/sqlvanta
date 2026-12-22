//! SQL dump of PostgreSQL schemas, written from the catalogs.
//!
//! "Database" in [`super::DumpOptions`] means a schema. Definitions are read
//! with `search_path` set to their own schema, so that names inside the schema
//! stay unqualified and the script can be restored under another schema name.
//!
//! Order: schemas, extensions, then types, sequences, functions and tables as
//! their dependencies require; rows; keys and indexes; views; foreign keys;
//! triggers and policies.

use std::collections::{HashMap, HashSet};

use futures_util::TryStreamExt;
use tokio_postgres::{Client, Row, SimpleQueryMessage};

use super::shared::{dependency_order, Dump, Inserts};
use super::{wanted, DumpPhase};
use crate::db::meta::ObjectKind;
use crate::engine::postgres::{map_err, qualified, quote_ident as q, quote_literal as lit};
use crate::engine::{Connection, Session};
use crate::{Error, Result};

pub(super) const HEADER: &str = "SET client_encoding = 'UTF8';\n\
    SET standard_conforming_strings = on;\n\
    SET check_function_bodies = false;\n\
    SET DateStyle = 'ISO, YMD';\n\
    SET IntervalStyle = 'postgres';\n\
    SET TimeZone = 'UTC';\n\
    SET lc_monetary = 'C';\n\
    SET client_min_messages = warning;\n\n";

/// Settings under which values are read, so that their text is exact.
const SOURCE_SETTINGS: &str = "SET client_encoding = 'UTF8'; SET DateStyle = 'ISO, YMD'; SET IntervalStyle = 'postgres'; \
    SET extra_float_digits = 3; SET bytea_output = 'hex'; SET lc_monetary = 'C'; SET TimeZone = 'UTC'; \
    SET statement_timeout = 0; SET row_security = off";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Type,
    Sequence,
    Function,
    Procedure,
    Aggregate,
    Table,
    View,
    MatView,
}

impl Kind {
    fn keyword(self) -> &'static str {
        match self {
            Kind::Type => "TYPE",
            Kind::Sequence => "SEQUENCE",
            Kind::Function => "FUNCTION",
            Kind::Procedure => "PROCEDURE",
            Kind::Aggregate => "AGGREGATE",
            Kind::Table => "TABLE",
            Kind::View => "VIEW",
            Kind::MatView => "MATERIALIZED VIEW",
        }
    }
    fn file(self) -> &'static str {
        match self {
            Kind::Type => "type",
            Kind::Sequence => "seq",
            Kind::Function => "func",
            Kind::Procedure => "proc",
            Kind::Aggregate => "agg",
            Kind::Table => "table",
            Kind::View | Kind::MatView => "view",
        }
    }
    fn object_kind(self) -> Option<ObjectKind> {
        match self {
            Kind::Table => Some(ObjectKind::Table),
            Kind::View | Kind::MatView => Some(ObjectKind::View),
            Kind::Function | Kind::Aggregate => Some(ObjectKind::Function),
            Kind::Procedure => Some(ObjectKind::Procedure),
            Kind::Type | Kind::Sequence => None,
        }
    }
}

/// A dependency key: `c` relation, `t` type, `p` function.
type Key = (char, u32);

struct Node {
    kind: Kind,
    key: Key,
    schema: String,
    name: String,
    /// The `CREATE` statement without the final `;`.
    create: String,
    /// What follows `DROP <keyword> IF EXISTS`.
    drop: String,
    /// `DOMAIN` is dropped with its own keyword.
    drop_keyword: &'static str,
    /// `COMMENT ON ...` statements.
    comments: Vec<String>,
}

#[derive(Debug, Clone)]
struct Column {
    name: String,
    type_name: String,
    identity: String,
    generated: bool,
    /// The sequence of an identity column.
    identity_sequence: Option<String>,
}

struct Table {
    oid: u32,
    schema: String,
    name: String,
    /// Holds rows of its own (not a partitioned or foreign table).
    has_rows: bool,
    columns: Vec<Column>,
}

/// A statement that belongs to a table and is written after the rows.
struct Extra {
    table: u32,
    schema: String,
    name: String,
    sql: String,
    /// Constraint: its type letter. Otherwise empty.
    kind: String,
}

struct OwnedSequence {
    key: Key,
    schema: String,
    name: String,
    table: Option<u32>,
    owner: Option<String>,
}

#[derive(Default)]
struct Catalog {
    nodes: Vec<Node>,
    tables: Vec<Table>,
    sequences: Vec<OwnedSequence>,
    constraints: Vec<Extra>,
    foreign_keys: Vec<Extra>,
    indexes: Vec<Extra>,
    triggers: Vec<Extra>,
    policies: Vec<Extra>,
}

fn text(r: &Row, i: usize) -> String {
    r.get::<_, Option<String>>(i).unwrap_or_default()
}

fn opt(r: &Row, i: usize) -> Option<String> {
    r.get::<_, Option<String>>(i).filter(|s| !s.is_empty())
}

async fn query(c: &Client, sql: &str, schema: &str) -> Result<Vec<Row>> {
    c.query(sql, &[&schema]).await.map_err(map_err)
}

fn comment(target: &str, value: Option<String>) -> Vec<String> {
    value.map(|v| format!("COMMENT ON {target} IS {}", lit(&v))).into_iter().collect()
}

pub(super) async fn dump(session: &Session, dump: &mut Dump<'_, '_>) -> Result<()> {
    let Connection::Postgres(conn) = session.conn().await? else {
        return Err(Error::invalid("Not a PostgreSQL connection"));
    };
    let c = conn.client();
    conn.batch(SOURCE_SETTINGS).await?;
    let begin = if dump.opts.single_transaction { "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY" } else { "BEGIN READ ONLY" };
    conn.batch(begin).await?;
    let result = write(c, session.info().major, dump).await;
    let _ = conn.batch("ROLLBACK").await;
    result
}

/// Read everything about one schema. `search_path` is set to it.
async fn read_schema(c: &Client, major: u16, schema: &str, cat: &mut Catalog, dump: &mut Dump<'_, '_>) -> Result<()> {
    c.batch_execute(&format!("SET search_path = {}", q(schema))).await.map_err(map_err)?;
    const NOT_EXT: &str = "NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.objid = x.oid AND e.deptype = 'e')";
    let in_schema = |alias: &str, column: &str| format!("JOIN pg_namespace n ON n.oid = {alias}.{column} AND n.nspname = $1");

    // ---- types
    let attributes = query(
        c,
        &format!(
            "SELECT t.oid, a.attname::text, format_type(a.atttypid, a.atttypmod), \
             CASE WHEN a.attcollation <> at.typcollation THEN quote_ident(cn.nspname) || '.' || quote_ident(co.collname) END \
             FROM pg_type t {} JOIN pg_class x ON x.oid = t.typrelid AND x.relkind = 'c' \
             JOIN pg_attribute a ON a.attrelid = x.oid AND a.attnum > 0 AND NOT a.attisdropped \
             JOIN pg_type at ON at.oid = a.atttypid \
             LEFT JOIN pg_collation co ON co.oid = a.attcollation LEFT JOIN pg_namespace cn ON cn.oid = co.collnamespace \
             ORDER BY t.oid, a.attnum",
            in_schema("t", "typnamespace")
        ),
        schema,
    )
    .await?;
    let domain_checks = query(
        c,
        &format!(
            "SELECT x.contypid, x.conname::text, pg_get_constraintdef(x.oid, true) FROM pg_constraint x \
             JOIN pg_type t ON t.oid = x.contypid {} WHERE x.contype = 'c' ORDER BY x.conname",
            in_schema("t", "typnamespace")
        ),
        schema,
    )
    .await?;
    let ranges = query(
        c,
        &format!(
            "SELECT r.rngtypid, format_type(r.rngsubtype, NULL), \
             NULLIF(r.rngsubdiff::regproc::text, '-'), NULLIF(r.rngcanonical::regproc::text, '-'), \
             CASE WHEN NOT o.opcdefault THEN quote_ident(o.opcname) END \
             FROM pg_range r JOIN pg_type t ON t.oid = r.rngtypid {} JOIN pg_opclass o ON o.oid = r.rngsubopc",
            in_schema("t", "typnamespace")
        ),
        schema,
    )
    .await?;
    let types = query(
        c,
        &format!(
            "SELECT x.oid, x.typname::text, x.typtype::text, format_type(x.typbasetype, x.typtypmod), x.typnotnull, x.typdefault, \
             CASE WHEN x.typtype = 'd' AND x.typcollation <> b.typcollation \
                  THEN quote_ident(cn.nspname) || '.' || quote_ident(co.collname) END, \
             obj_description(x.oid, 'pg_type'), \
             ARRAY(SELECT enumlabel::text FROM pg_enum WHERE enumtypid = x.oid ORDER BY enumsortorder) \
             FROM pg_type x {} LEFT JOIN pg_type b ON b.oid = x.typbasetype \
             LEFT JOIN pg_collation co ON co.oid = x.typcollation LEFT JOIN pg_namespace cn ON cn.oid = co.collnamespace \
             LEFT JOIN pg_class rel ON rel.oid = x.typrelid \
             WHERE (x.typtype IN ('e', 'd', 'r') OR (x.typtype = 'c' AND rel.relkind = 'c')) AND {NOT_EXT} ORDER BY x.typname",
            in_schema("x", "typnamespace")
        ),
        schema,
    )
    .await?;
    for r in &types {
        let oid: u32 = r.get(0);
        let name = text(r, 1);
        let ident = q(&name);
        let mut drop_keyword = "TYPE";
        let create = match text(r, 2).as_str() {
            "e" => {
                let labels: Vec<String> = r.get(8);
                format!("CREATE TYPE {ident} AS ENUM ({})", labels.iter().map(|l| lit(l)).collect::<Vec<_>>().join(", "))
            }
            "d" => {
                drop_keyword = "DOMAIN";
                let mut s = format!("CREATE DOMAIN {ident} AS {}", text(r, 3));
                if let Some(c) = opt(r, 6) {
                    s.push_str(&format!(" COLLATE {c}"));
                }
                if let Some(d) = r.get::<_, Option<String>>(5) {
                    s.push_str(&format!(" DEFAULT {d}"));
                }
                if r.get::<_, bool>(4) {
                    s.push_str(" NOT NULL");
                }
                for k in domain_checks.iter().filter(|k| k.get::<_, u32>(0) == oid) {
                    s.push_str(&format!(" CONSTRAINT {} {}", q(&text(k, 1)), text(k, 2)));
                }
                s
            }
            "r" => {
                let Some(g) = ranges.iter().find(|g| g.get::<_, u32>(0) == oid) else { continue };
                let mut parts = vec![format!("subtype = {}", text(g, 1))];
                parts.extend(opt(g, 4).map(|o| format!("subtype_opclass = {o}")));
                parts.extend(opt(g, 3).map(|f| format!("canonical = {f}")));
                parts.extend(opt(g, 2).map(|f| format!("subtype_diff = {f}")));
                format!("CREATE TYPE {ident} AS RANGE ({})", parts.join(", "))
            }
            _ => {
                let fields: Vec<String> = attributes
                    .iter()
                    .filter(|a| a.get::<_, u32>(0) == oid)
                    .map(|a| {
                        let collate = opt(a, 3).map(|c| format!(" COLLATE {c}")).unwrap_or_default();
                        format!("{} {}{collate}", q(&text(a, 1)), text(a, 2))
                    })
                    .collect();
                format!("CREATE TYPE {ident} AS ({})", fields.join(", "))
            }
        };
        cat.nodes.push(Node {
            kind: Kind::Type,
            key: ('t', oid),
            schema: schema.into(),
            create,
            drop: ident.clone(),
            drop_keyword,
            comments: comment(&format!("{drop_keyword} {ident}"), opt(r, 7)),
            name,
        });
    }

    // ---- sequences (those of identity columns are part of their table)
    let sequences = query(
        c,
        &format!(
            "SELECT x.oid, x.relname::text, format_type(s.seqtypid, NULL), s.seqstart, s.seqincrement, s.seqmin, s.seqmax, \
             s.seqcache, s.seqcycle, t.oid, t.relname::text, a.attname::text, obj_description(x.oid, 'pg_class'), \
             x.relpersistence::text \
             FROM pg_class x {} JOIN pg_sequence s ON s.seqrelid = x.oid \
             LEFT JOIN pg_depend d ON d.classid = 'pg_class'::regclass AND d.objid = x.oid AND d.deptype = 'a' \
                  AND d.refclassid = 'pg_class'::regclass AND d.refobjsubid > 0 \
             LEFT JOIN pg_class t ON t.oid = d.refobjid \
             LEFT JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid \
             WHERE x.relkind = 'S' AND NOT EXISTS (SELECT 1 FROM pg_depend i WHERE i.classid = 'pg_class'::regclass \
                  AND i.objid = x.oid AND i.deptype IN ('i', 'e')) ORDER BY x.relname",
            in_schema("x", "relnamespace")
        ),
        schema,
    )
    .await?;
    for r in &sequences {
        let oid: u32 = r.get(0);
        let name = text(r, 1);
        let ident = q(&name);
        let create = format!(
            "CREATE {}SEQUENCE {ident} AS {} INCREMENT BY {} MINVALUE {} MAXVALUE {} START WITH {} CACHE {}{}",
            if text(r, 13) == "u" { "UNLOGGED " } else { "" },
            text(r, 2),
            r.get::<_, i64>(4),
            r.get::<_, i64>(5),
            r.get::<_, i64>(6),
            r.get::<_, i64>(3),
            r.get::<_, i64>(7),
            if r.get::<_, bool>(8) { " CYCLE" } else { "" }
        );
        cat.sequences.push(OwnedSequence {
            key: ('c', oid),
            schema: schema.into(),
            name: name.clone(),
            table: r.get(9),
            owner: opt(r, 10).map(|t| format!("{}.{}", q(&t), q(&text(r, 11)))),
        });
        cat.nodes.push(Node {
            kind: Kind::Sequence,
            key: ('c', oid),
            schema: schema.into(),
            create,
            drop: ident.clone(),
            drop_keyword: "SEQUENCE",
            comments: comment(&format!("SEQUENCE {ident}"), opt(r, 12)),
            name,
        });
    }

    // ---- tables and views
    let virtual_generated = if major >= 18 { "a.attgenerated <> ''" } else { "a.attgenerated = 's'" };
    let columns = query(
        c,
        &format!(
            "SELECT x.oid, a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attidentity::text, \
             a.attgenerated::text, pg_get_expr(d.adbin, d.adrelid), \
             CASE WHEN a.attcollation <> t.typcollation THEN quote_ident(cn.nspname) || '.' || quote_ident(co.collname) END, \
             a.attislocal, col_description(x.oid, a.attnum), \
             sq.relname::text, sq.seqstart, sq.seqincrement, sq.seqmin, sq.seqmax, sq.seqcache, sq.seqcycle, {virtual_generated} \
             FROM pg_class x {} JOIN pg_attribute a ON a.attrelid = x.oid AND a.attnum > 0 AND NOT a.attisdropped \
             JOIN pg_type t ON t.oid = a.atttypid \
             LEFT JOIN pg_attrdef d ON d.adrelid = x.oid AND d.adnum = a.attnum \
             LEFT JOIN pg_collation co ON co.oid = a.attcollation LEFT JOIN pg_namespace cn ON cn.oid = co.collnamespace \
             LEFT JOIN LATERAL (SELECT c.relname, s.* FROM pg_depend dp JOIN pg_sequence s ON s.seqrelid = dp.objid \
                  JOIN pg_class c ON c.oid = dp.objid WHERE dp.classid = 'pg_class'::regclass AND dp.refobjid = x.oid \
                  AND dp.refobjsubid = a.attnum AND dp.deptype = 'i') sq ON true \
             WHERE x.relkind IN ('r', 'p', 'f', 'v', 'm') ORDER BY x.oid, a.attnum",
            in_schema("x", "relnamespace")
        ),
        schema,
    )
    .await?;
    let relations = query(
        c,
        &format!(
            "SELECT x.oid, x.relname::text, x.relkind::text, x.relpersistence::text, array_to_string(x.reloptions, ', '), \
             x.relispartition, pg_get_expr(x.relpartbound, x.oid), pg_get_partkeydef(x.oid), obj_description(x.oid, 'pg_class'), \
             CASE WHEN x.relkind IN ('v', 'm') THEN pg_get_viewdef(x.oid, true) END, \
             (SELECT string_agg(i.inhparent::regclass::text, ', ' ORDER BY i.inhseqno) FROM pg_inherits i WHERE i.inhrelid = x.oid) \
             FROM pg_class x {} WHERE x.relkind IN ('r', 'p', 'f', 'v', 'm') AND {NOT_EXT} ORDER BY x.relname",
            in_schema("x", "relnamespace")
        ),
        schema,
    )
    .await?;
    for r in &relations {
        let oid: u32 = r.get(0);
        let name = text(r, 1);
        let ident = q(&name);
        let relkind = text(r, 2);
        if relkind == "f" {
            dump.skip(format!("foreign table {schema}.{name}"))?;
            continue;
        }
        let cols: Vec<&Row> = columns.iter().filter(|x| x.get::<_, u32>(0) == oid).collect();
        let options = opt(r, 4).map(|o| format!(" WITH ({o})")).unwrap_or_default();
        let kind = match relkind.as_str() {
            "v" => Kind::View,
            "m" => Kind::MatView,
            _ => Kind::Table,
        };
        let mut comments = comment(&format!("{} {ident}", kind.keyword()), opt(r, 8));
        for col in &cols {
            comments.extend(comment(&format!("COLUMN {ident}.{}", q(&text(col, 1))), opt(col, 9)));
        }
        let create = match kind {
            Kind::View => {
                let body = text(r, 9);
                format!("CREATE VIEW {ident}{options} AS\n{}", body.trim_end().trim_end_matches(';'))
            }
            Kind::MatView => {
                let body = text(r, 9);
                format!("CREATE MATERIALIZED VIEW {ident}{options} AS\n{}\nWITH NO DATA", body.trim_end().trim_end_matches(';'))
            }
            _ => {
                let unlogged = if text(r, 3) == "u" { "UNLOGGED " } else { "" };
                let parents = opt(r, 10);
                let partition = r.get::<_, bool>(5);
                let key = opt(r, 7).map(|k| format!(" PARTITION BY {k}")).unwrap_or_default();
                if partition {
                    let parent = parents.unwrap_or_default();
                    format!("CREATE {unlogged}TABLE {ident} PARTITION OF {parent} {}{key}{options}", text(r, 6))
                } else {
                    let mut lines = Vec::new();
                    for col in cols.iter().filter(|col| col.get::<_, bool>(8)) {
                        lines.push(format!("    {}", column_sql(col)));
                    }
                    let inherits = parents.map(|p| format!(" INHERITS ({p})")).unwrap_or_default();
                    format!("CREATE {unlogged}TABLE {ident} (\n{}\n){inherits}{key}{options}", lines.join(",\n"))
                }
            }
        };
        if kind == Kind::Table {
            cat.tables.push(Table {
                oid,
                schema: schema.into(),
                name: name.clone(),
                has_rows: relkind == "r",
                columns: cols
                    .iter()
                    .map(|col| Column {
                        name: text(col, 1),
                        type_name: text(col, 2),
                        identity: text(col, 4),
                        generated: !text(col, 5).is_empty(),
                        identity_sequence: opt(col, 10),
                    })
                    .collect(),
            });
        }
        cat.nodes.push(Node {
            kind,
            key: ('c', oid),
            schema: schema.into(),
            create,
            drop: ident.clone(),
            drop_keyword: kind.keyword(),
            comments,
            name,
        });
    }

    // ---- functions, procedures, aggregates
    let functions = query(
        c,
        &format!(
            "SELECT x.oid, x.proname::text, x.prokind::text, quote_ident(n.nspname), pg_get_function_identity_arguments(x.oid), \
             CASE WHEN x.prokind <> 'a' THEN pg_get_functiondef(x.oid) END, obj_description(x.oid, 'pg_proc') \
             FROM pg_proc x {} WHERE {NOT_EXT} AND NOT EXISTS \
             (SELECT 1 FROM pg_depend i WHERE i.classid = 'pg_proc'::regclass AND i.objid = x.oid AND i.deptype = 'i') \
             ORDER BY x.proname, x.oid",
            in_schema("x", "pronamespace")
        ),
        schema,
    )
    .await?;
    let aggregates = query(
        c,
        &format!(
            "SELECT x.oid, a.aggtransfn::text, format_type(a.aggtranstype, NULL), NULLIF(a.aggfinalfn::text, '-'), a.agginitval, \
             NULLIF(a.aggcombinefn::text, '-'), a.aggkind::text, pg_get_function_arguments(x.oid), a.aggfinalextra \
             FROM pg_proc x {} JOIN pg_aggregate a ON a.aggfnoid = x.oid",
            in_schema("x", "pronamespace")
        ),
        schema,
    )
    .await?;
    for r in &functions {
        let oid: u32 = r.get(0);
        let name = text(r, 1);
        let args = text(r, 4);
        let signature = format!("{}({args})", q(&name));
        let (kind, create) = match text(r, 2).as_str() {
            "a" => {
                let Some(a) = aggregates.iter().find(|a| a.get::<_, u32>(0) == oid) else { continue };
                if text(a, 6) != "n" {
                    dump.skip(format!("ordered-set aggregate {schema}.{name}"))?;
                    continue;
                }
                let mut parts = vec![format!("SFUNC = {}", text(a, 1)), format!("STYPE = {}", text(a, 2))];
                parts.extend(opt(a, 3).map(|f| format!("FINALFUNC = {f}")));
                if a.get::<_, bool>(8) {
                    parts.push("FINALFUNC_EXTRA".into());
                }
                parts.extend(a.get::<_, Option<String>>(4).map(|v| format!("INITCOND = {}", lit(&v))));
                parts.extend(opt(a, 5).map(|f| format!("COMBINEFUNC = {f}")));
                let declared = text(a, 7);
                let declared = if declared.is_empty() { "*".to_string() } else { declared };
                (Kind::Aggregate, format!("CREATE AGGREGATE {}({declared}) ({})", q(&name), parts.join(", ")))
            }
            k => {
                let kind = if k == "p" { Kind::Procedure } else { Kind::Function };
                // The server always names the schema here.
                let own = format!("{} {}.", kind.keyword(), text(r, 3));
                let def = text(r, 5).replacen(&own, &format!("{} ", kind.keyword()), 1);
                (kind, def.trim_end().to_string())
            }
        };
        let drop = if kind == Kind::Aggregate && args.is_empty() { format!("{}(*)", q(&name)) } else { signature };
        cat.nodes.push(Node {
            kind,
            key: ('p', oid),
            schema: schema.into(),
            create,
            comments: comment(&format!("{} {drop}", kind.keyword()), opt(r, 6)),
            drop,
            drop_keyword: kind.keyword(),
            name,
        });
    }

    // ---- what belongs to tables
    let local = if major >= 11 { "x.conislocal AND x.conparentid = 0" } else { "x.conislocal" };
    let constraints = query(
        c,
        &format!(
            "SELECT t.oid, t.relname::text, x.conname::text, x.contype::text, pg_get_constraintdef(x.oid, true), \
             obj_description(x.oid, 'pg_constraint') \
             FROM pg_constraint x JOIN pg_class t ON t.oid = x.conrelid {} \
             WHERE x.contype IN ('p', 'u', 'c', 'x', 'f') AND {local} \
             ORDER BY t.relname, position(x.contype::text in 'puxcf'), x.conname",
            in_schema("t", "relnamespace")
        ),
        schema,
    )
    .await?;
    for r in &constraints {
        let (table, constraint) = (text(r, 1), text(r, 2));
        let mut sql = format!("ALTER TABLE {} ADD CONSTRAINT {} {}", q(&table), q(&constraint), text(r, 4));
        if let Some(v) = opt(r, 5) {
            sql.push_str(&format!(";\nCOMMENT ON CONSTRAINT {} ON {} IS {}", q(&constraint), q(&table), lit(&v)));
        }
        let extra = Extra { table: r.get(0), schema: schema.into(), name: constraint, sql, kind: text(r, 3) };
        if extra.kind == "f" {
            cat.foreign_keys.push(extra);
        } else {
            cat.constraints.push(extra);
        }
    }
    let indexes = query(
        c,
        &format!(
            "SELECT t.oid, x.relname::text, pg_get_indexdef(i.indexrelid, 0, true), obj_description(x.oid, 'pg_class') \
             FROM pg_index i JOIN pg_class x ON x.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid {} \
             WHERE NOT x.relispartition AND NOT EXISTS \
                  (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid AND k.conrelid = i.indrelid) \
             ORDER BY t.relname, x.relname",
            in_schema("t", "relnamespace")
        ),
        schema,
    )
    .await?;
    for r in &indexes {
        let name = text(r, 1);
        // On a partitioned table, create it on the partitions too.
        let mut sql = text(r, 2).replacen(" ON ONLY ", " ON ", 1);
        if let Some(v) = opt(r, 3) {
            sql.push_str(&format!(";\nCOMMENT ON INDEX {} IS {}", q(&name), lit(&v)));
        }
        cat.indexes.push(Extra { table: r.get(0), schema: schema.into(), name, sql, kind: String::new() });
    }
    let statistics = query(
        c,
        &format!(
            "SELECT x.stxrelid, x.stxname::text, pg_get_statisticsobjdef(x.oid), quote_ident(n.nspname) \
             FROM pg_statistic_ext x {} ORDER BY x.stxname",
            in_schema("x", "stxnamespace")
        ),
        schema,
    )
    .await?;
    for r in &statistics {
        let own = format!("STATISTICS {}.", text(r, 3));
        let sql = text(r, 2).replacen(&own, "STATISTICS ", 1);
        cat.indexes.push(Extra { table: r.get(0), schema: schema.into(), name: text(r, 1), sql, kind: String::new() });
    }
    let cloned = if major >= 13 { " AND x.tgparentid = 0" } else { "" };
    let triggers = query(
        c,
        &format!(
            "SELECT t.oid, t.relname::text, x.tgname::text, pg_get_triggerdef(x.oid, true), x.tgenabled::text, \
             obj_description(x.oid, 'pg_trigger') \
             FROM pg_trigger x JOIN pg_class t ON t.oid = x.tgrelid {} WHERE NOT x.tgisinternal{cloned} \
             ORDER BY t.relname, x.tgname",
            in_schema("t", "relnamespace")
        ),
        schema,
    )
    .await?;
    for r in &triggers {
        let (table, name) = (text(r, 1), text(r, 2));
        let mut sql = text(r, 3);
        if text(r, 4) == "D" {
            sql.push_str(&format!(";\nALTER TABLE {} DISABLE TRIGGER {}", q(&table), q(&name)));
        }
        if let Some(v) = opt(r, 5) {
            sql.push_str(&format!(";\nCOMMENT ON TRIGGER {} ON {} IS {}", q(&name), q(&table), lit(&v)));
        }
        cat.triggers.push(Extra { table: r.get(0), schema: schema.into(), name, sql, kind: table });
    }
    let security = query(
        c,
        &format!(
            "SELECT x.oid, x.relname::text, x.relrowsecurity, x.relforcerowsecurity FROM pg_class x {} \
             WHERE x.relrowsecurity OR x.relforcerowsecurity ORDER BY x.relname",
            in_schema("x", "relnamespace")
        ),
        schema,
    )
    .await?;
    for r in &security {
        let table = text(r, 1);
        for (on, what) in [(r.get::<_, bool>(2), "ENABLE"), (r.get::<_, bool>(3), "FORCE")] {
            if on {
                let sql = format!("ALTER TABLE {} {what} ROW LEVEL SECURITY", q(&table));
                cat.policies.push(Extra { table: r.get(0), schema: schema.into(), name: table.clone(), sql, kind: String::new() });
            }
        }
    }
    let policies = query(
        c,
        "SELECT x.oid, x.relname::text, p.policyname::text, p.permissive, p.roles::text[], p.cmd, p.qual, p.with_check \
         FROM pg_policies p JOIN pg_namespace n ON n.nspname = p.schemaname \
         JOIN pg_class x ON x.relnamespace = n.oid AND x.relname = p.tablename WHERE p.schemaname = $1 ORDER BY 2, 3",
        schema,
    )
    .await?;
    for r in &policies {
        let (table, name) = (text(r, 1), text(r, 2));
        let roles: Vec<String> = r.get(4);
        let roles: Vec<String> = roles.iter().map(|x| if x == "public" { "PUBLIC".into() } else { q(x) }).collect();
        let mut sql =
            format!("CREATE POLICY {} ON {} AS {} FOR {} TO {}", q(&name), q(&table), text(r, 3), text(r, 5), roles.join(", "));
        if let Some(e) = opt(r, 6) {
            sql.push_str(&format!(" USING ({e})"));
        }
        if let Some(e) = opt(r, 7) {
            sql.push_str(&format!(" WITH CHECK ({e})"));
        }
        cat.policies.push(Extra { table: r.get(0), schema: schema.into(), name, sql, kind: String::new() });
    }

    // ---- what is not written
    let others = query(
        c,
        "SELECT w.what, w.name FROM pg_namespace n, LATERAL ( \
             SELECT 'rule' AS what, r.rulename::text AS name FROM pg_rewrite r JOIN pg_class x ON x.oid = r.ev_class \
                 WHERE x.relnamespace = n.oid AND r.rulename <> '_RETURN' \
             UNION ALL SELECT 'collation', collname::text FROM pg_collation WHERE collnamespace = n.oid \
             UNION ALL SELECT 'operator', oprname::text FROM pg_operator WHERE oprnamespace = n.oid \
             UNION ALL SELECT 'text search configuration', cfgname::text FROM pg_ts_config WHERE cfgnamespace = n.oid \
         ) w WHERE n.nspname = $1 AND NOT EXISTS (SELECT 1 FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid \
             WHERE d.deptype = 'e' AND e.extnamespace = n.oid)",
        schema,
    )
    .await?;
    for r in &others {
        dump.skip(format!("{} {schema}.{}", text(r, 0), text(r, 1)))?;
    }
    Ok(())
}

/// One column of a `CREATE TABLE`.
fn column_sql(col: &Row) -> String {
    let mut s = format!("{} {}", q(&text(col, 1)), text(col, 2));
    if let Some(c) = opt(col, 7) {
        s.push_str(&format!(" COLLATE {c}"));
    }
    let expr: Option<String> = col.get(6);
    let identity = text(col, 4);
    let generated = text(col, 5);
    if !generated.is_empty() {
        let stored = if generated == "v" { "VIRTUAL" } else { "STORED" };
        s.push_str(&format!(" GENERATED ALWAYS AS ({}) {stored}", expr.unwrap_or_default()));
    } else if !identity.is_empty() {
        let when = if identity == "a" { "ALWAYS" } else { "BY DEFAULT" };
        s.push_str(&format!(" GENERATED {when} AS IDENTITY"));
        if let Some(name) = opt(col, 10) {
            s.push_str(&format!(
                " (SEQUENCE NAME {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {}{})",
                q(&name),
                col.get::<_, i64>(11),
                col.get::<_, i64>(12),
                col.get::<_, i64>(13),
                col.get::<_, i64>(14),
                col.get::<_, i64>(15),
                if col.get::<_, bool>(16) { " CYCLE" } else { "" }
            ));
        }
    } else if let Some(d) = expr {
        s.push_str(&format!(" DEFAULT {d}"));
    }
    if col.get::<_, bool>(3) {
        s.push_str(" NOT NULL");
    }
    s
}

/// `(item, depends on)` pairs between the nodes, from `pg_depend`.
async fn read_dependencies(c: &Client, nodes: &[Node]) -> Result<Vec<(usize, usize)>> {
    let index: HashMap<Key, usize> = nodes.iter().enumerate().map(|(i, n)| (n.key, i)).collect();
    // Row types and array types stand for their relation or element.
    let mut alias: HashMap<Key, Key> = HashMap::new();
    let types = c
        .query(
            "SELECT t.oid, t.typrelid, t.typelem, t.typcategory::text, r.relkind::text, g.rngtypid \
             FROM pg_type t LEFT JOIN pg_class r ON r.oid = t.typrelid LEFT JOIN pg_range g ON g.rngmultitypid = t.oid \
             WHERE t.oid >= 16384",
            &[],
        )
        .await
        .map_err(map_err)?;
    for r in &types {
        let (oid, rel, elem): (u32, u32, u32) = (r.get(0), r.get(1), r.get(2));
        if rel != 0 {
            if text(r, 4) == "c" {
                alias.insert(('c', rel), ('t', oid));
            } else {
                alias.insert(('t', oid), ('c', rel));
            }
        } else if elem != 0 && text(r, 3) == "A" {
            alias.insert(('t', oid), ('t', elem));
        } else if let Some(range) = r.get::<_, Option<u32>>(5) {
            alias.insert(('t', oid), ('t', range));
        }
    }
    let resolve = |mut k: Key| {
        // An array of a row type takes two steps.
        for _ in 0..3 {
            match alias.get(&k) {
                Some(next) => k = *next,
                None => break,
            }
        }
        k
    };
    let rows = c
        .query(
            "SELECT CASE WHEN d.classid = 'pg_type'::regclass THEN 't' WHEN d.classid = 'pg_proc'::regclass THEN 'p' \
                        WHEN d.classid = 'pg_constraint'::regclass \
                             AND EXISTS (SELECT 1 FROM pg_constraint WHERE oid = d.objid AND contypid <> 0) THEN 't' ELSE 'c' END, \
                    CASE d.classid WHEN 'pg_rewrite'::regclass THEN (SELECT ev_class FROM pg_rewrite WHERE oid = d.objid) \
                        WHEN 'pg_attrdef'::regclass THEN (SELECT adrelid FROM pg_attrdef WHERE oid = d.objid) \
                        WHEN 'pg_constraint'::regclass \
                             THEN (SELECT COALESCE(NULLIF(conrelid, 0), contypid) FROM pg_constraint WHERE oid = d.objid) \
                        WHEN 'pg_trigger'::regclass THEN (SELECT tgrelid FROM pg_trigger WHERE oid = d.objid) \
                        WHEN 'pg_policy'::regclass THEN (SELECT polrelid FROM pg_policy WHERE oid = d.objid) \
                        ELSE d.objid END, \
                    CASE d.refclassid WHEN 'pg_type'::regclass THEN 't' WHEN 'pg_proc'::regclass THEN 'p' ELSE 'c' END, \
                    d.refobjid \
             FROM pg_depend d WHERE d.deptype = 'n' AND d.objid >= 16384 AND d.refobjid >= 16384 \
                  AND d.refclassid IN ('pg_class'::regclass, 'pg_type'::regclass, 'pg_proc'::regclass) \
                  AND d.classid IN ('pg_class'::regclass, 'pg_type'::regclass, 'pg_proc'::regclass, 'pg_rewrite'::regclass, \
                                    'pg_attrdef'::regclass, 'pg_constraint'::regclass, 'pg_trigger'::regclass, \
                                    'pg_policy'::regclass) \
             UNION ALL SELECT 'c', inhrelid, 'c', inhparent FROM pg_inherits \
             UNION ALL SELECT 'c', i.indrelid, 'p', d.refobjid FROM pg_depend d JOIN pg_index i ON i.indexrelid = d.objid \
                  WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_proc'::regclass AND d.refobjid >= 16384",
            &[],
        )
        .await
        .map_err(map_err)?;
    let key = |kind: String, oid: u32| resolve((kind.chars().next().unwrap_or('c'), oid));
    Ok(rows
        .iter()
        .filter_map(|r| {
            let oid: Option<u32> = r.get(1);
            let from = index.get(&key(r.get::<_, String>(0), oid?))?;
            let on = index.get(&key(r.get::<_, String>(2), r.get(3)))?;
            Some((*from, *on))
        })
        .collect())
}

/// Which nodes are part of the dump.
fn selection(cat: &Catalog, edges: &[(usize, usize)], dump: &Dump<'_, '_>) -> Result<Vec<bool>> {
    let opts = dump.opts;
    let nodes = &cat.nodes;
    if let Some(list) = &opts.tables {
        let relation = |n: &Node| matches!(n.kind, Kind::Table | Kind::View | Kind::MatView);
        if let Some(t) = list.iter().find(|t| !nodes.iter().any(|n| relation(n) && n.name == **t)) {
            return Err(Error::invalid(format!("Table '{t}' does not exist")));
        }
    }
    let whole = opts.tables.is_none() && opts.objects.is_none();
    let allowed = |n: &Node| match n.kind {
        Kind::View | Kind::MatView => opts.views,
        Kind::Function | Kind::Procedure | Kind::Aggregate => opts.routines,
        _ => true,
    };
    let mut on: Vec<bool> =
        nodes.iter().map(|n| allowed(n) && n.kind.object_kind().map_or(whole, |k| wanted(opts, k, &n.name, None))).collect();
    if whole {
        return Ok(on);
    }
    // Add partitions of chosen tables, and the types, sequences and functions
    // the chosen objects need.
    loop {
        let mut changed = false;
        for &(item, needs) in edges {
            let partition = nodes[item].kind == Kind::Table && nodes[needs].kind == Kind::Table && on[needs];
            if partition && !on[item] && nodes[item].create.contains(" PARTITION OF ") {
                on[item] = true;
                changed = true;
            }
            let needed = matches!(nodes[needs].kind, Kind::Type | Kind::Sequence | Kind::Function | Kind::Aggregate);
            if on[item] && !on[needs] && needed && allowed(&nodes[needs]) {
                on[needs] = true;
                changed = true;
            }
        }
        if !changed {
            return Ok(on);
        }
    }
}

/// Keeps `search_path` of the script at the schema of the next statement.
struct Path(String);

impl Path {
    fn at(&mut self, dump: &mut Dump<'_, '_>, schema: &str) -> Result<()> {
        if self.0 != schema {
            self.0 = schema.to_string();
            dump.w(&format!("SET search_path = {};\n", q(schema)))?;
        }
        Ok(())
    }

    fn file(&mut self, dump: &mut Dump<'_, '_>, name: &str, schema: &str) -> Result<()> {
        if dump.sink.out.split() {
            dump.file(name, &format!("SET search_path = {};\n", q(schema)))?;
            self.0 = schema.to_string();
        }
        Ok(())
    }

    fn statement(&mut self, dump: &mut Dump<'_, '_>, schema: &str, sql: &str) -> Result<()> {
        self.at(dump, schema)?;
        dump.w(sql)?;
        dump.w(";\n")
    }
}

/// `setval` for a sequence, with the value it has now.
async fn sequence_value(c: &Client, schema: &str, name: &str, target: &str) -> Result<String> {
    let r = c.query_one(&format!("SELECT last_value, is_called FROM {}", qualified(schema, name)), &[]).await.map_err(map_err)?;
    let (value, called): (i64, bool) = (r.get(0), r.get(1));
    Ok(format!("SELECT pg_catalog.setval({target}, {value}, {called})"))
}

async fn write(c: &Client, major: u16, dump: &mut Dump<'_, '_>) -> Result<()> {
    let opts = dump.opts;
    let found: HashSet<String> =
        c.query("SELECT nspname::text FROM pg_namespace", &[]).await.map_err(map_err)?.iter().map(|r| r.get(0)).collect();
    let mut cat = Catalog::default();
    for schema in &opts.databases {
        dump.check()?;
        if !found.contains(schema) {
            return Err(Error::invalid(format!("Schema '{schema}' does not exist")));
        }
        if super::is_system_database_for(crate::profile::EngineKind::Postgres, schema) {
            return Err(Error::invalid(format!("'{schema}' is a system schema")));
        }
        dump.database = schema.clone();
        dump.progress(DumpPhase::Tables, "", 0, 0);
        read_schema(c, major, schema, &mut cat, dump).await?;
        dump.stats.databases += 1;
    }
    c.batch_execute("SET search_path = pg_catalog").await.map_err(map_err)?;
    let edges = read_dependencies(c, &cat.nodes).await?;
    let on = selection(&cat, &edges, dump)?;
    let order: Vec<usize> = dependency_order(cat.nodes.len(), &edges).into_iter().filter(|i| on[*i]).collect();
    // Views come after keys and rows (a view may rely on a primary key), and
    // so does everything that needs a view.
    let mut after: HashSet<usize> = HashSet::new();
    for &i in &order {
        let view = matches!(cat.nodes[i].kind, Kind::View | Kind::MatView);
        if view || edges.iter().any(|(item, needs)| *item == i && after.contains(needs)) {
            after.insert(i);
        }
    }
    let chosen: HashSet<Key> = order.iter().map(|i| cat.nodes[*i].key).collect();
    let tables: HashSet<u32> = cat.tables.iter().filter(|t| chosen.contains(&('c', t.oid))).map(|t| t.oid).collect();
    let relations: HashSet<u32> = chosen.iter().filter(|k| k.0 == 'c').map(|k| k.1).collect();
    let mut path = Path(String::new());

    // ---- schemas and extensions
    if opts.structure {
        for schema in &opts.databases {
            path.file(dump, &format!("schema_{schema}"), schema)?;
            path.at(dump, schema)?;
            if opts.drop_database {
                dump.w(&format!("DROP SCHEMA IF EXISTS {} CASCADE;\n", q(schema)))?;
            }
            if opts.create_database {
                dump.w(&format!("CREATE SCHEMA IF NOT EXISTS {};\n", q(schema)))?;
            }
            let r = c
                .query_one("SELECT obj_description(oid, 'pg_namespace') FROM pg_namespace WHERE nspname = $1", &[schema])
                .await
                .map_err(map_err)?;
            if let Some(v) = opt(&r, 0).filter(|v| v != "standard public schema") {
                dump.w(&format!("COMMENT ON SCHEMA {} IS {};\n", q(schema), lit(&v)))?;
            }
        }
        let extensions = c
            .query(
                "SELECT e.extname::text, n.nspname::text FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
                 WHERE e.extname <> 'plpgsql' AND (n.nspname = ANY ($1) OR n.nspname = 'public') ORDER BY e.oid",
                &[&opts.databases],
            )
            .await
            .map_err(map_err)?;
        if opts.tables.is_none() && opts.objects.is_none() {
            for r in &extensions {
                let (name, schema) = (text(r, 0), text(r, 1));
                // Without a schema clause it goes into the current one.
                let within = opts.databases.contains(&schema);
                path.at(dump, if within { &schema } else { &opts.databases[0] })?;
                let clause = if within { String::new() } else { format!(" WITH SCHEMA {}", q(&schema)) };
                dump.w(&format!("CREATE EXTENSION IF NOT EXISTS {}{clause};\n", q(&name)))?;
            }
        }

        if opts.add_drop && !opts.drop_database {
            for f in cat.foreign_keys.iter().filter(|f| tables.contains(&f.table)) {
                let table = cat.tables.iter().find(|t| t.oid == f.table).map(|t| q(&t.name)).unwrap_or_default();
                let sql = format!("ALTER TABLE IF EXISTS {table} DROP CONSTRAINT IF EXISTS {}", q(&f.name));
                path.statement(dump, &f.schema, &sql)?;
            }
            for &i in order.iter().rev() {
                let n = &cat.nodes[i];
                // Dropping a partitioned table drops its partitions.
                let sql = format!("DROP {} IF EXISTS {}", n.drop_keyword, n.drop);
                path.statement(dump, &n.schema, &sql)?;
            }
        }
        dump.w("\n")?;
    }

    // ---- everything that rows depend on
    if opts.structure {
        let pre: Vec<usize> = order.iter().copied().filter(|i| !after.contains(i)).collect();
        for (done, &i) in pre.iter().enumerate() {
            dump.check()?;
            let n = &cat.nodes[i];
            dump.database = n.schema.clone();
            let phase = if n.kind == Kind::Table { DumpPhase::Tables } else { DumpPhase::Routines };
            dump.progress(phase, &n.name, done, pre.len());
            path.file(dump, &format!("{}_{}", n.kind.file(), n.name), &n.schema)?;
            path.statement(dump, &n.schema, &n.create)?;
            for s in &n.comments {
                path.statement(dump, &n.schema, s)?;
            }
            if matches!(n.kind, Kind::Function | Kind::Procedure | Kind::Aggregate) {
                dump.stats.routines += 1;
            }
        }
        for s in cat.sequences.iter().filter(|s| chosen.contains(&s.key)) {
            if let (Some(owner), Some(table)) = (&s.owner, s.table) {
                if tables.contains(&table) {
                    let sql = format!("ALTER SEQUENCE {} OWNED BY {owner}", q(&s.name));
                    path.statement(dump, &s.schema, &sql)?;
                }
            }
        }
        dump.w("\n")?;
    }
    dump.stats.tables = tables.len();

    // ---- rows, referenced tables first
    if opts.data {
        let list: Vec<&Table> =
            order.iter().filter_map(|i| cat.tables.iter().find(|t| ('c', t.oid) == cat.nodes[*i].key && t.has_rows)).collect();
        let references = c
            .query("SELECT conrelid, confrelid FROM pg_constraint WHERE contype = 'f' AND confrelid <> 0", &[])
            .await
            .map_err(map_err)?;
        let position: HashMap<u32, usize> = list.iter().enumerate().map(|(i, t)| (t.oid, i)).collect();
        let fk_edges: Vec<(usize, usize)> = references
            .iter()
            .filter_map(|r| Some((*position.get(&r.get::<_, u32>(0))?, *position.get(&r.get::<_, u32>(1))?)))
            .collect();
        let total = list.len();
        for (done, i) in dependency_order(total, &fk_edges).into_iter().enumerate() {
            dump.check()?;
            let t = list[i];
            dump.database = t.schema.clone();
            dump.progress(DumpPhase::Tables, &t.name, done, total);
            path.file(dump, &format!("data_{}", t.name), &t.schema)?;
            path.at(dump, &t.schema)?;
            write_rows(c, dump, t, done, total).await?;
        }
        for s in cat.sequences.iter().filter(|s| chosen.contains(&s.key)) {
            let sql = sequence_value(c, &s.schema, &s.name, &lit(&q(&s.name))).await?;
            path.statement(dump, &s.schema, &sql)?;
        }
        for t in cat.tables.iter().filter(|t| tables.contains(&t.oid)) {
            for col in &t.columns {
                if let Some(seq) = &col.identity_sequence {
                    let target = format!("pg_get_serial_sequence({}, {})", lit(&q(&t.name)), lit(&col.name));
                    let sql = sequence_value(c, &t.schema, seq, &target).await?;
                    path.statement(dump, &t.schema, &sql)?;
                }
            }
        }
        dump.w("\n")?;
    }

    // ---- keys and indexes, views, foreign keys, triggers
    if opts.structure {
        let first = opts.databases[0].clone();
        path.file(dump, "constraints", &first)?;
        for e in cat.constraints.iter().chain(&cat.indexes).filter(|e| tables.contains(&e.table)) {
            path.statement(dump, &e.schema, &e.sql)?;
        }
        let post: Vec<usize> = order.iter().copied().filter(|i| after.contains(i)).collect();
        for (done, &i) in post.iter().enumerate() {
            dump.check()?;
            let n = &cat.nodes[i];
            dump.database = n.schema.clone();
            dump.progress(DumpPhase::Views, &n.name, done, post.len());
            path.file(dump, &format!("{}_{}", n.kind.file(), n.name), &n.schema)?;
            path.statement(dump, &n.schema, &n.create)?;
            for s in &n.comments {
                path.statement(dump, &n.schema, s)?;
            }
            // Indexes of a materialized view.
            for e in cat.indexes.iter().filter(|e| ('c', e.table) == n.key) {
                path.statement(dump, &e.schema, &e.sql)?;
            }
            match n.kind {
                Kind::View | Kind::MatView => dump.stats.views += 1,
                _ => dump.stats.routines += 1,
            }
        }
        path.file(dump, "foreign_keys", &first)?;
        for e in cat.foreign_keys.iter().filter(|e| tables.contains(&e.table)) {
            path.statement(dump, &e.schema, &e.sql)?;
        }
    }
    if opts.data {
        for &i in &order {
            let n = &cat.nodes[i];
            if n.kind == Kind::MatView {
                path.file(dump, &format!("refresh_{}", n.name), &n.schema)?;
                path.statement(dump, &n.schema, &format!("REFRESH MATERIALIZED VIEW {}", n.drop))?;
            }
        }
    }
    if opts.structure {
        path.file(dump, "triggers", &opts.databases[0])?;
        if opts.triggers {
            let list: Vec<&Extra> = cat
                .triggers
                .iter()
                .filter(|e| relations.contains(&e.table) && wanted(opts, ObjectKind::Trigger, &e.name, Some(&e.kind)))
                .collect();
            for (done, e) in list.iter().enumerate() {
                dump.database = e.schema.clone();
                dump.progress(DumpPhase::Triggers, &e.name, done, list.len());
                path.statement(dump, &e.schema, &e.sql)?;
                dump.stats.triggers += 1;
            }
        }
        for e in cat.policies.iter().filter(|e| relations.contains(&e.table)) {
            path.statement(dump, &e.schema, &e.sql)?;
        }
    }
    Ok(())
}

/// Stream the rows of one table into `INSERT` statements.
async fn write_rows(c: &Client, dump: &mut Dump<'_, '_>, t: &Table, done: usize, total: usize) -> Result<()> {
    let cols: Vec<&Column> = t.columns.iter().filter(|col| !col.generated).collect();
    let list = cols.iter().map(|col| q(&col.name)).collect::<Vec<_>>().join(", ");
    let always = cols.iter().any(|col| col.identity == "a");
    let head = format!(
        "INSERT INTO {} ({list}){} VALUES",
        q(&t.name),
        if always { " OVERRIDING SYSTEM VALUE" } else { "" }
    );
    // Whole numbers need no quotes.
    let plain: Vec<bool> = cols.iter().map(|col| matches!(col.type_name.as_str(), "smallint" | "integer" | "bigint")).collect();
    let mut inserts = Inserts::new(dump.opts, head, ";\n", 1_000_000);
    let select = format!("SELECT {list} FROM ONLY {}", qualified(&t.schema, &t.name));
    let stream = c.simple_query_raw(&select).await.map_err(map_err)?;
    futures_util::pin_mut!(stream);
    while let Some(message) = stream.try_next().await.map_err(map_err)? {
        let SimpleQueryMessage::Row(row) = message else { continue };
        if cols.is_empty() {
            dump.w(&format!("INSERT INTO {} DEFAULT VALUES;\n", q(&t.name)))?;
        } else {
            let mut tuple = String::from("(");
            for (i, is_plain) in plain.iter().enumerate() {
                if i > 0 {
                    tuple.push(',');
                }
                match row.try_get(i).map_err(map_err)? {
                    None => tuple.push_str("NULL"),
                    Some(v) if *is_plain => tuple.push_str(v),
                    Some(v) => tuple.push_str(&lit(v)),
                }
            }
            tuple.push(')');
            inserts.push(dump, &tuple)?;
        }
        dump.row(&t.name, done, total)?;
    }
    inserts.flush(dump)
}
