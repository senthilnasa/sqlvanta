//! PostgreSQL: schema to schema, from the system catalogs.
//!
//! Each side is read with `search_path` set to the compared schema, so the
//! server writes definitions without it; the script then sets the path to the
//! target schema.

mod types;

use std::collections::{BTreeMap, BTreeSet};

use super::{children, dependents, topo, widens, Builder, Mode, Part, Step};
use crate::backup::collapse_whitespace;
use crate::compare::schema::{ApplyFailure, ApplyReport, DiffKind, SchemaCompareOptions, SchemaDiff};
use crate::db::CancelToken;
use crate::engine::postgres::{quote_ident as q, quote_literal as lit, PgConn};
use crate::engine::{Backend, Dialect, Session};
use crate::{Error, Result};
use types::{types, UserType};

// Phases, in execution order.
const DROP_TRIGGER: u16 = 10;
const DROP_VIEW: u16 = 20;
const DROP_FK: u16 = 30;
const DROP_CONSTRAINT: u16 = 40;
const DROP_ROUTINE: u16 = 45;
const OBJECTS: u16 = 60;
const CONSTRAINT: u16 = 70;
const INDEX: u16 = 75;
const VIEW: u16 = 80;
const VIEW_INDEX: u16 = 82;
const FK: u16 = 85;
const TRIGGER: u16 = 90;
const COMMENT: u16 = 93;
const DROP_TABLE: u16 = 95;
const DROP_SEQUENCE: u16 = 96;
/// Functions, aggregates and types, in the reverse order of their creation.
const DROP_FUNCTION: u16 = 97;

/// A catalog object: class (`r`elation, `p`rocedure, `t`ype) and oid.
type Key = (char, u64);

#[derive(Default)]
struct Sequence {
    oid: u64,
    data_type: String,
    /// `INCREMENT BY ... CYCLE`
    options: String,
    owner: Option<(String, String)>,
    comment: String,
}

#[derive(Clone, Default)]
struct Column {
    name: String,
    data_type: String,
    nullable: bool,
    default: Option<String>,
    /// `ALWAYS`, `BY DEFAULT` or empty.
    identity: String,
    identity_options: String,
    generated: Option<String>,
    /// `STORED` or `VIRTUAL`.
    stored: String,
    collation: String,
    comment: String,
}

impl Column {
    fn sql(&self) -> String {
        let mut s = format!("{} {}", q(&self.name), self.data_type);
        if !self.collation.is_empty() {
            s.push_str(&format!(" COLLATE {}", q(&self.collation)));
        }
        if let Some(g) = &self.generated {
            s.push_str(&format!(" GENERATED ALWAYS AS ({g}) {}", self.stored));
        } else if !self.identity.is_empty() {
            s.push_str(&format!(" GENERATED {} AS IDENTITY ({})", self.identity, self.identity_options));
        } else if let Some(d) = &self.default {
            s.push_str(&format!(" DEFAULT {d}"));
        }
        if !self.nullable {
            s.push_str(" NOT NULL");
        }
        s
    }
}

#[derive(Clone)]
struct Constraint {
    /// `p`, `u`, `c`, `f` or `x`.
    kind: char,
    def: String,
    columns: Vec<String>,
    /// Referenced table, when it is in the compared schema.
    ref_table: Option<String>,
    ref_columns: Vec<String>,
    comment: String,
}

#[derive(Clone)]
struct Index {
    def: String,
    columns: Vec<String>,
    comment: String,
}

#[derive(Default)]
struct Table {
    oid: u64,
    columns: Vec<Column>,
    constraints: BTreeMap<String, Constraint>,
    indexes: BTreeMap<String, Index>,
    comment: String,
    partition_by: String,
    /// Parent table and bound of a partition.
    partition_of: Option<(String, String)>,
    unlogged: bool,
}

