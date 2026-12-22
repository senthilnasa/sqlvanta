//! Table design model and generation of `CREATE TABLE` / `ALTER TABLE`.
//!
//! The table designer edits a [`TableDesign`]; [`alter_table_sql`] compares
//! the original and the edited design and produces the minimal statements.
//! The same diff is used by schema comparison.

use serde::{Deserialize, Serialize};

use super::meta::{CheckInfo, ColumnInfo, ForeignKeyInfo, IndexInfo, TableInfo};
use super::session::Flavor;
use crate::sql::ident::{validate_data_type, validate_ident};
use crate::sql::{qualified, quote_ident, quote_literal};
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DefaultValue {
    /// No DEFAULT clause.
    #[default]
    None,
    /// `DEFAULT NULL`
    Null,
    /// A literal value, quoted when written.
    Literal(String),
    /// An expression such as `CURRENT_TIMESTAMP` or `(uuid())`.
    Expression(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ColumnDef {
    pub name: String,
    /// Full data type including length and attributes, e.g. `varchar(100)`,
    /// `int unsigned`, `enum('a','b')`.
    pub data_type: String,
    pub nullable: bool,
    pub default: DefaultValue,
    pub auto_increment: bool,
    /// `ON UPDATE CURRENT_TIMESTAMP` (with optional precision, e.g. `(3)`).
    pub on_update: String,
    pub comment: String,
    /// Empty = table default.
    pub collation: String,
    /// Generated column expression (empty = regular column).
    pub generated: String,
    pub generated_stored: bool,
    /// Name in the database before editing (None for new columns).
    pub original_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum IndexKind {
    Primary,
    Unique,
    #[default]
    Index,
    Fulltext,
    Spatial,
}

impl IndexKind {
    pub const ALL: [IndexKind; 5] = [IndexKind::Primary, IndexKind::Unique, IndexKind::Index, IndexKind::Fulltext, IndexKind::Spatial];
    pub fn label(self) -> &'static str {
        match self {
            IndexKind::Primary => "PRIMARY",
            IndexKind::Unique => "UNIQUE",
            IndexKind::Index => "INDEX",
            IndexKind::Fulltext => "FULLTEXT",
            IndexKind::Spatial => "SPATIAL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IndexPart {
    pub column: String,
    pub length: Option<u32>,
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IndexDef {
    pub name: String,
    pub kind: IndexKind,
    pub parts: Vec<IndexPart>,
    pub comment: String,
    pub original_name: Option<String>,
}

pub const FK_ACTIONS: [&str; 5] = ["RESTRICT", "CASCADE", "SET NULL", "NO ACTION", "SET DEFAULT"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ForeignKeyDef {
    pub name: String,
    pub columns: Vec<String>,
    /// Empty = same database.
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_delete: String,
    pub on_update: String,
    pub original_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CheckDef {
    pub name: String,
    pub clause: String,
    pub original_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TableDesign {
    pub name: String,
    pub engine: String,
    pub collation: String,
    pub comment: String,
    pub columns: Vec<ColumnDef>,
    pub indexes: Vec<IndexDef>,
    pub foreign_keys: Vec<ForeignKeyDef>,
    pub checks: Vec<CheckDef>,
    pub original_name: Option<String>,
    /// MySQL / MariaDB only settings (empty for other engines).
    #[serde(default)]
    pub options: TableOptions,
}

/// Advanced table options and index visibility. Empty strings mean "not set".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TableOptions {
    pub auto_increment: String,
    pub row_format: String,
    pub avg_row_length: String,
    pub max_rows: String,
    pub min_rows: String,
    pub checksum: bool,
    pub delay_key_write: bool,
    /// Names of indexes the optimizer ignores (MySQL `INVISIBLE`, MariaDB
    /// `IGNORED`).
    pub invisible: std::collections::BTreeSet<String>,
    /// Use the MariaDB spelling for index visibility.
    pub mariadb: bool,
}

pub const ROW_FORMATS: [&str; 6] = ["DEFAULT", "DYNAMIC", "FIXED", "COMPRESSED", "REDUNDANT", "COMPACT"];

impl TableOptions {
    /// Read the options from the last line(s) of `SHOW CREATE TABLE`.
    pub fn from_create(ddl: &str) -> Self {
        let tail = ddl.rfind("\n)").map(|p| &ddl[p + 2..]).unwrap_or("");
        let tail = tail.split(" COMMENT=").next().unwrap_or("");
        let mut o = TableOptions::default();
        for word in tail.split_whitespace() {
            let Some((k, v)) = word.split_once('=') else { continue };
            let v = v.trim_matches('\'').to_string();
            match k {
                "AUTO_INCREMENT" => o.auto_increment = v,
                "ROW_FORMAT" => o.row_format = v.to_ascii_uppercase(),
                "AVG_ROW_LENGTH" => o.avg_row_length = v,
                "MAX_ROWS" => o.max_rows = v,
                "MIN_ROWS" => o.min_rows = v,
                "CHECKSUM" => o.checksum = v == "1",
                "DELAY_KEY_WRITE" => o.delay_key_write = v == "1",
                _ => {}
            }
        }
        o
    }

    fn invisible_word(&self) -> &'static str {
        if self.mariadb {
            "IGNORED"
        } else {
            "INVISIBLE"
        }
    }

    /// `NAME=value` options that differ from `old`.
    fn changed(&self, old: &TableOptions) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let numbers = [
            ("AUTO_INCREMENT", &self.auto_increment, &old.auto_increment),
            ("AVG_ROW_LENGTH", &self.avg_row_length, &old.avg_row_length),
            ("MAX_ROWS", &self.max_rows, &old.max_rows),
            ("MIN_ROWS", &self.min_rows, &old.min_rows),
        ];
        for (name, new, old) in numbers {
            let (new, old) = (new.trim(), old.trim());
            if new == old || (new.is_empty() && name == "AUTO_INCREMENT") {
                continue;
            }
            let v = if new.is_empty() { "0" } else { new };
            if !v.chars().all(|c| c.is_ascii_digit()) {
                return Err(Error::invalid(format!("{name} must be a whole number")));
            }
            out.push(format!("{name}={v}"));
        }
        if self.row_format != old.row_format {
            let v = if self.row_format.is_empty() { "DEFAULT" } else { &self.row_format };
            check_word(v, "row format")?;
            out.push(format!("ROW_FORMAT={v}"));
        }
        for (name, new, old) in [("CHECKSUM", self.checksum, old.checksum), ("DELAY_KEY_WRITE", self.delay_key_write, old.delay_key_write)]
        {
            if new != old {
                out.push(format!("{name}={}", u8::from(new)));
            }
        }
        Ok(out)
    }
}

/// Engines that enforce foreign keys; others accept and ignore them.
pub fn engine_has_foreign_keys(engine: &str) -> bool {
    engine.is_empty() || ["innodb", "ndb", "ndbcluster", "pbxt", "soliddb"].iter().any(|e| engine.eq_ignore_ascii_case(e))
}

/// Interpret `information_schema.COLUMNS.COLUMN_DEFAULT`, whose format
/// differs between MySQL and MariaDB.
pub fn parse_default(flavor: Flavor, c: &ColumnInfo) -> DefaultValue {
    let extra = c.extra.to_ascii_uppercase();
    match flavor {
        Flavor::MariaDb | Flavor::Postgres | Flavor::Sqlite | Flavor::SqlServer => match &c.default {
            // MariaDB >= 10.2.7 reports `NULL` for DEFAULT NULL and quotes
            // literal strings.
            None => DefaultValue::None,
            Some(d) if d == "NULL" => DefaultValue::Null,
            Some(d) if d.starts_with('\'') && d.ends_with('\'') && d.len() >= 2 => {
                DefaultValue::Literal(unquote_mariadb(&d[1..d.len() - 1]))
            }
            Some(d) if super::value::looks_numeric(d) => DefaultValue::Literal(d.clone()),
            Some(d) => DefaultValue::Expression(d.clone()),
        },
        _ => match &c.default {
            None => {
                if c.nullable && !c.is_auto_increment() && !c.is_generated() {
                    DefaultValue::Null
                } else {
                    DefaultValue::None
                }
            }
            Some(d) => {
                let upper = d.to_ascii_uppercase();
                if extra.contains("DEFAULT_GENERATED")
                    || (matches!(c.data_type.as_str(), "timestamp" | "datetime") && upper.starts_with("CURRENT_TIMESTAMP"))
                {
                    DefaultValue::Expression(d.clone())
                } else {
                    DefaultValue::Literal(d.clone())
                }
            }
        },
    }
}

fn unquote_mariadb(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if chars.peek() == Some(&'\'') => {
                chars.next();
                out.push('\'');
            }
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('0') => out.push('\0'),
                Some('Z') => out.push('\u{1a}'),
                Some(o) => out.push(o),
                None => out.push('\\'),
            },
            c => out.push(c),
        }
    }
    out
}

impl ColumnDef {
    pub fn from_info(flavor: Flavor, c: &ColumnInfo) -> Self {
        let extra_l = c.extra.to_ascii_lowercase();
        let on_update = extra_l.find("on update ").map(|p| c.extra[p + "on update ".len()..].trim().to_string()).unwrap_or_default();
        let generated = if c.is_generated() { c.generation_expression.clone() } else { String::new() };
        ColumnDef {
            name: c.name.clone(),
            data_type: c.column_type.clone(),
            nullable: c.nullable,
            default: if c.is_generated() { DefaultValue::None } else { parse_default(flavor, c) },
            auto_increment: c.is_auto_increment(),
            on_update,
            comment: c.comment.clone(),
            collation: c.collation.clone(),
            generated_stored: extra_l.contains("stored") || extra_l.contains("persistent"),
            generated,
            original_name: Some(c.name.clone()),
        }
    }

    /// Column definition without the name, e.g.
    /// `varchar(20) NOT NULL DEFAULT 'x' COMMENT 'y'`.
    pub fn definition(&self, table_collation: &str) -> Result<String> {
        validate_ident(&self.name).map_err(|e| Error::invalid(format!("Column '{}': {e}", self.name)))?;
        validate_data_type(&self.data_type).map_err(|e| Error::invalid(format!("Column '{}': {e}", self.name)))?;
        let mut s = self.data_type.trim().to_string();
        let ty_lower = s.to_ascii_lowercase();
        let textual = ["char", "text", "enum", "set"].iter().any(|t| ty_lower.contains(t)) && !ty_lower.contains("binary");
        if textual && !self.collation.is_empty() && self.collation != table_collation {
            check_word(&self.collation, "collation")?;
            s.push_str(" COLLATE ");
            s.push_str(&self.collation);
        }
        if !self.generated.trim().is_empty() {
            s.push_str(&format!(
                " GENERATED ALWAYS AS ({}) {}",
                self.generated.trim(),
                if self.generated_stored { "STORED" } else { "VIRTUAL" }
            ));
            if !self.nullable {
                s.push_str(" NOT NULL");
            }
        } else {
            s.push_str(if self.nullable { " NULL" } else { " NOT NULL" });
            match &self.default {
                DefaultValue::None => {}
                DefaultValue::Null => s.push_str(" DEFAULT NULL"),
                DefaultValue::Literal(v) => {
                    s.push_str(" DEFAULT ");
                    s.push_str(&quote_literal(v));
                }
                DefaultValue::Expression(e) => {
                    s.push_str(" DEFAULT ");
                    s.push_str(&default_expression(e));
                }
            }
            if self.auto_increment {
                s.push_str(" AUTO_INCREMENT");
            }
            if !self.on_update.trim().is_empty() {
                let ou = self.on_update.trim();
                if !ou.to_ascii_uppercase().starts_with("CURRENT_TIMESTAMP") {
                    return Err(Error::invalid(format!("Column '{}': ON UPDATE only supports CURRENT_TIMESTAMP", self.name)));
                }
                s.push_str(" ON UPDATE ");
                s.push_str(ou);
            }
        }
        if !self.comment.is_empty() {
            s.push_str(" COMMENT ");
            s.push_str(&quote_literal(&self.comment));
        }
        Ok(s)
    }

    /// Equality of everything that affects the column definition.
    fn same_definition(&self, other: &ColumnDef) -> bool {
        let norm = |c: &ColumnDef| {
            let mut c = c.clone();
            c.original_name = None;
            c.name.clear();
            c.data_type = normalize_type(&c.data_type);
            c.on_update = c.on_update.to_ascii_uppercase().replace("()", "");
            c.generated = c.generated.split_whitespace().collect::<Vec<_>>().join(" ");
            if let DefaultValue::Expression(e) = &c.default {
                c.default = DefaultValue::Expression(e.to_ascii_uppercase().replace("()", ""));
            }
            c
        };
        let (a, b) = (norm(self), norm(other));
        // An empty collation means "table default": treat as equal to any.
        let collation_eq = a.collation.is_empty() || b.collation.is_empty() || a.collation == b.collation;
        let mut a2 = a.clone();
        let mut b2 = b.clone();
        a2.collation.clear();
        b2.collation.clear();
        a2 == b2 && collation_eq
    }
}

/// Lower-case the type and drop display widths of integer types, which
/// MySQL 8 no longer reports (`int(11)` == `int`).
pub fn normalize_type(t: &str) -> String {
    let t = t.trim().to_ascii_lowercase();
    for int in ["tinyint", "smallint", "mediumint", "bigint", "int"] {
        if let Some(rest) = t.strip_prefix(int) {
            if let Some(after) = rest.strip_prefix('(') {
                if let Some(close) = after.find(')') {
                    if after[..close].chars().all(|c| c.is_ascii_digit()) && int != "tinyint"
                        || (int == "tinyint" && &after[..close] != "1")
                    {
                        return format!("{int}{}", &after[close + 1..]);
                    }
                }
            }
            return t;
        }
    }
    t
}

fn default_expression(e: &str) -> String {
    let t = e.trim();
    let upper = t.to_ascii_uppercase();
    let bare_ok = upper.starts_with("CURRENT_TIMESTAMP")
        || upper.starts_with("NOW(")
        || upper.starts_with("LOCALTIME")
        || upper.starts_with("CURRENT_DATE")
        || upper == "NULL"
        || (t.starts_with('(') && t.ends_with(')'));
    if bare_ok {
        t.to_string()
    } else {
        format!("({t})")
    }
}

/// Only letters, digits and underscores (for engine / collation names).
fn check_word(w: &str, what: &str) -> Result<()> {
    if !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Ok(())
    } else {
        Err(Error::invalid(format!("Invalid {what} '{w}'")))
    }
}

fn check_fk_action(a: &str) -> Result<&str> {
    let t = a.trim();
    if t.is_empty() {
        return Ok("");
    }
    FK_ACTIONS
        .iter()
        .find(|x| x.eq_ignore_ascii_case(t))
        .copied()
        .ok_or_else(|| Error::invalid(format!("Invalid foreign key action '{t}'")))
}

impl IndexDef {
    pub fn from_info(i: &IndexInfo) -> Self {
        let kind = if i.is_primary() {
            IndexKind::Primary
        } else if i.index_type.eq_ignore_ascii_case("FULLTEXT") {
            IndexKind::Fulltext
        } else if i.index_type.eq_ignore_ascii_case("SPATIAL") {
            IndexKind::Spatial
        } else if i.unique {
            IndexKind::Unique
        } else {
            IndexKind::Index
        };
        IndexDef {
            name: i.name.clone(),
            kind,
            parts: i.columns.iter().map(|c| IndexPart { column: c.name.clone(), length: c.sub_part, descending: c.descending }).collect(),
            comment: i.comment.clone(),
            original_name: Some(i.name.clone()),
        }
    }

    fn parts_sql(&self) -> Result<String> {
        if self.parts.is_empty() {
            return Err(Error::invalid(format!("Index '{}' has no columns", self.name)));
        }
        let mut v = Vec::new();
        for p in &self.parts {
            if p.column.is_empty() {
                return Err(Error::invalid(format!("Index '{}' uses an expression and cannot be edited here", self.name)));
            }
            let mut s = quote_ident(&p.column);
            if let Some(l) = p.length {
                s.push_str(&format!("({l})"));
            }
            if p.descending {
                s.push_str(" DESC");
            }
            v.push(s);
        }
        Ok(v.join(", "))
    }

    /// Clause usable in CREATE TABLE and in `ALTER TABLE ... ADD`.
    pub fn clause(&self) -> Result<String> {
        let parts = self.parts_sql()?;
        let mut s = match self.kind {
            IndexKind::Primary => format!("PRIMARY KEY ({parts})"),
            other => {
                validate_ident(&self.name).map_err(|e| Error::invalid(format!("Index name: {e}")))?;
                let kw = match other {
                    IndexKind::Unique => "UNIQUE KEY",
                    IndexKind::Fulltext => "FULLTEXT KEY",
                    IndexKind::Spatial => "SPATIAL KEY",
                    _ => "KEY",
                };
                format!("{kw} {} ({parts})", quote_ident(&self.name))
            }
        };
        if !self.comment.is_empty() {
            s.push_str(" COMMENT ");
            s.push_str(&quote_literal(&self.comment));
        }
        Ok(s)
    }

    fn same(&self, o: &IndexDef) -> bool {
        self.kind == o.kind
            && self.parts == o.parts
            && self.comment == o.comment
            && (self.kind == IndexKind::Primary || self.name == o.name)
    }
}

impl ForeignKeyDef {
    pub fn from_info(f: &ForeignKeyInfo, own_schema: &str) -> Self {
        ForeignKeyDef {
            name: f.name.clone(),
            columns: f.columns.clone(),
            ref_schema: if f.ref_schema == own_schema { String::new() } else { f.ref_schema.clone() },
            ref_table: f.ref_table.clone(),
            ref_columns: f.ref_columns.clone(),
            on_delete: f.on_delete.clone(),
            on_update: f.on_update.clone(),
            original_name: Some(f.name.clone()),
        }
    }

    pub fn clause(&self) -> Result<String> {
        if self.columns.is_empty() || self.columns.len() != self.ref_columns.len() {
            return Err(Error::invalid(format!("Foreign key '{}' must have the same number of local and referenced columns", self.name)));
        }
        if self.ref_table.is_empty() {
            return Err(Error::invalid(format!("Foreign key '{}' needs a referenced table", self.name)));
        }
        let cols = |v: &[String]| v.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(", ");
        let target = if self.ref_schema.is_empty() { quote_ident(&self.ref_table) } else { qualified(&self.ref_schema, &self.ref_table) };
        let mut s = String::new();
        if !self.name.is_empty() {
            validate_ident(&self.name).map_err(|e| Error::invalid(format!("Foreign key name: {e}")))?;
            s.push_str(&format!("CONSTRAINT {} ", quote_ident(&self.name)));
        }
        s.push_str(&format!("FOREIGN KEY ({}) REFERENCES {} ({})", cols(&self.columns), target, cols(&self.ref_columns)));
        let del = check_fk_action(&self.on_delete)?;
        if !del.is_empty() && del != "RESTRICT" && del != "NO ACTION" {
            s.push_str(&format!(" ON DELETE {del}"));
        }
        let upd = check_fk_action(&self.on_update)?;
        if !upd.is_empty() && upd != "RESTRICT" && upd != "NO ACTION" {
            s.push_str(&format!(" ON UPDATE {upd}"));
        }
        Ok(s)
    }

    fn same(&self, o: &ForeignKeyDef) -> bool {
        let act = |a: &str| match a.to_ascii_uppercase().as_str() {
            "" | "RESTRICT" | "NO ACTION" => "RESTRICT".to_string(),
            x => x.to_string(),
        };
        self.name == o.name
            && self.columns == o.columns
            && self.ref_schema == o.ref_schema
            && self.ref_table == o.ref_table
            && self.ref_columns == o.ref_columns
            && act(&self.on_delete) == act(&o.on_delete)
            && act(&self.on_update) == act(&o.on_update)
    }
}

impl CheckDef {
    pub fn clause(&self) -> Result<String> {
        if self.clause.trim().is_empty() {
            return Err(Error::invalid("CHECK constraint expression is empty"));
        }
        let mut s = String::new();
        if !self.name.is_empty() {
            validate_ident(&self.name).map_err(|e| Error::invalid(format!("Check name: {e}")))?;
            s.push_str(&format!("CONSTRAINT {} ", quote_ident(&self.name)));
        }
        s.push_str(&format!("CHECK ({})", self.clause.trim()));
        Ok(s)
    }
}

impl TableDesign {
    /// Build a design from metadata of an existing table.
    pub fn from_meta(
        flavor: Flavor,
        schema: &str,
        info: &TableInfo,
        columns: &[ColumnInfo],
        indexes: &[IndexInfo],
        fks: &[ForeignKeyInfo],
        checks: &[CheckInfo],
    ) -> Self {
        // MariaDB reports NOT NULL / CHECK constraints from JSON columns as
        // CHECK constraints named after the column; hide those.
        let json_checks: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        TableDesign {
            name: info.name.clone(),
            engine: info.engine.clone(),
            collation: info.collation.clone(),
            comment: info.comment.clone(),
            columns: columns.iter().map(|c| ColumnDef::from_info(flavor, c)).collect(),
            indexes: indexes.iter().map(IndexDef::from_info).collect(),
            foreign_keys: fks.iter().map(|f| ForeignKeyDef::from_info(f, schema)).collect(),
            checks: checks
                .iter()
                .filter(|c| !(flavor == Flavor::MariaDb && json_checks.contains(&c.name.as_str()) && c.clause.contains("json_valid")))
                .map(|c| CheckDef { name: c.name.clone(), clause: c.clause.clone(), original_name: Some(c.name.clone()) })
                .collect(),
            original_name: Some(info.name.clone()),
            options: TableOptions::default(),
        }
    }

    fn validate(&self) -> Result<()> {
        validate_ident(&self.name).map_err(|e| Error::invalid(format!("Table name: {e}")))?;
        if self.columns.is_empty() {
            return Err(Error::invalid("A table needs at least one column"));
        }
        let mut seen = std::collections::HashSet::new();
        for c in &self.columns {
            if !seen.insert(c.name.to_lowercase()) {
                return Err(Error::invalid(format!("Duplicate column name '{}'", c.name)));
            }
        }
        if self.indexes.iter().filter(|i| i.kind == IndexKind::Primary).count() > 1 {
            return Err(Error::invalid("A table can have only one primary key"));
        }
        for ix in &self.indexes {
            for p in &ix.parts {
                if !p.column.is_empty() && !self.columns.iter().any(|c| c.name == p.column) {
                    return Err(Error::invalid(format!("Index '{}' uses unknown column '{}'", ix.name, p.column)));
                }
            }
        }
        if let Some(c) = self.columns.iter().find(|c| c.auto_increment) {
            let indexed = self.indexes.iter().any(|i| i.parts.first().map(|p| p.column == c.name).unwrap_or(false));
            if !indexed {
                return Err(Error::invalid(format!(
                    "AUTO_INCREMENT column '{}' must be the first column of an index (usually the primary key)",
                    c.name
                )));
            }
        }
        for c in &self.columns {
            let ty = c.data_type.trim().to_ascii_lowercase();
            if ty == "varchar" || ty == "varbinary" {
                return Err(Error::invalid(format!("Column '{}': {ty} needs a length", c.name)));
            }
            let numeric = ["int", "serial", "float", "double", "real", "decimal", "numeric"].iter().any(|t| ty.contains(t));
            if c.auto_increment && !numeric && !ty.starts_with("bool") {
                return Err(Error::invalid(format!("Column '{}': only numeric columns can be AUTO_INCREMENT", c.name)));
            }
        }
        if !self.engine.is_empty() {
            check_word(&self.engine, "engine")?;
        }
        if !self.collation.is_empty() {
            check_word(&self.collation, "collation")?;
        }
        Ok(())
    }

    fn table_options(&self) -> String {
        let mut s = String::new();
        if !self.engine.is_empty() {
            s.push_str(&format!(" ENGINE={}", self.engine));
        }
        if !self.collation.is_empty() {
            s.push_str(&format!(" COLLATE={}", self.collation));
        }
        if !self.comment.is_empty() {
            s.push_str(&format!(" COMMENT={}", quote_literal(&self.comment)));
        }
        s
    }
}

/// `CREATE TABLE` for a new design.
pub fn create_table_sql(db: &str, t: &TableDesign) -> Result<String> {
    t.validate()?;
    let mut lines = Vec::new();
    for c in &t.columns {
        lines.push(format!("  {} {}", quote_ident(&c.name), c.definition(&t.collation)?));
    }
    for i in &t.indexes {
        let hide = if t.options.invisible.contains(&i.name) { format!(" {}", t.options.invisible_word()) } else { String::new() };
        lines.push(format!("  {}{hide}", i.clause()?));
    }
    for f in &t.foreign_keys {
        lines.push(format!("  {}", f.clause()?));
    }
    for c in &t.checks {
        lines.push(format!("  {}", c.clause()?));
    }
    let mut options = t.table_options();
    for o in t.options.changed(&TableOptions::default())? {
        options.push(' ');
        options.push_str(&o);
    }
    Ok(format!("CREATE TABLE {} (\n{}\n){options}", qualified(db, &t.name), lines.join(",\n")))
}

/// Statements turning `old` into `new`. Returns an empty list when nothing
/// changed.
///
/// Order: drop foreign keys and indexes that changed, rename the table,
/// alter columns, re-create indexes, then add foreign keys (which may depend
/// on the new indexes).
pub fn alter_table_sql(db: &str, old: &TableDesign, new: &TableDesign) -> Result<Vec<String>> {
    new.validate()?;
    let mut stmts = Vec::new();
    let mut table_name = old.name.clone();

    // Foreign keys: dropped or changed ones are dropped first.
    let mut drop_fk = Vec::new();
    let mut add_fk = Vec::new();
    for ofk in &old.foreign_keys {
        let kept = new.foreign_keys.iter().find(|n| n.original_name.as_deref() == Some(ofk.name.as_str()));
        match kept {
            Some(n) if n.same(ofk) => {}
            Some(n) => {
                drop_fk.push(format!("DROP FOREIGN KEY {}", quote_ident(&ofk.name)));
                add_fk.push(format!("ADD {}", n.clause()?));
            }
            None => drop_fk.push(format!("DROP FOREIGN KEY {}", quote_ident(&ofk.name))),
        }
    }
    for nfk in
        new.foreign_keys.iter().filter(|n| n.original_name.as_ref().map(|o| !old.foreign_keys.iter().any(|f| &f.name == o)).unwrap_or(true))
    {
        add_fk.push(format!("ADD {}", nfk.clause()?));
    }
    if !drop_fk.is_empty() {
        stmts.push(format!("ALTER TABLE {} {}", qualified(db, &table_name), drop_fk.join(", ")));
    }

    if new.name != old.name {
        validate_ident(&new.name).map_err(|e| Error::invalid(format!("Table name: {e}")))?;
        stmts.push(format!("RENAME TABLE {} TO {}", qualified(db, &old.name), qualified(db, &new.name)));
        table_name = new.name.clone();
    }

    let mut clauses: Vec<String> = Vec::new();

    // Indexes that are dropped or changed.
    let mut add_ix = Vec::new();
    for oix in &old.indexes {
        let kept = new.indexes.iter().find(|n| match (&n.original_name, oix.kind) {
            (Some(o), _) => o == &oix.name,
            _ => false,
        });
        let drop = |ix: &IndexDef| {
            if ix.kind == IndexKind::Primary {
                "DROP PRIMARY KEY".to_string()
            } else {
                format!("DROP INDEX {}", quote_ident(&ix.name))
            }
        };
        let hidden = |d: &TableDesign, n: &str| d.options.invisible.contains(n);
        match kept {
            Some(n) if n.same(oix) => {
                if hidden(old, &oix.name) != hidden(new, &n.name) {
                    let word = match (hidden(new, &n.name), new.options.mariadb) {
                        (true, _) => new.options.invisible_word(),
                        (false, true) => "NOT IGNORED",
                        (false, false) => "VISIBLE",
                    };
                    clauses.push(format!("ALTER INDEX {} {word}", quote_ident(&n.name)));
                }
            }
            Some(n) => {
                clauses.push(drop(oix));
                add_ix.push(add_index(new, n)?);
            }
            None => clauses.push(drop(oix)),
        }
    }
    for nix in new.indexes.iter().filter(|n| n.original_name.as_ref().map(|o| !old.indexes.iter().any(|i| &i.name == o)).unwrap_or(true)) {
        add_ix.push(add_index(new, nix)?);
    }

    // Checks.
    let mut add_ck = Vec::new();
    for ock in &old.checks {
        let kept = new.checks.iter().find(|n| n.original_name.as_deref() == Some(ock.name.as_str()));
        match kept {
            Some(n) if n.clause.trim() == ock.clause.trim() && n.name == ock.name => {}
            Some(n) => {
                clauses.push(format!("DROP CONSTRAINT {}", quote_ident(&ock.name)));
                add_ck.push(format!("ADD {}", n.clause()?));
            }
            None => clauses.push(format!("DROP CONSTRAINT {}", quote_ident(&ock.name))),
        }
    }
    for nck in new.checks.iter().filter(|n| n.original_name.is_none()) {
        add_ck.push(format!("ADD {}", nck.clause()?));
    }

    // Columns: dropped ones.
    for oc in &old.columns {
        if !new.columns.iter().any(|n| n.original_name.as_deref() == Some(oc.name.as_str())) {
            clauses.push(format!("DROP COLUMN {}", quote_ident(&oc.name)));
        }
    }
    // Columns: added, changed, renamed or moved. Positions are compared on
    // the surviving columns only.
    let surviving_old: Vec<&str> = old
        .columns
        .iter()
        .filter(|oc| new.columns.iter().any(|n| n.original_name.as_deref() == Some(oc.name.as_str())))
        .map(|c| c.name.as_str())
        .collect();
    let mut expected_order: Vec<String> = surviving_old.iter().map(|s| s.to_string()).collect();
    for (pos, nc) in new.columns.iter().enumerate() {
        let position = if pos == 0 { " FIRST".to_string() } else { format!(" AFTER {}", quote_ident(&new.columns[pos - 1].name)) };
        match nc.original_name.as_ref().and_then(|o| old.columns.iter().find(|c| &c.name == o)) {
            None => {
                clauses.push(format!("ADD COLUMN {} {}{}", quote_ident(&nc.name), nc.definition(&new.collation)?, position));
            }
            Some(oc) => {
                let old_pos = expected_order.iter().position(|n| n == &oc.name);
                let moved = old_pos != Some(pos.min(expected_order.len().saturating_sub(1))) && old_pos.is_some() && {
                    // Position relative to the previous column in the new
                    // order.
                    let prev_new = pos.checked_sub(1).map(|p| {
                        let c = &new.columns[p];
                        c.original_name.clone().unwrap_or_else(|| c.name.clone())
                    });
                    let prev_old = old_pos.and_then(|p| p.checked_sub(1)).map(|p| expected_order[p].clone());
                    prev_new != prev_old
                };
                let renamed = nc.name != oc.name;
                if renamed || moved || !nc.same_definition(oc) {
                    clauses.push(format!(
                        "CHANGE COLUMN {} {} {}{}",
                        quote_ident(&oc.name),
                        quote_ident(&nc.name),
                        nc.definition(&new.collation)?,
                        if moved { position } else { String::new() }
                    ));
                }
                if let Some(p) = expected_order.iter().position(|n| n == &oc.name) {
                    expected_order.remove(p);
                    expected_order.insert(pos.min(expected_order.len()), oc.name.clone());
                }
            }
        }
    }

    clauses.extend(add_ix);
    clauses.extend(add_ck);

    let mut opts = Vec::new();
    if new.engine != old.engine && !new.engine.is_empty() {
        check_word(&new.engine, "engine")?;
        opts.push(format!("ENGINE={}", new.engine));
    }
    if new.collation != old.collation && !new.collation.is_empty() {
        check_word(&new.collation, "collation")?;
        opts.push(format!("COLLATE={}", new.collation));
    }
    if new.comment != old.comment {
        opts.push(format!("COMMENT={}", quote_literal(&new.comment)));
    }
    opts.extend(new.options.changed(&old.options)?);
    clauses.extend(opts);

    if !clauses.is_empty() {
        stmts.push(format!("ALTER TABLE {}\n  {}", qualified(db, &table_name), clauses.join(",\n  ")));
    }
    if !add_fk.is_empty() {
        stmts.push(format!("ALTER TABLE {} {}", qualified(db, &table_name), add_fk.join(", ")));
    }
    Ok(stmts)
}

/// `ADD ...` clause of an index, with its visibility.
fn add_index(design: &TableDesign, ix: &IndexDef) -> Result<String> {
    let hide = if design.options.invisible.contains(&ix.name) { format!(" {}", design.options.invisible_word()) } else { String::new() };
    Ok(format!("ADD {}{hide}", ix.clause()?))
}

/// Load the full design of an existing MySQL / MariaDB table.
pub async fn load_design(conn: &mut mysql_async::Conn, db: &str, table: &str) -> Result<TableDesign> {
    use super::meta;
    let info = meta::list_tables(conn, db)
        .await?
        .into_iter()
        .find(|t| t.name == table)
        .ok_or_else(|| Error::invalid(format!("Table {db}.{table} not found")))?;
    let cols = meta::columns(conn, db, table).await?;
    let ix = meta::indexes(conn, db, table).await?;
    let fks = meta::foreign_keys(conn, db, table).await?;
    let checks = meta::check_constraints(conn, db, table).await?;
    let version: Option<String> = mysql_async::prelude::Queryable::query_first(conn, "SELECT @@version").await?;
    let (flavor, ..) = super::session::ServerInfo::parse_version(&version.unwrap_or_default());
    let mut design = TableDesign::from_meta(flavor, db, &info, &cols, &ix, &fks, &checks);
    let ddl = meta::show_create(conn, meta::ObjectKind::Table, db, table).await?;
    design.options = TableOptions::from_create(&ddl);
    design.options.mariadb = flavor == Flavor::MariaDb;
    design.options.invisible = meta::invisible_indexes(conn, db, table, design.options.mariadb).await?;
    Ok(design)
}

/// Statements creating or replacing a design in a database where the table
/// may or may not exist — used by schema synchronisation.
pub fn drop_table_sql(db: &str, table: &str) -> String {
    format!("DROP TABLE IF EXISTS {}", qualified(db, table))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str) -> ColumnDef {
        ColumnDef {
            name: name.into(),
            data_type: ty.into(),
            nullable: true,
            default: DefaultValue::None,
            original_name: Some(name.into()),
            ..Default::default()
        }
    }

    fn base() -> TableDesign {
        let mut id = col("id", "int unsigned");
        id.nullable = false;
        id.auto_increment = true;
        TableDesign {
            name: "users".into(),
            engine: "InnoDB".into(),
            collation: "utf8mb4_general_ci".into(),
            columns: vec![id, col("name", "varchar(100)"), col("email", "varchar(200)")],
            indexes: vec![IndexDef {
                name: "PRIMARY".into(),
                kind: IndexKind::Primary,
                parts: vec![IndexPart { column: "id".into(), ..Default::default() }],
                original_name: Some("PRIMARY".into()),
                ..Default::default()
            }],
            original_name: Some("users".into()),
            ..Default::default()
        }
    }

    #[test]
    fn create_table() {
        let sql = create_table_sql("app", &base()).unwrap();
        assert!(sql.starts_with("CREATE TABLE `app`.`users` ("));
        assert!(sql.contains("`id` int unsigned NOT NULL AUTO_INCREMENT"));
        assert!(sql.contains("PRIMARY KEY (`id`)"));
        assert!(sql.ends_with("ENGINE=InnoDB COLLATE=utf8mb4_general_ci"));
    }

    #[test]
    fn no_changes_no_sql() {
        assert!(alter_table_sql("app", &base(), &base()).unwrap().is_empty());
    }

    #[test]
    fn add_drop_modify_rename() {
        let old = base();
        let mut new = base();
        new.columns[1].data_type = "varchar(150)".into(); // modify name
        new.columns[2].name = "mail".into(); // rename email
        new.columns.push(ColumnDef {
            name: "age".into(),
            data_type: "int".into(),
            nullable: false,
            default: DefaultValue::Literal("0".into()),
            ..Default::default()
        });
        let sql = alter_table_sql("app", &old, &new).unwrap();
        assert_eq!(sql.len(), 1, "{sql:?}");
        let s = &sql[0];
        assert!(s.contains("CHANGE COLUMN `name` `name` varchar(150) NULL"), "{s}");
        assert!(s.contains("CHANGE COLUMN `email` `mail` varchar(200) NULL"), "{s}");
        assert!(s.contains("ADD COLUMN `age` int NOT NULL DEFAULT '0' AFTER `mail`"), "{s}");
        assert!(!s.contains("`id`"), "{s}");
    }

    #[test]
    fn drop_column_and_index() {
        let mut old = base();
        old.indexes.push(IndexDef {
            name: "ix_email".into(),
            kind: IndexKind::Unique,
            parts: vec![IndexPart { column: "email".into(), ..Default::default() }],
            original_name: Some("ix_email".into()),
            ..Default::default()
        });
        let mut new = base();
        new.columns.pop();
        let sql = alter_table_sql("app", &old, &new).unwrap();
        assert!(sql[0].contains("DROP INDEX `ix_email`"));
        assert!(sql[0].contains("DROP COLUMN `email`"));
    }

    #[test]
    fn reorder_column() {
        let old = base();
        let mut new = base();
        new.columns.swap(1, 2); // email before name
        let sql = alter_table_sql("app", &old, &new).unwrap();
        assert_eq!(sql.len(), 1);
        assert!(sql[0].contains("AFTER `id`") || sql[0].contains("AFTER `email`"), "{}", sql[0]);
    }

    #[test]
    fn foreign_keys_ordering() {
        let old = base();
        let mut new = base();
        new.columns.push(ColumnDef { name: "team_id".into(), data_type: "int unsigned".into(), nullable: true, ..Default::default() });
        new.indexes.push(IndexDef {
            name: "ix_team".into(),
            kind: IndexKind::Index,
            parts: vec![IndexPart { column: "team_id".into(), ..Default::default() }],
            ..Default::default()
        });
        new.foreign_keys.push(ForeignKeyDef {
            name: "fk_team".into(),
            columns: vec!["team_id".into()],
            ref_table: "teams".into(),
            ref_columns: vec!["id".into()],
            on_delete: "SET NULL".into(),
            on_update: "CASCADE".into(),
            ..Default::default()
        });
        let sql = alter_table_sql("app", &old, &new).unwrap();
        assert_eq!(sql.len(), 2);
        assert!(sql[0].contains("ADD KEY `ix_team` (`team_id`)"));
        assert!(sql[1]
            .contains("ADD CONSTRAINT `fk_team` FOREIGN KEY (`team_id`) REFERENCES `teams` (`id`) ON DELETE SET NULL ON UPDATE CASCADE"));
    }

    #[test]
    fn rename_table() {
        let old = base();
        let mut new = base();
        new.name = "people".into();
        let sql = alter_table_sql("app", &old, &new).unwrap();
        assert_eq!(sql, vec!["RENAME TABLE `app`.`users` TO `app`.`people`"]);
    }

    #[test]
    fn rejects_injection_in_types_and_names() {
        let mut t = base();
        t.columns[1].data_type = "int); DROP TABLE x; --".into();
        assert!(create_table_sql("app", &t).is_err());
        let mut t = base();
        t.engine = "InnoDB; DROP".into();
        assert!(create_table_sql("app", &t).is_err());
        let mut t = base();
        t.columns[1].name = "we`ird".into();
        let sql = create_table_sql("app", &t).unwrap();
        assert!(sql.contains("`we``ird`"));
    }

    #[test]
    fn auto_increment_needs_index() {
        let mut t = base();
        t.indexes.clear();
        assert!(create_table_sql("app", &t).is_err());
    }

    #[test]
    fn defaults() {
        let mut c = col("ts", "timestamp");
        c.default = DefaultValue::Expression("CURRENT_TIMESTAMP".into());
        c.on_update = "CURRENT_TIMESTAMP".into();
        assert_eq!(c.definition("").unwrap(), "timestamp NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP");
        let mut c = col("u", "char(36)");
        c.default = DefaultValue::Expression("uuid()".into());
        assert_eq!(c.definition("").unwrap(), "char(36) NULL DEFAULT (uuid())");
        let mut c = col("s", "varchar(5)");
        c.default = DefaultValue::Literal("it's".into());
        assert_eq!(c.definition("").unwrap(), "varchar(5) NULL DEFAULT 'it''s'");
    }

    #[test]
    fn parse_defaults_per_flavor() {
        let info = |default: Option<&str>, extra: &str, ty: &str| ColumnInfo {
            name: "c".into(),
            column_type: ty.into(),
            data_type: ty.split('(').next().unwrap().into(),
            nullable: true,
            default: default.map(str::to_string),
            extra: extra.into(),
            ..Default::default()
        };
        assert_eq!(parse_default(Flavor::MariaDb, &info(Some("'abc'"), "", "varchar(5)")), DefaultValue::Literal("abc".into()));
        assert_eq!(parse_default(Flavor::MariaDb, &info(Some("NULL"), "", "int")), DefaultValue::Null);
        assert_eq!(
            parse_default(Flavor::MariaDb, &info(Some("current_timestamp()"), "", "timestamp")),
            DefaultValue::Expression("current_timestamp()".into())
        );
        assert_eq!(parse_default(Flavor::MariaDb, &info(Some("5"), "", "int")), DefaultValue::Literal("5".into()));
        assert_eq!(parse_default(Flavor::MySql, &info(Some("abc"), "", "varchar(5)")), DefaultValue::Literal("abc".into()));
        assert_eq!(parse_default(Flavor::MySql, &info(None, "", "int")), DefaultValue::Null);
        assert_eq!(
            parse_default(Flavor::MySql, &info(Some("CURRENT_TIMESTAMP"), "DEFAULT_GENERATED", "timestamp")),
            DefaultValue::Expression("CURRENT_TIMESTAMP".into())
        );
    }

    #[test]
    fn type_normalization() {
        assert_eq!(normalize_type("INT(11)"), "int");
        assert_eq!(normalize_type("int(10) unsigned"), "int unsigned");
        assert_eq!(normalize_type("tinyint(1)"), "tinyint(1)");
        assert_eq!(normalize_type("tinyint(4)"), "tinyint");
        assert_eq!(normalize_type("varchar(10)"), "varchar(10)");
    }
}
