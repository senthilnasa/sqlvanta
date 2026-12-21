//! Server administration for MySQL / MariaDB: processes, variables, status,
//! database and table maintenance operations.

use mysql_async::prelude::*;
use mysql_async::Conn;

use super::query::ResultSet;
use crate::sql::{qualified, quote_ident};
use crate::{Error, Result};

/// `information_schema.PROCESSLIST`, longest-running first.
pub async fn processlist(conn: &mut Conn) -> Result<ResultSet> {
    super::data::query_with_params(
        conn,
        "SELECT ID, USER, HOST, DB, COMMAND, TIME, STATE, LEFT(INFO, 2000) AS INFO \
         FROM information_schema.PROCESSLIST ORDER BY TIME DESC",
        vec![],
        0,
    )
    .await
}

/// Kill a connection (`query_only` = kill only its running statement).
pub async fn kill(conn: &mut Conn, id: u64, query_only: bool) -> Result<()> {
    let sql = if query_only {
        format!("KILL QUERY {id}")
    } else {
        format!("KILL CONNECTION {id}")
    };
    conn.query_drop(sql).await?;
    Ok(())
}

/// `SHOW GLOBAL VARIABLES` as `(name, value)`.
pub async fn variables(conn: &mut Conn, global: bool) -> Result<Vec<(String, String)>> {
    let sql = if global { "SHOW GLOBAL VARIABLES" } else { "SHOW SESSION VARIABLES" };
    let rows: Vec<(String, Option<String>)> = conn.query(sql).await?;
    Ok(rows.into_iter().map(|(k, v)| (k, v.unwrap_or_default())).collect())
}

/// `SHOW GLOBAL STATUS` as `(name, value)`.
pub async fn status(conn: &mut Conn) -> Result<Vec<(String, String)>> {
    let rows: Vec<(String, Option<String>)> = conn.query("SHOW GLOBAL STATUS").await?;
    Ok(rows.into_iter().map(|(k, v)| (k, v.unwrap_or_default())).collect())
}

fn check_word(w: &str, what: &str) -> Result<()> {
    if !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Ok(())
    } else {
        Err(Error::invalid(format!("Invalid {what} '{w}'")))
    }
}

pub fn create_database_sql(name: &str, charset: &str, collation: &str) -> Result<String> {
    crate::sql::ident::validate_ident(name).map_err(Error::invalid)?;
    let mut s = format!("CREATE DATABASE {}", quote_ident(name));
    if !charset.is_empty() {
        check_word(charset, "character set")?;
        s.push_str(&format!(" CHARACTER SET {charset}"));
    }
    if !collation.is_empty() {
        check_word(collation, "collation")?;
        s.push_str(&format!(" COLLATE {collation}"));
    }
    Ok(s)
}

pub fn alter_database_sql(name: &str, charset: &str, collation: &str) -> Result<String> {
    let mut s = format!("ALTER DATABASE {}", quote_ident(name));
    if charset.is_empty() && collation.is_empty() {
        return Err(Error::invalid("Nothing to change"));
    }
    if !charset.is_empty() {
        check_word(charset, "character set")?;
        s.push_str(&format!(" CHARACTER SET {charset}"));
    }
    if !collation.is_empty() {
        check_word(collation, "collation")?;
        s.push_str(&format!(" COLLATE {collation}"));
    }
    Ok(s)
}

pub fn drop_database_sql(name: &str) -> String {
    format!("DROP DATABASE {}", quote_ident(name))
}