#[derive(Default)]
struct View {
    oid: u64,
    materialized: bool,
    body: String,
    options: String,
    comment: String,
    indexes: BTreeMap<String, Index>,
    grants: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum RoutineKind {
    Function,
    Procedure,
    Aggregate,
}

struct Routine {
    oid: u64,
    kind: RoutineKind,
    def: String,
    /// Result and full argument list: a change needs `DROP` first.
    signature: String,
    comment: String,
}

struct Trigger {
    table: String,
    name: String,
    def: String,
    disabled: bool,
    function: u64,
}

struct Incoming {
    schema: String,
    table: String,
    name: String,
    def: String,
    ref_table: String,
    ref_columns: Vec<String>,
    comment: String,
}

#[derive(Default)]
struct Side {
    types: BTreeMap<String, UserType>,
    /// Foreign keys of other schemas that point into this one.
    incoming: Vec<Incoming>,
    sequences: BTreeMap<String, Sequence>,
    tables: BTreeMap<String, Table>,
    views: BTreeMap<String, View>,
    /// By `name(argument types)`: a label, never taken apart again.
    routines: BTreeMap<String, Routine>,
    /// Name and identity arguments of each routine, by oid. A name may hold
    /// any character, so statements quote it from here.
    routine_names: BTreeMap<u64, (String, String)>,
    /// By table and name, either of which may hold a dot.
    triggers: BTreeMap<(String, String), Trigger>,
    /// `(dependent, dependency)`.
    edges: Vec<(Key, Key)>,
    warnings: Vec<String>,
}

type Row = Vec<Option<String>>;

fn s(r: &Row, i: usize) -> String {
    r.get(i).cloned().flatten().unwrap_or_default()
}

fn n(r: &Row, i: usize) -> u64 {
    s(r, i).parse().unwrap_or(0)
}

fn flag(r: &Row, i: usize) -> bool {
    s(r, i) == "true"
}

fn list(r: &Row, i: usize) -> Vec<String> {
    s(r, i).split('\u{1}').filter(|v| !v.is_empty()).map(str::to_string).collect()
}

/// Extension members belong to their extension, not to the schema.
fn own(class: &str, oid: &str) -> String {
    format!("NOT EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = '{class}'::regclass AND x.objid = {oid} AND x.deptype = 'e')")
}

async fn load(conn: &PgConn, schema: &str, opts: &SchemaCompareOptions, major: u16) -> Result<Side> {
    let mut side = Side::default();
    let exists = conn.rows("SELECT nspname::text FROM pg_namespace WHERE nspname = $1", &[&schema]).await?;
    if exists.is_empty() {
        return Err(Error::invalid(format!("Schema '{schema}' does not exist")));
    }
    conn.batch(&format!("SET search_path TO {}", q(schema))).await?;

    let relations = conn
        .rows(
            &format!(
                "SELECT c.oid::text, c.relname::text, c.relkind::text, c.relpersistence::text, \
                 pg_get_expr(c.relpartbound, c.oid), pg_get_partkeydef(c.oid), \
                 (SELECT p.relname::text FROM pg_inherits i JOIN pg_class p ON p.oid = i.inhparent \
                  WHERE i.inhrelid = c.oid AND c.relispartition), \
                 obj_description(c.oid, 'pg_class'), array_to_string(c.reloptions, ', '), \
                 CASE WHEN c.relkind IN ('v','m') THEN pg_get_viewdef(c.oid, true) END \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relkind IN ('r','p','f','v','m') AND {} ORDER BY c.relname",
                own("pg_class", "c.oid")
            ),
            &[&schema],
        )
        .await?;
    for r in &relations {
        let (oid, name) = (n(r, 0), s(r, 1));
        match s(r, 2).as_str() {
            "f" => side.warnings.push(format!("Foreign table {schema}.{name} is not compared")),
            "v" | "m" => {
                let body = s(r, 9).trim_end().trim_end_matches(';').to_string();
                let view = View { oid, materialized: s(r, 2) == "m", body, options: s(r, 8), comment: s(r, 7), ..Default::default() };
                side.views.insert(name, view);
            }
            _ => {
                let table = Table {
                    oid,
                    comment: s(r, 7),
                    partition_by: s(r, 5),
                    partition_of: r[6].clone().map(|p| (p, s(r, 4))),
                    unlogged: s(r, 3) == "u",
                    ..Default::default()
                };
                side.tables.insert(name, table);
            }
        }
    }

    let generated = if major >= 12 { "a.attgenerated::text" } else { "''::text" };
    let columns = conn
        .rows(
            &format!(
                "SELECT c.relname::text, a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull::text, \
                 pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, {generated}, \
                 CASE WHEN a.attcollation <> t.typcollation THEN co.collname::text END, col_description(c.oid, a.attnum), \
                 (SELECT format('START WITH %s INCREMENT BY %s MINVALUE %s MAXVALUE %s CACHE %s%s', s.seqstart, s.seqincrement, \
                   s.seqmin, s.seqmax, s.seqcache, CASE WHEN s.seqcycle THEN ' CYCLE' ELSE ' NO CYCLE' END) \
                  FROM pg_depend p JOIN pg_sequence s ON s.seqrelid = p.objid \
                  WHERE p.classid = 'pg_class'::regclass AND p.refobjid = c.oid AND p.refobjsubid = a.attnum AND p.deptype = 'i') \
                 FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
                 JOIN pg_type t ON t.oid = a.atttypid LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum \
                 LEFT JOIN pg_collation co ON co.oid = a.attcollation \
                 WHERE n.nspname = $1 AND c.relkind IN ('r','p') AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY c.relname, a.attnum"
            ),
            &[&schema],
        )
        .await?;
    for r in &columns {
        let Some(t) = side.tables.get_mut(&s(r, 0)) else { continue };
        let generated = s(r, 6);
        let identity = match s(r, 5).as_str() {
            "a" => "ALWAYS",
            "d" => "BY DEFAULT",
            _ => "",
        };
        t.columns.push(Column {
            name: s(r, 1),
            data_type: s(r, 2),
            nullable: !flag(r, 3),
            default: if generated.is_empty() { r[4].clone() } else { None },
            identity: identity.into(),
            identity_options: s(r, 9),
            stored: match generated.as_str() {
                "v" => "VIRTUAL".into(),
                _ => "STORED".into(),
            },
            generated: if generated.is_empty() { None } else { r[4].clone() },
            collation: if opts.ignore_charset { String::new() } else { s(r, 7) },
            comment: s(r, 8),
        });
    }

    let constraints = conn
        .rows(
            "SELECT c.relname::text, con.conname::text, con.contype::text, pg_get_constraintdef(con.oid, true), \
             (SELECT string_agg(a.attname::text, chr(1) ORDER BY a.attnum) FROM pg_attribute a \
              WHERE a.attrelid = c.oid AND a.attnum = ANY (con.conkey)), \
             CASE WHEN rn.nspname = n.nspname THEN rc.relname::text END, \
             (SELECT string_agg(a.attname::text, chr(1) ORDER BY a.attnum) FROM pg_attribute a \
              WHERE a.attrelid = con.confrelid AND a.attnum = ANY (con.confkey)), \
             obj_description(con.oid, 'pg_constraint') \
             FROM pg_constraint con JOIN pg_class c ON c.oid = con.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_class rc ON rc.oid = con.confrelid LEFT JOIN pg_namespace rn ON rn.oid = rc.relnamespace \
             WHERE n.nspname = $1 AND con.contype IN ('p','u','c','f','x') AND con.conislocal \
             ORDER BY c.relname, con.conname",
            &[&schema],
        )
        .await?;
    for r in &constraints {
        let Some(t) = side.tables.get_mut(&s(r, 0)) else { continue };
        // A partition's copy of its parent's foreign key.
        t.constraints.insert(
            s(r, 1),
            Constraint {
                kind: s(r, 2).chars().next().unwrap_or('c'),
                def: s(r, 3),
                columns: list(r, 4),
                ref_table: r[5].clone(),
                ref_columns: list(r, 6),
                comment: s(r, 7),
            },
        );
    }

    let incoming = conn
        .rows(
            &format!(
                "SELECT n.nspname::text, c.relname::text, con.conname::text, pg_get_constraintdef(con.oid, true), \
                 rc.relname::text, (SELECT string_agg(a.attname::text, chr(1) ORDER BY a.attnum) FROM pg_attribute a \
                   WHERE a.attrelid = con.confrelid AND a.attnum = ANY (con.confkey)), \
                 obj_description(con.oid, 'pg_constraint') \
                 FROM pg_constraint con JOIN pg_class c ON c.oid = con.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
                 JOIN pg_class rc ON rc.oid = con.confrelid JOIN pg_namespace rn ON rn.oid = rc.relnamespace \
                 WHERE rn.nspname = $1 AND n.nspname <> $1 AND con.contype = 'f' {}",
                if major >= 11 { "AND con.conparentid = 0" } else { "" }
            ),
            &[&schema],
        )
        .await?;
    side.incoming = incoming
        .iter()
        .map(|r| Incoming {
            schema: s(r, 0),
            table: s(r, 1),
            name: s(r, 2),
            def: s(r, 3),
            ref_table: s(r, 4),
            ref_columns: list(r, 5),
            comment: s(r, 6),
        })
        .collect();

    let indexes = conn
        .rows(
            "SELECT c.relname::text, ic.relname::text, pg_get_indexdef(i.indexrelid, 0, true), \
             (SELECT string_agg(a.attname::text, chr(1) ORDER BY a.attnum) FROM pg_attribute a WHERE a.attrelid = c.oid AND \
              (a.attnum = ANY (i.indkey) OR a.attnum IN (SELECT d.refobjsubid FROM pg_depend d \
               WHERE d.classid = 'pg_class'::regclass AND d.objid = i.indexrelid AND d.refobjid = c.oid))), \
             obj_description(i.indexrelid, 'pg_class') \
             FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_class c ON c.oid = i.indrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 \
             AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid AND k.contype IN ('p','u','x')) \
             AND NOT EXISTS (SELECT 1 FROM pg_inherits h WHERE h.inhrelid = i.indexrelid) \
             ORDER BY ic.relname",
            &[&schema],
        )
        .await?;
    for r in &indexes {
        let (table, name) = (s(r, 0), s(r, 1));
        // An index of a partitioned table also covers its partitions.
        let index = Index { def: s(r, 2).replacen(" ON ONLY ", " ON ", 1), columns: list(r, 3), comment: s(r, 4) };
        if let Some(t) = side.tables.get_mut(&table) {
            t.indexes.insert(name, index);
        } else if let Some(v) = side.views.get_mut(&table) {
            v.indexes.insert(name, index);
        }
    }

    let grants = conn
        .rows(
            "SELECT c.relname::text, x.privilege_type, \
             CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x.grantee)) END, x.is_grantable::text \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace CROSS JOIN LATERAL aclexplode(c.relacl) x \
             WHERE n.nspname = $1 AND c.relkind IN ('v','m') AND x.grantee <> c.relowner ORDER BY 1, 2, 3",
            &[&schema],
        )
        .await?;
    for r in &grants {
        let name = s(r, 0);
        if let Some(v) = side.views.get_mut(&name) {
            let option = if flag(r, 3) { " WITH GRANT OPTION" } else { "" };
            v.grants.push(format!("GRANT {} ON {} TO {}{option}", s(r, 1), q(&name), s(r, 2)));
        }
    }

    types::load(conn, schema, &mut side).await?;
    if opts.routines {
        types::load_aggregates(conn, schema, &mut side).await?;
    }

    let sequences = conn
        .rows(
            &format!(
                "SELECT c.oid::text, c.relname::text, format_type(s.seqtypid, NULL), \
                 format('INCREMENT BY %s MINVALUE %s MAXVALUE %s START WITH %s CACHE %s%s', s.seqincrement, s.seqmin, s.seqmax, \
                   s.seqstart, s.seqcache, CASE WHEN s.seqcycle THEN ' CYCLE' ELSE ' NO CYCLE' END), \
                 o.relname::text, a.attname::text, obj_description(c.oid, 'pg_class') \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_sequence s ON s.seqrelid = c.oid \
                 LEFT JOIN pg_depend d ON d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'a' \
                   AND d.refclassid = 'pg_class'::regclass \
                 LEFT JOIN pg_class o ON o.oid = d.refobjid \
                 LEFT JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid \
                 WHERE n.nspname = $1 AND {} \
                 AND NOT EXISTS (SELECT 1 FROM pg_depend i WHERE i.classid = 'pg_class'::regclass AND i.objid = c.oid AND i.deptype = 'i')",
                own("pg_class", "c.oid")
            ),
            &[&schema],
        )
        .await?;
    for r in &sequences {
        side.sequences.insert(
            s(r, 1),
            Sequence { oid: n(r, 0), data_type: s(r, 2), options: s(r, 3), owner: r[4].clone().zip(r[5].clone()), comment: s(r, 6) },
        );
    }

    if opts.routines {
        let routines = conn
            .rows(
                &format!(
                    "SELECT p.oid::text, p.proname::text, p.prokind::text, pg_get_function_identity_arguments(p.oid), \
                     pg_get_functiondef(p.oid), \
                     COALESCE(pg_get_function_result(p.oid), '') || '|' || pg_get_function_arguments(p.oid), \
                     obj_description(p.oid, 'pg_proc') \
                     FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                     WHERE n.nspname = $1 AND p.prokind IN ('f','p','w') AND {} \
                     AND NOT EXISTS (SELECT 1 FROM pg_depend i WHERE i.classid = 'pg_proc'::regclass AND i.objid = p.oid \
                       AND i.deptype = 'i') ORDER BY p.proname, p.oid",
                    own("pg_proc", "p.oid")
                ),
                &[&schema],
            )
            .await?;
        // The header of a definition names the schema.
        let prefixes = [format!(" {}.", q(schema)), format!(" {schema}.")];
        for r in &routines {
            let mut def = s(r, 4).replace("\r\n", "\n").trim_end().to_string();
            if let Some((head, rest)) = def.split_once('\n') {
                let mut head = head.to_string();
                for p in &prefixes {
                    head = head.replacen(p.as_str(), " ", 1);
                }
                def = format!("{head}\n{rest}");
            }
            side.routine_names.insert(n(r, 0), (s(r, 1), s(r, 3)));
            side.routines.insert(
                format!("{}({})", s(r, 1), s(r, 3)),
                Routine {
                    oid: n(r, 0),
                    kind: if s(r, 2) == "p" { RoutineKind::Procedure } else { RoutineKind::Function },
                    def,
                    signature: s(r, 5),
                    comment: s(r, 6),
                },
            );
        }
        let aggregates = conn
            .rows(
                "SELECT p.oid::text, p.proname::text, pg_get_function_identity_arguments(p.oid) FROM pg_proc p \
                 JOIN pg_aggregate a ON a.aggfnoid = p.oid JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = $1",
                &[&schema],
            )
            .await?;
        side.routine_names.extend(aggregates.iter().map(|r| (n(r, 0), (s(r, 1), s(r, 2)))));
    }

    let triggers = conn
        .rows(
            &format!(
                "SELECT c.relname::text, t.tgname::text, pg_get_triggerdef(t.oid, true), t.tgenabled::text, t.tgfoid::text \
                 FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND NOT t.tgisinternal {}",
                if major >= 13 { "AND t.tgparentid = 0" } else { "" }
            ),
            &[&schema],
        )
        .await?;
    for r in &triggers {
        side.triggers.insert(
            (s(r, 0), s(r, 1)),
            Trigger { table: s(r, 0), name: s(r, 1), def: s(r, 2), disabled: s(r, 3) == "D", function: n(r, 4) },
        );
    }

    let edges = conn
        .rows(
            "WITH d AS (SELECT classid::regclass::text AS class, objid, refclassid::regclass::text AS refclass, refobjid \
                        FROM pg_depend WHERE deptype = 'n') \
             SELECT CASE WHEN d.class = 'pg_proc' THEN 'p' WHEN d.class IN ('pg_type','pg_constraint') THEN 't' ELSE 'r' END, \
             (CASE d.class WHEN 'pg_rewrite' THEN (SELECT ev_class FROM pg_rewrite w WHERE w.oid = d.objid) \
               WHEN 'pg_attrdef' THEN (SELECT adrelid FROM pg_attrdef a WHERE a.oid = d.objid) \
               WHEN 'pg_class' THEN d.objid \
               WHEN 'pg_proc' THEN d.objid WHEN 'pg_type' THEN d.objid \
               WHEN 'pg_constraint' THEN (SELECT NULLIF(contypid, 0) FROM pg_constraint k WHERE k.oid = d.objid) END)::text, \
             CASE WHEN d.refclass = 'pg_proc' THEN 'p' WHEN d.refclass = 'pg_class' THEN 'r' \
               WHEN COALESCE(e.typtype, t.typtype) = 'c' THEN 'r' ELSE 't' END, \
             (CASE WHEN d.refclass <> 'pg_type' THEN d.refobjid \
               WHEN COALESCE(e.typtype, t.typtype) = 'c' THEN COALESCE(e.typrelid, t.typrelid) ELSE COALESCE(e.oid, t.oid) END)::text \
             FROM d LEFT JOIN pg_type t ON d.refclass = 'pg_type' AND t.oid = d.refobjid \
             LEFT JOIN pg_type e ON t.typcategory = 'A' AND e.oid = t.typelem \
             WHERE d.class IN ('pg_class','pg_rewrite','pg_attrdef','pg_proc','pg_type','pg_constraint') \
             AND d.refclass IN ('pg_class','pg_proc','pg_type')",
            &[],
        )
        .await?;
    let key = |c: String, oid: u64| (c.chars().next().unwrap_or('r'), oid);
    side.edges = edges.iter().map(|r| (key(s(r, 0), n(r, 1)), key(s(r, 2), n(r, 3)))).collect();
    // A partition is created after its parent.
    for t in side.tables.values() {
        if let Some((parent, _)) = &t.partition_of {
            if let Some(p) = side.tables.get(parent) {
                side.edges.push((('r', t.oid), ('r', p.oid)));
            }
        }
    }
    Ok(side)
}

fn names<'a, K: Ord, V>(a: &'a BTreeMap<K, V>, b: &'a BTreeMap<K, V>) -> BTreeSet<&'a K> {
    a.keys().chain(b.keys()).collect()
}

fn comment_sql(target: &str, text: &str) -> String {
    let value = if text.is_empty() { "NULL".to_string() } else { lit(text) };
    format!("COMMENT ON {target} IS {value}")
}

fn enum_sql(name: &str, labels: &[String]) -> String {
    format!("CREATE TYPE {} AS ENUM ({})", q(name), labels.iter().map(|l| lit(l)).collect::<Vec<_>>().join(", "))
}

fn sequence_sql(name: &str, s: &Sequence) -> String {
    format!("CREATE SEQUENCE {} AS {} {}", q(name), s.data_type, s.options)
}

fn create_table_sql(name: &str, t: &Table) -> String {
    let unlogged = if t.unlogged { "UNLOGGED " } else { "" };
    if let Some((parent, bound)) = &t.partition_of {
        let by = if t.partition_by.is_empty() { String::new() } else { format!(" PARTITION BY {}", t.partition_by) };
        return format!("CREATE {unlogged}TABLE {} PARTITION OF {} {bound}{by}", q(name), q(parent));
    }
    let cols = t.columns.iter().map(|c| format!("    {}", c.sql())).collect::<Vec<_>>().join(",\n");
    let mut s = format!("CREATE {unlogged}TABLE {} (\n{cols}\n)", q(name));
    if !t.partition_by.is_empty() {
        s.push_str(&format!(" PARTITION BY {}", t.partition_by));
    }
    s
}

fn add_constraint_sql(table: &str, name: &str, c: &Constraint) -> String {
    format!("ALTER TABLE {} ADD CONSTRAINT {} {}", q(table), q(name), c.def)
}

fn drop_constraint_sql(table: &str, name: &str) -> String {
    format!("ALTER TABLE {} DROP CONSTRAINT IF EXISTS {}", q(table), q(name))
}

/// The whole definition of a table, for reading.
fn table_text(name: &str, t: &Table) -> String {
    let mut s = format!("{};\n", create_table_sql(name, t));
    for (n, c) in &t.constraints {
        s.push_str(&format!("{};\n", add_constraint_sql(name, n, c)));
    }
    for i in t.indexes.values() {
        s.push_str(&format!("{};\n", i.def));
    }
    if !t.comment.is_empty() {
        s.push_str(&format!("{};\n", comment_sql(&format!("TABLE {}", q(name)), &t.comment)));
    }
    for c in t.columns.iter().filter(|c| !c.comment.is_empty()) {
        s.push_str(&format!("{};\n", comment_sql(&format!("COLUMN {}.{}", q(name), q(&c.name)), &c.comment)));
    }
    s
}

fn view_keyword(v: &View) -> &'static str {
    if v.materialized {
        "MATERIALIZED VIEW"
    } else {
        "VIEW"
    }
}

