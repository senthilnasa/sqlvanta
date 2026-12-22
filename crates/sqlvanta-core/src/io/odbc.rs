//! ODBC data sources as an import source (Windows). Every function blocks, so
//! call them from a blocking task. Connection strings hold passwords: they are
//! never logged, stored or put into error messages.

use odbc_api::{Connection, ConnectionOptions, Cursor, DataType, Environment, ResultSetMetadata};
use tokio::sync::mpsc;

use super::import::{ColType, NewColumn, NewTable, RowSource};
use super::reader::Record;
use crate::db::ddl::{ForeignKeyDef, IndexDef};
use crate::db::Cell;
use crate::{Error, Result};

fn error(e: odbc_api::Error) -> Error {
    Error::invalid(format!("ODBC: {e}"))
}

/// A data source defined in the Windows ODBC administrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dsn {
    pub name: String,
    pub driver: String,
    pub system: bool,
}

/// User and system data sources.
pub fn data_sources() -> Result<Vec<Dsn>> {
    let env = Environment::new().map_err(error)?;
    let mut out: Vec<Dsn> = Vec::new();
    for system in [false, true] {
        let list = if system { env.system_data_sources() } else { env.user_data_sources() }.map_err(error)?;
        out.extend(list.into_iter().map(|d| Dsn { name: d.server_name, driver: d.driver, system }));
    }
    Ok(out)
}

/// `{value}` as needed for a connection string.
pub fn attribute(key: &str, value: &str) -> String {
    if value.contains([';', '{', '}', '=']) || value != value.trim() {
        format!("{key}={{{}}};", value.replace('}', "}}"))
    } else {
        format!("{key}={value};")
    }
}

/// Add the user and password to a connection string.
pub fn connection_string(base: &str, user: &str, password: &str) -> String {
    let mut s = base.trim().trim_end_matches(';').to_string();
    s.push(';');
    if !user.is_empty() {
        s.push_str(&attribute("UID", user));
    }
    if !password.is_empty() {
        s.push_str(&attribute("PWD", password));
    }
    s
}

/// A connection string for a database or spreadsheet file.
pub fn file_connection_string(path: &str) -> Option<String> {
    let lower = path.to_ascii_lowercase();
    let driver = if lower.ends_with(".mdb") || lower.ends_with(".accdb") {
        "Microsoft Access Driver (*.mdb, *.accdb)"
    } else if lower.ends_with(".xls") || lower.ends_with(".xlsx") {
        "Microsoft Excel Driver (*.xls, *.xlsx, *.xlsm, *.xlsb)"
    } else {
        return None;
    };
    Some(format!("Driver={{{driver}}};{}", attribute("DBQ", path)))
}

fn connect<'a>(env: &'a Environment, text: &str) -> Result<Connection<'a>> {
    env.connect_with_connection_string(text, ConnectionOptions { login_timeout_sec: Some(15), packet_size: None }).map_err(error)
}

/// A table or view of the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OdbcTable {
    pub catalog: String,
    pub schema: String,
    pub name: String,
    pub view: bool,
}

/// The quoted name, with the schema when there is one.
pub fn quote(quote_char: char, name: &str) -> String {
    let close = if quote_char == '[' { ']' } else { quote_char };
    format!("{quote_char}{}{close}", name.replace(close, &format!("{close}{close}")))
}

/// Connection facts and the tables of a source.
#[derive(Debug, Clone)]
pub struct Source {
    pub quote: char,
    pub tables: Vec<OdbcTable>,
}

impl Source {
    pub fn table_sql(&self, t: &OdbcTable) -> String {
        match t.schema.is_empty() {
            true => quote(self.quote, &t.name),
            false => format!("{}.{}", quote(self.quote, &t.schema), quote(self.quote, &t.name)),
        }
    }
}

fn text<const N: usize>(v: &odbc_api::parameter::VarCharArray<N>) -> String {
    v.as_bytes().map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default()
}

pub fn open(connection: &str) -> Result<Source> {
    let env = Environment::new().map_err(error)?;
    let conn = connect(&env, connection)?;
    let quote = conn.identifier_quote_char().ok().flatten().filter(|c| !c.is_whitespace()).unwrap_or('"');
    let mut tables = Vec::new();
    for row in conn.tables("", "", "", "TABLE,VIEW").map_err(error)? {
        let row = row.map_err(error)?;
        let kind = text(&row.table_type);
        let schema = text(&row.schema);
        if kind.contains("SYSTEM") || matches!(schema.as_str(), "sys" | "INFORMATION_SCHEMA" | "information_schema" | "pg_catalog") {
            continue;
        }
        tables.push(OdbcTable { catalog: text(&row.catalog), schema, name: text(&row.table), view: kind.contains("VIEW") });
    }
    Ok(Source { quote, tables })
}

