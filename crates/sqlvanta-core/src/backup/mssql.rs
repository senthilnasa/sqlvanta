//! SQL dump of SQL Server databases, written from the catalog views, as `GO`
//! batches.
//!
//! Values are converted to text or binary by the server, so that they do not
//! depend on what the driver can decode. Order: schemas, types, sequences,
//! synonyms, tables (with the functions they need), rows, keys and indexes,
//! views and programs, foreign keys, triggers.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use futures_util::TryStreamExt;
use tiberius::{ColumnData, QueryItem};

use super::shared::{dependency_order, Dump, Inserts};
use super::{wanted, DumpPhase};
use crate::db::meta::ObjectKind;
use crate::db::Cell;
use crate::engine::mssql::{format_type, map_err, MsConn};
use crate::engine::{Connection, Dialect, Session};
use crate::{Error, Result};

pub(super) const HEADER: &str = "SET NOCOUNT ON;\n\
    SET ANSI_NULLS, ANSI_PADDING, ANSI_WARNINGS, ARITHABORT, CONCAT_NULL_YIELDS_NULL, QUOTED_IDENTIFIER ON;\n\
    SET NUMERIC_ROUNDABORT OFF;\nGO\n\n";

/// Marks a batch that is left out when restoring into another database.
pub(super) const DATABASE_MARK: &str = "-- sqlvanta:database";

pub(super) fn quote(name: &str) -> String {
    Dialect::SqlServer.quote_ident(name)
}

pub(super) fn nliteral(value: &str) -> String {
    format!("N'{}'", value.replace('\'', "''"))
}

/// A string constant for data. A backslash at the end of a line would join the
/// lines, so such a value is written in pieces.
fn data_literal(value: &str) -> String {
    let plain = nliteral(value);
    if !value.contains("\\\n") && !value.contains("\\\r\n") {
        return plain;
    }
    let pieces = plain.replace("\\\r\n", "\\' + N'\r\n").replace("\\\n", "\\' + N'\n");
    format!("CAST(N'' AS nvarchar(max)) + {pieces}")
}

/// Name of an object in the API: plain for `dbo`, else `schema.name`.
fn display(schema: &str, name: &str) -> String {
    if schema.eq_ignore_ascii_case("dbo") && !name.contains('.') {
        name.to_string()
    } else {
        format!("{schema}.{name}")
    }
}

fn full(schema: &str, name: &str) -> String {
    format!("{}.{}", quote(schema), quote(name))
}

// Readers for the cells of a catalog row.
fn s(r: &[Cell], i: usize) -> String {
    r.get(i).and_then(Cell::as_text).unwrap_or_default()
}
fn opt(r: &[Cell], i: usize) -> Option<String> {
    r.get(i).and_then(Cell::as_text).filter(|v| !v.is_empty())
}
fn n(r: &[Cell], i: usize) -> i64 {
    s(r, i).trim().parse().unwrap_or(0)
}
fn b(r: &[Cell], i: usize) -> bool {
    n(r, i) != 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Table,
    View,
    Function,
    Procedure,
}

impl Kind {
    fn keyword(self) -> &'static str {
        match self {
            Kind::Table => "TABLE",
            Kind::View => "VIEW",
            Kind::Function => "FUNCTION",
            Kind::Procedure => "PROCEDURE",
        }
    }
    fn object_kind(self) -> ObjectKind {
        match self {
            Kind::Table => ObjectKind::Table,
            Kind::View => ObjectKind::View,
            Kind::Function => ObjectKind::Function,
            Kind::Procedure => ObjectKind::Procedure,
        }
    }
}

struct Node {
    kind: Kind,
    id: i64,
    schema: String,
    name: String,
    /// `CREATE TABLE`, or the stored definition of a program.
    create: String,
    ansi_nulls: bool,
    quoted_identifier: bool,
}

/// How a column is read and written.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    /// Written as it comes.
    Number,
    Text,
    Binary,
    /// A CLR type, made from its binary form.
    Clr(String),
    Variant,
}

struct Column {
    table: i64,
    name: String,
    /// The expression that reads it.
    select: Vec<String>,
    value: Value,
    identity: bool,
}

struct Trigger {
    table: i64,
    schema: String,
    name: String,
    definition: String,
    disabled: bool,
    ansi_nulls: bool,
    quoted_identifier: bool,
}

#[derive(Default)]
struct Catalog {
    schemas: Vec<(String, String)>,
    /// `(schema, name, create)` of alias and table types.
    types: Vec<(String, String, String, bool)>,
    /// `(schema, name, create, value statement, object id)`.
    sequences: Vec<(String, String, String, String, i64)>,
    /// `(schema, name, create)`.
    synonyms: Vec<(String, String, String)>,
    nodes: Vec<Node>,
    columns: Vec<Column>,
    /// Identity values: `(table, last, increment)`.
    identities: HashMap<i64, (i128, i128)>,
    /// Keys, checks and indexes of an object.
    after_rows: Vec<(i64, String)>,
    /// `(table, referenced table, drop, create, disable)`.
    foreign_keys: Vec<(i64, i64, String, String, Option<String>)>,
    triggers: Vec<Trigger>,
    /// Extended properties of an object (0: of a schema).
    properties: Vec<(i64, String)>,
    /// `(item object, needed object)`.
    edges: Vec<(i64, i64)>,
    /// Types used by each table.
    table_types: Vec<(i64, String)>,
}