fn view_sql(name: &str, v: &View) -> String {
    let with = if v.options.is_empty() { String::new() } else { format!(" WITH ({})", v.options) };
    format!("CREATE {} {}{with} AS\n{}", view_keyword(v), q(name), v.body)
}

fn view_text(name: &str, v: &View) -> String {
    let mut s = format!("{};\n", view_sql(name, v));
    for i in v.indexes.values() {
        s.push_str(&format!("{};\n", i.def));
    }
    s
}

fn view_same(a: &View, b: &View) -> bool {
    a.materialized == b.materialized && a.options == b.options && collapse_whitespace(&a.body) == collapse_whitespace(&b.body)
}

fn trim_lines(s: &str) -> String {
    s.lines().map(str::trim_end).collect::<Vec<_>>().join("\n")
}

fn routine_keyword(r: &Routine) -> &'static str {
    match r.kind {
        RoutineKind::Function => "FUNCTION",
        RoutineKind::Procedure => "PROCEDURE",
        RoutineKind::Aggregate => "AGGREGATE",
    }
}

/// `"name"(types)` of a routine of `side`. The key is only used, quoted as a
/// whole, should the catalog have lost the routine while it was read.
fn routine_ref(side: &Side, key: &str, r: &Routine) -> String {
    let Some((name, args)) = side.routine_names.get(&r.oid) else { return q(key) };
    // `count(*)` is how an aggregate without arguments is written.
    let args = if args.is_empty() && r.kind == RoutineKind::Aggregate { "*" } else { args };
    format!("{}({args})", q(name))
}

