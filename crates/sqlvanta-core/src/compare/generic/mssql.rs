//! SQL Server: database to database, all its schemas, from the `sys` views.

mod types;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{canonical, children, dependents, tokens, topo, widens, Builder, Mode, Part, Step, Tok};
use crate::compare::schema::{ApplyFailure, ApplyReport, DiffKind, SchemaCompareOptions, SchemaDiff};
use crate::db::{CancelToken, Cell};
use crate::engine::mssql::MsConn;
use crate::engine::{Backend, Dialect, Session};
use crate::{Error, Result};
use types::{Synonym, UserType, OWNERS};

// Phases, in execution order.
const SCHEMA: u16 = 5;
const DROP_TRIGGER: u16 = 10;
const DROP_DEPENDENT: u16 = 20;
/// A changed type or synonym goes and comes back before anything uses it.
const DROP_CHANGED_TYPE: u16 = 25;
const TYPE: u16 = 27;
const DROP_FK: u16 = 30;
const DROP_CONSTRAINT: u16 = 40;
const OBJECTS: u16 = 60;
const CONSTRAINT: u16 = 70;
const INDEX: u16 = 75;
const FK: u16 = 85;
const REFRESH: u16 = 88;
const TRIGGER: u16 = 90;
const COMMENT: u16 = 93;
const DROP_TABLE: u16 = 95;
const DROP_SEQUENCE: u16 = 96;
const DROP_MODULE: u16 = 97;
const DROP_TYPE: u16 = 98;
const DROP_SCHEMA: u16 = 99;

fn q(name: &str) -> String {
    Dialect::SqlServer.quote_ident(name)
}

fn lit(v: &str) -> String {
    format!("N'{}'", v.replace('\'', "''"))
}

/// A schema-qualified object.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Name {
    schema: String,
    name: String,
}

impl Name {
    fn sql(&self) -> String {
        format!("{}.{}", q(&self.schema), q(&self.name))
    }

    /// As the explorer shows it: `dbo` is left out.
    fn label(&self) -> String {
        if self.schema.eq_ignore_ascii_case("dbo") && !self.name.contains('.') {
            self.name.clone()
        } else {
            format!("{}.{}", self.schema, self.name)
        }
    }
}

#[derive(Clone, Default)]
struct Column {
    name: String,
    data_type: String,
    nullable: bool,
    identity: Option<String>,
    computed: Option<String>,
    persisted: bool,
    /// Name, definition and whether the server chose the name.
    default: Option<(String, String, bool)>,
    collation: String,
    comment: String,
}

impl Column {
    /// The definition, with or without its default constraint.
    fn sql(&self, with_default: bool) -> String {
        if let Some(c) = &self.computed {
            let persisted = match (self.persisted, self.nullable) {
                (true, false) => " PERSISTED NOT NULL",
                (true, true) => " PERSISTED",
                _ => "",
            };
            return format!("{} AS {c}{persisted}", q(&self.name));
        }
        let mut s = format!("{} {}", q(&self.name), self.data_type);
        if !self.collation.is_empty() {
            s.push_str(&format!(" COLLATE {}", self.collation));
        }
        if let Some(i) = &self.identity {
            s.push_str(&format!(" IDENTITY({i})"));
        }
        s.push_str(if self.nullable { " NULL" } else { " NOT NULL" });
        if let (true, Some((name, def, system))) = (with_default, &self.default) {
            if !system {
                s.push_str(&format!(" CONSTRAINT {}", q(name)));
            }
            s.push_str(&format!(" DEFAULT {def}"));
        }
        s
    }

    fn text(&self) -> String {
        format!("{} {}", self.sql(true), self.comment).trim().to_string()
    }

    /// Without constraint names the server chose.
    fn compare_text(&self) -> String {
        let mut c = self.clone();
        if let Some(d) = &mut c.default {
            d.2 = true;
        }
        c.text()
    }

    fn add_default(&self, table: &Name) -> Option<String> {
        let (name, def, system) = self.default.as_ref()?;
        let named = if *system { String::new() } else { format!("CONSTRAINT {} ", q(name)) };
        Some(format!("ALTER TABLE {} ADD {named}DEFAULT {def} FOR {}", table.sql(), q(&self.name)))
    }
}

/// A primary or unique key, check, index or foreign key.
#[derive(Clone, Default)]
struct Constraint {
    name: String,
    /// The server chose the name.
    system: bool,
    /// `p`rimary, `u`nique, `c`heck, `i`ndex or `f`oreign key.
    kind: char,
    /// Everything but the name.
    def: String,
    columns: Vec<String>,
    ref_table: Option<Name>,
    ref_columns: Vec<String>,
    disabled: bool,
    /// Index filter or check expression.
    condition: String,
}

impl Constraint {
    /// Name clause, left out when the server may as well choose again.
    fn named(&self) -> String {
        if self.system && !self.disabled {
            String::new()
        } else {
            format!("CONSTRAINT {} ", q(&self.name))
        }
    }

    fn add(&self, table: &Name) -> Vec<String> {
        let t = table.sql();
        if self.kind == 'i' {
            let def = self.def.replacen("INDEX ON", &format!("INDEX {} ON", q(&self.name)), 1);
            let mut v = vec![def];
            if self.disabled {
                v.push(format!("ALTER INDEX {} ON {t} DISABLE", q(&self.name)));
            }
            return v;
        }
        let nocheck = if self.disabled && matches!(self.kind, 'c' | 'f') { " WITH NOCHECK" } else { "" };
        let mut v = vec![format!("ALTER TABLE {t}{nocheck} ADD {}{}", self.named(), self.def)];
        if self.disabled && matches!(self.kind, 'c' | 'f') {
            v.push(format!("ALTER TABLE {t} NOCHECK CONSTRAINT {}", q(&self.name)));
        }
        v
    }

    fn drop(&self, table: &Name) -> String {
        if self.kind == 'i' {
            format!("DROP INDEX IF EXISTS {} ON {}", q(&self.name), table.sql())
        } else {
            format!("ALTER TABLE {} DROP CONSTRAINT {}", table.sql(), q(&self.name))
        }
    }

    fn cmp_text(&self) -> String {
        format!("{}{}", self.def, if self.disabled { " DISABLED" } else { "" })
    }

    fn part_text(&self) -> String {
        if self.system {
            self.cmp_text()
        } else {
            format!("{}: {}", self.name, self.cmp_text())
        }
    }

    fn touches(&self, columns: &BTreeSet<String>) -> bool {
        self.columns.iter().any(|c| columns.contains(c)) || columns.iter().any(|c| mentions(&self.condition, c))
    }
}

/// Whether `text` uses `name` as a bracketed or plain word.
fn mentions(text: &str, name: &str) -> bool {
    tokens(text).iter().any(|(t, ..)| matches!(t, Tok::Word { text, .. } if text.eq_ignore_ascii_case(name)))
}

#[derive(Clone, Default)]
struct Table {
    id: i64,
    columns: Vec<Column>,
    constraints: Vec<Constraint>,
    comment: String,
    grants: Vec<String>,
}

struct Module {
    id: i64,
    kind: DiffKind,
    /// `sys.objects.type`, a change of which needs `DROP` first.
    type_code: String,
    definition: String,
    /// `SET ANSI_NULLS` / `QUOTED_IDENTIFIER` the module was made with.
    ansi_nulls: bool,
    quoted_identifier: bool,
    schema_bound: bool,
    /// Table or view of a trigger.
    parent: Option<Name>,
    disabled: bool,
    indexes: Vec<Constraint>,
    grants: Vec<String>,
}

struct Sequence {
    id: i64,
    data_type: String,
    start: String,
    /// `INCREMENT BY ... CACHE`.
    options: String,
}

