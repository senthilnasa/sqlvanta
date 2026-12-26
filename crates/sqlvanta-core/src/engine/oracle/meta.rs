//! Schema metadata from the `ALL_*` views and `DBMS_METADATA`.

use std::collections::BTreeMap;

use ::oracle::sql_type::{OracleType, ToSql};

use super::{map_err, num, query, s, text, Bind, OraConn};
use crate::db::meta::{
    CheckInfo, ColumnInfo, DatabaseInfo, DbObjects, ForeignKeyInfo, IndexColumn, IndexInfo, ObjectKind, RoutineInfo, TableInfo, TriggerInfo,
};
use crate::engine::Dialect;
use crate::{Error, Result};

/// Marks a schema Oracle maintains itself, in [`DatabaseInfo::collation`].
pub const MAINTAINED: &str = "oracle-maintained";

pub(super) fn quote(name: &str) -> String {
    Dialect::Oracle.quote_ident(name)
}

pub(super) fn qualified(owner: &str, name: &str) -> String {
    Dialect::Oracle.qualified(owner, name)
}

/// `"X" IS NOT NULL`, the constraint behind every `NOT NULL` column.
pub(crate) fn is_not_null_check(clause: &str) -> bool {
    not_null_column(clause).is_some()
}

/// The column of such a constraint.
pub(crate) fn not_null_column(clause: &str) -> Option<&str> {
    let (column, rest) = clause.trim().strip_prefix('"')?.split_once('"')?;
    rest.trim().eq_ignore_ascii_case("IS NOT NULL").then_some(column)
}

/// Makes a column of a table mandatory. `DBMS_METADATA` leaves `NOT NULL` out
/// when constraints are switched off, so it is written on its own; `name` is
/// the constraint's, when the user gave one.
pub(crate) fn set_not_null(table: &str, column: &str, name: &str, validated: bool) -> String {
    let named = if name.is_empty() { String::new() } else { format!("CONSTRAINT {} ", quote(name)) };
    let state = if validated { "" } else { " ENABLE NOVALIDATE" };
    format!("ALTER TABLE {} MODIFY ({} {named}NOT NULL{state})", quote(table), quote(column))
}

/// The declared type, from the catalog's parts.
fn column_type(data_type: &str, length: u64, chars: u64, char_used: &str, precision: Option<u64>, scale: Option<i64>) -> String {
    match data_type {
        "VARCHAR2" | "CHAR" => {
            format!("{data_type}({} {})", if char_used == "C" { chars } else { length }, if char_used == "C" { "CHAR" } else { "BYTE" })
        }
        "NVARCHAR2" | "NCHAR" => format!("{data_type}({chars})"),
        "RAW" => format!("RAW({length})"),
        "FLOAT" => precision.map(|p| format!("FLOAT({p})")).unwrap_or_else(|| "FLOAT".into()),
        "NUMBER" => match (precision, scale) {
            (Some(p), Some(0)) => format!("NUMBER({p})"),
            (Some(p), Some(s)) => format!("NUMBER({p},{s})"),
            (None, Some(0)) => "INTEGER".into(),
            (None, Some(s)) => format!("NUMBER(*,{s})"),
            _ => "NUMBER".into(),
        },
        other => other.to_string(),
    }
}

/// Columns of one owner's tables and views; the first value is the table.
fn columns_sql(one_table: bool, invisible: bool, major: u16) -> String {
    // Identity columns came with 12.1.
    let identity = if major >= 12 {
        "(SELECT i.generation_type FROM all_tab_identity_cols i WHERE i.owner = c.owner AND i.table_name = c.table_name \
         AND i.column_name = c.column_name)"
    } else {
        "CAST(NULL AS VARCHAR2(20))"
    };
    format!(
        "SELECT c.table_name, c.column_name, c.data_type, c.data_length, c.char_length, c.char_used, c.data_precision, \
         c.data_scale, c.nullable, c.data_default, c.virtual_column, {identity}, m.comments \
         FROM all_tab_cols c LEFT JOIN all_col_comments m ON m.owner = c.owner AND m.table_name = c.table_name \
         AND m.column_name = c.column_name \
         WHERE c.owner = :1 AND {} AND c.table_name NOT LIKE 'BIN$%'{} \
         ORDER BY c.table_name, c.column_id",
        // Invisible columns are hidden ones that the user made.
        if invisible {
            "c.hidden_column = 'YES' AND c.user_generated = 'YES' AND c.column_name NOT LIKE 'SYS\\_%' ESCAPE '\\'"
        } else {
            "c.hidden_column = 'NO'"
        },
        if one_table { " AND c.table_name = :2" } else { "" }
    )
}

