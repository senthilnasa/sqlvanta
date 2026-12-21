//! Cell values and column metadata for result sets.

use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::{Column, Value};
use serde::{Deserialize, Serialize};

/// Binary character set number in MySQL / MariaDB.
pub const BINARY_CHARSET: u16 = 63;

/// A single value in a result set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Cell {
    Null,
    Int(i64),
    UInt(u64),
    Double(f64),
    /// Text, including numbers and dates as returned by the text protocol.
    Text(String),
    /// Binary data (BLOB, BINARY, VARBINARY, BIT, GEOMETRY, or invalid UTF-8).
    Bytes(Vec<u8>),
}

impl Cell {
    pub fn is_null(&self) -> bool {
        matches!(self, Cell::Null)
    }

    /// Convert a driver value. `binary` forces binary interpretation of byte
    /// strings (based on the column's character set).
    pub fn from_value(v: Value, binary: bool) -> Cell {
        match v {
            Value::NULL => Cell::Null,
            Value::Int(i) => Cell::Int(i),
            Value::UInt(u) => Cell::UInt(u),
            Value::Float(f) => Cell::Double(f as f64),
            Value::Double(d) => Cell::Double(d),
            Value::Bytes(b) => {
                if binary {
                    Cell::Bytes(b)
                } else {
                    match String::from_utf8(b) {
                        Ok(s) => Cell::Text(s),
                        Err(e) => Cell::Bytes(e.into_bytes()),
                    }
                }
            }
            Value::Date(y, m, d, h, mi, s, us) => {
                if h == 0 && mi == 0 && s == 0 && us == 0 {
                    Cell::Text(format!("{y:04}-{m:02}-{d:02}"))
                } else if us == 0 {
                    Cell::Text(format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}"))
                } else {
                    Cell::Text(format!(
                        "{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}.{us:06}"
                    ))
                }
            }
            Value::Time(neg, days, h, m, s, us) => {
                let hours = days * 24 + h as u32;
                let sign = if neg { "-" } else { "" };
                if us == 0 {
                    Cell::Text(format!("{sign}{hours:02}:{m:02}:{s:02}"))
                } else {
                    Cell::Text(format!("{sign}{hours:02}:{m:02}:{s:02}.{us:06}"))
                }
            }
        }
    }

    /// Value to send as a bound parameter.
    pub fn to_value(&self) -> Value {
        match self {
            Cell::Null => Value::NULL,
            Cell::Int(i) => Value::Int(*i),
            Cell::UInt(u) => Value::UInt(*u),
            Cell::Double(d) => Value::Double(*d),
            Cell::Text(s) => Value::Bytes(s.as_bytes().to_vec()),
            Cell::Bytes(b) => Value::Bytes(b.clone()),
        }
    }

    /// Text for display in a grid (single line, truncated by the caller).
    pub fn display(&self) -> String {
        match self {
            Cell::Null => "NULL".into(),
            Cell::Int(i) => i.to_string(),
            Cell::UInt(u) => u.to_string(),
            Cell::Double(d) => d.to_string(),
            Cell::Text(s) => s.clone(),
            Cell::Bytes(b) => {
                if b.len() <= 32 {
                    let mut s = String::from("0x");
                    for x in b {
                        s.push_str(&format!("{x:02X}"));
                    }
                    s
                } else {
                    format!("(binary, {} bytes)", b.len())
                }
            }
        }
    }

    /// Text representation for editing and export (`None` for NULL).
    pub fn as_text(&self) -> Option<String> {
        match self {
            Cell::Null => None,
            Cell::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
            other => Some(other.display()),
        }
    }

    /// SQL literal for dumps and generated scripts.
    pub fn to_sql_literal(&self, numeric: bool) -> String {
        match self {
            Cell::Null => "NULL".into(),
            Cell::Int(i) => i.to_string(),
            Cell::UInt(u) => u.to_string(),
            Cell::Double(d) => {
                if d.is_finite() {
                    d.to_string()
                } else {
                    "NULL".into()
                }
            }
            Cell::Text(s) => {
                if numeric && looks_numeric(s) {
                    s.clone()
                } else {
                    crate::sql::quote_literal(s)
                }
            }
            Cell::Bytes(b) => crate::sql::ident::hex_literal(b),
        }
    }