#[derive(Default)]
struct Side {
    schemas: BTreeSet<String>,
    tables: BTreeMap<Name, Table>,
    modules: BTreeMap<Name, Module>,
    sequences: BTreeMap<Name, Sequence>,
    types: BTreeMap<Name, UserType>,
    synonyms: BTreeMap<Name, Synonym>,
    /// `(module object id, user type id)` of parameters.
    type_users: Vec<(i64, i64)>,
    /// `(dependent, dependency)` object ids.
    edges: Vec<(i64, i64)>,
    warnings: Vec<String>,
}

fn s(r: &[Cell], i: usize) -> String {
    match r.get(i) {
        None | Some(Cell::Null) => String::new(),
        Some(Cell::Text(t)) => t.clone(),
        Some(c) => c.display().to_string(),
    }
}

fn int(r: &[Cell], i: usize) -> i64 {
    s(r, i).parse().unwrap_or(0)
}

fn flag(r: &[Cell], i: usize) -> bool {
    matches!(s(r, i).as_str(), "1" | "true")
}

fn grant_sql(state: &str, permission: &str, on: &str, to: &str) -> String {
    let (state, option) = match state {
        "GRANT_WITH_GRANT_OPTION" => ("GRANT", " WITH GRANT OPTION"),
        other => (other, ""),
    };
    format!("{state} {permission} ON {on} TO {}{option}", q(to))
}

fn name_at(r: &[Cell], i: usize) -> Name {
    Name { schema: s(r, i), name: s(r, i + 1) }
}

fn format_type(name: &str, max_len: i64, precision: i64, scale: i64) -> String {
    let len = |l: i64| if l < 0 { "max".to_string() } else { l.to_string() };
    match name {
        "char" | "varchar" | "binary" | "varbinary" => format!("{name}({})", len(max_len)),
        "nchar" | "nvarchar" => format!("{name}({})", len(if max_len < 0 { max_len } else { max_len / 2 })),
        "decimal" | "numeric" => format!("{name}({precision},{scale})"),
        "datetime2" | "time" | "datetimeoffset" => format!("{name}({scale})"),
        "float" if precision != 53 => format!("{name}({precision})"),
        _ => name.to_string(),
    }
}

/// The definition with `CREATE [OR ALTER]` and the current object name, so
/// renamed objects and other spellings of the header compare equal.
fn module_header(definition: &str, name: &Name, create: &str) -> String {
    let toks = tokens(definition);
    let word = |i: usize, w: &str| matches!(toks.get(i), Some((Tok::Word { text, quoted: false }, ..)) if text.eq_ignore_ascii_case(w));
    let Some(start) = (0..toks.len()).find(|&i| word(i, "CREATE") || word(i, "ALTER")) else {
        return definition.to_string();
    };
    let mut i = start + 1;
    if word(i, "OR") {
        i += 2;
    }
    let keyword = i;
    i += 1;
    let mut end = i;
    while matches!(toks.get(end + 1), Some((Tok::Sym('.'), ..))) {
        end += 2;
    }
    let (Some(k), Some(b)) = (toks.get(keyword), toks.get(end)) else {
        return definition.to_string();
    };
    let kind = definition[k.1..k.2].to_ascii_uppercase();
    let kind = if kind == "PROC" { "PROCEDURE".to_string() } else { kind };
    format!("{}{create} {kind} {}{}", &definition[..toks[start].1], name.sql(), &definition[b.2..])
}

const SCHEMAS_FILTER: &str = "s.name NOT IN (N'sys', N'INFORMATION_SCHEMA', N'guest') AND s.schema_id < 16384";