pub(super) async fn dump(session: &Session, dump: &mut Dump<'_, '_>) -> Result<()> {
    let Connection::SqlServer(mut c) = session.conn().await? else {
        return Err(Error::invalid("Not a SQL Server connection"));
    };
    let opts = dump.opts;
    for db in &opts.databases {
        dump.check()?;
        if super::is_system_database_for(crate::profile::EngineKind::SqlServer, db) {
            return Err(Error::invalid(format!("The system database '{db}' cannot be dumped")));
        }
        let info = c
            .rows(&format!(
                "SELECT COALESCE(collation_name, N''), snapshot_isolation_state FROM sys.databases WHERE name = {}",
                nliteral(db)
            ))
            .await?;
        let Some(info) = info.first() else {
            return Err(Error::invalid(format!("Database '{db}' does not exist")));
        };
        let (collation, snapshot) = (s(info, 0), n(info, 1) == 1);
        c.batch(&format!("USE {}", quote(db))).await?;
        let transaction = opts.single_transaction && snapshot;
        if transaction {
            c.batch("SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRANSACTION").await?;
        } else if opts.single_transaction {
            dump.warn(format!(
                "Snapshot isolation is off for database {db}, so rows are read without one consistent snapshot \
                 (ALTER DATABASE {} SET ALLOW_SNAPSHOT_ISOLATION ON turns it on)",
                quote(db)
            ));
        }
        dump.database = db.clone();
        dump.stats.databases += 1;
        let result = match read_catalog(&mut c, dump).await {
            Ok(cat) => write(&mut c, &cat, db, &collation, dump).await,
            Err(e) => Err(e),
        };
        if transaction {
            let _ = c.batch("IF @@TRANCOUNT > 0 COMMIT; SET TRANSACTION ISOLATION LEVEL READ COMMITTED").await;
        }
        result?;
    }
    Ok(())
}

/// The expressions that read a column of the system type `base`.
fn value_of(column: &str, base: &str, type_name: &str, clr: bool) -> (Vec<String>, Value) {
    let c = quote(column);
    let text = |e: String| (vec![e], Value::Text);
    let number = |e: String| (vec![e], Value::Number);
    if clr {
        return (vec![format!("CAST({c} AS varbinary(max))")], Value::Clr(type_name.to_string()));
    }
    match base {
        "binary" | "varbinary" | "image" => (vec![format!("CAST({c} AS varbinary(max))")], Value::Binary),
        "float" | "real" => number(format!("CONVERT(nvarchar(50), {c}, 3)")),
        "money" | "smallmoney" => number(format!("CONVERT(nvarchar(50), {c}, 2)")),
        "bigint" | "int" | "smallint" | "tinyint" | "bit" | "decimal" | "numeric" => number(format!("CAST({c} AS nvarchar(50))")),
        "datetime" | "smalldatetime" | "datetime2" | "datetimeoffset" => text(format!("CONVERT(nvarchar(50), {c}, 126)")),
        "date" => text(format!("CONVERT(nvarchar(50), {c}, 23)")),
        "sql_variant" => {
            let base = format!("CAST(SQL_VARIANT_PROPERTY({c}, 'BaseType') AS nvarchar(128))");
            let size = |p: &str| format!("CAST(SQL_VARIANT_PROPERTY({c}, '{p}') AS nvarchar(20))");
            let value = format!(
                "CASE WHEN {base} IN (N'binary', N'varbinary') THEN CONVERT(nvarchar(max), CAST({c} AS varbinary(8000)), 1) \
                 WHEN {base} IN (N'float', N'real') THEN CONVERT(nvarchar(50), CAST({c} AS float), 3) \
                 WHEN {base} IN (N'money', N'smallmoney') THEN CONVERT(nvarchar(50), CAST({c} AS money), 2) \
                 WHEN {base} = N'datetimeoffset' THEN CONVERT(nvarchar(50), CAST({c} AS datetimeoffset), 126) \
                 WHEN {base} IN (N'datetime', N'smalldatetime') THEN CONVERT(nvarchar(50), CAST({c} AS datetime), 126) \
                 WHEN {base} = N'datetime2' THEN CONVERT(nvarchar(50), CAST({c} AS datetime2), 126) \
                 WHEN {base} = N'date' THEN CONVERT(nvarchar(50), CAST({c} AS date), 23) \
                 ELSE CAST({c} AS nvarchar(max)) END"
            );
            (vec![value, base, size("Precision"), size("Scale"), size("MaxLength")], Value::Variant)
        }
        "time" | "uniqueidentifier" => text(format!("CAST({c} AS nvarchar(50))")),
        _ => text(format!("CAST({c} AS nvarchar(max))")),
    }
}