/// What changing a table requires elsewhere.
#[derive(Default)]
struct Altered {
    /// Columns whose type or generation changes.
    columns: BTreeSet<String>,
    /// Columns removed, with drops.
    dropped: BTreeSet<String>,
    /// Columns dropped and added again, which loses their keys and indexes.
    recreated: BTreeSet<String>,
    /// Keys that foreign keys may point to are dropped.
    keys: bool,
}

/// Statements that turn the columns of `t` into those of `s`.
#[allow(clippy::too_many_arguments)]
fn alter_columns(b: &mut Builder, item: usize, rank: (u16, u32), table: &str, s: &Table, t: &Table, major: u16) -> Altered {
    let mut out = Altered::default();
    let alter = |c: &str| format!("ALTER TABLE {} ALTER COLUMN {}", q(table), q(c));
    for old in &t.columns {
        if !s.columns.iter().any(|c| c.name == old.name) {
            let loss = format!("drops column {table}.{} and its values", old.name);
            b.lossy_step(Mode::Full, rank, item, format!("ALTER TABLE {} DROP COLUMN {}", q(table), q(&old.name)), Some(&loss));
            out.dropped.insert(old.name.clone());
        }
    }
    for new in &s.columns {
        let comment_target = format!("COLUMN {}.{}", q(table), q(&new.name));
        let Some(old) = t.columns.iter().find(|c| c.name == new.name) else {
            b.step(Mode::Both, rank, item, format!("ALTER TABLE {} ADD COLUMN {}", q(table), new.sql()));
            if !new.comment.is_empty() {
                b.step(Mode::Both, (COMMENT, 0), item, comment_sql(&comment_target, &new.comment));
            }
            continue;
        };
        if new.comment != old.comment {
            b.step(Mode::Both, (COMMENT, 0), item, comment_sql(&comment_target, &new.comment));
        }
        let name = new.name.as_str();
        let type_changed = new.data_type != old.data_type || new.collation != old.collation;
        let gen_changed = new.generated != old.generated || (new.generated.is_some() && new.stored != old.stored);
        if gen_changed && new.generated.is_some() {
            out.columns.insert(name.into());
            match (&new.generated, &old.generated) {
                (Some(g), Some(_)) if major >= 17 && !type_changed && new.stored == old.stored => {
                    b.step(Mode::Both, rank, item, format!("{} SET EXPRESSION AS ({g})", alter(name)));
                }
                _ => {
                    let loss = old.generated.is_none().then(|| format!("replaces the values of {table}.{name} with computed ones"));
                    b.lossy_step(Mode::Both, rank, item, format!("ALTER TABLE {} DROP COLUMN {}", q(table), q(name)), loss.as_deref());
                    b.step(Mode::Both, rank, item, format!("ALTER TABLE {} ADD COLUMN {}", q(table), new.sql()));
                    b.step(Mode::Both, (COMMENT, 0), item, comment_sql(&comment_target, &new.comment));
                    out.recreated.insert(name.into());
                }
            }
            continue;
        }
        if gen_changed {
            b.step(Mode::Both, rank, item, format!("{} DROP EXPRESSION", alter(name)));
        }
        let identity_dropped = !old.identity.is_empty() && new.identity.is_empty();
        if identity_dropped {
            b.step(Mode::Both, rank, item, format!("{} DROP IDENTITY", alter(name)));
        }
        let old_default = if old.identity.is_empty() { old.default.as_ref() } else { None };
        let mut default = old_default;
        if type_changed {
            out.columns.insert(name.into());
            if old_default.is_some() {
                b.step(Mode::Both, rank, item, format!("{} DROP DEFAULT", alter(name)));
                default = None;
            }
            let collate = if new.collation.is_empty() { String::new() } else { format!(" COLLATE {}", q(&new.collation)) };
            let loss = (!widens(&old.data_type, &new.data_type))
                .then(|| format!("converts {table}.{name} from {} to {}", old.data_type, new.data_type));
            b.lossy_step(
                Mode::Both,
                rank,
                item,
                format!("{} TYPE {}{collate} USING {}::{}", alter(name), new.data_type, q(name), new.data_type),
                loss.as_deref(),
            );
        }
        let wanted = if new.identity.is_empty() { new.default.as_ref() } else { None };
        if new.generated.is_none() && wanted != default {
            match wanted {
                Some(d) => b.step(Mode::Both, rank, item, format!("{} SET DEFAULT {d}", alter(name))),
                None => b.step(Mode::Both, rank, item, format!("{} DROP DEFAULT", alter(name))),
            }
        }
        if new.nullable != old.nullable {
            let action = if new.nullable { "DROP" } else { "SET" };
            b.step(Mode::Both, rank, item, format!("{} {action} NOT NULL", alter(name)));
        }
        if !new.identity.is_empty() {
            if old.identity.is_empty() {
                b.step(
                    Mode::Both,
                    rank,
                    item,
                    format!("{} ADD GENERATED {} AS IDENTITY ({})", alter(name), new.identity, new.identity_options),
                );
                // Continue after the rows that are there.
                b.step(
                    Mode::Both,
                    rank,
                    item,
                    format!(
                        "SELECT setval(pg_get_serial_sequence({}, {}), m) FROM (SELECT max({}) AS m FROM {}) AS x WHERE m IS NOT NULL",
                        lit(&q(table)),
                        lit(name),
                        q(name),
                        q(table)
                    ),
                );
            } else {
                if new.identity != old.identity {
                    b.step(Mode::Both, rank, item, format!("{} SET GENERATED {}", alter(name), new.identity));
                }
                if new.identity_options != old.identity_options {
                    // "START WITH 1 INCREMENT BY 2 ..." as SET clauses.
                    let o: Vec<&str> = new.identity_options.split(' ').collect();
                    let cycle = if new.identity_options.ends_with("NO CYCLE") { "NO CYCLE" } else { "CYCLE" };
                    if o.len() > 11 {
                        b.step(
                            Mode::Both,
                            rank,
                            item,
                            format!(
                                "{} SET START WITH {} SET INCREMENT BY {} SET MINVALUE {} SET MAXVALUE {} SET CACHE {} SET {cycle}",
                                alter(name),
                                o[2],
                                o[5],
                                o[7],
                                o[9],
                                o[11]
                            ),
                        );
                    }
                }
            }
        }
    }
    out
}

fn column_parts(t: Option<&Table>) -> Vec<Part> {
    t.map(|t| t.columns.iter().map(|c| Part::new(&c.name, format!("{} {}", c.sql(), c.comment).trim().to_string())).collect())
        .unwrap_or_default()
}

fn constraint_parts(t: Option<&Table>, kinds: &str) -> Vec<Part> {
    let Some(t) = t else { return Vec::new() };
    t.constraints
        .iter()
        .filter(|(_, c)| kinds.contains(c.kind))
        .map(|(n, c)| Part::new(n, format!("{} {}", c.def, c.comment).trim().to_string()))
        .collect()
}

fn index_parts(t: Option<&Table>) -> Vec<Part> {
    t.map(|t| t.indexes.iter().map(|(n, i)| Part::new(n, format!("{} {}", i.def, i.comment).trim().to_string())).collect())
        .unwrap_or_default()
}

struct Ctx<'a> {
    a: &'a Side,
    b: &'a Side,
    order: std::collections::HashMap<Key, u32>,
    target_order: std::collections::HashMap<Key, u32>,
}