async fn load(conn: &mut MsConn, db: &str, opts: &SchemaCompareOptions) -> Result<Side> {
    conn.exec(&format!("USE {}", q(db))).await?;
    let mut side = Side::default();
    let comment = |major: &str, minor: &str| {
        format!(
            "ISNULL(CAST((SELECT ep.value FROM sys.extended_properties ep WHERE ep.class = 1 AND ep.major_id = {major} \
             AND ep.minor_id = {minor} AND ep.name = N'MS_Description') AS nvarchar(4000)), N'')"
        )
    };
    for r in conn.fetch(&format!("SELECT s.name FROM sys.schemas s WHERE {SCHEMAS_FILTER}"), &[]).await? {
        side.schemas.insert(s(&r, 0));
    }
    let tables = conn
        .fetch(
            &format!(
                "SELECT s.name, t.name, t.object_id, {}, t.temporal_type, t.is_memory_optimized FROM sys.tables t \
                 JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE t.is_ms_shipped = 0",
                comment("t.object_id", "0")
            ),
            &[],
        )
        .await?;
    for r in &tables {
        let name = name_at(r, 0);
        if int(r, 4) != 0 || flag(r, 5) {
            side.warnings.push(format!("Table {} is temporal or memory optimized and is not compared", name.label()));
            continue;
        }
        side.tables.insert(name, Table { id: int(r, 2), comment: s(r, 3), ..Default::default() });
    }
    types::load_types(conn, &mut side).await?;

    let columns = conn
        .fetch(
            &format!(
                "SELECT t.schema_name, t.name, c.name, ty.name, c.max_length, c.precision, c.scale, c.is_nullable, \
                 CONVERT(nvarchar(50), ic.seed_value) + N',' + CONVERT(nvarchar(50), ic.increment_value), \
                 cc.definition, cc.is_persisted, dc.name, dc.definition, dc.is_system_named, \
                 CASE WHEN c.collation_name <> CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS nvarchar(128)) \
                   THEN c.collation_name END, {}, ty.is_user_defined, SCHEMA_NAME(ty.schema_id) \
                 FROM sys.columns c JOIN {OWNERS} t ON t.object_id = c.object_id AND t.type <> 'V' \
                 JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
                 LEFT JOIN sys.identity_columns ic ON ic.object_id = c.object_id AND ic.column_id = c.column_id \
                 LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id \
                 LEFT JOIN sys.default_constraints dc ON dc.object_id = c.default_object_id \
                 ORDER BY t.schema_name, t.name, c.column_id",
                comment("c.object_id", "c.column_id")
            ),
            &[],
        )
        .await?;
    for r in &columns {
        let Some(t) = side.tables.get_mut(&name_at(r, 0)) else { continue };
        let data_type =
            if flag(r, 16) { format!("{}.{}", q(&s(r, 17)), q(&s(r, 3))) } else { format_type(&s(r, 3), int(r, 4), int(r, 5), int(r, 6)) };
        let computed = (!s(r, 9).is_empty()).then(|| s(r, 9));
        t.columns.push(Column {
            name: s(r, 2),
            data_type,
            nullable: flag(r, 7),
            identity: (!s(r, 8).is_empty()).then(|| s(r, 8)),
            persisted: computed.is_some() && flag(r, 10),
            default: (!s(r, 11).is_empty()).then(|| (s(r, 11), s(r, 12), flag(r, 13))),
            // An alias type takes no COLLATE clause.
            collation: if computed.is_some() || flag(r, 16) || opts.ignore_charset { String::new() } else { s(r, 14) },
            computed,
            comment: s(r, 15),
        });
    }

    // Keys and indexes, one row per column.
    let rows = conn
        .fetch(
            &format!("SELECT o.schema_name, o.name, i.name, i.is_primary_key, i.is_unique_constraint, i.is_unique, i.type, i.filter_definition, \
             i.is_disabled, k.is_system_named, c.name, ic.is_descending_key, ic.is_included_column, o.type \
             FROM sys.indexes i JOIN {OWNERS} o ON o.object_id = i.object_id \
             JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
             JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
             LEFT JOIN sys.key_constraints k ON k.parent_object_id = i.object_id AND k.unique_index_id = i.index_id \
             WHERE i.type > 0 AND i.is_hypothetical = 0 \
             ORDER BY o.schema_name, o.name, i.index_id, ic.is_included_column, ic.key_ordinal, ic.index_column_id"),
            &[],
        )
        .await?;
    // (table, of a view, index, type, key columns, included columns)
    #[allow(clippy::type_complexity)]
    let mut indexes: Vec<(Name, bool, Constraint, i64, Vec<String>, Vec<String>)> = Vec::new();
    for r in &rows {
        let (table, index) = (name_at(r, 0), s(r, 2));
        if indexes.last().is_none_or(|x| x.0 != table || x.2.name != index) {
            let kind = if flag(r, 3) {
                'p'
            } else if flag(r, 4) {
                'u'
            } else {
                'i'
            };
            let c = Constraint {
                name: index,
                system: flag(r, 9),
                kind,
                disabled: flag(r, 8),
                condition: s(r, 7),
                def: if flag(r, 5) { "UNIQUE " } else { "" }.to_string(),
                ..Default::default()
            };
            indexes.push((table, s(r, 13).trim() == "V", c, int(r, 6), Vec::new(), Vec::new()));
        }
        let last = indexes.last_mut().expect("pushed above");
        let column = s(r, 10);
        last.2.columns.push(column.clone());
        if flag(r, 12) {
            last.5.push(q(&column));
        } else {
            last.4.push(format!("{} {}", q(&column), if flag(r, 11) { "DESC" } else { "ASC" }));
        }
    }
    let mut view_indexes: Vec<(Name, Constraint)> = Vec::new();
    for (table, of_view, mut c, ty, keys, included) in indexes {
        let clustered = if matches!(ty, 1 | 5) { "CLUSTERED" } else { "NONCLUSTERED" };
        let filter = if c.condition.is_empty() { String::new() } else { format!(" WHERE {}", c.condition) };
        let on = table.sql();
        c.def = match (c.kind, ty) {
            ('p', _) => format!("PRIMARY KEY {clustered} ({})", keys.join(", ")),
            ('u', _) => format!("UNIQUE {clustered} ({})", keys.join(", ")),
            (_, 1 | 2) => {
                let include = if included.is_empty() { String::new() } else { format!(" INCLUDE ({})", included.join(", ")) };
                format!("CREATE {}{clustered} INDEX ON {on} ({}){include}{filter}", c.def, keys.join(", "))
            }
            (_, 5) => format!("CREATE CLUSTERED COLUMNSTORE INDEX ON {on}"),
            (_, 6) => {
                let cols: Vec<String> = c.columns.iter().map(|x| q(x)).collect();
                format!("CREATE NONCLUSTERED COLUMNSTORE INDEX ON {on} ({}){filter}", cols.join(", "))
            }
            _ => {
                side.warnings.push(format!("XML or spatial index {} on {} is not compared", c.name, table.label()));
                continue;
            }
        };
        if of_view {
            view_indexes.push((table, c));
        } else if let Some(t) = side.tables.get_mut(&table) {
            t.constraints.push(c);
        }
    }

    let checks = conn
        .fetch(
            &format!(
                "SELECT t.schema_name, t.name, k.name, k.definition, k.is_system_named, k.is_disabled \
                 FROM sys.check_constraints k JOIN {OWNERS} t ON t.object_id = k.parent_object_id"
            ),
            &[],
        )
        .await?;
    for r in &checks {
        if let Some(t) = side.tables.get_mut(&name_at(r, 0)) {
            t.constraints.push(Constraint {
                name: s(r, 2),
                kind: 'c',
                def: format!("CHECK {}", s(r, 3)),
                condition: s(r, 3),
                system: flag(r, 4),
                disabled: flag(r, 5),
                ..Default::default()
            });
        }
    }

    let keys = conn
        .fetch(
            "SELECT s.name, t.name, f.name, rs.name, r.name, pc.name, rc.name, f.delete_referential_action_desc, \
             f.update_referential_action_desc, f.is_system_named, f.is_disabled FROM sys.foreign_keys f \
             JOIN sys.tables t ON t.object_id = f.parent_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id \
             JOIN sys.tables r ON r.object_id = f.referenced_object_id JOIN sys.schemas rs ON rs.schema_id = r.schema_id \
             JOIN sys.foreign_key_columns k ON k.constraint_object_id = f.object_id \
             JOIN sys.columns pc ON pc.object_id = k.parent_object_id AND pc.column_id = k.parent_column_id \
             JOIN sys.columns rc ON rc.object_id = k.referenced_object_id AND rc.column_id = k.referenced_column_id \
             ORDER BY s.name, t.name, f.name, k.constraint_column_id",
            &[],
        )
        .await?;
    let mut fks: Vec<(Name, Constraint, String)> = Vec::new();
    for r in &keys {
        let (table, key) = (name_at(r, 0), s(r, 2));
        if fks.last().is_none_or(|x| x.0 != table || x.1.name != key) {
            let mut actions = String::new();
            for (i, on) in [(7, "DELETE"), (8, "UPDATE")] {
                if s(r, i) != "NO_ACTION" {
                    actions.push_str(&format!(" ON {on} {}", s(r, i).replace('_', " ")));
                }
            }
            let c = Constraint {
                name: key,
                kind: 'f',
                system: flag(r, 9),
                disabled: flag(r, 10),
                ref_table: Some(name_at(r, 3)),
                ..Default::default()
            };
            fks.push((table, c, actions));
        }
        let last = fks.last_mut().expect("pushed above");
        last.1.columns.push(s(r, 5));
        last.1.ref_columns.push(s(r, 6));
    }
    for (table, mut c, actions) in fks {
        let list = |v: &[String]| v.iter().map(|x| q(x)).collect::<Vec<_>>().join(", ");
        let target = c.ref_table.as_ref().map(Name::sql).unwrap_or_default();
        c.def = format!("FOREIGN KEY ({}) REFERENCES {target} ({}){actions}", list(&c.columns), list(&c.ref_columns));
        if let Some(t) = side.tables.get_mut(&table) {
            t.constraints.push(c);
        }
    }

    let modules = conn
        .fetch(
            "SELECT s.name, o.name, o.object_id, o.type, m.definition, m.uses_ansi_nulls, m.uses_quoted_identifier, \
             m.is_schema_bound, ps.name, p.name, ISNULL(tr.is_disabled, 0) FROM sys.objects o \
             JOIN sys.schemas s ON s.schema_id = o.schema_id LEFT JOIN sys.sql_modules m ON m.object_id = o.object_id \
             LEFT JOIN sys.triggers tr ON tr.object_id = o.object_id \
             LEFT JOIN sys.objects p ON p.object_id = o.parent_object_id LEFT JOIN sys.schemas ps ON ps.schema_id = p.schema_id \
             WHERE o.is_ms_shipped = 0 AND o.type IN ('V', 'P', 'PC', 'FN', 'IF', 'TF', 'FS', 'FT', 'TR')",
            &[],
        )
        .await?;
    for r in &modules {
        let name = name_at(r, 0);
        let type_code = s(r, 3).trim().to_string();
        let kind = match type_code.as_str() {
            "V" => DiffKind::View,
            "P" | "PC" => DiffKind::Procedure,
            "TR" => DiffKind::Trigger,
            _ => DiffKind::Function,
        };
        let wanted = match kind {
            DiffKind::View => opts.views,
            DiffKind::Trigger => opts.triggers,
            _ => opts.routines,
        };
        if s(r, 4).is_empty() {
            side.warnings.push(format!("{} {} is encrypted or a CLR object and is not compared", kind.keyword(), name.label()));
            continue;
        }
        if !wanted {
            continue;
        }
        let module = Module {
            id: int(r, 2),
            kind,
            type_code,
            definition: s(r, 4).replace("\r\n", "\n").trim().to_string(),
            ansi_nulls: flag(r, 5),
            quoted_identifier: flag(r, 6),
            schema_bound: flag(r, 7),
            parent: (kind == DiffKind::Trigger).then(|| name_at(r, 8)),
            disabled: flag(r, 10),
            indexes: Vec::new(),
            grants: Vec::new(),
        };
        side.modules.insert(name, module);
    }
    for (view, c) in view_indexes {
        if let Some(m) = side.modules.get_mut(&view) {
            m.indexes.push(c);
        }
    }

    // Object permissions, to put back on what has to be re-created.
    let grants = conn
        .fetch(
            "SELECT s.name, o.name, p.state_desc, p.permission_name, USER_NAME(p.grantee_principal_id) \
             FROM sys.database_permissions p JOIN sys.objects o ON o.object_id = p.major_id \
             JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE p.class = 1 AND p.minor_id = 0 AND o.is_ms_shipped = 0",
            &[],
        )
        .await?;
    for r in &grants {
        let name = name_at(r, 0);
        let sql = grant_sql(&s(r, 2), &s(r, 3), &name.sql(), &s(r, 4));
        if let Some(m) = side.modules.get_mut(&name) {
            m.grants.push(sql);
        } else if let Some(t) = side.tables.get_mut(&name) {
            t.grants.push(sql);
        }
    }

    let sequences = conn
        .fetch(
            "SELECT s.name, q.name, q.object_id, ty.name, CONVERT(nvarchar(50), q.start_value), q.precision, q.scale, \
             N'INCREMENT BY ' + CONVERT(nvarchar(50), q.increment) + N' MINVALUE ' + CONVERT(nvarchar(50), q.minimum_value) \
             + N' MAXVALUE ' + CONVERT(nvarchar(50), q.maximum_value) + CASE WHEN q.is_cycling = 1 THEN N' CYCLE' ELSE N' NO CYCLE' END \
             + CASE WHEN q.is_cached = 0 THEN N' NO CACHE' WHEN q.cache_size IS NULL THEN N' CACHE' \
               ELSE N' CACHE ' + CONVERT(nvarchar(20), q.cache_size) END \
             FROM sys.sequences q JOIN sys.schemas s ON s.schema_id = q.schema_id JOIN sys.types ty ON ty.user_type_id = q.user_type_id",
            &[],
        )
        .await?;
    for r in &sequences {
        let data_type = format_type(&s(r, 3), 0, int(r, 5), int(r, 6));
        side.sequences.insert(name_at(r, 0), Sequence { id: int(r, 2), data_type, start: s(r, 4), options: s(r, 7) });
    }

    let edges = conn
        .fetch(
            "SELECT CASE WHEN o.type IN ('C', 'D') THEN o.parent_object_id ELSE d.referencing_id END, \
             ISNULL(d.referenced_id, OBJECT_ID(QUOTENAME(ISNULL(d.referenced_schema_name, N'dbo')) + N'.' + \
               QUOTENAME(d.referenced_entity_name))) \
             FROM sys.sql_expression_dependencies d JOIN sys.objects o ON o.object_id = d.referencing_id \
             WHERE d.referencing_class = 1 AND d.referenced_class = 1 AND d.referenced_database_name IS NULL",
            &[],
        )
        .await?;
    side.edges = edges.iter().filter(|r| int(r, 1) != 0).map(|r| (int(r, 0), int(r, 1))).collect();

    types::finish_load(conn, &mut side).await?;
    // Permissions on synonyms were read with those of the objects.
    for r in &grants {
        if let Some(y) = side.synonyms.get_mut(&name_at(r, 0)) {
            y.grants.push(grant_sql(&s(r, 2), &s(r, 3), &name_at(r, 0).sql(), &s(r, 4)));
        }
    }
    Ok(side)
}

fn names<'a, K: Ord, V>(a: &'a BTreeMap<K, V>, b: &'a BTreeMap<K, V>) -> BTreeSet<&'a K> {
    a.keys().chain(b.keys()).collect()
}

/// Pair the constraints of two tables: by name, the primary keys with each
/// other, and by definition where the server chose a name.
fn pairs<'a>(s: &'a [Constraint], t: &'a [Constraint]) -> Vec<(Option<&'a Constraint>, Option<&'a Constraint>)> {
    let mut used = vec![false; t.len()];
    let mut out = Vec::new();
    let mut rest = Vec::new();
    for x in s {
        let found = t.iter().enumerate().position(|(i, y)| {
            !used[i] && y.kind == x.kind && (x.kind == 'p' || (!x.system && !y.system && x.name.eq_ignore_ascii_case(&y.name)))
        });
        match found {
            Some(i) => {
                used[i] = true;
                out.push((Some(x), Some(&t[i])));
            }
            None => rest.push(x),
        }
    }
    for x in rest {
        let found =
            t.iter().enumerate().position(|(i, y)| !used[i] && y.kind == x.kind && (x.system || y.system) && x.cmp_text() == y.cmp_text());
        match found {
            Some(i) => {
                used[i] = true;
                out.push((Some(x), Some(&t[i])));
            }
            None => out.push((Some(x), None)),
        }
    }
    out.extend(t.iter().enumerate().filter(|(i, _)| !used[*i]).map(|(_, y)| (None, Some(y))));
    out
}

