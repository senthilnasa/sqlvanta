//! What a data grid needs to know to edit the columns of a table: the kind of
//! value each takes, its defaults and the foreign keys.

use super::meta::{ColumnInfo, ForeignKeyInfo};
use super::value::Input;
use crate::engine::{Connection, Dialect};
use crate::{Error, Result};

/// Which editor a column gets.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EditKind {
    #[default]
    Text,
    /// TEXT, CLOB, XML: edited in the value viewer.
    Long,
    Json,
    Blob,
    Binary,
    /// Number of bits.
    Bit(u32),
    Enum(Vec<String>),
    Set(Vec<String>),
    Date,
    DateTime,
}

impl EditKind {
    /// How typed text is read.
    pub fn input(&self, d: Dialect) -> Input {
        match self {
            EditKind::Blob | EditKind::Binary => Input::Binary,
            EditKind::Bit(_) if d == Dialect::MySql => Input::Bit,
            _ => Input::Text,
        }
    }

    /// Edited in the value viewer rather than in the cell.
    pub fn is_long(&self) -> bool {
        matches!(self, EditKind::Long | EditKind::Json | EditKind::Blob)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditColumn {
    pub name: String,
    pub kind: EditKind,
    /// Full type as the server spells it.
    pub type_name: String,
    pub nullable: bool,
    pub default: Option<String>,
    /// Auto-increment, identity or serial.
    pub auto: bool,
    /// Computed by the server; cannot be written.
    pub generated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableMeta {
    pub columns: Vec<EditColumn>,
    pub foreign_keys: Vec<ForeignKeyInfo>,
}

impl TableMeta {
    pub fn column(&self, name: &str) -> Option<&EditColumn> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// The first foreign key containing `column`.
    pub fn foreign_key(&self, column: &str) -> Option<&ForeignKeyInfo> {
        self.foreign_keys.iter().find(|f| f.columns.iter().any(|c| c == column))
    }
}

/// The values of `enum('a','it''s')` / `set(..)`.
fn type_values(column_type: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = column_type.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut v = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    v.push('\'');
                }
                '\'' => break,
                c => v.push(c),
            }
        }
        out.push(v);
    }
    out
}

/// The editor for a column of an engine.
pub fn edit_kind(c: &ColumnInfo, d: Dialect) -> EditKind {
    let t = c.data_type.to_ascii_lowercase();
    let full = c.column_type.to_ascii_lowercase();
    // `bit(4)` -> 4.
    let width = || full.split(['(', ')']).nth(1).and_then(|n| n.parse().ok()).unwrap_or(1);
    match t.as_str() {
        "enum" => EditKind::Enum(type_values(&c.column_type)),
        "set" => EditKind::Set(type_values(&c.column_type)),
        "bit" | "varbit" | "bit varying" if d != Dialect::SqlServer => EditKind::Bit(width()),
        "timestamp" | "rowversion" if d == Dialect::SqlServer => EditKind::Binary,
        "bytea" | "image" => EditKind::Blob,
        "binary" | "varbinary" if full.contains("(max)") => EditKind::Blob,
        "binary" | "varbinary" => EditKind::Binary,
        "json" | "jsonb" => EditKind::Json,
        "date" => EditKind::Date,
        "xml" => EditKind::Long,
        t if t.contains("blob") => EditKind::Blob,
        t if t.contains("text") || t.contains("clob") || full.contains("(max)") => EditKind::Long,
        t if t.starts_with("datetime") || t.starts_with("timestamp") || t == "smalldatetime" => EditKind::DateTime,
        _ => EditKind::Text,
    }
}

impl Connection {
    /// Edit information for the columns of a table.
    pub async fn table_meta(&mut self, db: &str, table: &str) -> Result<TableMeta> {
        let d = self.dialect();
        let infos = self.columns(db, table).await?;
        let mut columns: Vec<EditColumn> = infos
            .iter()
            .map(|c| EditColumn {
                name: c.name.clone(),
                kind: edit_kind(c, d),
                type_name: c.column_type.clone(),
                nullable: c.nullable,
                default: c.default.clone(),
                auto: c.is_auto_increment(),
                generated: c.is_generated(),
            })
            .collect();
        if let Connection::Postgres(pg) = self {
            for (column, values) in pg.enum_columns(db, table).await? {
                if let Some(c) = columns.iter_mut().find(|c| c.name == column) {
                    c.kind = EditKind::Enum(values);
                }
            }
        }
        let foreign_keys = self.foreign_keys(db, table).await.unwrap_or_default();
        Ok(TableMeta { columns, foreign_keys })
    }

    /// The server's current date and time as `YYYY-MM-DD HH:MM:SS`.
    pub async fn server_now(&mut self) -> Result<String> {
        let sql = match self.dialect() {
            Dialect::MySql => "SELECT DATE_FORMAT(NOW(), '%Y-%m-%d %H:%i:%s')",
            Dialect::Postgres => "SELECT to_char(localtimestamp, 'YYYY-MM-DD HH24:MI:SS')",
            Dialect::SqlServer => "SELECT CONVERT(varchar(19), GETDATE(), 120)",
            Dialect::Sqlite => "SELECT datetime('now', 'localtime')",
            Dialect::Oracle => "SELECT TO_CHAR(LOCALTIMESTAMP, 'YYYY-MM-DD HH24:MI:SS') FROM dual",
        };
        let out = self.execute_script(sql, &Default::default(), &Default::default(), |_, _| {}).await;
        let out = out.into_iter().next().ok_or_else(|| Error::invalid("The server returned no time"))?;
        if let Some(e) = out.error {
            return Err(Error::invalid(e));
        }
        let cell = out.result_sets.into_iter().next().and_then(|r| r.rows.into_iter().next()).and_then(|r| r.into_iter().next());
        cell.and_then(|c| c.as_text()).ok_or_else(|| Error::invalid("The server returned no time"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        let c = |data_type: &str, column_type: &str| ColumnInfo {
            data_type: data_type.into(),
            column_type: column_type.into(),
            ..Default::default()
        };
        let k = |t, f| edit_kind(&c(t, f), Dialect::MySql);
        assert_eq!(k("enum", "enum('a','it''s','x,y')"), EditKind::Enum(vec!["a".into(), "it's".into(), "x,y".into()]));
        assert_eq!(k("set", "set('r')"), EditKind::Set(vec!["r".into()]));
        assert_eq!(k("bit", "bit(12)"), EditKind::Bit(12));
        assert_eq!(k("longblob", "longblob"), EditKind::Blob);
        assert_eq!(k("mediumtext", "mediumtext"), EditKind::Long);
        assert_eq!(k("timestamp", "timestamp"), EditKind::DateTime);
        assert_eq!(edit_kind(&c("timestamp", "timestamp"), Dialect::SqlServer), EditKind::Binary);
        assert_eq!(edit_kind(&c("nvarchar", "nvarchar(max)"), Dialect::SqlServer), EditKind::Long);
    }
}