fn column_from_row(r: &[Option<String>], ordinal: u32) -> ColumnInfo {
    let int = |i: usize| r[i].as_deref().and_then(|v| v.parse::<i64>().ok());
    let data_type = s(r, 2);
    let generated = s(r, 10) == "YES";
    let identity = s(r, 11);
    let default = r[9].as_deref().map(str::trim).filter(|d| !d.is_empty()).map(str::to_string);
    let extra = match identity.as_str() {
        _ if generated => "VIRTUAL GENERATED",
        "ALWAYS" => "auto_increment identity always",
        "BY DEFAULT" => "auto_increment identity by default",
        _ => "",
    };
    ColumnInfo {
        name: s(r, 1),
        column_type: column_type(&data_type, num(r, 3), num(r, 4), &s(r, 5), int(6).map(|v| v as u64), int(7)),
        data_type,
        nullable: s(r, 8) != "N",
        // An identity's default is its hidden sequence.
        default: if generated || !identity.is_empty() { None } else { default.clone() },
        extra: extra.to_string(),
        key: String::new(),
        comment: s(r, 12),
        charset: String::new(),
        collation: String::new(),
        generation_expression: if generated { default.unwrap_or_default() } else { String::new() },
        ordinal,
    }
}

/// Which `DBMS_METADATA` type and `ALL_SOURCE` types a kind has.
fn metadata_type(kind: ObjectKind) -> Result<&'static str> {
    Ok(match kind {
        ObjectKind::Table => "TABLE",
        ObjectKind::View => "VIEW",
        ObjectKind::MaterializedView => "MATERIALIZED_VIEW",
        ObjectKind::Procedure => "PROCEDURE",
        ObjectKind::Function => "FUNCTION",
        ObjectKind::Package => "PACKAGE",
        ObjectKind::Trigger => "TRIGGER",
        ObjectKind::Sequence => "SEQUENCE",
        ObjectKind::Synonym => "SYNONYM",
        ObjectKind::Event => return Err(crate::engine::unsupported(crate::profile::EngineKind::Oracle, "events")),
    })
}

/// `DBMS_METADATA.GET_DDL`, tidied: no storage clauses, statements ended.
pub(crate) fn get_ddl(c: &::oracle::Connection, kind: &str, owner: &str, name: &str) -> Result<String> {
    super::execute(
        c,
        "BEGIN DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'SQLTERMINATOR', TRUE); \
         DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'PRETTY', TRUE); \
         DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'SEGMENT_ATTRIBUTES', FALSE); END;",
        &[],
    )?;
    let mut stmt = c.statement("SELECT DBMS_METADATA.GET_DDL(:1, :2, :3) FROM dual").build().map_err(map_err)?;
    stmt.bind(1, &(&kind.to_string(), &OracleType::Varchar2(30))).map_err(map_err)?;
    stmt.bind(2, &(&name.to_string(), &OracleType::Varchar2(261))).map_err(map_err)?;
    stmt.bind(3, &(&owner.to_string(), &OracleType::Varchar2(261))).map_err(map_err)?;
    let none: &[&dyn ToSql] = &[];
    let row = stmt.query_row(none).map_err(map_err)?;
    let ddl: String = row.get(0).map_err(map_err)?;
    // Lines carry the indentation of the server's own layout.
    Ok(ddl.trim_matches(['\n', ' ']).lines().map(str::trim_end).collect::<Vec<_>>().join("\n"))
}