async fn read_catalog(c: &mut MsConn, dump: &mut Dump<'_, '_>) -> Result<Catalog> {
    let mut cat = Catalog::default();

    for r in c
        .rows("SELECT name, USER_NAME(principal_id) FROM sys.schemas WHERE schema_id BETWEEN 5 AND 16383 ORDER BY name")
        .await?
    {
        cat.schemas.push((s(&r, 0), s(&r, 1)));
    }

    // ---- types
    for r in c
        .rows(
            "SELECT sc.name, t.name, b.name, t.max_length, t.precision, t.scale, t.is_nullable, t.is_assembly_type \
             FROM sys.types t JOIN sys.schemas sc ON sc.schema_id = t.schema_id \
             LEFT JOIN sys.types b ON b.user_type_id = t.system_type_id \
             WHERE t.is_user_defined = 1 AND t.is_table_type = 0 ORDER BY sc.name, t.name",
        )
        .await?
    {
        let (schema, name) = (s(&r, 0), s(&r, 1));
        if b(&r, 7) {
            dump.skip(format!("CLR type {schema}.{name}"))?;
            continue;
        }
        let base = format_type(&s(&r, 2), n(&r, 3), n(&r, 4), n(&r, 5));
        let null = if b(&r, 6) { "NULL" } else { "NOT NULL" };
        let create = format!("CREATE TYPE {} FROM {base} {null}", full(&schema, &name));
        cat.types.push((schema, name, create, false));
    }
    let table_type_columns = c
        .rows(
            "SELECT tt.user_type_id, sc.name, tt.name, col.name, ts.name, t.name, t.is_user_defined, col.max_length, col.precision, \
             col.scale, col.is_nullable, col.is_identity, \
             (SELECT COUNT(*) FROM sys.index_columns ic JOIN sys.indexes i ON i.object_id = ic.object_id AND i.index_id = ic.index_id \
              WHERE i.is_primary_key = 1 AND ic.object_id = col.object_id AND ic.column_id = col.column_id) \
             FROM sys.table_types tt JOIN sys.schemas sc ON sc.schema_id = tt.schema_id \
             JOIN sys.columns col ON col.object_id = tt.type_table_object_id \
             JOIN sys.types t ON t.user_type_id = col.user_type_id JOIN sys.schemas ts ON ts.schema_id = t.schema_id \
             ORDER BY sc.name, tt.name, col.column_id",
        )
        .await?;
    let mut table_types: BTreeMap<(String, String), (Vec<String>, Vec<String>)> = BTreeMap::new();
    for r in &table_type_columns {
        let ty =
            if b(r, 6) { full(&s(r, 4), &s(r, 5)) } else { format_type(&s(r, 5), n(r, 7), n(r, 8), n(r, 9)) };
        let entry = table_types.entry((s(r, 1), s(r, 2))).or_default();
        let identity = if b(r, 11) { " IDENTITY(1,1)" } else { "" };
        let null = if b(r, 10) { "NULL" } else { "NOT NULL" };
        entry.0.push(format!("    {} {ty}{identity} {null}", quote(&s(r, 3))));
        if b(r, 12) {
            entry.1.push(quote(&s(r, 3)));
        }
    }
    for ((schema, name), (mut lines, key)) in table_types {
        if !key.is_empty() {
            lines.push(format!("    PRIMARY KEY ({})", key.join(", ")));
        }
        let create = format!("CREATE TYPE {} AS TABLE (\n{}\n)", full(&schema, &name), lines.join(",\n"));
        cat.types.push((schema, name, create, true));
    }

    // ---- sequences and synonyms
    for r in c
        .rows(
            "SELECT sc.name, q.name, TYPE_NAME(q.system_type_id), q.precision, CAST(q.start_value AS nvarchar(50)), \
             CAST(q.increment AS nvarchar(50)), CAST(q.minimum_value AS nvarchar(50)), CAST(q.maximum_value AS nvarchar(50)), \
             q.is_cycling, q.is_cached, q.cache_size, CAST(q.current_value AS nvarchar(50)), \
             CAST(q.last_used_value AS nvarchar(50)), q.object_id \
             FROM sys.sequences q JOIN sys.schemas sc ON sc.schema_id = q.schema_id ORDER BY sc.name, q.name",
        )
        .await?
    {
        let (schema, name) = (s(&r, 0), s(&r, 1));
        let ty = match s(&r, 2).as_str() {
            t @ ("decimal" | "numeric") => format!("{t}({},0)", s(&r, 3)),
            t => t.to_string(),
        };
        let cache = match (b(&r, 9), opt(&r, 10)) {
            (false, _) => " NO CACHE".to_string(),
            (true, Some(size)) => format!(" CACHE {size}"),
            (true, None) => " CACHE".to_string(),
        };
        let create = format!(
            "CREATE SEQUENCE {} AS {ty} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} {}{cache}",
            full(&schema, &name),
            s(&r, 4),
            s(&r, 5),
            s(&r, 6),
            s(&r, 7),
            if b(&r, 8) { "CYCLE" } else { "NO CYCLE" }
        );
        // Restart at the current value and, if it was used, take it again.
        let restart = format!("ALTER SEQUENCE {} RESTART WITH {}", full(&schema, &name), s(&r, 11));
        let value = match opt(&r, 12) {
            Some(_) => format!("{restart};\nDECLARE @used sql_variant = NEXT VALUE FOR {}", full(&schema, &name)),
            None if s(&r, 11) != s(&r, 4) => restart,
            None => String::new(),
        };
        cat.sequences.push((schema, name, create, value, n(&r, 13)));
    }
    for r in c
        .rows(
            "SELECT sc.name, y.name, y.base_object_name FROM sys.synonyms y JOIN sys.schemas sc ON sc.schema_id = y.schema_id \
             ORDER BY sc.name, y.name",
        )
        .await?
    {
        let (schema, name) = (s(&r, 0), s(&r, 1));
        let create = format!("CREATE SYNONYM {} FOR {}", full(&schema, &name), s(&r, 2));
        cat.synonyms.push((schema, name, create));
    }

    // ---- tables
    let columns = c
        .rows(
            "SELECT col.object_id, col.name, ts.name, t.name, t.is_user_defined, t.is_assembly_type, bt.name, col.max_length, \
             col.precision, col.scale, col.collation_name, col.is_nullable, col.is_identity, \
             CAST(ic.seed_value AS nvarchar(50)), CAST(ic.increment_value AS nvarchar(50)), CAST(ic.last_value AS nvarchar(50)), \
             cc.definition, cc.is_persisted, dc.name, dc.definition, col.is_rowguidcol, col.is_sparse, col.generated_always_type, \
             col.xml_collection_id \
             FROM sys.columns col JOIN sys.tables tb ON tb.object_id = col.object_id AND tb.is_ms_shipped = 0 \
             JOIN sys.types t ON t.user_type_id = col.user_type_id JOIN sys.schemas ts ON ts.schema_id = t.schema_id \
             LEFT JOIN sys.types bt ON bt.user_type_id = col.system_type_id \
             LEFT JOIN sys.identity_columns ic ON ic.object_id = col.object_id AND ic.column_id = col.column_id \
             LEFT JOIN sys.computed_columns cc ON cc.object_id = col.object_id AND cc.column_id = col.column_id \
             LEFT JOIN sys.default_constraints dc ON dc.object_id = col.default_object_id \
             ORDER BY col.object_id, col.column_id",
        )
        .await?;
    let mut definitions: HashMap<i64, Vec<String>> = HashMap::new();
    for r in &columns {
        let table = n(r, 0);
        let name = s(r, 1);
        let (type_schema, type_name, user, clr) = (s(r, 2), s(r, 3), b(r, 4), b(r, 5));
        let base = opt(r, 6).unwrap_or_else(|| type_name.clone());
        let declared = if user { full(&type_schema, &type_name) } else { format_type(&type_name, n(r, 7), n(r, 8), n(r, 9)) };
        if user {
            cat.table_types.push((table, format!("{type_schema}.{type_name}")));
        }
        let computed = opt(r, 16);
        let mut line = format!("    {} ", quote(&name));
        if let Some(expr) = &computed {
            line.push_str(&format!("AS {expr}"));
            if b(r, 17) {
                line.push_str(" PERSISTED");
                if !b(r, 11) {
                    line.push_str(" NOT NULL");
                }
            }
        } else {
            line.push_str(&declared);
            if let Some(collation) = opt(r, 10).filter(|_| !user) {
                line.push_str(&format!(" COLLATE {collation}"));
            }
            if b(r, 21) {
                line.push_str(" SPARSE");
            }
            if b(r, 12) {
                let (seed, step) = (s(r, 13), s(r, 14));
                line.push_str(&format!(" IDENTITY({seed},{step})"));
                if let Some(last) = opt(r, 15) {
                    cat.identities.insert(table, (last.parse().unwrap_or(0), step.parse().unwrap_or(1)));
                }
            }
            line.push_str(if b(r, 11) { " NULL" } else { " NOT NULL" });
            if b(r, 20) {
                line.push_str(" ROWGUIDCOL");
            }
            if let (Some(constraint), Some(default)) = (opt(r, 18), opt(r, 19)) {
                line.push_str(&format!(" CONSTRAINT {} DEFAULT {default}", quote(&constraint)));
            }
        }
        definitions.entry(table).or_default().push(line);
        if n(r, 23) != 0 {
            dump.warn("XML schema collections are not dumped: typed xml columns become plain xml");
        }
        // Computed and row version columns get their values from the server.
        if computed.is_none() && base != "timestamp" {
            let (select, value) = value_of(&name, &base, &declared, clr);
            cat.columns.push(Column { table, name, select, value, identity: b(r, 12) });
        }
    }
    for r in c
        .rows(
            "SELECT t.object_id, sc.name, t.name, t.temporal_type, t.is_memory_optimized FROM sys.tables t \
             JOIN sys.schemas sc ON sc.schema_id = t.schema_id WHERE t.is_ms_shipped = 0 ORDER BY sc.name, t.name",
        )
        .await?
    {
        let (id, schema, name) = (n(&r, 0), s(&r, 1), s(&r, 2));
        if n(&r, 3) != 0 {
            dump.warn(format!("{schema}.{name} is part of a temporal table: both are written as plain tables, without versioning"));
        }
        if b(&r, 4) {
            dump.warn(format!("{schema}.{name} is memory optimized: it is written as a normal table"));
        }
        let lines = definitions.remove(&id).unwrap_or_default();
        cat.nodes.push(Node {
            kind: Kind::Table,
            id,
            create: format!("CREATE TABLE {} (\n{}\n)", full(&schema, &name), lines.join(",\n")),
            schema,
            name,
            ansi_nulls: true,
            quoted_identifier: true,
        });
    }

    // ---- views, programs, triggers
    for r in c
        .rows(
            "SELECT o.object_id, sc.name, o.name, RTRIM(o.type), m.definition, m.uses_ansi_nulls, m.uses_quoted_identifier, \
             o.parent_object_id, tr.is_disabled \
             FROM sys.objects o JOIN sys.schemas sc ON sc.schema_id = o.schema_id \
             LEFT JOIN sys.sql_modules m ON m.object_id = o.object_id LEFT JOIN sys.triggers tr ON tr.object_id = o.object_id \
             WHERE o.is_ms_shipped = 0 AND o.type IN ('V', 'P', 'FN', 'IF', 'TF', 'TR', 'PC', 'FS', 'FT', 'TA', 'AF') \
             ORDER BY sc.name, o.name",
        )
        .await?
    {
        let (id, schema, name, kind) = (n(&r, 0), s(&r, 1), s(&r, 2), s(&r, 3));
        let Some(definition) = opt(&r, 4) else {
            let why = if matches!(kind.as_str(), "PC" | "FS" | "FT" | "TA" | "AF") { "CLR object" } else { "encrypted object" };
            dump.skip(format!("{why} {schema}.{name}"))?;
            continue;
        };
        let definition = definition.trim().to_string();
        let (ansi_nulls, quoted_identifier) = (b(&r, 5), b(&r, 6));
        if kind == "TR" {
            cat.triggers.push(Trigger {
                table: n(&r, 7),
                schema,
                name,
                definition,
                disabled: b(&r, 8),
                ansi_nulls,
                quoted_identifier,
            });
            continue;
        }
        let kind = match kind.as_str() {
            "V" => Kind::View,
            "P" => Kind::Procedure,
            _ => Kind::Function,
        };
        cat.nodes.push(Node { kind, id, schema, name, create: definition, ansi_nulls, quoted_identifier });
    }
    if !c.rows("SELECT 1 FROM sys.triggers WHERE parent_class = 0 AND is_ms_shipped = 0").await?.is_empty() {
        dump.warn("Database (DDL) triggers are not dumped");
    }

    // ---- keys and indexes
    let index_columns = c
        .rows(
            "SELECT ic.object_id, ic.index_id, col.name, ic.key_ordinal, ic.is_descending_key, ic.is_included_column \
             FROM sys.index_columns ic JOIN sys.columns col ON col.object_id = ic.object_id AND col.column_id = ic.column_id \
             JOIN sys.objects o ON o.object_id = ic.object_id AND o.is_ms_shipped = 0 \
             ORDER BY ic.object_id, ic.index_id, ic.key_ordinal, ic.index_column_id",
        )
        .await?;
    for r in c
        .rows(
            "SELECT i.object_id, i.index_id, i.name, i.type, i.is_unique, i.is_primary_key, i.is_unique_constraint, \
             i.filter_definition, i.is_disabled, i.fill_factor, i.ignore_dup_key, i.is_padded, sc.name, o.name \
             FROM sys.indexes i JOIN sys.objects o ON o.object_id = i.object_id AND o.is_ms_shipped = 0 AND o.type IN ('U', 'V') \
             JOIN sys.schemas sc ON sc.schema_id = o.schema_id WHERE i.type > 0 AND i.is_hypothetical = 0 \
             ORDER BY i.object_id, CASE WHEN i.type IN (1, 5) THEN 0 ELSE 1 END, i.name",
        )
        .await?
    {
        let (object, index, name, kind) = (n(&r, 0), n(&r, 1), s(&r, 2), n(&r, 3));
        let table = full(&s(&r, 12), &s(&r, 13));
        if !matches!(kind, 1 | 2 | 5 | 6) {
            dump.skip(format!("XML, spatial or hash index {name} on {table}"))?;
            continue;
        }
        let mine = || index_columns.iter().filter(move |x| n(x, 0) == object && n(x, 1) == index);
        let keys = mine()
            .filter(|x| n(x, 3) > 0)
            .map(|x| format!("{}{}", quote(&s(x, 2)), if b(x, 4) { " DESC" } else { "" }))
            .collect::<Vec<_>>()
            .join(", ");
        let included = mine().filter(|x| b(x, 5)).map(|x| quote(&s(x, 2))).collect::<Vec<_>>().join(", ");
        let shape = if matches!(kind, 1 | 5) { "CLUSTERED" } else { "NONCLUSTERED" };
        let mut with = Vec::new();
        let fill = n(&r, 9);
        if fill > 0 && fill < 100 {
            with.push(format!("FILLFACTOR = {fill}"));
        }
        if b(&r, 10) {
            with.push("IGNORE_DUP_KEY = ON".to_string());
        }
        if b(&r, 11) {
            with.push("PAD_INDEX = ON".to_string());
        }
        let with = if with.is_empty() { String::new() } else { format!(" WITH ({})", with.join(", ")) };
        let mut sql = if b(&r, 5) || b(&r, 6) {
            let what = if b(&r, 5) { "PRIMARY KEY" } else { "UNIQUE" };
            format!("ALTER TABLE {table} ADD CONSTRAINT {} {what} {shape} ({keys}){with}", quote(&name))
        } else if kind == 5 {
            format!("CREATE CLUSTERED COLUMNSTORE INDEX {} ON {table}", quote(&name))
        } else {
            let unique = if b(&r, 4) { "UNIQUE " } else { "" };
            let what = if kind == 6 { "COLUMNSTORE " } else { "" };
            let mut sql = format!("CREATE {unique}{shape} {what}INDEX {} ON {table}", quote(&name));
            if kind == 6 {
                sql.push_str(&format!(" ({included})"));
            } else {
                sql.push_str(&format!(" ({keys})"));
                if !included.is_empty() {
                    sql.push_str(&format!(" INCLUDE ({included})"));
                }
            }
            if let Some(filter) = opt(&r, 7) {
                sql.push_str(&format!(" WHERE {filter}"));
            }
            sql + &with
        };
        if b(&r, 8) {
            sql.push_str(&format!(";\nALTER INDEX {} ON {table} DISABLE", quote(&name)));
        }
        cat.after_rows.push((object, sql));
    }
    for r in c
        .rows(
            "SELECT k.parent_object_id, sc.name, t.name, k.name, k.definition, k.is_disabled, k.is_not_trusted \
             FROM sys.check_constraints k JOIN sys.tables t ON t.object_id = k.parent_object_id \
             JOIN sys.schemas sc ON sc.schema_id = t.schema_id ORDER BY sc.name, t.name, k.name",
        )
        .await?
    {
        let (table, constraint) = (full(&s(&r, 1), &s(&r, 2)), quote(&s(&r, 3)));
        let check = if b(&r, 6) { "NOCHECK" } else { "CHECK" };
        let mut sql = format!("ALTER TABLE {table} WITH {check} ADD CONSTRAINT {constraint} CHECK {}", s(&r, 4));
        if b(&r, 5) {
            sql.push_str(&format!(";\nALTER TABLE {table} NOCHECK CONSTRAINT {constraint}"));
        }
        cat.after_rows.push((n(&r, 0), sql));
    }
    let keys = c
        .rows(
            "SELECT f.object_id, f.parent_object_id, f.referenced_object_id, f.name, sc.name, t.name, rs.name, rt.name, \
             pc.name, rc.name, f.delete_referential_action_desc, f.update_referential_action_desc, f.is_disabled, f.is_not_trusted \
             FROM sys.foreign_keys f JOIN sys.foreign_key_columns k ON k.constraint_object_id = f.object_id \
             JOIN sys.tables t ON t.object_id = f.parent_object_id JOIN sys.schemas sc ON sc.schema_id = t.schema_id \
             JOIN sys.tables rt ON rt.object_id = f.referenced_object_id JOIN sys.schemas rs ON rs.schema_id = rt.schema_id \
             JOIN sys.columns pc ON pc.object_id = k.parent_object_id AND pc.column_id = k.parent_column_id \
             JOIN sys.columns rc ON rc.object_id = k.referenced_object_id AND rc.column_id = k.referenced_column_id \
             ORDER BY sc.name, t.name, f.name, k.constraint_column_id",
        )
        .await?;
    let mut i = 0;
    while i < keys.len() {
        let r = &keys[i];
        let rows: Vec<_> = keys[i..].iter().take_while(|x| n(x, 0) == n(r, 0)).collect();
        i += rows.len();
        let table = full(&s(r, 4), &s(r, 5));
        let name = s(r, 3);
        let columns = |at: usize| rows.iter().map(|x| quote(&s(x, at))).collect::<Vec<_>>().join(", ");
        let check = if b(r, 13) { "NOCHECK" } else { "CHECK" };
        let mut sql = format!(
            "ALTER TABLE {table} WITH {check} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
            quote(&name),
            columns(8),
            full(&s(r, 6), &s(r, 7)),
            columns(9)
        );
        for (at, when) in [(10, "DELETE"), (11, "UPDATE")] {
            let action = s(r, at).replace('_', " ");
            if action != "NO ACTION" {
                sql.push_str(&format!(" ON {when} {action}"));
            }
        }
        let disable = b(r, 12).then(|| format!("ALTER TABLE {table} NOCHECK CONSTRAINT {}", quote(&name)));
        let drop = format!(
            "IF OBJECT_ID({}, N'F') IS NOT NULL ALTER TABLE {table} DROP CONSTRAINT {}",
            nliteral(&full(&s(r, 4), &name)),
            quote(&name)
        );
        // The first statement drops the key before a restore over it.
        cat.foreign_keys.push((n(r, 1), n(r, 2), drop, sql, disable));
    }

    // ---- comments and other extended properties
    for r in c
        .rows(
            "SELECT p.major_id, p.name, CAST(p.value AS nvarchar(4000)), sc.name, o.name, RTRIM(o.type), col.name \
             FROM sys.extended_properties p JOIN sys.objects o ON o.object_id = p.major_id AND o.is_ms_shipped = 0 \
             JOIN sys.schemas sc ON sc.schema_id = o.schema_id \
             LEFT JOIN sys.columns col ON col.object_id = p.major_id AND col.column_id = p.minor_id \
             WHERE p.class = 1 AND p.name <> N'microsoft_database_tools_support' ORDER BY sc.name, o.name, p.minor_id, p.name",
        )
        .await?
    {
        let level1 = match s(&r, 5).as_str() {
            "U" => "TABLE",
            "V" => "VIEW",
            "P" => "PROCEDURE",
            "FN" | "IF" | "TF" => "FUNCTION",
            _ => continue,
        };
        let mut sql = format!(
            "EXEC sys.sp_addextendedproperty @name = {}, @value = {}, @level0type = N'SCHEMA', @level0name = {}, \
             @level1type = N'{level1}', @level1name = {}",
            nliteral(&s(&r, 1)),
            nliteral(&s(&r, 2)),
            nliteral(&s(&r, 3)),
            nliteral(&s(&r, 4))
        );
        if let Some(column) = opt(&r, 6) {
            sql.push_str(&format!(", @level2type = N'COLUMN', @level2name = {}", nliteral(&column)));
        }
        cat.properties.push((n(&r, 0), sql));
    }

    // ---- what needs what
    for r in c
        .rows(
            "SELECT DISTINCT CASE WHEN o.type = 'D' THEN o.parent_object_id ELSE d.referencing_id END, d.referenced_id \
             FROM sys.sql_expression_dependencies d JOIN sys.objects o ON o.object_id = d.referencing_id \
             WHERE d.referenced_id IS NOT NULL AND d.referenced_class = 1 AND o.type <> 'C'",
        )
        .await?
    {
        cat.edges.push((n(&r, 0), n(&r, 1)));
    }
    Ok(cat)
}