fn parts(t: Option<&Table>, kind: &str, other: Option<&Table>) -> Vec<Part> {
    // Keys of the parts: the name, or the definition when the server chose it
    // on either side.
    let Some(t) = t else { return Vec::new() };
    t.constraints
        .iter()
        .filter(|c| kind.contains(c.kind))
        .map(|c| {
            let system = c.system
                || other.is_some_and(|o| o.constraints.iter().any(|x| x.system && x.kind == c.kind && x.cmp_text() == c.cmp_text()));
            let key = if c.kind == 'p' {
                "PRIMARY".to_string()
            } else if system {
                c.cmp_text()
            } else {
                c.name.to_lowercase()
            };
            let name = if c.system { "(system named)".to_string() } else { c.name.clone() };
            let cmp = if system { c.cmp_text() } else { c.part_text() };
            Part { key, name, text: c.part_text(), cmp }
        })
        .collect()
}

fn column_parts(t: Option<&Table>) -> Vec<Part> {
    t.map(|t| {
        t.columns.iter().map(|c| Part { key: c.name.to_lowercase(), name: c.name.clone(), text: c.text(), cmp: c.compare_text() }).collect()
    })
    .unwrap_or_default()
}

fn create_table_sql(name: &str, columns: &[Column], with_default: bool) -> String {
    let cols = columns.iter().map(|c| format!("    {}", c.sql(with_default))).collect::<Vec<_>>().join(",\n");
    format!("CREATE TABLE {name} (\n{cols}\n)")
}

fn table_text(name: &Name, t: &Table) -> String {
    let mut out = vec![create_table_sql(&name.sql(), &t.columns, true)];
    for c in &t.constraints {
        out.extend(c.add(name));
    }
    out.join(";\n") + ";"
}

fn property(verb: &str, value: Option<&str>, table: &Name, column: Option<&str>) -> String {
    let value = value.map(|v| format!(", {}", lit(v))).unwrap_or_default();
    let column = column.map(|c| format!(", N'COLUMN', {}", lit(c))).unwrap_or_default();
    format!(
        "EXEC sys.sp_{verb}extendedproperty N'MS_Description'{value}, N'SCHEMA', {}, N'TABLE', {}{column}",
        lit(&table.schema),
        lit(&table.name)
    )
}