impl Ctx<'_> {
    fn rank(&self, phase: u16, source: u64, class: char) -> (u16, u32) {
        (phase, self.order.get(&(class, source)).copied().unwrap_or(0))
    }

    /// Drops run in the reverse order of creation.
    fn drop_rank(&self, phase: u16, target: u64, class: char) -> (u16, u32) {
        (phase, u32::MAX - self.target_order.get(&(class, target)).copied().unwrap_or(0))
    }
}

/// Target views and routines to drop and create again, with the items that
/// need it.
#[derive(Default)]
struct Remake {
    /// Items, and whether only the script with drops needs it.
    views: BTreeMap<String, BTreeSet<(usize, bool)>>,
    routines: BTreeMap<String, BTreeSet<(usize, bool)>>,
}

impl Remake {
    /// Item `item` replaces `root`: what depends on it has to make way.
    fn dependents(&mut self, ctx: &Ctx, item: usize, root: Key, full_only: bool) {
        let b = ctx.b;
        let found = dependents(&[root], &b.edges, |k| {
            b.views.values().any(|v| ('r', v.oid) == *k) || b.routines.values().any(|r| ('p', r.oid) == *k)
        });
        for (name, _) in b.views.iter().filter(|(_, v)| found.contains(&('r', v.oid))) {
            self.views.entry(name.clone()).or_default().insert((item, full_only));
        }
        for (name, _) in b.routines.iter().filter(|(_, r)| found.contains(&('p', r.oid))) {
            self.routines.entry(name.clone()).or_default().insert((item, full_only));
        }
    }
}

pub(super) async fn compare(src: &Session, src_db: &str, dst: &Session, dst_db: &str, opts: &SchemaCompareOptions) -> Result<SchemaDiff> {
    let (Backend::Postgres(sa), Backend::Postgres(sb)) = (&src.backend, &dst.backend) else {
        return Err(Error::invalid("Not a PostgreSQL connection"));
    };
    // Own connections: they change `search_path`.
    let (ca, cb) = tokio::try_join!(sa.dedicated(0), sb.dedicated(0))?;
    let (major_a, major) = (src.info().major, dst.info().major);
    let (a, b) = tokio::try_join!(load(&ca, src_db, opts, major_a), load(&cb, dst_db, opts, major))?;
    Ok(build(&a, &b, src_db, dst_db, opts, major))
}

fn build(a: &Side, b: &Side, src_db: &str, dst_db: &str, opts: &SchemaCompareOptions, major: u16) -> SchemaDiff {
    let nodes = |s: &Side| -> Vec<Key> {
        let mut v: Vec<Key> = s.types.values().map(|t| (t.class(), t.oid)).collect();
        v.extend(s.sequences.values().map(|q| ('r', q.oid)));
        v.extend(s.routines.values().map(|r| ('p', r.oid)));
        v.extend(s.tables.values().map(|t| ('r', t.oid)));
        v.extend(s.views.values().map(|x| ('r', x.oid)));
        v
    };
    let ctx = Ctx { a, b, order: topo(&nodes(a), &a.edges), target_order: topo(&nodes(b), &b.edges) };
    let mut out = Builder { warnings: a.warnings.iter().chain(&b.warnings).cloned().collect(), ..Default::default() };
    let mut remake = Remake::default();

    if opts.tables {
        types(&ctx, &mut out, opts, &mut remake);
        sequences(&ctx, &mut out, opts);
        tables(&ctx, &mut out, opts, major, &mut remake);
    }

    // Routines.
    let mut routine_items: BTreeMap<&String, usize> = BTreeMap::new();
    if opts.routines {
        for key in names(&ctx.a.routines, &ctx.b.routines) {
            let (s, t) = (ctx.a.routines.get(key), ctx.b.routines.get(key));
            let procedure = s.or(t).is_some_and(|r| r.kind == RoutineKind::Procedure);
            let kind = if procedure { DiffKind::Procedure } else { DiffKind::Function };
            let item = out.item(kind, key, s.map(|r| format!("{};", r.def)), t.map(|r| format!("{};", r.def)));
            routine_items.insert(key, item);
            match (s, t) {
                (Some(s), t) => {
                    let comment = if opts.ignore_comments { None } else { Some(&s.comment) };
                    let changed = t.is_none_or(|t| trim_lines(&s.def) != trim_lines(&t.def) || s.kind != t.kind);
                    // An aggregate is dropped and created again.
                    let aggregate = |r: &Routine| r.kind == RoutineKind::Aggregate;
                    let replaced = changed && t.is_some_and(|t| aggregate(s) || aggregate(t));
                    if let Some(t) = t.filter(|_| changed) {
                        if replaced || t.signature != s.signature || t.kind != s.kind {
                            remake.dependents(&ctx, item, ('p', t.oid), false);
                            remake.routines.entry(key.clone()).or_default().insert((item, false));
                        }
                    }
                    if changed && !replaced {
                        out.step(Mode::Both, ctx.rank(OBJECTS, s.oid, 'p'), item, &s.def);
                    }
                    if comment.is_some_and(|c| *c != t.map(|t| t.comment.clone()).unwrap_or_default()) {
                        let what = format!("{} {}", routine_keyword(s), routine_ref(ctx.a, key, s));
                        out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&what, &s.comment));
                    }
                }
                (None, Some(t)) => {
                    let sql = format!("DROP {} IF EXISTS {}", routine_keyword(t), routine_ref(ctx.b, key, t));
                    out.step(Mode::Full, ctx.drop_rank(DROP_FUNCTION, t.oid, 'p'), item, sql);
                }
                (None, None) => {}
            }
        }
    }

    // Views.
    let mut view_items: BTreeMap<&String, usize> = BTreeMap::new();
    if opts.views {
        for name in names(&ctx.a.views, &ctx.b.views) {
            let (s, t) = (ctx.a.views.get(name), ctx.b.views.get(name));
            let kind = if s.or(t).is_some_and(|v| v.materialized) { DiffKind::MaterializedView } else { DiffKind::View };
            let item = out.item(kind, name, s.map(|v| view_text(name, v)), t.map(|v| view_text(name, v)));
            view_items.insert(name, item);
            let parts = |v: Option<&View>| {
                v.map(|v| v.indexes.iter().map(|(n, i)| Part::new(n, i.def.clone())).collect::<Vec<_>>()).unwrap_or_default()
            };
            children(&mut out.items[item].children, "Index", &parts(s), &parts(t));
            match (s, t) {
                (Some(s), Some(t)) if !view_same(s, t) => {
                    remake.dependents(&ctx, item, ('r', t.oid), false);
                    remake.views.entry(name.clone()).or_default().insert((item, false));
                }
                (Some(s), Some(t)) => {
                    for index in names(&s.indexes, &t.indexes) {
                        let (i, j) = (s.indexes.get(index), t.indexes.get(index));
                        if i.map(|i| &i.def) == j.map(|j| &j.def) {
                            continue;
                        }
                        if j.is_some() {
                            let mode = if i.is_some() { Mode::Both } else { Mode::Full };
                            out.step(mode, (DROP_CONSTRAINT, 0), item, format!("DROP INDEX IF EXISTS {}", q(index)));
                        }
                        if let Some(i) = i {
                            out.step(Mode::Both, (VIEW_INDEX, 0), item, &i.def);
                        }
                    }
                    if !opts.ignore_comments && s.comment != t.comment {
                        let what = format!("{} {}", view_keyword(s), q(name));
                        out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&what, &s.comment));
                    }
                }
                (Some(s), None) => {
                    let rank = ctx.rank(VIEW, s.oid, 'r');
                    out.step(Mode::Both, rank, item, view_sql(name, s));
                    for i in s.indexes.values() {
                        out.step(Mode::Both, (VIEW_INDEX, rank.1), item, &i.def);
                    }
                    if !opts.ignore_comments && !s.comment.is_empty() {
                        let what = format!("{} {}", view_keyword(s), q(name));
                        out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&what, &s.comment));
                    }
                }
                (None, Some(t)) => {
                    let sql = format!("DROP {} IF EXISTS {}", view_keyword(t), q(name));
                    out.step(Mode::Full, ctx.drop_rank(DROP_VIEW, t.oid, 'r'), item, sql);
                }
                (None, None) => {}
            }
        }
    }

    // Triggers: the functions they call may be dropped under them.
    let mut remake_triggers: BTreeMap<(String, String), BTreeSet<(usize, bool)>> = BTreeMap::new();
    for (key, t) in &ctx.b.triggers {
        for (routine, owners) in &remake.routines {
            if ctx.b.routines.get(routine).is_some_and(|r| r.oid == t.function) {
                remake_triggers.entry(key.clone()).or_default().extend(owners);
            }
        }
        if let Some(owners) = remake.views.get(&t.table) {
            remake_triggers.entry(key.clone()).or_default().extend(owners);
        }
    }

    // Drop and create the dependent routines and views.
    for (key, owners) in &remake.routines {
        let Some(t) = ctx.b.routines.get(key) else { continue };
        let source = ctx.a.routines.get(key);
        let drop = format!("DROP {} IF EXISTS {}", routine_keyword(t), routine_ref(ctx.b, key, t));
        for &(o, full_only) in owners {
            out.step(Mode::when(full_only), ctx.drop_rank(DROP_ROUTINE, t.oid, 'p'), o, &drop);
            match source {
                Some(s) => out.step(Mode::when(full_only), ctx.rank(OBJECTS, s.oid, 'p'), o, &s.def),
                // Kept unless drops are wanted.
                None if !full_only => out.step(Mode::Safe, (OBJECTS, u32::MAX), o, &t.def),
                None => {}
            }
            // Its comment went with it.
            let comment = source.map_or(&t.comment, |s| &s.comment);
            if !comment.is_empty() {
                let named = source.map_or_else(|| routine_ref(ctx.b, key, t), |s| routine_ref(ctx.a, key, s));
                let what = format!("{} {named}", routine_keyword(source.unwrap_or(t)));
                let mode = if source.is_some() { Mode::when(full_only) } else { Mode::Safe };
                if source.is_some() || !full_only {
                    out.step(mode, (COMMENT, 0), o, comment_sql(&what, comment));
                }
            }
        }
    }
    for (name, owners) in &remake.views {
        let Some(t) = ctx.b.views.get(name) else { continue };
        let source = ctx.a.views.get(name).filter(|_| opts.views);
        let drop = format!("DROP {} IF EXISTS {}", view_keyword(t), q(name));
        for &(o, full_only) in owners {
            out.step(Mode::when(full_only), ctx.drop_rank(DROP_VIEW, t.oid, 'r'), o, &drop);
            let (view, rank, mode) = match source {
                Some(s) => (s, ctx.rank(VIEW, s.oid, 'r'), Mode::when(full_only)),
                None if full_only => continue,
                None => (t, (VIEW, u32::MAX), Mode::Safe),
            };
            out.step(mode, rank, o, view_sql(name, view));
            for i in view.indexes.values() {
                out.step(mode, (VIEW_INDEX, rank.1), o, &i.def);
            }
            for g in &t.grants {
                out.step(mode, (VIEW_INDEX, rank.1), o, g);
            }
            if !view.comment.is_empty() {
                out.step(mode, (COMMENT, 0), o, comment_sql(&format!("{} {}", view_keyword(view), q(name)), &view.comment));
            }
        }
    }

    // Triggers.
    if opts.triggers {
        for key in names(&ctx.a.triggers, &ctx.b.triggers) {
            let (s, t) = (ctx.a.triggers.get(key), ctx.b.triggers.get(key));
            let text = |x: &Trigger| format!("{};{}", x.def, if x.disabled { "\n-- disabled" } else { "" });
            let item = out.item(DiffKind::Trigger, &format!("{}.{}", key.0, key.1), s.map(text), t.map(text));
            let changed = match (s, t) {
                (Some(s), Some(t)) => s.def != t.def || s.disabled != t.disabled,
                _ => true,
            };
            let remade = remake_triggers.remove(key).unwrap_or_default();
            if let Some(t) = t {
                let drop = format!("DROP TRIGGER IF EXISTS {} ON {}", q(&t.name), q(&t.table));
                if changed && s.is_some() {
                    out.step(Mode::Both, (DROP_TRIGGER, 0), item, &drop);
                } else if changed {
                    out.step(Mode::Full, (DROP_TRIGGER, 0), item, &drop);
                }
                for &(o, full_only) in &remade {
                    out.step(Mode::when(full_only), (DROP_TRIGGER, 0), o, &drop);
                    if s.is_none() && !full_only {
                        out.step(Mode::Safe, (TRIGGER, 0), o, &t.def);
                    }
                }
            }
            if let Some(s) = s {
                let mut owners = remade;
                if changed {
                    owners.insert((item, false));
                }
                for (o, full_only) in owners {
                    out.step(Mode::when(full_only), (TRIGGER, 0), o, &s.def);
                    if s.disabled {
                        let sql = format!("ALTER TABLE {} DISABLE TRIGGER {}", q(&s.table), q(&s.name));
                        out.step(Mode::when(full_only), (TRIGGER, 0), o, sql);
                    }
                }
            }
        }
    }
    out.finish(Dialect::Postgres, src_db, dst_db)
}