/// `statement;` and `GO`.
fn batch(dump: &mut Dump<'_, '_>, sql: &str) -> Result<()> {
    dump.w(sql)?;
    dump.w("\nGO\n")
}

fn file(dump: &mut Dump<'_, '_>, db: &str, name: &str) -> Result<()> {
    dump.file(name, &format!("{DATABASE_MARK}\nUSE {};\nGO\n", quote(db)))
}

/// A view, routine or trigger, under the settings it was created with.
fn module(dump: &mut Dump<'_, '_>, definition: &str, ansi_nulls: bool, quoted: bool) -> Result<()> {
    let on = |b: bool| if b { "ON" } else { "OFF" };
    batch(dump, &format!("SET ANSI_NULLS {};\nSET QUOTED_IDENTIFIER {};", on(ansi_nulls), on(quoted)))?;
    batch(dump, definition)?;
    if !ansi_nulls || !quoted {
        batch(dump, "SET ANSI_NULLS ON;\nSET QUOTED_IDENTIFIER ON;")?;
    }
    Ok(())
}

async fn write(c: &mut MsConn, cat: &Catalog, db: &str, collation: &str, dump: &mut Dump<'_, '_>) -> Result<()> {
    let opts = dump.opts;
    let index: HashMap<i64, usize> = cat.nodes.iter().enumerate().map(|(i, x)| (x.id, i)).collect();
    let edges: Vec<(usize, usize)> = cat.edges.iter().filter_map(|(a, b)| Some((*index.get(a)?, *index.get(b)?))).collect();

    // ---- what is chosen
    if let Some(list) = &opts.tables {
        let found = |t: &String| {
            cat.nodes.iter().any(|x| matches!(x.kind, Kind::Table | Kind::View) && display(&x.schema, &x.name) == *t)
        };
        if let Some(t) = list.iter().find(|t| !found(t)) {
            return Err(Error::invalid(format!("Table '{t}' does not exist in '{db}'")));
        }
    }
    let allowed = |x: &Node| match x.kind {
        Kind::Table => true,
        Kind::View => opts.views,
        Kind::Function | Kind::Procedure => opts.routines,
    };
    let mut on: Vec<bool> = cat
        .nodes
        .iter()
        .map(|x| allowed(x) && wanted(opts, x.kind.object_kind(), &display(&x.schema, &x.name), None))
        .collect();
    let whole = opts.tables.is_none() && opts.objects.is_none();
    // Add the functions the chosen objects need.
    while !whole {
        let more: Vec<usize> = edges
            .iter()
            .filter(|(item, needs)| on[*item] && !on[*needs])
            .map(|(_, needs)| *needs)
            .filter(|i| cat.nodes[*i].kind == Kind::Function && allowed(&cat.nodes[*i]))
            .collect();
        if more.is_empty() {
            break;
        }
        for i in more {
            on[i] = true;
        }
    }
    let order: Vec<usize> = dependency_order(cat.nodes.len(), &edges).into_iter().filter(|i| on[*i]).collect();
    // Views and procedures come after keys and rows, with what needs them.
    let mut after: HashSet<usize> = HashSet::new();
    for &i in &order {
        let late = matches!(cat.nodes[i].kind, Kind::View | Kind::Procedure);
        if late || edges.iter().any(|(item, needs)| *item == i && after.contains(needs)) {
            after.insert(i);
        }
    }
    let ids: HashSet<i64> = order.iter().map(|i| cat.nodes[*i].id).collect();
    let tables: Vec<&Node> = order.iter().map(|i| &cat.nodes[*i]).filter(|x| x.kind == Kind::Table).collect();
    let used_types: BTreeSet<&str> =
        cat.table_types.iter().filter(|(t, _)| ids.contains(t)).map(|(_, name)| name.as_str()).collect();
    let types: Vec<_> =
        cat.types.iter().filter(|(s, name, _, _)| whole || used_types.contains(format!("{s}.{name}").as_str())).collect();
    let sequences: Vec<_> =
        cat.sequences.iter().filter(|q| whole || cat.edges.iter().any(|(a, b)| *b == q.4 && ids.contains(a))).collect();
    let synonyms: &[_] = if whole { &cat.synonyms } else { &[] };
    let schemas: Vec<&(String, String)> = cat
        .schemas
        .iter()
        .filter(|(name, _)| {
            whole
                || tables.iter().any(|t| t.schema == *name)
                || order.iter().any(|i| cat.nodes[*i].schema == *name)
                || types.iter().any(|t| t.0 == *name)
                || sequences.iter().any(|q| q.0 == *name)
        })
        .collect();

    // ---- the database
    file(dump, db, &format!("database_{db}"))?;
    dump.w(&format!("--\n-- Database: {}\n--\n\n", db.replace(['\n', '\r'], " ")))?;
    let (ident, name) = (quote(db), nliteral(db));
    if opts.drop_database {
        batch(
            dump,
            &format!(
                "{DATABASE_MARK}\nUSE master;\nIF DB_ID({name}) IS NOT NULL\nBEGIN\n    \
                 ALTER DATABASE {ident} SET SINGLE_USER WITH ROLLBACK IMMEDIATE;\n    DROP DATABASE {ident};\nEND;"
            ),
        )?;
    }
    if opts.create_database {
        let collate = if collation.is_empty() { String::new() } else { format!(" COLLATE {collation}") };
        batch(dump, &format!("{DATABASE_MARK}\nIF DB_ID({name}) IS NULL CREATE DATABASE {ident}{collate};"))?;
    }
    if opts.use_database {
        batch(dump, &format!("{DATABASE_MARK}\nUSE {ident};"))?;
    }

    if opts.structure {
        if opts.add_drop && !opts.drop_database {
            for (table, _, drop, _, _) in &cat.foreign_keys {
                if ids.contains(table) {
                    batch(dump, drop)?;
                }
            }
            for &i in order.iter().rev() {
                let x = &cat.nodes[i];
                batch(dump, &format!("DROP {} IF EXISTS {};", x.kind.keyword(), full(&x.schema, &x.name)))?;
            }
            for (schema, name, _) in synonyms {
                batch(dump, &format!("DROP SYNONYM IF EXISTS {};", full(schema, name)))?;
            }
            for q in &sequences {
                batch(dump, &format!("DROP SEQUENCE IF EXISTS {};", full(&q.0, &q.1)))?;
            }
            // Table types may use alias types.
            for (schema, name, _, _) in types.iter().rev().map(|t| &**t) {
                batch(dump, &format!("DROP TYPE IF EXISTS {};", full(schema, name)))?;
            }
        }
        for (schema, owner) in schemas.iter().map(|s| &**s) {
            let authorization = if owner == "dbo" { " AUTHORIZATION [dbo]" } else { "" };
            let create = format!("CREATE SCHEMA {}{authorization}", quote(schema));
            batch(dump, &format!("IF SCHEMA_ID({}) IS NULL EXEC({});", nliteral(schema), nliteral(&create)))?;
        }
        for (_, _, create, _) in types.iter().filter(|t| !t.3).chain(types.iter().filter(|t| t.3)).map(|t| &**t) {
            batch(dump, &format!("{create};"))?;
        }
        for q in &sequences {
            batch(dump, &format!("{};", q.2))?;
        }
        for (_, _, create) in synonyms {
            batch(dump, &format!("{create};"))?;
        }

        // ---- tables, and the functions they need
        let pre: Vec<usize> = order.iter().copied().filter(|i| !after.contains(i)).collect();
        for (done, &i) in pre.iter().enumerate() {
            dump.check()?;
            let x = &cat.nodes[i];
            let phase = if x.kind == Kind::Table { DumpPhase::Tables } else { DumpPhase::Routines };
            dump.progress(phase, &display(&x.schema, &x.name), done, pre.len());
            file(dump, db, &format!("{}_{}", x.kind.keyword().to_ascii_lowercase(), display(&x.schema, &x.name)))?;
            if x.kind == Kind::Table {
                batch(dump, &format!("{};", x.create))?;
            } else {
                module(dump, &x.create, x.ansi_nulls, x.quoted_identifier)?;
                dump.stats.routines += 1;
            }
        }
    }
    dump.stats.tables += tables.len();

    // ---- rows, referenced tables first
    if opts.data {
        let position: HashMap<i64, usize> = tables.iter().enumerate().map(|(i, t)| (t.id, i)).collect();
        let fk_edges: Vec<(usize, usize)> =
            cat.foreign_keys.iter().filter_map(|k| Some((*position.get(&k.0)?, *position.get(&k.1)?))).collect();
        for (done, i) in dependency_order(tables.len(), &fk_edges).into_iter().enumerate() {
            dump.check()?;
            let t = tables[i];
            let shown = display(&t.schema, &t.name);
            dump.progress(DumpPhase::Tables, &shown, done, tables.len());
            file(dump, db, &format!("data_{shown}"))?;
            write_rows(c, cat, t, dump, done, tables.len()).await?;
        }
        for q in &sequences {
            if !q.3.is_empty() {
                batch(dump, &format!("{};", q.3))?;
            }
        }
    }

    if opts.structure {
        file(dump, db, "constraints")?;
        let table_ids: HashSet<i64> = tables.iter().map(|t| t.id).collect();
        for (id, sql) in &cat.after_rows {
            if table_ids.contains(id) {
                batch(dump, &format!("{sql};"))?;
            }
        }
        // ---- views and programs
        let post: Vec<usize> = order.iter().copied().filter(|i| after.contains(i)).collect();
        for (done, &i) in post.iter().enumerate() {
            dump.check()?;
            let x = &cat.nodes[i];
            let shown = display(&x.schema, &x.name);
            let phase = if x.kind == Kind::View { DumpPhase::Views } else { DumpPhase::Routines };
            dump.progress(phase, &shown, done, post.len());
            file(dump, db, &format!("{}_{shown}", x.kind.keyword().to_ascii_lowercase()))?;
            module(dump, &x.create, x.ansi_nulls, x.quoted_identifier)?;
            // Indexes of an indexed view.
            for (_, sql) in cat.after_rows.iter().filter(|a| a.0 == x.id) {
                batch(dump, &format!("{sql};"))?;
            }
            if x.kind == Kind::View {
                dump.stats.views += 1;
            } else {
                dump.stats.routines += 1;
            }
        }
        file(dump, db, "foreign_keys")?;
        for (table, _, _, sql, disable) in &cat.foreign_keys {
            if ids.contains(table) {
                batch(dump, &format!("{sql};"))?;
                if let Some(d) = disable {
                    batch(dump, &format!("{d};"))?;
                }
            }
        }
        file(dump, db, "triggers")?;
        if opts.triggers {
            let parents: HashMap<i64, String> =
                order.iter().map(|i| (cat.nodes[*i].id, display(&cat.nodes[*i].schema, &cat.nodes[*i].name))).collect();
            let list: Vec<&Trigger> = cat
                .triggers
                .iter()
                .filter(|t| {
                    parents.get(&t.table).is_some_and(|p| wanted(opts, ObjectKind::Trigger, &display(&t.schema, &t.name), Some(p)))
                })
                .collect();
            for (done, t) in list.iter().enumerate() {
                dump.progress(DumpPhase::Triggers, &display(&t.schema, &t.name), done, list.len());
                module(dump, &t.definition, t.ansi_nulls, t.quoted_identifier)?;
                if t.disabled {
                    let table = cat.nodes.iter().find(|x| x.id == t.table).map(|x| full(&x.schema, &x.name)).unwrap_or_default();
                    batch(dump, &format!("DISABLE TRIGGER {} ON {table};", full(&t.schema, &t.name)))?;
                }
                dump.stats.triggers += 1;
            }
        }
        for (id, sql) in &cat.properties {
            if ids.contains(id) {
                batch(dump, &format!("{sql};"))?;
            }
        }
    }
    Ok(())
}