/// The statement that turns the description `old` into `new`.
fn comment_sql(new: &str, old: &str, table: &Name, column: Option<&str>) -> Option<String> {
    match (new.is_empty(), old.is_empty()) {
        _ if new == old => None,
        (false, true) => Some(property("add", Some(new), table, column)),
        (false, false) => Some(property("update", Some(new), table, column)),
        _ => Some(property("drop", None, table, column)),
    }
}

/// Statements that create (or alter) a module, with its session settings.
fn module_sql(name: &Name, m: &Module, create: &str) -> Vec<String> {
    let mut v = Vec::new();
    if !m.ansi_nulls {
        v.push("SET ANSI_NULLS OFF".to_string());
    }
    if !m.quoted_identifier {
        v.push("SET QUOTED_IDENTIFIER OFF".to_string());
    }
    v.push(module_header(&m.definition, name, create));
    if !m.ansi_nulls {
        v.push("SET ANSI_NULLS ON".to_string());
    }
    if !m.quoted_identifier {
        v.push("SET QUOTED_IDENTIFIER ON".to_string());
    }
    if m.disabled {
        if let Some(p) = &m.parent {
            v.push(format!("DISABLE TRIGGER {} ON {}", name.sql(), p.sql()));
        }
    }
    v
}

fn module_cmp(name: &Name, m: &Module, opts: &SchemaCompareOptions) -> String {
    canonical(&module_header(&m.definition, name, "CREATE"), !opts.ignore_comments)
}

fn module_drop(name: &Name, m: &Module) -> String {
    let kind = m.kind.keyword();
    format!("DROP {kind} IF EXISTS {}", name.sql())
}

struct Ctx<'a> {
    a: &'a Side,
    b: &'a Side,
    order: HashMap<i64, u32>,
    target_order: HashMap<i64, u32>,
}

impl Ctx<'_> {
    fn rank(&self, phase: u16, source: i64) -> (u16, u32) {
        (phase, self.order.get(&source).copied().unwrap_or(0))
    }

    /// Drops run in the reverse order of creation.
    fn drop_rank(&self, phase: u16, target: i64) -> (u16, u32) {
        (phase, u32::MAX - self.target_order.get(&target).copied().unwrap_or(0))
    }

    /// Schema-bound modules that depend on `root`.
    fn bound_to(&self, root: i64) -> Vec<Name> {
        let found = dependents(&[root], &self.b.edges, |id| self.b.modules.values().any(|m| m.id == *id && m.schema_bound));
        self.b.modules.iter().filter(|(_, m)| found.contains(&m.id)).map(|(n, _)| n.clone()).collect()
    }
}

/// Modules to drop before and create after a change, with the items that
/// need it and whether only the script with drops does.
type Remake = BTreeMap<Name, BTreeSet<(usize, bool)>>;

pub(super) async fn compare(src: &Session, src_db: &str, dst: &Session, dst_db: &str, opts: &SchemaCompareOptions) -> Result<SchemaDiff> {
    let (Backend::SqlServer(sa), Backend::SqlServer(sb)) = (&src.backend, &dst.backend) else {
        return Err(Error::invalid("Not a SQL Server connection"));
    };
    let (mut ca, mut cb) = tokio::try_join!(sa.dedicated(0), sb.dedicated(0))?;
    let (a, b) = tokio::try_join!(load(&mut ca, src_db, opts), load(&mut cb, dst_db, opts))?;
    Ok(build(&a, &b, src_db, dst_db, opts))
}

fn build(a: &Side, b: &Side, src_db: &str, dst_db: &str, opts: &SchemaCompareOptions) -> SchemaDiff {
    let order = |s: &Side| {
        let mut nodes: Vec<i64> = s.sequences.values().map(|x| x.id).collect();
        nodes.extend(s.tables.values().map(|x| x.id));
        nodes.extend(s.modules.values().map(|x| x.id));
        topo(&nodes, &s.edges)
    };
    let ctx = Ctx { a, b, order: order(a), target_order: order(b) };
    let mut out = Builder { warnings: a.warnings.iter().chain(&b.warnings).cloned().collect(), ..Default::default() };
    let mut remake = Remake::new();

    // Schemas.
    for schema in a.schemas.union(&b.schemas).filter(|s| *s != "dbo") {
        let (x, y) = (a.schemas.contains(schema), b.schemas.contains(schema));
        if x == y {
            continue;
        }
        let create = format!("CREATE SCHEMA {}", q(schema));
        let item = out.item(DiffKind::Schema, schema, x.then(|| create.clone()), y.then(|| create.clone()));
        if x {
            out.step(Mode::Both, (SCHEMA, 0), item, create);
        } else {
            out.step(Mode::Full, (DROP_SCHEMA, 0), item, format!("DROP SCHEMA IF EXISTS {}", q(schema)));
        }
    }
    // Objects of a selected item need its schema.
    let schema_items: Vec<(String, usize)> = out.items.iter().enumerate().map(|(i, it)| (it.name.clone(), i)).collect();

    if opts.tables {
        types::synonyms(&ctx, &mut out, &schema_items);
        types::types(&ctx, &mut out, &schema_items, &mut remake);
        sequences(&ctx, &mut out, &schema_items);
        tables(&ctx, &mut out, opts, &schema_items, &mut remake);
    }
    modules(&ctx, &mut out, opts, &schema_items, remake);
    out.finish(Dialect::SqlServer, src_db, dst_db)
}

/// Create the schema of a new object along with it.
fn with_schema(out: &mut Builder, schema_items: &[(String, usize)], name: &Name, item: usize) {
    if schema_items.iter().any(|(s, _)| *s == name.schema) {
        out.step(Mode::Both, (SCHEMA, 0), item, format!("CREATE SCHEMA {}", q(&name.schema)));
    }
}

fn sequences(ctx: &Ctx, out: &mut Builder, schema_items: &[(String, usize)]) {
    for name in names(&ctx.a.sequences, &ctx.b.sequences) {
        let (s, t) = (ctx.a.sequences.get(name), ctx.b.sequences.get(name));
        let create = |x: &Sequence| format!("CREATE SEQUENCE {} AS {} START WITH {} {}", name.sql(), x.data_type, x.start, x.options);
        let item = out.item(DiffKind::Sequence, &name.label(), s.map(create), t.map(create));
        match (s, t) {
            (Some(s), None) => {
                with_schema(out, schema_items, name, item);
                out.step(Mode::Both, ctx.rank(OBJECTS, s.id), item, create(s));
            }
            (Some(s), Some(t)) if s.data_type != t.data_type => {
                let rank = ctx.rank(OBJECTS, s.id);
                out.lossy_step(Mode::Both, rank, item, format!("DROP SEQUENCE {}", name.sql()), Some("restarts the sequence"));
                out.step(Mode::Both, rank, item, create(s));
            }
            (Some(s), Some(t)) if (&s.start, &s.options) != (&t.start, &t.options) => {
                let restart = if s.start == t.start { String::new() } else { format!("RESTART WITH {} ", s.start) };
                let loss = (!restart.is_empty()).then_some("restarts the sequence");
                let sql = format!("ALTER SEQUENCE {} {restart}{}", name.sql(), s.options);
                out.lossy_step(Mode::Both, ctx.rank(OBJECTS, s.id), item, sql, loss);
            }
            (None, Some(_)) => out.step(Mode::Full, (DROP_SEQUENCE, 0), item, format!("DROP SEQUENCE IF EXISTS {}", name.sql())),
            _ => {}
        }
    }
}