impl OraConn {
    pub async fn list_databases(&mut self) -> Result<Vec<DatabaseInfo>> {
        // ORACLE_MAINTAINED exists from 12c.
        let flag = if self.major >= 12 { "oracle_maintained" } else { "'N'" };
        let rows = self.rows(format!("SELECT username, {flag} FROM all_users ORDER BY username"), Vec::new()).await?;
        Ok(rows
            .iter()
            .map(|r| DatabaseInfo {
                name: s(r, 0),
                charset: String::new(),
                collation: if s(r, 1) == "Y" || crate::db::meta::is_oracle_system(&s(r, 0)) { MAINTAINED.into() } else { String::new() },
            })
            .collect())
    }

    pub async fn list_objects(&mut self, db: &str) -> Result<DbObjects> {
        let owner = db.to_string();
        let major = self.major;
        self.call(move |c| {
            let p = [text(&owner)];
            let tables = query(
                c,
                "SELECT t.table_name, CASE WHEN t.temporary = 'Y' THEN 'temporary' WHEN t.partitioned = 'YES' THEN 'partitioned' \
                 WHEN t.iot_type IS NOT NULL THEN 'index organized' END, t.num_rows, t.num_rows * t.avg_row_len, m.comments \
                 FROM all_tables t LEFT JOIN all_tab_comments m ON m.owner = t.owner AND m.table_name = t.table_name \
                 WHERE t.owner = :1 AND t.secondary = 'N' AND t.nested = 'NO' AND t.table_name NOT LIKE 'BIN$%' \
                 AND (t.iot_type IS NULL OR t.iot_type = 'IOT') \
                 AND NOT EXISTS (SELECT 1 FROM all_mviews v WHERE v.owner = t.owner AND v.mview_name = t.table_name) \
                 ORDER BY t.table_name",
                &p,
            )?
            .iter()
            .map(|r| TableInfo { name: s(r, 0), engine: s(r, 1), rows: num(r, 2), data_length: num(r, 3), comment: s(r, 4), ..Default::default() })
            .collect();
            let names = |sql: &str| -> Result<Vec<String>> { Ok(query(c, sql, &p)?.iter().map(|r| s(r, 0)).collect()) };
            let views = names("SELECT view_name FROM all_views WHERE owner = :1 ORDER BY view_name")?;
            let materialized_views = names("SELECT mview_name FROM all_mviews WHERE owner = :1 ORDER BY mview_name")?;
            let mut procedures = Vec::new();
            let mut functions = Vec::new();
            let mut packages = Vec::new();
            for r in query(
                c,
                "SELECT object_name, object_type, status FROM all_objects WHERE owner = :1 \
                 AND object_type IN ('PROCEDURE', 'FUNCTION', 'PACKAGE') ORDER BY object_name",
                &p,
            )? {
                let comment = if s(&r, 2) == "VALID" { String::new() } else { "invalid".to_string() };
                let info = RoutineInfo { name: s(&r, 0), returns: String::new(), definer: owner.clone(), comment };
                match s(&r, 1).as_str() {
                    "PROCEDURE" => procedures.push(info),
                    "FUNCTION" => functions.push(info),
                    _ => packages.push(info.name),
                }
            }
            let triggers = query(
                c,
                "SELECT trigger_name, table_name, trigger_type, triggering_event FROM all_triggers \
                 WHERE owner = :1 AND trigger_name NOT LIKE 'BIN$%' ORDER BY trigger_name",
                &p,
            )?
            .iter()
            .map(|r| {
                let kind = s(r, 2);
                let timing = ["INSTEAD OF", "BEFORE", "AFTER", "COMPOUND"].into_iter().find(|t| kind.starts_with(t)).unwrap_or("");
                TriggerInfo { name: s(r, 0), table: s(r, 1), timing: timing.into(), event: s(r, 3).trim().into() }
            })
            .collect();
            // The sequences behind identity columns are the server's business.
            let sequences = names(
                "SELECT sequence_name FROM all_sequences WHERE sequence_owner = :1 AND sequence_name NOT LIKE 'ISEQ$$%' ORDER BY sequence_name",
            )?;
            let synonyms = names("SELECT synonym_name FROM all_synonyms WHERE owner = :1 ORDER BY synonym_name")?;
            let _ = major;
            Ok(DbObjects {
                tables,
                views,
                procedures,
                functions,
                triggers,
                materialized_views,
                packages,
                sequences,
                synonyms,
                ..Default::default()
            })
        })
        .await
    }