/// MySQL and MariaDB have no `RENAME DATABASE`. Tables can be moved with
/// `RENAME TABLE`, but views, routines, triggers and events cannot. This
/// returns the statements for a database that contains only tables, and an
/// error explaining the alternative otherwise.
pub async fn rename_database_plan(conn: &mut Conn, from: &str, to: &str) -> Result<Vec<String>> {
    crate::sql::ident::validate_ident(to).map_err(Error::invalid)?;
    let objs = super::meta::list_objects(conn, from).await?;
    if !objs.views.is_empty() || !objs.procedures.is_empty() || !objs.functions.is_empty() || !objs.triggers.is_empty() || !objs.events.is_empty() {
        return Err(Error::Unsupported {
            server: "MySQL/MariaDB".into(),
            what: "renaming a database that contains views, routines, triggers or events. \
                   Use Backup to dump it and restore into a new database instead"
                .into(),
        });
    }
    let dbs = super::meta::list_databases(conn).await?;
    let info = dbs
        .iter()
        .find(|d| d.name == from)
        .ok_or_else(|| Error::invalid(format!("Database {from} not found")))?;
    let mut stmts = vec![create_database_sql(to, &info.charset, &info.collation)?];
    if !objs.tables.is_empty() {
        let pairs: Vec<String> = objs
            .tables
            .iter()
            .map(|t| format!("{} TO {}", qualified(from, &t.name), qualified(to, &t.name)))
            .collect();
        stmts.push(format!("RENAME TABLE {}", pairs.join(", ")));
    }
    stmts.push(drop_database_sql(from));
    Ok(stmts)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableMaintenance {
    Analyze,
    Check,
    Optimize,
    Repair,
}

impl TableMaintenance {
    pub fn sql(self, db: &str, table: &str) -> String {
        let kw = match self {
            TableMaintenance::Analyze => "ANALYZE",
            TableMaintenance::Check => "CHECK",
            TableMaintenance::Optimize => "OPTIMIZE",
            TableMaintenance::Repair => "REPAIR",
        };
        format!("{kw} TABLE {}", qualified(db, table))
    }
}

pub fn truncate_table_sql(db: &str, table: &str) -> String {
    format!("TRUNCATE TABLE {}", qualified(db, table))
}

pub fn drop_object_sql(kind: super::meta::ObjectKind, db: &str, name: &str) -> String {
    format!("DROP {} IF EXISTS {}", kind.keyword(), qualified(db, name))
}

pub fn rename_table_sql(db: &str, from: &str, to: &str) -> Result<String> {
    crate::sql::ident::validate_ident(to).map_err(Error::invalid)?;
    Ok(format!("RENAME TABLE {} TO {}", qualified(db, from), qualified(db, to)))
}

/// Copy a table's structure (and optionally data) to a new table.
pub fn duplicate_table_sql(db: &str, from: &str, to: &str, with_data: bool) -> Result<Vec<String>> {
    crate::sql::ident::validate_ident(to).map_err(Error::invalid)?;
    let mut v = vec![format!("CREATE TABLE {} LIKE {}", qualified(db, to), qualified(db, from))];
    if with_data {
        v.push(format!("INSERT INTO {} SELECT * FROM {}", qualified(db, to), qualified(db, from)));
    }
    Ok(v)
}

/// Templates for new objects, opened in the editor for the user to complete.
pub fn create_template(kind: super::meta::ObjectKind, db: &str) -> String {
    use super::meta::ObjectKind::*;
    let d = quote_ident(db);
    match kind {
        Table => format!("CREATE TABLE {d}.`new_table` (\n  `id` INT UNSIGNED NOT NULL AUTO_INCREMENT,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB;"),
        View => format!("CREATE VIEW {d}.`new_view` AS\nSELECT 1 AS `col`;"),
        Procedure => format!("DELIMITER $$\nCREATE PROCEDURE {d}.`new_procedure`(IN p_id INT)\nBEGIN\n  SELECT p_id;\nEND$$\nDELIMITER ;"),
        Function => format!("DELIMITER $$\nCREATE FUNCTION {d}.`new_function`(p_value INT)\nRETURNS INT\nDETERMINISTIC\nBEGIN\n  RETURN p_value * 2;\nEND$$\nDELIMITER ;"),
        Trigger => format!("DELIMITER $$\nCREATE TRIGGER {d}.`new_trigger`\nBEFORE INSERT ON {d}.`table_name`\nFOR EACH ROW\nBEGIN\n  -- SET NEW.created_at = NOW();\nEND$$\nDELIMITER ;"),
        Event => format!("-- Requires event_scheduler=ON\nDELIMITER $$\nCREATE EVENT {d}.`new_event`\nON SCHEDULE EVERY 1 DAY\nDO\nBEGIN\n  -- DELETE FROM ... WHERE created_at < NOW() - INTERVAL 30 DAY;\nEND$$\nDELIMITER ;"),
    }
}

/// Wrap a `SHOW CREATE` result for editing: `DROP ... IF EXISTS` followed by
/// the definition inside `DELIMITER $$` for routines, triggers and events.
pub fn edit_script(kind: super::meta::ObjectKind, db: &str, name: &str, create: &str) -> String {
    use super::meta::ObjectKind::*;
    match kind {
        Table => create.to_string(),
        View => {
            let body = create.replacen("CREATE ", "CREATE OR REPLACE ", 1);
            format!("{body};")
        }
        _ => format!(
            "{};\nDELIMITER $$\n{}$$\nDELIMITER ;",
            drop_object_sql(kind, db, name),
            create.trim_end_matches(';')
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::meta::ObjectKind;

    #[test]
    fn database_sql() {
        assert_eq!(
            create_database_sql("shop", "utf8mb4", "utf8mb4_unicode_ci").unwrap(),
            "CREATE DATABASE `shop` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"
        );
        assert!(create_database_sql("x", "utf8; DROP", "").is_err());
        assert!(alter_database_sql("x", "", "").is_err());
    }

    #[test]
    fn edit_scripts_split_cleanly() {
        let s = edit_script(ObjectKind::Procedure, "d", "p", "CREATE PROCEDURE `p`() BEGIN SELECT 1; END");
        let stmts = crate::sql::split_statements(&s);
        assert_eq!(stmts.len(), 2);
        assert_eq!(stmts[0].sql, "DROP PROCEDURE IF EXISTS `d`.`p`");
        assert!(stmts[1].sql.ends_with("END"));
        for k in [ObjectKind::Procedure, ObjectKind::Function, ObjectKind::Trigger, ObjectKind::Event, ObjectKind::Table, ObjectKind::View] {
            assert!(!crate::sql::split_statements(&create_template(k, "d")).is_empty());
        }
    }

    #[test]
    fn duplicate() {
        let v = duplicate_table_sql("d", "a", "b", true).unwrap();
        assert_eq!(v[0], "CREATE TABLE `d`.`b` LIKE `d`.`a`");
        assert_eq!(v.len(), 2);
    }
}