fn tables(ctx: &Ctx, out: &mut Builder, opts: &SchemaCompareOptions, schema_items: &[(String, usize)], remake: &mut Remake) {
    for name in names(&ctx.a.tables, &ctx.b.tables) {
        let (mut s, t) = (ctx.a.tables.get(name), ctx.b.tables.get(name));
        let adjusted;
        if let (Some(x), Some(y), true) = (s, t, opts.ignore_comments) {
            let mut x = x.clone();
            x.comment = y.comment.clone();
            for c in &mut x.columns {
                if let Some(o) = y.columns.iter().find(|o| o.name == c.name) {
                    c.comment = o.comment.clone();
                }
            }
            adjusted = x;
            s = Some(&adjusted);
        }
        let item = out.item(DiffKind::Table, &name.label(), s.map(|x| table_text(name, x)), t.map(|x| table_text(name, x)));
        let mut list = Vec::new();
        children(&mut list, "Column", &column_parts(s), &column_parts(t));
        for (label, kinds) in [("Key", "pu"), ("Index", "i"), ("Foreign key", "f"), ("Check", "c")] {
            children(&mut list, label, &parts(s, kinds, t), &parts(t, kinds, s));
        }
        out.items[item].children = list;
        match (s, t) {
            (Some(s), None) => {
                with_schema(out, schema_items, name, item);
                let rank = ctx.rank(OBJECTS, s.id);
                out.step(Mode::Both, rank, item, create_table_sql(&name.sql(), &s.columns, true));
                for c in &s.constraints {
                    for sql in c.add(name) {
                        out.step(Mode::Both, add_rank(c), item, sql);
                    }
                }
                for (text, column) in
                    std::iter::once((&s.comment, None)).chain(s.columns.iter().map(|c| (&c.comment, Some(c.name.as_str()))))
                {
                    if let Some(sql) = comment_sql(text, "", name, column) {
                        out.step(Mode::Both, (COMMENT, 0), item, sql);
                    }
                }
            }
            (None, Some(t)) => {
                for c in t.constraints.iter().filter(|c| c.kind == 'f') {
                    out.step(Mode::Full, (DROP_FK, 0), item, c.drop(name));
                }
                for module in ctx.bound_to(t.id) {
                    remake.entry(module).or_default().insert((item, true));
                }
                let loss = format!("drops table {} and its rows", name.label());
                let sql = format!("DROP TABLE IF EXISTS {}", name.sql());
                out.lossy_step(Mode::Full, ctx.drop_rank(DROP_TABLE, t.id), item, sql, Some(&loss));
            }
            (Some(s), Some(t)) => alter_table(ctx, out, item, name, s, t, remake),
            (None, None) => {}
        }
    }
}

fn add_rank(c: &Constraint) -> (u16, u32) {
    match c.kind {
        // Clustered before the rest, keys before foreign keys.
        'p' => (CONSTRAINT, 0),
        'u' | 'c' => (CONSTRAINT, 1),
        'i' => (INDEX, u32::from(c.def.contains("NONCLUSTERED"))),
        _ => (FK, 0),
    }
}

/// Functions that the script alters.
fn changed_functions<'a>(ctx: &'a Ctx) -> Vec<&'a Name> {
    ctx.b
        .modules
        .iter()
        .filter(|(n, m)| {
            m.kind == DiffKind::Function
                && ctx.a.modules.get(*n).is_some_and(|x| {
                    canonical(&module_header(&x.definition, n, "CREATE"), true)
                        != canonical(&module_header(&m.definition, n, "CREATE"), true)
                })
        })
        .map(|(n, _)| n)
        .collect()
}