fn col_type(t: DataType) -> ColType {
    let len = |l: Option<std::num::NonZeroUsize>| l.map(|n| n.get() as u32);
    let text = |l: Option<std::num::NonZeroUsize>| match len(l) {
        Some(n) if n <= 4000 => ColType::Text(n),
        _ => ColType::LongText,
    };
    match t {
        DataType::Bit => ColType::Bool,
        DataType::TinyInt | DataType::SmallInt | DataType::Integer => ColType::Int,
        DataType::BigInt => ColType::BigInt,
        DataType::Numeric { precision, scale } | DataType::Decimal { precision, scale } => {
            let p = (precision as u32).clamp(1, 65);
            ColType::Decimal(p, (scale.max(0) as u32).min(30).min(p))
        }
        DataType::Float { .. } | DataType::Real | DataType::Double => ColType::Double,
        DataType::Date => ColType::Date,
        DataType::Time { .. } => ColType::Time,
        DataType::Timestamp { .. } => ColType::DateTime,
        DataType::Char { length } | DataType::Varchar { length } | DataType::WChar { length } | DataType::WVarchar { length } => {
            text(length)
        }
        DataType::Binary { .. } | DataType::Varbinary { .. } | DataType::LongVarbinary { .. } => ColType::Binary,
        _ => ColType::LongText,
    }
}

/// Columns, primary key, unique indexes aside, and foreign keys of a table.
pub fn describe(connection: &str, source: &Source, table: &OdbcTable, dialect: crate::engine::Dialect) -> Result<NewTable> {
    let env = Environment::new().map_err(error)?;
    let conn = connect(&env, connection)?;
    let mut columns: Vec<NewColumn> = Vec::new();
    {
        let sql = format!("SELECT * FROM {} WHERE 1=0", source.table_sql(table));
        let Some(mut cursor) = conn.execute(&sql, (), None).map_err(error)? else {
            return Err(Error::invalid(format!("ODBC: {} has no columns", table.name)));
        };
        for i in 1..=cursor.num_result_cols().map_err(error)? as u16 {
            let name = cursor.col_name(i).map_err(error)?;
            let ty = col_type(cursor.col_data_type(i).map_err(error)?);
            let mut c = NewColumn::of(&name, ty, dialect);
            c.not_null = matches!(cursor.col_nullability(i).map_err(error)?, odbc_api::Nullability::NoNulls);
            columns.push(c);
        }
    }
    // Keys are optional: not every driver can report them.
    let catalog = Some(table.catalog.as_str()).filter(|c| !c.is_empty());
    let schema = Some(table.schema.as_str()).filter(|c| !c.is_empty());
    if let Ok(rows) = conn.primary_keys(catalog, schema, &table.name) {
        for row in rows.flatten() {
            let name = text(&row.column);
            if let Some(c) = columns.iter_mut().find(|c| c.name == name) {
                c.primary = true;
                c.not_null = true;
            }
        }
    }
    let mut foreign_keys: Vec<ForeignKeyDef> = Vec::new();
    if let Ok(rows) = conn.foreign_keys("", "", "", &table.catalog, &table.schema, &table.name) {
        for row in rows.flatten() {
            let (name, column, parent, parent_column) =
                (text(&row.fk_name), text(&row.fk_column), text(&row.pk_table), text(&row.pk_column));
            match foreign_keys.iter_mut().find(|f| f.name == name) {
                Some(f) => {
                    f.columns.push(column);
                    f.ref_columns.push(parent_column);
                }
                None => foreign_keys.push(ForeignKeyDef {
                    name,
                    columns: vec![column],
                    ref_table: parent,
                    ref_columns: vec![parent_column],
                    ..Default::default()
                }),
            }
        }
    }
    let engine = if dialect == crate::engine::Dialect::MySql { "InnoDB".into() } else { String::new() };
    Ok(NewTable { columns, engine, indexes: Vec::<IndexDef>::new(), foreign_keys })
}