    /// Columns without the key markers.
    pub(crate) async fn bare_columns(&mut self, db: &str, table: Option<&str>) -> Result<Vec<(String, ColumnInfo)>> {
        let mut binds = vec![text(db)];
        binds.extend(table.map(text));
        let rows = self.rows(columns_sql(table.is_some(), false, self.major), binds).await?;
        let mut out: Vec<(String, ColumnInfo)> = Vec::with_capacity(rows.len());
        let mut n = 0;
        for r in &rows {
            let t = s(r, 0);
            n = if out.last().is_some_and(|(last, _)| *last == t) { n + 1 } else { 1 };
            out.push((t, column_from_row(r, n)));
        }
        Ok(out)
    }

    /// The `INVISIBLE` columns of a table, which `SELECT *` and the other
    /// column lists leave out.
    pub(crate) async fn invisible_columns(&mut self, db: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let rows = self.rows(columns_sql(true, true, self.major), vec![text(db), text(table)]).await?;
        Ok(rows.iter().enumerate().map(|(n, r)| column_from_row(r, n as u32 + 1)).collect())
    }

    /// `(table, column, PRI | UNI | MUL)` for one table or a whole schema.
    async fn key_marks(&mut self, db: &str, table: Option<&str>) -> Result<BTreeMap<(String, String), &'static str>> {
        let mut binds = vec![text(db)];
        binds.extend(table.map(text));
        let filter = if table.is_some() { " AND i.table_name = :2" } else { "" };
        let rows = self
            .rows(
                format!(
                    "SELECT i.table_name, c.column_name, i.uniqueness, k.constraint_type, c.column_position, \
                     COUNT(*) OVER (PARTITION BY i.owner, i.index_name) \
                     FROM all_indexes i JOIN all_ind_columns c ON c.index_owner = i.owner AND c.index_name = i.index_name \
                     LEFT JOIN all_constraints k ON k.owner = i.table_owner AND k.table_name = i.table_name \
                     AND k.index_name = i.index_name AND k.constraint_type = 'P' \
                     WHERE i.table_owner = :1{filter}"
                ),
                binds,
            )
            .await?;
        let rank = |m: &str| match m {
            "PRI" => 3,
            "UNI" => 2,
            _ => 1,
        };
        let mut out: BTreeMap<(String, String), &'static str> = BTreeMap::new();
        for r in &rows {
            let mark = if s(r, 3) == "P" {
                "PRI"
            } else if num(r, 4) != 1 {
                continue;
            } else if s(r, 2) == "UNIQUE" && num(r, 5) == 1 {
                "UNI"
            } else {
                "MUL"
            };
            let e = out.entry((s(r, 0), s(r, 1))).or_insert(mark);
            if rank(mark) > rank(e) {
                *e = mark;
            }
        }
        Ok(out)
    }

    pub async fn columns(&mut self, db: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let marks = self.key_marks(db, Some(table)).await?;
        Ok(self
            .bare_columns(db, Some(table))
            .await?
            .into_iter()
            .map(|(t, mut c)| {
                c.key = marks.get(&(t, c.name.clone())).copied().unwrap_or("").into();
                c
            })
            .collect())
    }

    pub async fn all_columns(&mut self, db: &str) -> Result<BTreeMap<String, Vec<ColumnInfo>>> {
        let marks = self.key_marks(db, None).await?;
        let mut map: BTreeMap<String, Vec<ColumnInfo>> = BTreeMap::new();
        for (t, mut c) in self.bare_columns(db, None).await? {
            c.key = marks.get(&(t.clone(), c.name.clone())).copied().unwrap_or("").into();
            map.entry(t).or_default().push(c);
        }
        Ok(map)
    }

    /// Indexes with their real names; `.1` = backs the primary key, `.2` =
    /// backs a unique constraint.
    pub(super) async fn indexes_raw(&mut self, db: &str, table: &str) -> Result<Vec<(IndexInfo, bool, bool)>> {
        let rows = self
            .rows(
                "SELECT i.index_name, i.uniqueness, i.index_type, c.column_name, c.descend, k.constraint_type, e.column_expression \
                 FROM all_indexes i JOIN all_ind_columns c ON c.index_owner = i.owner AND c.index_name = i.index_name \
                 LEFT JOIN all_ind_expressions e ON e.index_owner = c.index_owner AND e.index_name = c.index_name \
                 AND e.column_position = c.column_position \
                 LEFT JOIN all_constraints k ON k.owner = i.table_owner AND k.table_name = i.table_name \
                 AND k.index_name = i.index_name AND k.constraint_type IN ('P', 'U') \
                 WHERE i.table_owner = :1 AND i.table_name = :2 AND i.index_type <> 'LOB' \
                 ORDER BY i.index_name, c.column_position",
                vec![text(db), text(table)],
            )
            .await?;
        let mut out: Vec<(IndexInfo, bool, bool)> = Vec::new();
        for r in &rows {
            let name = s(r, 0);
            // A descending key column is stored as an expression of its name.
            let expr = s(r, 6);
            let column = match expr.strip_prefix('"').and_then(|e| e.strip_suffix('"')) {
                Some(plain) if !plain.contains('"') => plain.to_string(),
                _ if expr.is_empty() => s(r, 3),
                _ => expr,
            };
            let col = IndexColumn { name: column, sub_part: None, descending: s(r, 4) == "DESC" };
            if let Some((ix, ..)) = out.iter_mut().find(|(i, ..)| i.name == name) {
                ix.columns.push(col);
                continue;
            }
            let kind = s(r, 2);
            let index_type = if kind.contains("BITMAP") { "BITMAP" } else { "BTREE" };
            out.push((
                IndexInfo { name, unique: s(r, 1) == "UNIQUE", index_type: index_type.into(), columns: vec![col], comment: String::new() },
                s(r, 5) == "P",
                s(r, 5) == "U",
            ));
        }
        out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.name.cmp(&b.0.name)));
        Ok(out)
    }

    /// Indexes of a table. The primary key index is reported as `PRIMARY`.
    pub async fn indexes(&mut self, db: &str, table: &str) -> Result<Vec<IndexInfo>> {
        Ok(self
            .indexes_raw(db, table)
            .await?
            .into_iter()
            .map(|(mut i, pk, _)| {
                if pk {
                    i.name = "PRIMARY".into();
                }
                i
            })
            .collect())
    }

    async fn fks(&mut self, db: &str, table: Option<&str>) -> Result<Vec<ForeignKeyInfo>> {
        let mut binds = vec![text(db)];
        binds.extend(table.map(text));
        let filter = if table.is_some() { " AND c.table_name = :2" } else { "" };
        let rows = self
            .rows(
                format!(
                    "SELECT c.table_name, c.constraint_name, cc.column_name, r.owner, r.table_name, rc.column_name, c.delete_rule \
                     FROM all_constraints c \
                     JOIN all_cons_columns cc ON cc.owner = c.owner AND cc.constraint_name = c.constraint_name \
                     JOIN all_constraints r ON r.owner = c.r_owner AND r.constraint_name = c.r_constraint_name \
                     JOIN all_cons_columns rc ON rc.owner = r.owner AND rc.constraint_name = r.constraint_name AND rc.position = cc.position \
                     WHERE c.constraint_type = 'R' AND c.owner = :1 AND c.table_name NOT LIKE 'BIN$%'{filter} \
                     ORDER BY c.table_name, c.constraint_name, cc.position"
                ),
                binds,
            )
            .await?;
        let mut out: Vec<ForeignKeyInfo> = Vec::new();
        for r in &rows {
            let (t, name) = (s(r, 0), s(r, 1));
            if let Some(fk) = out.iter_mut().find(|f| f.name == name && f.table == t) {
                fk.columns.push(s(r, 2));
                fk.ref_columns.push(s(r, 5));
                continue;
            }
            out.push(ForeignKeyInfo {
                name,
                table: t,
                columns: vec![s(r, 2)],
                ref_schema: s(r, 3),
                ref_table: s(r, 4),
                ref_columns: vec![s(r, 5)],
                on_update: "NO ACTION".into(),
                on_delete: s(r, 6),
            });
        }
        Ok(out)
    }

    pub async fn foreign_keys(&mut self, db: &str, table: &str) -> Result<Vec<ForeignKeyInfo>> {
        self.fks(db, Some(table)).await
    }

    pub async fn all_foreign_keys(&mut self, db: &str) -> Result<Vec<ForeignKeyInfo>> {
        self.fks(db, None).await
    }

    pub async fn check_constraints(&mut self, db: &str, table: &str) -> Result<Vec<CheckInfo>> {
        let rows = self
            .rows(
                "SELECT constraint_name, search_condition FROM all_constraints \
                 WHERE constraint_type = 'C' AND owner = :1 AND table_name = :2 ORDER BY constraint_name",
                vec![text(db), text(table)],
            )
            .await?;
        Ok(rows.iter().map(|r| CheckInfo { name: s(r, 0), clause: s(r, 1) }).filter(|c| !is_not_null_check(&c.clause)).collect())
    }

    pub async fn primary_key(&mut self, db: &str, table: &str) -> Result<Vec<String>> {
        let ix = self.indexes_raw(db, table).await?;
        if let Some((pk, ..)) = ix.iter().find(|(_, p, _)| *p) {
            return Ok(pk.columns.iter().map(|c| c.name.clone()).collect());
        }
        // A unique index over NOT NULL columns identifies rows as well.
        let cols = self.columns(db, table).await?;
        for (i, ..) in ix.iter().filter(|(i, ..)| i.unique) {
            if i.columns.iter().all(|ic| cols.iter().any(|c| c.name == ic.name && !c.nullable)) {
                return Ok(i.columns.iter().map(|c| c.name.clone()).collect());
            }
        }
        Ok(Vec::new())
    }

    pub async fn show_create(&mut self, kind: ObjectKind, db: &str, name: &str) -> Result<String> {
        let wanted = metadata_type(kind)?;
        let (owner, object) = (db.to_string(), name.to_string());
        let ddl = self.call(move |c| get_ddl(c, wanted, &owner, &object)).await;
        match ddl {
            Ok(mut ddl) => {
                if kind == ObjectKind::Table {
                    ddl.push_str(&self.table_extras(db, name).await?);
                }
                Ok(ddl)
            }
            // Without the right to read other schemas' metadata (or the
            // package), put it together from the dictionary views.
            Err(e) => self.ddl_from_catalog(kind, db, name).await.map_err(|_| e),
        }
    }

    /// Indexes and comments, which `GET_DDL('TABLE')` leaves out.
    async fn table_extras(&mut self, db: &str, table: &str) -> Result<String> {
        let mut out = String::new();
        let t = qualified(db, table);
        for (ix, pk, unique) in self.indexes_raw(db, table).await? {
            if pk || unique {
                continue;
            }
            let kind = if ix.unique {
                "UNIQUE "
            } else if ix.index_type == "BITMAP" {
                "BITMAP "
            } else {
                ""
            };
            let cols: Vec<String> = ix
                .columns
                .iter()
                .map(|c| {
                    let name = if c.name.contains(['(', '"', ' ']) { c.name.clone() } else { quote(&c.name) };
                    format!("{name}{}", if c.descending { " DESC" } else { "" })
                })
                .collect();
            out.push_str(&format!("\nCREATE {kind}INDEX {} ON {t} ({});", qualified(db, &ix.name), cols.join(", ")));
        }
        let lit = |v: &str| Dialect::Oracle.quote_literal(v);
        let comment =
            self.rows("SELECT comments FROM all_tab_comments WHERE owner = :1 AND table_name = :2", vec![text(db), text(table)]).await?;
        if let Some(c) = comment.first().and_then(|r| r[0].clone()) {
            out.push_str(&format!("\nCOMMENT ON TABLE {t} IS {};", lit(&c)));
        }
        for c in self.columns(db, table).await?.iter().filter(|c| !c.comment.is_empty()) {
            out.push_str(&format!("\nCOMMENT ON COLUMN {t}.{} IS {};", quote(&c.name), lit(&c.comment)));
        }
        Ok(out)
    }

    async fn ddl_from_catalog(&mut self, kind: ObjectKind, db: &str, name: &str) -> Result<String> {
        let p = || vec![text(db), text(name)];
        let missing = || Error::invalid(format!("The definition of {db}.{name} is not visible to this user"));
        let q = qualified(db, name);
        Ok(match kind {
            ObjectKind::Table => {
                let design = self.table_design(db, name).await?;
                let stmts = self.design_sql(db, None, &design)?;
                if stmts.is_empty() {
                    return Err(missing());
                }
                stmts.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n")
            }
            ObjectKind::View => {
                let r = self.rows("SELECT text FROM all_views WHERE owner = :1 AND view_name = :2", p()).await?;
                let body = r.first().and_then(|r| r[0].clone()).ok_or_else(missing)?;
                format!("CREATE OR REPLACE VIEW {q} AS\n{};", body.trim_end())
            }
            ObjectKind::MaterializedView => {
                let r = self.rows("SELECT query FROM all_mviews WHERE owner = :1 AND mview_name = :2", p()).await?;
                let body = r.first().and_then(|r| r[0].clone()).ok_or_else(missing)?;
                format!("CREATE MATERIALIZED VIEW {q} AS\n{};", body.trim_end())
            }
            ObjectKind::Sequence => {
                let r = self
                    .rows(
                        "SELECT min_value, max_value, increment_by, last_number, cache_size, cycle_flag FROM all_sequences \
                         WHERE sequence_owner = :1 AND sequence_name = :2",
                        p(),
                    )
                    .await?;
                let r = r.first().ok_or_else(missing)?;
                let cache = if num(r, 4) == 0 { "NOCACHE".to_string() } else { format!("CACHE {}", s(r, 4)) };
                let cycle = if s(r, 5) == "Y" { "CYCLE" } else { "NOCYCLE" };
                format!(
                    "CREATE SEQUENCE {q} MINVALUE {} MAXVALUE {} INCREMENT BY {} START WITH {} {cache} {cycle};",
                    s(r, 0),
                    s(r, 1),
                    s(r, 2),
                    s(r, 3)
                )
            }
            ObjectKind::Synonym => {
                let r = self
                    .rows("SELECT table_owner, table_name, db_link FROM all_synonyms WHERE owner = :1 AND synonym_name = :2", p())
                    .await?;
                let r = r.first().ok_or_else(missing)?;
                let owner = if s(r, 0).is_empty() { String::new() } else { format!("{}.", quote(&s(r, 0))) };
                let link = if s(r, 2).is_empty() { String::new() } else { format!("@{}", quote(&s(r, 2))) };
                format!("CREATE OR REPLACE SYNONYM {q} FOR {owner}{}{link};", quote(&s(r, 1)))
            }
            _ => {
                let types: &[&str] = match kind {
                    ObjectKind::Package => &["PACKAGE", "PACKAGE BODY"],
                    ObjectKind::Procedure => &["PROCEDURE"],
                    ObjectKind::Function => &["FUNCTION"],
                    ObjectKind::Trigger => &["TRIGGER"],
                    _ => return Err(missing()),
                };
                let mut out = Vec::new();
                for t in types {
                    let binds: Vec<Bind> = vec![text(db), text(name), text(t)];
                    let lines =
                        self.rows("SELECT text FROM all_source WHERE owner = :1 AND name = :2 AND type = :3 ORDER BY line", binds).await?;
                    if !lines.is_empty() {
                        let body: String = lines.iter().map(|r| s(r, 0)).collect();
                        out.push(format!("CREATE OR REPLACE {}\n/", body.trim_end()));
                    }
                }
                if out.is_empty() {
                    return Err(missing());
                }
                out.join("\n\n")
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_and_checks() {
        assert_eq!(column_type("NUMBER", 22, 0, "", Some(10), Some(2)), "NUMBER(10,2)");
        assert_eq!(column_type("NUMBER", 22, 0, "", None, Some(0)), "INTEGER");
        assert_eq!(column_type("NUMBER", 22, 0, "", None, None), "NUMBER");
        assert_eq!(column_type("VARCHAR2", 80, 20, "C", None, None), "VARCHAR2(20 CHAR)");
        assert!(is_not_null_check("\"ID\" IS NOT NULL"));
        assert!(!is_not_null_check("\"ID\" > 0 OR \"ID\" IS NOT NULL"));
    }
}