fn alter_table(ctx: &Ctx, out: &mut Builder, item: usize, name: &Name, s: &Table, t: &Table, remake: &mut Remake) {
    let table = name.sql();
    let rank = ctx.rank(OBJECTS, s.id);
    let find = |cols: &'_ [Column], n: &str| cols.iter().find(|c| c.name.eq_ignore_ascii_case(n)).cloned();
    let functions = changed_functions(ctx);
    let uses_changed = |text: &str| functions.iter().any(|f| mentions(text, &f.name));

    // Columns that are removed, converted or replaced.
    let mut altered = BTreeSet::new();
    let mut dropped = BTreeSet::new();
    let mut rebuild = false;
    for old in &t.columns {
        match find(&s.columns, &old.name) {
            None => {
                dropped.insert(old.name.clone());
            }
            Some(new) => {
                if new.identity != old.identity {
                    rebuild = true;
                }
                if new.data_type != old.data_type
                    || new.collation != old.collation
                    || new.nullable != old.nullable
                    || new.computed != old.computed
                    || new.persisted != old.persisted
                    || old.computed.as_deref().is_some_and(uses_changed)
                {
                    altered.insert(old.name.clone());
                }
            }
        }
    }
    // Computed columns over a changed column are replaced too.
    for c in &t.columns {
        if c.computed.as_deref().is_some_and(|e| altered.iter().chain(&dropped).any(|a| mentions(e, a))) {
            altered.insert(c.name.clone());
        }
    }
    let columns_change = !altered.is_empty() || s.columns.iter().any(|c| find(&t.columns, &c.name).is_none());
    if !altered.is_empty() || !dropped.is_empty() || rebuild {
        let full_only = altered.is_empty() && !rebuild;
        for module in ctx.bound_to(t.id) {
            remake.entry(module).or_default().insert((item, full_only));
        }
    }
    if columns_change || !dropped.is_empty() {
        let mode = Mode::when(!columns_change);
        // Views that are not schema bound keep their old column list.
        for (view, m) in &ctx.b.modules {
            if m.kind == DiffKind::View && !m.schema_bound && ctx.a.modules.contains_key(view) && ctx.b.edges.contains(&(m.id, t.id)) {
                out.step(mode, (REFRESH, 0), item, format!("EXEC sys.sp_refreshview {}", lit(&view.sql())));
            }
        }
    }

    for (text, old, column) in std::iter::once((&s.comment, t.comment.clone(), None)).chain(
        s.columns.iter().map(|c| (&c.comment, find(&t.columns, &c.name).map(|o| o.comment).unwrap_or_default(), Some(c.name.as_str()))),
    ) {
        if let Some(sql) = comment_sql(text, &old, name, column) {
            out.step(Mode::Both, (COMMENT, 0), item, sql);
        }
    }

    if rebuild {
        rebuild_table(ctx, out, item, name, s, t);
        return;
    }

    // Defaults of the columns, and of the ones that have to make way.
    for old in &t.columns {
        let Some(new) = find(&s.columns, &old.name) else { continue };
        let changed = new.default.as_ref().map(|d| &d.1) != old.default.as_ref().map(|d| &d.1);
        let blocked = altered.contains(&old.name) || old.default.as_ref().is_some_and(|d| uses_changed(&d.1));
        if !(changed || blocked) {
            continue;
        }
        if let Some((constraint, ..)) = &old.default {
            out.step(Mode::Both, (DROP_CONSTRAINT, 0), item, format!("ALTER TABLE {table} DROP CONSTRAINT {}", q(constraint)));
        }
        if let Some(sql) = new.add_default(name) {
            out.step(Mode::Both, (CONSTRAINT, 0), item, sql);
        }
    }

    // Removed columns, after what depends on them.
    for column in &dropped {
        let old = find(&t.columns, column).expect("dropped column");
        let loss = format!("drops column {}.{column} and its values", name.label());
        if let Some((constraint, ..)) = &old.default {
            out.step(Mode::Full, (DROP_CONSTRAINT, 0), item, format!("ALTER TABLE {table} DROP CONSTRAINT {}", q(constraint)));
        }
        out.lossy_step(Mode::Full, rank, item, format!("ALTER TABLE {table} DROP COLUMN {}", q(column)), Some(&loss));
    }

    // Computed columns are dropped first, so their sources can change.
    for c in &t.columns {
        if c.computed.is_some() && altered.contains(&c.name) {
            out.step(Mode::Both, (rank.0 - 1, rank.1), item, format!("ALTER TABLE {table} DROP COLUMN {}", q(&c.name)));
        }
    }
    for new in &s.columns {
        let Some(old) = find(&t.columns, &new.name) else {
            out.step(Mode::Both, rank, item, format!("ALTER TABLE {table} ADD {}", new.sql(true)));
            continue;
        };
        if !altered.contains(&old.name) {
            continue;
        }
        if old.computed.is_some() || new.computed.is_some() {
            let loss = old.computed.is_none().then(|| format!("replaces the values of {}.{} with computed ones", name.label(), old.name));
            if old.computed.is_none() {
                if let Some((constraint, ..)) = &old.default {
                    out.step(Mode::Both, (DROP_CONSTRAINT, 0), item, format!("ALTER TABLE {table} DROP CONSTRAINT {}", q(constraint)));
                }
                out.lossy_step(Mode::Both, rank, item, format!("ALTER TABLE {table} DROP COLUMN {}", q(&old.name)), loss.as_deref());
            }
            out.step(Mode::Both, rank, item, format!("ALTER TABLE {table} ADD {}", new.sql(true)));
            continue;
        }
        let collate = if new.collation.is_empty() && old.collation.is_empty() {
            String::new()
        } else if new.collation.is_empty() {
            " COLLATE DATABASE_DEFAULT".into()
        } else {
            format!(" COLLATE {}", new.collation)
        };
        let null = if new.nullable { "NULL" } else { "NOT NULL" };
        let loss = (!widens(&old.data_type, &new.data_type))
            .then(|| format!("converts {}.{} from {} to {}", name.label(), old.name, old.data_type, new.data_type));
        let sql = format!("ALTER TABLE {table} ALTER COLUMN {} {}{collate} {null}", q(&new.name), new.data_type);
        out.lossy_step(Mode::Both, rank, item, sql, loss.as_deref());
    }

    // Keys, indexes and checks.
    let mut key_dropped = false;
    for (x, y) in pairs(&s.constraints, &t.constraints) {
        let blocked_by = |columns: &BTreeSet<String>| y.is_some_and(|y| y.kind != 'f' && y.touches(columns));
        let blocked = blocked_by(&altered) || y.is_some_and(|y| y.kind == 'c' && uses_changed(&y.condition));
        // In the way of a column that goes away.
        let blocked_drop = !blocked && blocked_by(&dropped);
        let same = matches!((x, y), (Some(x), Some(y)) if x.cmp_text() == y.cmp_text());
        if same && !blocked && !blocked_drop {
            continue;
        }
        let drop_phase = |c: &Constraint| if c.kind == 'f' { DROP_FK } else { DROP_CONSTRAINT };
        // Non-clustered before the clustered index they point into.
        let drop_order = |c: &Constraint| u32::from(!c.def.contains("NONCLUSTERED"));
        match (x, y) {
            (Some(x), y) => {
                let mode = Mode::when(same && blocked_drop);
                if let Some(y) = y {
                    out.step(mode, (drop_phase(y), drop_order(y)), item, y.drop(name));
                    key_dropped |= mode == Mode::Both && (matches!(y.kind, 'p' | 'u') || y.def.starts_with("CREATE UNIQUE"));
                }
                for sql in x.add(name) {
                    out.step(mode, add_rank(x), item, sql);
                }
            }
            (None, Some(y)) => {
                out.step(Mode::Full, (drop_phase(y), drop_order(y)), item, y.drop(name));
                key_dropped |= matches!(y.kind, 'p' | 'u') || y.def.starts_with("CREATE UNIQUE");
                if blocked {
                    out.step(Mode::Safe, (drop_phase(y), drop_order(y)), item, y.drop(name));
                    for sql in y.add(name) {
                        out.step(Mode::Safe, add_rank(y), item, sql);
                    }
                }
            }
            (None, None) => {}
        }
    }

    // Foreign keys in the way, here and in the tables pointing here.
    if !altered.is_empty() || !dropped.is_empty() || key_dropped {
        for (from, x) in &ctx.b.tables {
            for fk in x.constraints.iter().filter(|c| c.kind == 'f') {
                let uses = |columns: &BTreeSet<String>| {
                    (from == name && fk.columns.iter().any(|c| columns.contains(c)))
                        || (fk.ref_table.as_ref() == Some(name) && fk.ref_columns.iter().any(|c| columns.contains(c)))
                };
                let both = uses(&altered) || (fk.ref_table.as_ref() == Some(name) && key_dropped);
                if !both && !uses(&dropped) {
                    continue;
                }
                out.step(Mode::when(!both), (DROP_FK, 0), item, fk.drop(from));
                let source = ctx.a.tables.get(from).and_then(|x| x.constraints.iter().find(|c| c.kind == 'f' && c.name == fk.name));
                let gone = from == name && fk.columns.iter().any(|c| dropped.contains(c));
                for sql in source.unwrap_or(fk).add(from) {
                    if both {
                        out.step(Mode::Safe, (FK, 0), item, &sql);
                    }
                    if source.is_some() || !gone {
                        out.step(Mode::Full, (FK, 0), item, &sql);
                    }
                }
            }
        }
    }
}

/// An identity property cannot be altered: copy the rows into a new table.
fn rebuild_table(ctx: &Ctx, out: &mut Builder, item: usize, name: &Name, s: &Table, t: &Table) {
    let rank = ctx.rank(OBJECTS, s.id);
    let temp = Name { schema: name.schema.clone(), name: format!("{}__sv_new", name.name) };
    for (from, x) in &ctx.b.tables {
        for fk in x.constraints.iter().filter(|c| c.kind == 'f' && (from == name || c.ref_table.as_ref() == Some(name))) {
            out.step(Mode::Both, (DROP_FK, 0), item, fk.drop(from));
            if from != name {
                let source = ctx.a.tables.get(from).and_then(|x| x.constraints.iter().find(|c| c.kind == 'f' && c.name == fk.name));
                for sql in source.unwrap_or(fk).add(from) {
                    out.step(Mode::Both, (FK, 0), item, sql);
                }
            }
        }
    }
    for (mode, keep) in [(Mode::Safe, true), (Mode::Full, false)] {
        let mut columns = s.columns.clone();
        let extra: Vec<&Column> = t.columns.iter().filter(|c| !s.columns.iter().any(|x| x.name.eq_ignore_ascii_case(&c.name))).collect();
        if keep {
            columns.extend(extra.iter().map(|c| (*c).clone()));
        }
        let copied: Vec<String> = columns
            .iter()
            .filter(|c| c.computed.is_none() && t.columns.iter().any(|o| o.computed.is_none() && o.name.eq_ignore_ascii_case(&c.name)))
            .map(|c| q(&c.name))
            .collect();
        // New columns have no default in the copy yet: fill it in here.
        let (mut into, mut from) = (copied.clone(), copied.clone());
        for c in columns.iter().filter(|c| !copied.contains(&q(&c.name))) {
            if let Some((_, default, _)) = &c.default {
                into.push(q(&c.name));
                from.push(default.clone());
            }
        }
        out.step(mode, rank, item, create_table_sql(&temp.sql(), &columns, false));
        let mut copy = format!("INSERT INTO {} ({}) SELECT {} FROM {}", temp.sql(), into.join(", "), from.join(", "), name.sql());
        if columns.iter().any(|c| c.identity.is_some() && copied.contains(&q(&c.name))) {
            copy = format!("SET IDENTITY_INSERT {0} ON; {copy}; SET IDENTITY_INSERT {0} OFF", temp.sql());
        }
        let loss = (!keep && !extra.is_empty()).then(|| format!("drops columns of {} that the source does not have", name.label()));
        out.lossy_step(mode, rank, item, copy, loss.as_deref());
        out.step(mode, rank, item, format!("DROP TABLE {}", name.sql()));
        out.step(mode, rank, item, format!("EXEC sys.sp_rename {}, {}", lit(&temp.sql()), lit(&name.name)));
        for c in &columns {
            if let Some(sql) = c.add_default(name) {
                out.step(mode, (CONSTRAINT, 0), item, sql);
            }
        }
        for (x, y) in pairs(&s.constraints, &t.constraints) {
            let Some(c) = x.or(if keep { y } else { None }) else { continue };
            for sql in c.add(name) {
                out.step(mode, add_rank(c), item, sql);
            }
        }
        for g in &t.grants {
            out.step(mode, (REFRESH, 0), item, g);
        }
    }
    // The rename keeps no descriptions.
    for (text, column) in std::iter::once((&s.comment, None)).chain(s.columns.iter().map(|c| (&c.comment, Some(c.name.as_str())))) {
        if let Some(sql) = comment_sql(text, "", name, column) {
            out.step(Mode::Both, (COMMENT, 0), item, sql);
        }
    }
    // Triggers went with the old table.
    for (trigger, m) in ctx.b.modules.iter().filter(|(_, m)| m.parent.as_ref() == Some(name)) {
        let source = ctx.a.modules.get(trigger);
        for sql in module_sql(trigger, source.unwrap_or(m), "CREATE OR ALTER") {
            out.step(Mode::Both, (TRIGGER, 0), item, sql);
        }
    }
}