fn sequences(ctx: &Ctx, out: &mut Builder, opts: &SchemaCompareOptions) {
    for name in names(&ctx.a.sequences, &ctx.b.sequences) {
        let (s, t) = (ctx.a.sequences.get(name), ctx.b.sequences.get(name));
        let owner = |x: &Sequence| x.owner.as_ref().map(|(t, c)| format!("{}.{}", q(t), q(c)));
        let text = |x: &Sequence| {
            let owned = owner(x).map(|o| format!("\nALTER SEQUENCE {} OWNED BY {o};", q(name))).unwrap_or_default();
            format!("{};{owned}", sequence_sql(name, x))
        };
        let item = out.item(DiffKind::Sequence, name, s.map(text), t.map(text));
        match (s, t) {
            (Some(s), t) => {
                let rank = ctx.rank(OBJECTS, s.oid, 'r');
                match t {
                    None => out.step(Mode::Both, rank, item, sequence_sql(name, s)),
                    Some(t) if (&s.data_type, &s.options) != (&t.data_type, &t.options) => {
                        out.step(Mode::Both, rank, item, format!("ALTER SEQUENCE {} AS {} {}", q(name), s.data_type, s.options));
                    }
                    Some(_) => {}
                }
                if t.and_then(owner) != owner(s) {
                    let to = owner(s).unwrap_or_else(|| "NONE".into());
                    out.step(Mode::Both, (CONSTRAINT, 0), item, format!("ALTER SEQUENCE {} OWNED BY {to}", q(name)));
                }
                let commented = t.map(|t| t.comment.clone()).unwrap_or_default();
                if s.comment != commented && (t.is_none() || !opts.ignore_comments) {
                    out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&format!("SEQUENCE {}", q(name)), &s.comment));
                }
            }
            // A sequence owned by a column may be gone with it.
            (None, Some(_)) => out.step(Mode::Full, (DROP_SEQUENCE, 0), item, format!("DROP SEQUENCE IF EXISTS {}", q(name))),
            (None, None) => {}
        }
    }
}

/// Checks, exclusions and partial indexes that use `column` compare it with
/// values of its old type, so they make way while the type changes.
fn around_retype(ctx: &Ctx, out: &mut Builder, item: usize, mode: Mode, table: &str, column: &str) {
    let Some(t) = ctx.b.tables.get(table) else { return };
    let source = ctx.a.tables.get(table);
    let uses = |columns: &[String]| columns.iter().any(|c| c == column);
    for (name, c) in t.constraints.iter().filter(|(_, c)| matches!(c.kind, 'c' | 'x') && uses(&c.columns)) {
        out.step(mode, (DROP_CONSTRAINT, 0), item, drop_constraint_sql(table, name));
        match source.and_then(|s| s.constraints.get(name)) {
            Some(x) => out.step(mode, (CONSTRAINT, 1), item, add_constraint_sql(table, name, x)),
            None if mode != Mode::Full => out.step(Mode::Safe, (CONSTRAINT, 1), item, add_constraint_sql(table, name, c)),
            None => {}
        }
    }
    for (name, i) in t.indexes.iter().filter(|(_, i)| i.def.contains(" WHERE ") && uses(&i.columns)) {
        out.step(mode, (DROP_CONSTRAINT, 0), item, format!("DROP INDEX IF EXISTS {}", q(name)));
        match source.and_then(|s| s.indexes.get(name)) {
            Some(x) => out.step(mode, (INDEX, 0), item, &x.def),
            None if mode != Mode::Full => out.step(Mode::Safe, (INDEX, 0), item, &i.def),
            None => {}
        }
    }
}