/// The literal for the values of one column in one row.
fn literal(value: &Value, parts: &[ColumnData<'static>]) -> Result<String> {
    let text = |i: usize| match parts.get(i) {
        Some(ColumnData::String(v)) => v.as_deref(),
        _ => None,
    };
    let hex = |b: &[u8]| {
        use std::fmt::Write;
        let mut out = String::with_capacity(2 + b.len() * 2);
        out.push_str("0x");
        for x in b {
            let _ = write!(out, "{x:02X}");
        }
        out
    };
    Ok(match (value, &parts[0]) {
        (_, ColumnData::String(None) | ColumnData::Binary(None)) => "NULL".into(),
        (Value::Number, ColumnData::String(Some(v))) => v.to_string(),
        (Value::Text, ColumnData::String(Some(v))) => data_literal(v),
        (Value::Binary, ColumnData::Binary(Some(v))) => hex(v),
        (Value::Clr(ty), ColumnData::Binary(Some(v))) => format!("CAST({} AS {ty})", hex(v)),
        (Value::Variant, ColumnData::String(Some(v))) => {
            let base = text(1).unwrap_or("nvarchar");
            let (precision, scale, length) = (text(2).unwrap_or("0"), text(3).unwrap_or("0"), text(4).unwrap_or("0"));
            let ty = format_type(base, length.parse().unwrap_or(0), precision.parse().unwrap_or(0), scale.parse().unwrap_or(0));
            let value = match base {
                "binary" | "varbinary" | "bigint" | "int" | "smallint" | "tinyint" | "bit" | "decimal" | "numeric" | "float"
                | "real" | "money" | "smallmoney" => v.to_string(),
                _ => data_literal(v),
            };
            format!("CAST(CAST({value} AS {ty}) AS sql_variant)")
        }
        _ => return Err(Error::invalid("Unexpected value while reading rows")),
    })
}

/// Stream the rows of one table into `INSERT` statements.
async fn write_rows(c: &mut MsConn, cat: &Catalog, t: &Node, dump: &mut Dump<'_, '_>, done: usize, total: usize) -> Result<()> {
    let columns: Vec<&Column> = cat.columns.iter().filter(|col| col.table == t.id).collect();
    let table = full(&t.schema, &t.name);
    let shown = display(&t.schema, &t.name);
    let identity = columns.iter().any(|col| col.identity);
    let list = columns.iter().map(|col| quote(&col.name)).collect::<Vec<_>>().join(", ");
    let select = if columns.is_empty() {
        format!("SELECT N'' FROM {table}")
    } else {
        format!("SELECT {} FROM {table}", columns.iter().flat_map(|col| col.select.iter().cloned()).collect::<Vec<_>>().join(", "))
    };
    // A table value constructor takes 1000 rows at most.
    let mut inserts = Inserts::new(dump.opts, format!("INSERT INTO {table} ({list}) VALUES"), ";\nGO\n", 1000);
    let mut rows = 0u64;
    let mut stream = c.client().simple_query(select).await.map_err(map_err)?;
    while let Some(item) = stream.try_next().await.map_err(map_err)? {
        let QueryItem::Row(row) = item else { continue };
        if rows == 0 && identity {
            batch(dump, &format!("SET IDENTITY_INSERT {table} ON;"))?;
        }
        rows += 1;
        if columns.is_empty() {
            batch(dump, &format!("INSERT INTO {table} DEFAULT VALUES;"))?;
        } else {
            let data: Vec<ColumnData<'static>> = row.into_iter().collect();
            let mut at = 0;
            let mut tuple = String::from("(");
            for col in &columns {
                if at > 0 {
                    tuple.push(',');
                }
                tuple.push_str(&literal(&col.value, &data[at..at + col.select.len()])?);
                at += col.select.len();
            }
            tuple.push(')');
            inserts.push(dump, &tuple)?;
        }
        dump.row(&shown, done, total)?;
    }
    drop(stream);
    inserts.flush(dump)?;
    if rows > 0 && identity {
        batch(dump, &format!("SET IDENTITY_INSERT {table} OFF;"))?;
    }
    if let Some((last, step)) = cat.identities.get(&t.id) {
        // A new table without rows gives the reseed value itself next.
        let value = if rows == 0 && dump.opts.structure { last + step } else { *last };
        batch(dump, &format!("DBCC CHECKIDENT({}, RESEED, {value}) WITH NO_INFOMSGS;", nliteral(&table)))?;
    }
    Ok(())
}