fn modules(ctx: &Ctx, out: &mut Builder, opts: &SchemaCompareOptions, schema_items: &[(String, usize)], mut remake: Remake) {
    for name in names(&ctx.a.modules, &ctx.b.modules) {
        let (s, t) = (ctx.a.modules.get(name), ctx.b.modules.get(name));
        let kind = s.or(t).map_or(DiffKind::View, |m| m.kind);
        let text = |m: &Module| {
            let mut v = module_sql(name, m, "CREATE");
            v.extend(m.indexes.iter().flat_map(|i| i.add(name)));
            v.join("\nGO\n")
        };
        let item = out.item(kind, &name.label(), s.map(text), t.map(text));
        let index_parts = |m: Option<&Module>| {
            m.map(|m| m.indexes.iter().map(|i| Part::new(&i.name, i.cmp_text())).collect::<Vec<_>>()).unwrap_or_default()
        };
        children(&mut out.items[item].children, "Index", &index_parts(s), &index_parts(t));
        let phase = if kind == DiffKind::Trigger { TRIGGER } else { OBJECTS };
        match (s, t) {
            (Some(s), t) => {
                let changed = t.is_none_or(|t| {
                    module_cmp(name, s, opts) != module_cmp(name, t, opts) || s.disabled != t.disabled || s.type_code != t.type_code
                });
                if t.is_none() {
                    with_schema(out, schema_items, name, item);
                }
                if let Some(t) = t.filter(|_| changed) {
                    // Schema-bound objects would block the change.
                    for m in ctx.bound_to(t.id) {
                        remake.entry(m).or_default().insert((item, false));
                    }
                    if s.type_code != t.type_code {
                        out.step(Mode::Both, ctx.drop_rank(DROP_DEPENDENT, t.id), item, module_drop(name, t));
                    }
                }
                let rank = ctx.rank(phase, s.id);
                if changed {
                    for sql in module_sql(name, s, "CREATE OR ALTER") {
                        out.step(Mode::Both, rank, item, sql);
                    }
                    if t.is_some_and(|t| t.disabled && !s.disabled) {
                        if let Some(p) = &s.parent {
                            out.step(Mode::Both, rank, item, format!("ENABLE TRIGGER {} ON {}", name.sql(), p.sql()));
                        }
                    }
                }
                // Altering a view drops its indexes.
                let old = t.map(|t| t.indexes.as_slice()).unwrap_or_default();
                for (x, y) in pairs(&s.indexes, old) {
                    let same = matches!((x, y), (Some(x), Some(y)) if x.cmp_text() == y.cmp_text());
                    if let Some(x) = x.filter(|_| !same || changed) {
                        if let Some(y) = y.filter(|_| !changed) {
                            out.step(Mode::Both, (DROP_CONSTRAINT, 1), item, y.drop(name));
                        }
                        for sql in x.add(name) {
                            out.step(Mode::Both, add_rank(x), item, sql);
                        }
                    } else if let (None, Some(y)) = (x, y) {
                        out.step(Mode::Full, (DROP_CONSTRAINT, 1), item, y.drop(name));
                    }
                }
            }
            (None, Some(t)) => {
                let phase = match t.kind {
                    DiffKind::Trigger => DROP_TRIGGER,
                    DiffKind::View => DROP_DEPENDENT,
                    _ => DROP_MODULE,
                };
                out.step(Mode::Full, ctx.drop_rank(phase, t.id), item, module_drop(name, t));
            }
            (None, None) => {}
        }
    }

    for (name, owners) in &remake {
        let Some(t) = ctx.b.modules.get(name) else { continue };
        let source = ctx.a.modules.get(name);
        for &(o, full_only) in owners {
            out.step(Mode::when(full_only), ctx.drop_rank(DROP_DEPENDENT, t.id), o, module_drop(name, t));
            let (module, mode, rank) = match source {
                Some(s) => (s, Mode::when(full_only), ctx.rank(OBJECTS, s.id)),
                None if full_only => continue,
                None => (t, Mode::Safe, (OBJECTS, u32::MAX)),
            };
            for sql in module_sql(name, module, "CREATE OR ALTER") {
                out.step(mode, rank, o, sql);
            }
            for i in &module.indexes {
                for sql in i.add(name) {
                    out.step(mode, add_rank(i), o, sql);
                }
            }
            for g in &t.grants {
                out.step(mode, (REFRESH, 0), o, g);
            }
        }
    }
}

/// Run the steps in one transaction, each as its own batch. Everything the
/// script holds (tables, keys, indexes, modules, types, synonyms, permissions)
/// can be rolled back.
pub(super) async fn apply(target: &Session, before: &[String], steps: &[&Step], cancel: &CancelToken) -> Result<ApplyReport> {
    let Backend::SqlServer(session) = &target.backend else {
        return Err(Error::invalid("Not a SQL Server connection"));
    };
    let mut conn = session.dedicated(0).await?;
    for s in before {
        conn.exec(s).await?;
    }
    let mut report = ApplyReport::default();
    for step in steps {
        if cancel.is_cancelled() {
            report.cancelled = true;
            break;
        }
        match conn.exec(&step.sql).await {
            Ok(()) => report.statements_executed += 1,
            // The server rolls back what a lost session began.
            Err(e) if e.is_connection_lost() => return Err(e),
            Err(e) => {
                report.failures.push(ApplyFailure { item: step.owners[0], sql: step.sql.clone(), error: e.to_string() });
                break;
            }
        }
    }
    report.rolled_back = report.cancelled || !report.failures.is_empty();
    if report.rolled_back {
        // XACT_ABORT may have done it already.
        conn.exec("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION").await?;
    } else if let Err(e) = conn.exec("COMMIT TRANSACTION").await {
        report.failures.push(ApplyFailure { item: 0, sql: "COMMIT TRANSACTION".into(), error: e.to_string() });
        report.rolled_back = true;
    }
    Ok(report)
}
