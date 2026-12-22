//! Schema optimizer: propose the smallest column types that hold the data a
//! MySQL / MariaDB table has now (what `PROCEDURE ANALYSE` did).

use mysql_async::prelude::*;
use mysql_async::{Conn, Row};

use super::meta::{self, ColumnInfo};
use super::value::value_to_string;
use crate::sql::{qualified, quote_ident};
use crate::Result;

/// What the data of one column looks like.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnStats {
    pub rows: u64,
    pub nulls: u64,
    pub distinct: u64,
    /// Smallest and largest value (numbers) or length (text).
    pub min: i128,
    pub max: i128,
    /// Digits before and after the point (decimals); `after` is 0 for
    /// datetimes whose time is always midnight and 1 otherwise.
    pub before: u32,
    pub after: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub column: String,
    pub current: String,
    /// The proposed type; equals `current` when nothing is smaller.
    pub proposed: String,
    /// The column is nullable but holds no NULL.
    pub not_null: bool,
    pub distinct: u64,
}

fn int_type(min: i128, max: i128) -> (&'static str, bool) {
    let unsigned = min >= 0;
    let sizes: [(&str, i128); 4] = [("tinyint", 1 << 7), ("smallint", 1 << 15), ("mediumint", 1 << 23), ("int", 1 << 31)];
    let fits = |half: i128| if unsigned { max < half * 2 } else { min >= -half && max < half };
    (sizes.iter().find(|(_, h)| fits(*h)).map_or("bigint", |(n, _)| n), unsigned)
}

const INT_ORDER: [&str; 5] = ["tinyint", "smallint", "mediumint", "int", "bigint"];

/// The type that best fits `s`, or the current one.
pub fn propose(c: &ColumnInfo, s: &ColumnStats) -> String {
    let current = c.column_type.clone();
    if s.rows == s.nulls {
        return current;
    }
    let ty = c.data_type.to_ascii_lowercase();
    match ty.as_str() {
        "smallint" | "mediumint" | "int" | "bigint" => {
            let (t, unsigned) = int_type(s.min, s.max);
            let at = |x: &str| INT_ORDER.iter().position(|i| *i == x);
            if at(t) < at(&ty) {
                format!("{t}{}", if unsigned { " unsigned" } else { "" })
            } else {
                current
            }
        }
        "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" => {
            let max = s.max.max(1);
            if max > 16_000 {
                return current;
            }
            let new = if s.min == s.max && max <= 255 { format!("char({max})") } else { format!("varchar({max})") };
            let declared: Option<i128> = current.split(['(', ')']).nth(1).and_then(|n| n.parse().ok());
            if declared.is_some_and(|d| d <= max) {
                current
            } else {
                new
            }
        }
        "decimal" => {
            let after = s.after;
            let precision = (s.before + after).max(1);
            let new = format!("decimal({precision},{after})");
            let declared: Option<u32> = current.split(['(', ',']).nth(1).and_then(|n| n.trim_end_matches(')').parse().ok());
            if declared.is_some_and(|d| d > precision) {
                new
            } else {
                current
            }
        }
        "datetime" if s.after == 0 => "date".into(),
        _ => current,
    }
}

fn stats_sql(db: &str, table: &str, c: &ColumnInfo) -> String {
    let col = quote_ident(&c.name);
    let ty = c.data_type.to_ascii_lowercase();
    let (min, max, before, after) = if ty.ends_with("int") {
        (format!("MIN({col})"), format!("MAX({col})"), "0".into(), "0".into())
    } else if ty.contains("char") || ty.contains("text") {
        (format!("MIN(CHAR_LENGTH({col}))"), format!("MAX(CHAR_LENGTH({col}))"), "0".into(), "0".into())
    } else if ty == "decimal" {
        let digits = format!("CAST(ABS({col}) AS CHAR)");
        (
            "0".into(),
            "0".into(),
            format!("MAX(IF(ABS({col}) < 1, 0, LENGTH(SUBSTRING_INDEX({digits}, '.', 1))))"),
            format!("MAX(IF(LOCATE('.', {digits}) = 0, 0, LENGTH(TRIM(TRAILING '0' FROM SUBSTRING_INDEX({digits}, '.', -1)))))"),
        )
    } else if ty == "datetime" {
        ("0".into(), "0".into(), "0".into(), format!("MAX(TIME({col}) <> '00:00:00')"))
    } else {
        ("0".into(), "0".into(), "0".into(), "0".into())
    };
    format!(
        "SELECT COUNT(*), COUNT(*) - COUNT({col}), COUNT(DISTINCT {col}), {min}, {max}, {before}, {after} FROM {}",
        qualified(db, table)
    )
}

/// Analyse every column. Reads the whole table once per column.
pub async fn analyze(conn: &mut Conn, db: &str, table: &str) -> Result<Vec<Proposal>> {
    let mut out = Vec::new();
    for c in meta::columns(conn, db, table).await? {
        if c.is_generated() {
            continue;
        }
        let row: Option<Row> = conn.query_first(stats_sql(db, table, &c)).await?;
        let Some(row) = row else { continue };
        let n = |i: usize| row.as_ref(i).and_then(value_to_string).and_then(|v| v.parse::<i128>().ok()).unwrap_or(0);
        let s = ColumnStats {
            rows: n(0) as u64,
            nulls: n(1) as u64,
            distinct: n(2) as u64,
            min: n(3),
            max: n(4),
            before: n(5) as u32,
            after: n(6) as u32,
        };
        out.push(Proposal {
            proposed: propose(&c, &s),
            not_null: c.nullable && s.rows > 0 && s.nulls == 0,
            distinct: s.distinct,
            column: c.name,
            current: c.column_type,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(ty: &str) -> ColumnInfo {
        ColumnInfo { data_type: ty.split(['(', ' ']).next().unwrap().into(), column_type: ty.into(), ..Default::default() }
    }

    #[test]
    fn proposals() {
        let s = |min, max| ColumnStats { rows: 3, min, max, ..Default::default() };
        assert_eq!(propose(&col("int"), &s(0, 200)), "tinyint unsigned");
        assert_eq!(propose(&col("bigint"), &s(-1, 40_000)), "mediumint");
        assert_eq!(propose(&col("smallint"), &s(0, 70_000)), "smallint");
        assert_eq!(propose(&col("varchar(100)"), &s(3, 37)), "varchar(37)");
        assert_eq!(propose(&col("varchar(100)"), &s(2, 2)), "char(2)");
        assert_eq!(propose(&col("char(2)"), &s(2, 2)), "char(2)");
        assert_eq!(propose(&col("decimal(10,4)"), &ColumnStats { rows: 1, before: 2, after: 1, ..Default::default() }), "decimal(3,1)");
        assert_eq!(propose(&col("datetime"), &ColumnStats { rows: 1, ..Default::default() }), "date");
        assert_eq!(propose(&col("int"), &ColumnStats { rows: 2, nulls: 2, ..Default::default() }), "int");
    }
}