/// Foreign keys of the target that must be out of the way while a key or a
/// column changes, and how to put them back.
fn drop_foreign_keys(ctx: &Ctx, out: &mut Builder, item: usize, table: &str, altered: &Altered) {
    for (from, t) in &ctx.b.tables {
        for (name, fk) in t.constraints.iter().filter(|(_, c)| c.kind == 'f') {
            let points_here = fk.ref_table.as_deref() == Some(table);
            let uses = |cols: &BTreeSet<String>| {
                (from == table && fk.columns.iter().any(|c| cols.contains(c)))
                    || (points_here && fk.ref_columns.iter().any(|c| cols.contains(c)))
            };
            let both = uses(&altered.columns) || (points_here && altered.keys);
            if !both && !uses(&altered.dropped) {
                continue;
            }
            let mode = Mode::when(!both);
            out.step(mode, (DROP_FK, 0), item, drop_constraint_sql(from, name));
            let source = ctx.a.tables.get(from).and_then(|x| x.constraints.get(name));
            // A dropped column takes its foreign key with it.
            let gone = from == table && fk.columns.iter().any(|c| altered.dropped.contains(c));
            match source {
                Some(s) => out.step(mode, (FK, 0), item, add_constraint_sql(from, name, s)),
                None if both => {
                    out.step(Mode::Safe, (FK, 0), item, add_constraint_sql(from, name, fk));
                    if !gone {
                        out.step(Mode::Full, (FK, 0), item, add_constraint_sql(from, name, fk));
                    }
                }
                None => {}
            }
        }
    }
    incoming_foreign_keys(ctx, out, item, table, altered);
}

/// The source table has a key or unique index on exactly these columns.
fn has_key(t: Option<&Table>, columns: &[String]) -> bool {
    let same = |c: &[String]| c.len() == columns.len() && columns.iter().all(|x| c.contains(x));
    t.is_some_and(|t| {
        t.constraints.values().any(|c| matches!(c.kind, 'p' | 'u') && same(&c.columns))
            || t.indexes.values().any(|i| i.def.starts_with("CREATE UNIQUE") && !i.def.contains(" WHERE ") && same(&i.columns))
    })
}

/// Foreign keys of other schemas are dropped and put back as they were, or
/// the change is refused when they could not be.
fn incoming_foreign_keys(ctx: &Ctx, out: &mut Builder, item: usize, table: &str, altered: &Altered) {
    let source = ctx.a.tables.get(table);
    for fk in ctx.b.incoming.iter().filter(|fk| fk.ref_table == table) {
        let from = format!("{}.{}", q(&fk.schema), q(&fk.table));
        let who = format!("foreign key {} of {}.{}", fk.name, fk.schema, fk.table);
        if fk.ref_columns.iter().any(|c| altered.dropped.contains(c)) {
            out.refuse(Mode::Full, item, format!("{who} references a column that would be removed"));
        }
        if !(altered.keys || fk.ref_columns.iter().any(|c| altered.columns.contains(c))) {
            continue;
        }
        if !has_key(source, &fk.ref_columns) {
            // Without drops a key only the target has stays; one the source
            // defines differently is replaced either way.
            let replaced = source.is_some_and(|s| {
                let t = &ctx.b.tables[table];
                t.constraints.iter().any(|(n, c)| c.columns == fk.ref_columns && s.constraints.contains_key(n))
                    || t.indexes.iter().any(|(n, i)| i.columns == fk.ref_columns && s.indexes.contains_key(n))
            });
            let mode = if replaced { Mode::Both } else { Mode::Full };
            out.refuse(mode, item, format!("{who} needs a unique key on ({}), which would go", fk.ref_columns.join(", ")));
            continue;
        }
        let name = q(&fk.name);
        out.step(Mode::Both, (DROP_FK, 0), item, format!("ALTER TABLE {from} DROP CONSTRAINT IF EXISTS {name}"));
        out.step(Mode::Both, (FK, 0), item, format!("ALTER TABLE {from} ADD CONSTRAINT {name} {}", fk.def));
        if !fk.comment.is_empty() {
            let what = format!("CONSTRAINT {name} ON {from}");
            out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&what, &fk.comment));
        }
    }
}