    /// JSON representation for export.
    pub fn to_json(&self, numeric: bool) -> serde_json::Value {
        use serde_json::Value as J;
        match self {
            Cell::Null => J::Null,
            Cell::Int(i) => J::from(*i),
            Cell::UInt(u) => J::from(*u),
            Cell::Double(d) => serde_json::Number::from_f64(*d).map(J::Number).unwrap_or(J::Null),
            Cell::Text(s) => {
                if numeric {
                    if let Ok(i) = s.parse::<i64>() {
                        return J::from(i);
                    }
                    if let Ok(u) = s.parse::<u64>() {
                        return J::from(u);
                    }
                    // Keep DECIMALs as strings when they would lose precision.
                    if let Ok(f) = s.parse::<f64>() {
                        if f.to_string() == *s {
                            if let Some(n) = serde_json::Number::from_f64(f) {
                                return J::Number(n);
                            }
                        }
                    }
                }
                J::String(s.clone())
            }
            Cell::Bytes(b) => {
                use base64::Engine;
                J::String(base64::engine::general_purpose::STANDARD.encode(b))
            }
        }
    }
}

/// Whether a text value is a plain numeric literal that can be written to SQL
/// unquoted.
pub fn looks_numeric(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t != s {
        return false;
    }
    let body = t.strip_prefix('-').unwrap_or(t);
    let mut seen_digit = false;
    let mut seen_dot = false;
    let mut seen_e = false;
    let mut prev = ' ';
    let mut exp_digit = false;
    for c in body.chars() {
        match c {
            '0'..='9' => {
                seen_digit = true;
                if seen_e {
                    exp_digit = true;
                }
            }
            '.' if !seen_dot && !seen_e => seen_dot = true,
            'e' | 'E' if seen_digit && !seen_e => seen_e = true,
            '+' | '-' if prev == 'e' || prev == 'E' => {}
            _ => return false,
        }
        prev = c;
    }
    seen_digit && (!seen_e || exp_digit)
}

/// Column metadata of a result set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnMeta {
    pub name: String,
    /// Underlying column name (empty for expressions).
    pub org_name: String,
    /// Table alias as used in the query.
    pub table: String,
    /// Underlying table (empty for expressions and derived tables).
    pub org_table: String,
    pub schema: String,
    pub type_name: String,
    pub numeric: bool,
    pub binary: bool,
    pub primary_key: bool,
    pub not_null: bool,
    pub auto_increment: bool,
    pub unsigned: bool,
}

impl ColumnMeta {
    pub fn from_column(c: &Column) -> Self {
        let ty = c.column_type();
        let flags = c.flags();
        let binary_charset = c.character_set() == BINARY_CHARSET;
        let is_text_like = matches!(
            ty,
            ColumnType::MYSQL_TYPE_STRING
                | ColumnType::MYSQL_TYPE_VAR_STRING
                | ColumnType::MYSQL_TYPE_VARCHAR
                | ColumnType::MYSQL_TYPE_BLOB
                | ColumnType::MYSQL_TYPE_TINY_BLOB
                | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
                | ColumnType::MYSQL_TYPE_LONG_BLOB
        );
        let binary = matches!(ty, ColumnType::MYSQL_TYPE_BIT | ColumnType::MYSQL_TYPE_GEOMETRY)
            || (is_text_like && binary_charset);
        ColumnMeta {
            name: c.name_str().into_owned(),
            org_name: c.org_name_str().into_owned(),
            table: c.table_str().into_owned(),
            org_table: c.org_table_str().into_owned(),
            schema: c.schema_str().into_owned(),
            type_name: type_name(ty, binary, flags).to_string(),
            numeric: is_numeric(ty),
            binary,
            primary_key: flags.contains(ColumnFlags::PRI_KEY_FLAG),
            not_null: flags.contains(ColumnFlags::NOT_NULL_FLAG),
            auto_increment: flags.contains(ColumnFlags::AUTO_INCREMENT_FLAG),
            unsigned: flags.contains(ColumnFlags::UNSIGNED_FLAG),
        }
    }
}

pub fn is_numeric(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::MYSQL_TYPE_TINY
            | ColumnType::MYSQL_TYPE_SHORT
            | ColumnType::MYSQL_TYPE_LONG
            | ColumnType::MYSQL_TYPE_INT24
            | ColumnType::MYSQL_TYPE_LONGLONG
            | ColumnType::MYSQL_TYPE_DECIMAL
            | ColumnType::MYSQL_TYPE_NEWDECIMAL
            | ColumnType::MYSQL_TYPE_FLOAT
            | ColumnType::MYSQL_TYPE_DOUBLE
            | ColumnType::MYSQL_TYPE_YEAR
    )
}