/// Read the columns of a query, then stream up to `limit` rows.
fn read(
    conn: &Connection<'_>,
    sql: &str,
    limit: u64,
    columns: impl FnOnce(Vec<String>),
    mut row: impl FnMut(Record) -> bool,
) -> Result<()> {
    let Some(mut cursor) = conn.execute(sql, (), None).map_err(error)? else {
        return Err(Error::invalid("ODBC: the statement returns no rows"));
    };
    let n = cursor.num_result_cols().map_err(error)? as u16;
    let mut names = Vec::new();
    let mut binary = Vec::new();
    for i in 1..=n {
        names.push(cursor.col_name(i).map_err(error)?);
        binary.push(col_type(cursor.col_data_type(i).map_err(error)?) == ColType::Binary);
    }
    columns(names);
    let mut wide: Vec<u16> = Vec::with_capacity(1024);
    let mut bytes: Vec<u8> = Vec::with_capacity(1024);
    let mut line = 0;
    while line < limit {
        let Some(mut r) = cursor.next_row().map_err(error)? else { break };
        line += 1;
        let mut values = Vec::with_capacity(n as usize);
        for i in 1..=n {
            values.push(if binary[i as usize - 1] {
                match r.get_binary(i, &mut bytes).map_err(error)? {
                    true => Cell::Bytes(bytes.clone()),
                    false => Cell::Null,
                }
            } else {
                match r.get_wide_text(i, &mut wide).map_err(error)? {
                    true => Cell::Text(String::from_utf16_lossy(&wide)),
                    false => Cell::Null,
                }
            });
        }
        if !row(Record { line, values }) {
            break;
        }
    }
    Ok(())
}

/// Columns and the first `limit` rows of a query.
pub fn preview(connection: &str, sql: &str, limit: u64) -> Result<(Vec<String>, Vec<Record>)> {
    let env = Environment::new().map_err(error)?;
    let conn = connect(&env, connection)?;
    let (mut names, mut rows) = (Vec::new(), Vec::new());
    read(
        &conn,
        sql,
        limit,
        |c| names = c,
        |r| {
            rows.push(r);
            true
        },
    )?;
    Ok((names, rows))
}

/// Stream the rows of a query from a thread. Must be called inside tokio.
pub async fn stream(connection: String, sql: String) -> Result<(Vec<String>, RowSource)> {
    let (ready, columns) = tokio::sync::oneshot::channel::<Result<Vec<String>>>();
    let (send, receive) = mpsc::channel(1024);
    tokio::task::spawn_blocking(move || {
        let mut ready = Some(ready);
        let result = (|| {
            let env = Environment::new().map_err(error)?;
            let conn = connect(&env, &connection)?;
            read(
                &conn,
                &sql,
                u64::MAX,
                |c| {
                    if let Some(r) = ready.take() {
                        let _ = r.send(Ok(c));
                    }
                },
                |r| send.blocking_send(Ok(r)).is_ok(),
            )
        })();
        if let Err(e) = result {
            match ready.take() {
                Some(r) => {
                    let _ = r.send(Err(e));
                }
                None => {
                    let _ = send.blocking_send(Err(e));
                }
            }
        }
    });
    let columns = columns.await.map_err(|_| Error::invalid("ODBC: the source was closed"))??;
    Ok((columns, RowSource::Channel(receive)))
}

/// Run statements on the source (actions after an import).
pub fn execute(connection: &str, statements: &[String]) -> Result<()> {
    let env = Environment::new().map_err(error)?;
    let conn = connect(&env, connection)?;
    conn.set_autocommit(false).map_err(error)?;
    for s in statements {
        if let Err(e) = conn.execute(s, (), None) {
            let _ = conn.rollback();
            return Err(error(e));
        }
    }
    conn.commit().map_err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_strings_and_quoting() {
        assert_eq!(connection_string("DSN=x;", "sa", "a;b}c"), "DSN=x;UID=sa;PWD={a;b}}c};");
        assert_eq!(connection_string("DSN=x", "", ""), "DSN=x;");
        assert!(file_connection_string("C:\\a b\\db.ACCDB").unwrap().starts_with("Driver={Microsoft Access"));
        assert!(file_connection_string("x.txt").is_none());
        assert_eq!(quote('"', "a\"b"), "\"a\"\"b\"");
        assert_eq!(quote('[', "a]b"), "[a]]b]");
    }
}