fn tables(ctx: &Ctx, out: &mut Builder, opts: &SchemaCompareOptions, major: u16, remake: &mut Remake) {
    for name in names(&ctx.a.tables, &ctx.b.tables) {
        let (mut s, t) = (ctx.a.tables.get(name), ctx.b.tables.get(name));
        let adjusted;
        if let (Some(x), Some(y), true) = (s, t, opts.ignore_comments) {
            adjusted = without_comments(x, y);
            s = Some(&adjusted);
        }
        let item = out.item(DiffKind::Table, name, s.map(|x| table_text(name, x)), t.map(|x| table_text(name, x)));
        let mut list = Vec::new();
        children(&mut list, "Column", &column_parts(s), &column_parts(t));
        children(&mut list, "Key", &constraint_parts(s, "pux"), &constraint_parts(t, "pux"));
        children(&mut list, "Index", &index_parts(s), &index_parts(t));
        children(&mut list, "Foreign key", &constraint_parts(s, "f"), &constraint_parts(t, "f"));
        children(&mut list, "Check", &constraint_parts(s, "c"), &constraint_parts(t, "c"));
        out.items[item].children = list;
        let target = q(name);
        match (s, t) {
            (Some(s), None) => {
                let rank = ctx.rank(OBJECTS, s.oid, 'r');
                out.step(Mode::Both, rank, item, create_table_sql(name, s));
                for (cname, c) in &s.constraints {
                    let phase = if c.kind == 'f' { FK } else { CONSTRAINT };
                    // Keys before the checks and exclusions.
                    let order = if c.kind == 'p' { 0 } else { 1 };
                    out.step(Mode::Both, (phase, order), item, add_constraint_sql(name, cname, c));
                    if !c.comment.is_empty() {
                        let what = format!("CONSTRAINT {} ON {target}", q(cname));
                        out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&what, &c.comment));
                    }
                }
                for (iname, i) in &s.indexes {
                    out.step(Mode::Both, (INDEX, 0), item, &i.def);
                    if !i.comment.is_empty() {
                        out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&format!("INDEX {}", q(iname)), &i.comment));
                    }
                }
                if !s.comment.is_empty() {
                    out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&format!("TABLE {target}"), &s.comment));
                }
                for c in s.columns.iter().filter(|c| !c.comment.is_empty()) {
                    let what = format!("COLUMN {target}.{}", q(&c.name));
                    out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&what, &c.comment));
                }
            }
            (None, Some(t)) => {
                for (cname, _) in t.constraints.iter().filter(|(_, c)| c.kind == 'f') {
                    out.step(Mode::Full, (DROP_FK, 0), item, drop_constraint_sql(name, cname));
                }
                for fk in ctx.b.incoming.iter().filter(|fk| fk.ref_table == *name) {
                    let why = format!("foreign key {} of {}.{} points to it; drop that first", fk.name, fk.schema, fk.table);
                    out.refuse(Mode::Full, item, why);
                }
                remake.dependents(ctx, item, ('r', t.oid), true);
                let loss = format!("drops table {name} and its rows");
                out.lossy_step(
                    Mode::Full,
                    ctx.drop_rank(DROP_TABLE, t.oid, 'r'),
                    item,
                    format!("DROP TABLE IF EXISTS {target}"),
                    Some(&loss),
                );
            }
            (Some(s), Some(t)) => {
                if s.partition_by != t.partition_by || s.partition_of != t.partition_of {
                    out.warnings.push(format!("Table {name}: partitioning differs and cannot be changed by a script"));
                }
                if s.unlogged != t.unlogged {
                    let how = if s.unlogged { "UNLOGGED" } else { "LOGGED" };
                    out.step(Mode::Both, ctx.rank(OBJECTS, s.oid, 'r'), item, format!("ALTER TABLE {target} SET {how}"));
                }
                if s.comment != t.comment {
                    out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&format!("TABLE {target}"), &s.comment));
                }
                // Partitions follow their parent.
                let mut altered = if t.partition_of.is_some() {
                    Altered::default()
                } else {
                    alter_columns(out, item, ctx.rank(OBJECTS, s.oid, 'r'), name, s, t, major)
                };
                let touches = |cols: &[String]| cols.iter().any(|c| altered.recreated.contains(c));
                let mut key_dropped = false;

                // Constraints, by name; the primary key whatever its name.
                let primary = |x: &Table| x.constraints.iter().find(|(_, c)| c.kind == 'p').map(|(n, c)| (n.clone(), c.clone()));
                let (sp, tp) = (primary(s), primary(t));
                if let (Some((sn, sc)), Some((tn, tc))) = (&sp, &tp) {
                    if sn != tn && sc.def == tc.def {
                        let sql = format!("ALTER TABLE {target} RENAME CONSTRAINT {} TO {}", q(tn), q(sn));
                        out.step(Mode::Both, (CONSTRAINT, 0), item, sql);
                    } else if sn != tn {
                        out.step(Mode::Both, (DROP_CONSTRAINT, 0), item, drop_constraint_sql(name, tn));
                        out.step(Mode::Both, (CONSTRAINT, 0), item, add_constraint_sql(name, sn, sc));
                        key_dropped = true;
                    }
                }
                let renamed_key = matches!((&sp, &tp), (Some(a), Some(b)) if a.0 != b.0);
                for cname in names(&s.constraints, &t.constraints) {
                    let (x, y) = (s.constraints.get(cname), t.constraints.get(cname));
                    let kind = x.or(y).map_or('c', |c| c.kind);
                    if kind == 'p' && renamed_key {
                        continue;
                    }
                    let (drop_phase, add_phase) = if kind == 'f' { (DROP_FK, FK) } else { (DROP_CONSTRAINT, CONSTRAINT) };
                    let drop = drop_constraint_sql(name, cname);
                    let recreated = y.is_some_and(|y| touches(&y.columns));
                    let same = matches!((x, y), (Some(x), Some(y)) if x.def == y.def);
                    if same && !recreated {
                        let (x, y) = (x.expect("same"), y.expect("same"));
                        if x.comment != y.comment {
                            let what = format!("CONSTRAINT {} ON {target}", q(cname));
                            out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&what, &x.comment));
                        }
                        continue;
                    }
                    match (x, y) {
                        (Some(x), y) => {
                            if y.is_some() {
                                out.step(Mode::Both, (drop_phase, 0), item, &drop);
                                key_dropped |= matches!(kind, 'p' | 'u');
                            }
                            out.step(Mode::Both, (add_phase, u32::from(kind != 'p')), item, add_constraint_sql(name, cname, x));
                            if !x.comment.is_empty() {
                                let what = format!("CONSTRAINT {} ON {target}", q(cname));
                                out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&what, &x.comment));
                            }
                        }
                        (None, Some(y)) => {
                            out.step(Mode::Full, (drop_phase, 0), item, &drop);
                            key_dropped |= matches!(kind, 'p' | 'u');
                            if recreated {
                                out.step(Mode::Safe, (drop_phase, 0), item, &drop);
                                out.step(Mode::Safe, (add_phase, 1), item, add_constraint_sql(name, cname, y));
                            }
                        }
                        (None, None) => {}
                    }
                }
                for iname in names(&s.indexes, &t.indexes) {
                    let (x, y) = (s.indexes.get(iname), t.indexes.get(iname));
                    let recreated = y.is_some_and(|y| touches(&y.columns));
                    let drop = format!("DROP INDEX IF EXISTS {}", q(iname));
                    let same = matches!((x, y), (Some(x), Some(y)) if x.def == y.def);
                    if same && !recreated {
                        let (x, y) = (x.expect("same"), y.expect("same"));
                        if x.comment != y.comment {
                            out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&format!("INDEX {}", q(iname)), &x.comment));
                        }
                        continue;
                    }
                    match (x, y) {
                        (Some(x), y) => {
                            if y.is_some() {
                                out.step(Mode::Both, (DROP_CONSTRAINT, 0), item, &drop);
                                key_dropped |= x.def.starts_with("CREATE UNIQUE");
                            }
                            out.step(Mode::Both, (INDEX, 0), item, &x.def);
                            if !x.comment.is_empty() {
                                out.step(Mode::Both, (COMMENT, 0), item, comment_sql(&format!("INDEX {}", q(iname)), &x.comment));
                            }
                        }
                        (None, Some(y)) => {
                            out.step(Mode::Full, (DROP_CONSTRAINT, 0), item, &drop);
                            key_dropped |= y.def.starts_with("CREATE UNIQUE");
                            if recreated {
                                out.step(Mode::Safe, (DROP_CONSTRAINT, 0), item, &drop);
                                out.step(Mode::Safe, (INDEX, 0), item, &y.def);
                            }
                        }
                        (None, None) => {}
                    }
                }
                altered.keys = key_dropped;
                for column in &altered.columns {
                    around_retype(ctx, out, item, Mode::Both, name, column);
                }
                if !altered.columns.is_empty() {
                    remake.dependents(ctx, item, ('r', t.oid), false);
                } else if !altered.dropped.is_empty() {
                    remake.dependents(ctx, item, ('r', t.oid), true);
                }
                if !altered.columns.is_empty() || !altered.dropped.is_empty() || altered.keys {
                    drop_foreign_keys(ctx, out, item, name, &altered);
                }
            }
            (None, None) => {}
        }
    }
}

/// The source table with the comments of the target, so they do not differ.
fn without_comments(s: &Table, t: &Table) -> Table {
    let mut out = Table {
        oid: s.oid,
        columns: s.columns.clone(),
        constraints: s.constraints.clone(),
        indexes: s.indexes.clone(),
        comment: t.comment.clone(),
        partition_by: s.partition_by.clone(),
        partition_of: s.partition_of.clone(),
        unlogged: s.unlogged,
    };
    for c in &mut out.columns {
        if let Some(o) = t.columns.iter().find(|o| o.name == c.name) {
            c.comment = o.comment.clone();
        }
    }
    for (n, c) in &mut out.constraints {
        if let Some(o) = t.constraints.get(n) {
            c.comment = o.comment.clone();
        }
    }
    for (n, i) in &mut out.indexes {
        if let Some(o) = t.indexes.get(n) {
            i.comment = o.comment.clone();
        }
    }
    out
}

/// Run the steps in one transaction.
pub(super) async fn apply(target: &Session, before: &[String], steps: &[&Step], cancel: &CancelToken) -> Result<ApplyReport> {
    let Backend::Postgres(session) = &target.backend else {
        return Err(Error::invalid("Not a PostgreSQL connection"));
    };
    let conn = session.dedicated(0).await?;
    let mut report = ApplyReport::default();
    for s in before {
        conn.batch(s).await?;
    }
    for step in steps {
        if cancel.is_cancelled() {
            report.cancelled = true;
            break;
        }
        match conn.batch(&step.sql).await {
            Ok(()) => report.statements_executed += 1,
            Err(e) if e.is_connection_lost() => return Err(e),
            Err(e) => {
                report.failures.push(ApplyFailure { item: step.owners[0], sql: step.sql.clone(), error: e.to_string() });
                break;
            }
        }
    }
    report.rolled_back = report.cancelled || !report.failures.is_empty();
    if report.rolled_back {
        conn.batch("ROLLBACK").await?;
    } else if let Err(e) = conn.batch("COMMIT").await {
        // Deferred constraints fail here.
        report.failures.push(ApplyFailure { item: 0, sql: "COMMIT".into(), error: e.to_string() });
        report.rolled_back = true;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A function name is free text: it is quoted whole, whatever it holds.
    #[test]
    fn routine_names_cannot_add_statements() {
        let name = "x();DROP TABLE t;--";
        let side = |oid: u64, kind: RoutineKind, comment: &str| {
            let mut side = Side::default();
            let def = format!("CREATE FUNCTION {}() ...", q(name));
            let routine = Routine { oid, kind, def, signature: String::new(), comment: comment.into() };
            side.routines.insert(format!("{name}()"), routine);
            side.routine_names.insert(oid, (name.into(), String::new()));
            side
        };
        let opts = SchemaCompareOptions::default();
        for (kind, args, word) in
            [(RoutineKind::Function, "", "FUNCTION"), (RoutineKind::Procedure, "", "PROCEDURE"), (RoutineKind::Aggregate, "*", "AGGREGATE")]
        {
            let quoted = format!("\"x();DROP TABLE t;--\"({args})");
            let drop = build(&Side::default(), &side(1, kind, ""), "s", "t", &opts, 17).sync_script(true);
            assert!(drop.contains(&format!("DROP {word} IF EXISTS {quoted};")), "{drop}");
            let new = build(&side(1, kind, "c"), &Side::default(), "s", "t", &opts, 17).sync_script(true);
            assert!(new.contains(&format!("COMMENT ON {word} {quoted} IS 'c';")), "{new}");
        }
    }
}