fn type_name(ty: ColumnType, binary: bool, flags: ColumnFlags) -> &'static str {
    use ColumnType::*;
    match ty {
        MYSQL_TYPE_TINY => "TINYINT",
        MYSQL_TYPE_SHORT => "SMALLINT",
        MYSQL_TYPE_INT24 => "MEDIUMINT",
        MYSQL_TYPE_LONG => "INT",
        MYSQL_TYPE_LONGLONG => "BIGINT",
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => "DECIMAL",
        MYSQL_TYPE_FLOAT => "FLOAT",
        MYSQL_TYPE_DOUBLE => "DOUBLE",
        MYSQL_TYPE_YEAR => "YEAR",
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => "DATE",
        MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => "TIME",
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => "DATETIME",
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => "TIMESTAMP",
        MYSQL_TYPE_BIT => "BIT",
        MYSQL_TYPE_JSON => "JSON",
        MYSQL_TYPE_GEOMETRY => "GEOMETRY",
        MYSQL_TYPE_ENUM => "ENUM",
        MYSQL_TYPE_SET => "SET",
        MYSQL_TYPE_VECTOR => "VECTOR",
        MYSQL_TYPE_BLOB | MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB => {
            if binary {
                "BLOB"
            } else {
                "TEXT"
            }
        }
        MYSQL_TYPE_STRING => {
            if flags.contains(ColumnFlags::ENUM_FLAG) {
                "ENUM"
            } else if flags.contains(ColumnFlags::SET_FLAG) {
                "SET"
            } else if binary {
                "BINARY"
            } else {
                "CHAR"
            }
        }
        MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR => {
            if binary {
                "VARBINARY"
            } else {
                "VARCHAR"
            }
        }
        _ => "UNKNOWN",
    }
}

/// Convert a driver value to an owned string (for metadata queries).
pub fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::NULL => None,
        Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
        other => Cell::from_value(other.clone(), false).as_text(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_detection() {
        for ok in ["0", "-1", "3.14", "1e10", "1.5E-3", "-0.0"] {
            assert!(looks_numeric(ok), "{ok}");
        }
        for bad in ["", " 1", "1 ", "abc", "1.2.3", "--1", "0x10", "1e", "e1", "1; drop"] {
            assert!(!looks_numeric(bad), "{bad}");
        }
    }

    #[test]
    fn date_time_formatting() {
        assert_eq!(
            Cell::from_value(Value::Date(2024, 1, 2, 0, 0, 0, 0), false),
            Cell::Text("2024-01-02".into())
        );
        assert_eq!(
            Cell::from_value(Value::Date(2024, 1, 2, 3, 4, 5, 6), false),
            Cell::Text("2024-01-02 03:04:05.000006".into())
        );
        assert_eq!(
            Cell::from_value(Value::Time(true, 1, 2, 3, 4, 0), false),
            Cell::Text("-26:03:04".into())
        );
    }

    #[test]
    fn literals() {
        assert_eq!(Cell::Text("12".into()).to_sql_literal(true), "12");
        assert_eq!(Cell::Text("12".into()).to_sql_literal(false), "'12'");
        assert_eq!(Cell::Text("1; DROP".into()).to_sql_literal(true), "'1; DROP'");
        assert_eq!(Cell::Bytes(vec![1, 2]).to_sql_literal(false), "X'0102'");
        assert_eq!(Cell::Null.to_sql_literal(true), "NULL");
    }

    #[test]
    fn invalid_utf8_becomes_bytes() {
        assert_eq!(
            Cell::from_value(Value::Bytes(vec![0xff, 0xfe]), false),
            Cell::Bytes(vec![0xff, 0xfe])
        );
    }

    #[test]
    fn json_numbers() {
        assert_eq!(Cell::Text("42".into()).to_json(true), serde_json::json!(42));
        assert_eq!(Cell::Text("42".into()).to_json(false), serde_json::json!("42"));
        // Precision-losing decimals stay strings.
        assert_eq!(
            Cell::Text("12345678901234567890.123".into()).to_json(true),
            serde_json::json!("12345678901234567890.123")
        );
    }
}
