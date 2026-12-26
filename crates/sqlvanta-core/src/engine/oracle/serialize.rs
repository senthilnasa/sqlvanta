//! The driver cannot fetch `JSON` or `VECTOR` columns, nor, with time zone
//! files other than the server's, `TIMESTAMP WITH TIME ZONE` values of a named
//! region. A query that returns one is run again with those columns turned into
//! text by the server.

use ::oracle::sql_type::{OracleType, ToSql};
use ::oracle::Connection as Client;

use super::map_err;
use crate::engine::Dialect;
use crate::{Error, Result};

/// `DBMS_SQL`'s numbers for the types.
const JSON: &str = "119";
const VECTOR: &str = "127";
const TIMESTAMP_TZ: &str = "181";

pub(super) fn needed(e: &::oracle::Error) -> bool {
    let e = e.to_string();
    e.contains("unsupported Oracle type JSON") || e.contains("unsupported Oracle type VECTOR") || e.contains("ORA-01805")
}

/// The query around `sql`, and for each column the type it really has when it
/// was turned into text.
pub(super) fn rewrite(c: &Client, sql: &str) -> Result<(String, Vec<Option<&'static str>>)> {
    // Parsing a query describes it without running it.
    let mut stmt = c
        .statement(
            "DECLARE h INTEGER := DBMS_SQL.OPEN_CURSOR; n INTEGER; d DBMS_SQL.DESC_TAB3; o CLOB; BEGIN \
             DBMS_SQL.PARSE(h, :1, DBMS_SQL.NATIVE); DBMS_SQL.DESCRIBE_COLUMNS3(h, n, d); \
             FOR i IN 1 .. n LOOP o := o || d(i).col_type || ' ' || d(i).col_name || CHR(10); END LOOP; \
             DBMS_SQL.CLOSE_CURSOR(h); :2 := o; END;",
        )
        .build()
        .map_err(map_err)?;
    stmt.bind(1, &(&sql.to_string(), &OracleType::CLOB)).map_err(map_err)?;
    stmt.bind(2, &OracleType::CLOB).map_err(map_err)?;
    let none: &[&dyn ToSql] = &[];
    stmt.execute(none).map_err(map_err)?;
    let described: Option<String> = stmt.bind_value(2).map_err(map_err)?;
    wrap(sql, &described.unwrap_or_default())
}

fn wrap(sql: &str, described: &str) -> Result<(String, Vec<Option<&'static str>>)> {
    let mut list = Vec::new();
    let mut types = Vec::new();
    for line in described.lines() {
        let Some((kind, name)) = line.split_once(' ') else { continue };
        let name = Dialect::Oracle.quote_ident(name);
        let (expr, real) = match kind {
            JSON => (format!("JSON_SERIALIZE({name} RETURNING CLOB) AS {name}"), Some("JSON")),
            VECTOR => (format!("VECTOR_SERIALIZE({name} RETURNING CLOB) AS {name}"), Some("VECTOR")),
            TIMESTAMP_TZ => (format!("TO_CHAR({name}) AS {name}"), Some("TIMESTAMP WITH TIME ZONE")),
            _ => (name, None),
        };
        list.push(expr);
        types.push(real);
    }
    if list.is_empty() {
        return Err(Error::invalid("A JSON or VECTOR column cannot be fetched here: use JSON_SERIALIZE or VECTOR_SERIALIZE"));
    }
    // The line break ends a trailing `--` comment.
    Ok((format!("SELECT {} FROM (\n{sql}\n)", list.join(", ")), types))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_unreadable_columns_change() {
        let (sql, types) = wrap("SELECT * FROM t -- x", "2 ID\n119 doc\n").unwrap();
        assert_eq!(sql, "SELECT \"ID\", JSON_SERIALIZE(\"doc\" RETURNING CLOB) AS \"doc\" FROM (\nSELECT * FROM t -- x\n)");
        assert_eq!(types, [None, Some("JSON")]);
        assert!(wrap("x", "").is_err());
    }
}
