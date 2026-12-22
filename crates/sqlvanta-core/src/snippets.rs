//! Saved SQL snippets.
//!
//! User snippets live in `snippets.json` in the data directory. A set of
//! built-in snippets (table sizes, running queries, locks, index usage,
//! duplicate rows, ...) ships for every engine; they are never written to
//! disk and cannot be edited or deleted.
//!
//! Snippet text may contain variables written `${name}` or
//! `${name:default}`; use [`variables`] to list them for a prompt and
//! [`expand`] to substitute values.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::profile::EngineKind;
use crate::store::write_atomic;
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snippet {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub sql: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// `None` = works on every engine.
    #[serde(default)]
    pub engine: Option<EngineKind>,
    /// Short text that expands to the snippet in the editor (`tsize`).
    #[serde(default)]
    pub prefix: String,
    /// Built-in snippets are read-only. Never trusted from disk.
    #[serde(default, skip_serializing)]
    pub builtin: bool,
}

impl Snippet {
    pub fn new(name: &str, sql: &str) -> Self {
        Snippet {
            id: Uuid::new_v4(),
            name: name.to_string(),
            description: String::new(),
            sql: sql.to_string(),
            tags: Vec::new(),
            engine: None,
            prefix: String::new(),
            builtin: false,
        }
    }

    pub fn applies_to(&self, engine: Option<EngineKind>) -> bool {
        match (self.engine, engine) {
            (None, _) | (_, None) => true,
            (Some(a), Some(b)) => a == b,
        }
    }

    /// See [`variables`].
    pub fn variables(&self) -> Vec<(String, String)> {
        variables(&self.sql)
    }
}

// ---------------------------------------------------------------------------
// Variables
// ---------------------------------------------------------------------------

/// Iterate `${name[:default]}` occurrences: `(range, name, default)`.
fn scan(sql: &str) -> Vec<(std::ops::Range<usize>, String, Option<String>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(rel) = sql[i..].find("${") {
        let start = i + rel;
        let Some(end_rel) = sql[start + 2..].find('}') else { break };
        let end = start + 2 + end_rel;
        let inner = &sql[start + 2..end];
        let (name, default) = match inner.split_once(':') {
            Some((n, d)) => (n.trim(), Some(d.to_string())),
            None => (inner.trim(), None),
        };
        let valid = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
        if valid {
            out.push((start..end + 1, name.to_string(), default));
            i = end + 1;
        } else {
            i = start + 2;
        }
    }
    out
}

/// Variables of a snippet in order of first appearance, with their default
/// (empty when none). When a variable appears several times, the first
/// default found wins.
pub fn variables(sql: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (_, name, default) in scan(sql) {
        match out.iter_mut().find(|(n, _)| *n == name) {
            Some(existing) => {
                if existing.1.is_empty() {
                    if let Some(d) = default {
                        existing.1 = d;
                    }
                }
            }
            None => out.push((name, default.unwrap_or_default())),
        }
    }
    out
}

/// Replace variables with `values` (falling back to the default, then to
/// the empty string). Text that is not a variable is left untouched.
pub fn expand(sql: &str, values: &BTreeMap<String, String>) -> String {
    let defaults: BTreeMap<String, String> = variables(sql).into_iter().collect();
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    for (range, name, _) in scan(sql) {
        out.push_str(&sql[last..range.start]);
        match values.get(&name) {
            Some(v) => out.push_str(v),
            None => out.push_str(defaults.get(&name).map(String::as_str).unwrap_or("")),
        }
        last = range.end;
    }
    out.push_str(&sql[last..]);
    out
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Serialize, Deserialize)]
struct SnippetFile {
    #[serde(default)]
    snippets: Vec<Snippet>,
}

/// User snippets plus the built-ins.
#[derive(Debug)]
pub struct SnippetStore {
    path: PathBuf,
    pub user: Vec<Snippet>,
    builtin: Vec<Snippet>,
}

impl SnippetStore {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("snippets.json");
        let mut user = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<SnippetFile>(&text)?.snippets,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        for s in &mut user {
            s.builtin = false;
        }
        Ok(Self { path, user, builtin: builtin_snippets() })
    }

    pub fn save(&self) -> Result<()> {
        let file = SnippetFile { snippets: self.user.iter().filter(|s| !s.builtin).cloned().collect() };
        write_atomic(&self.path, &serde_json::to_vec_pretty(&file)?)
    }

    pub fn builtins(&self) -> &[Snippet] {
        &self.builtin
    }

    /// Built-ins then user snippets that apply to `engine` (`None` = all).
    pub fn all(&self, engine: Option<EngineKind>) -> Vec<&Snippet> {
        self.builtin.iter().chain(self.user.iter()).filter(|s| s.applies_to(engine)).collect()
    }

    pub fn get(&self, id: Uuid) -> Option<&Snippet> {
        self.builtin.iter().chain(self.user.iter()).find(|s| s.id == id)
    }

    /// Add a user snippet (a fresh id is assigned when it collides).
    pub fn add(&mut self, mut snippet: Snippet) -> Result<Uuid> {
        validate(&snippet)?;
        snippet.builtin = false;
        if self.get(snippet.id).is_some() {
            snippet.id = Uuid::new_v4();
        }
        let id = snippet.id;
        self.user.push(snippet);
        self.save()?;
        Ok(id)
    }

    pub fn update(&mut self, snippet: Snippet) -> Result<()> {
        validate(&snippet)?;
        if self.builtin.iter().any(|s| s.id == snippet.id) {
            return Err(Error::invalid("Built-in snippets cannot be edited; duplicate it first"));
        }
        let slot = self.user.iter_mut().find(|s| s.id == snippet.id).ok_or_else(|| Error::invalid("Snippet not found"))?;
        *slot = Snippet { builtin: false, ..snippet };
        self.save()
    }

    pub fn delete(&mut self, id: Uuid) -> Result<()> {
        if self.builtin.iter().any(|s| s.id == id) {
            return Err(Error::invalid("Built-in snippets cannot be deleted"));
        }
        let before = self.user.len();
        self.user.retain(|s| s.id != id);
        if self.user.len() == before {
            return Err(Error::invalid("Snippet not found"));
        }
        self.save()
    }

    /// Copy of a snippet (built-in or not) as a new editable user snippet.
    pub fn duplicate(&mut self, id: Uuid) -> Result<Uuid> {
        let mut s = self.get(id).cloned().ok_or_else(|| Error::invalid("Snippet not found"))?;
        s.id = Uuid::new_v4();
        s.builtin = false;
        s.name = format!("{} (copy)", s.name);
        self.add(s)
    }

    /// Snippets matching `query` (all words must match name, description,
    /// tags, prefix or SQL), best first.
    pub fn search(&self, query: &str, engine: Option<EngineKind>) -> Vec<&Snippet> {
        search(self.all(engine), query)
    }

    /// Exact prefix match (case-insensitive), for editor expansion. User
    /// snippets win over built-ins.
    pub fn find_by_prefix(&self, prefix: &str, engine: Option<EngineKind>) -> Option<&Snippet> {
        if prefix.is_empty() {
            return None;
        }
        self.user.iter().chain(self.builtin.iter()).filter(|s| s.applies_to(engine)).find(|s| s.prefix.eq_ignore_ascii_case(prefix))
    }
}

fn validate(s: &Snippet) -> Result<()> {
    if s.name.trim().is_empty() {
        return Err(Error::invalid("A snippet needs a name"));
    }
    if s.sql.trim().is_empty() {
        return Err(Error::invalid("A snippet needs SQL"));
    }
    Ok(())
}

/// Rank `snippets` by `query`. An empty query returns them unchanged.
pub fn search<'a>(snippets: Vec<&'a Snippet>, query: &str) -> Vec<&'a Snippet> {
    let words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();
    if words.is_empty() {
        return snippets;
    }
    let mut scored: Vec<(u32, &Snippet)> = Vec::new();
    for s in snippets {
        let name = s.name.to_lowercase();
        let desc = s.description.to_lowercase();
        let prefix = s.prefix.to_lowercase();
        let sql = s.sql.to_lowercase();
        let tags: Vec<String> = s.tags.iter().map(|t| t.to_lowercase()).collect();
        let mut total = 0;
        let mut ok = true;
        for w in &words {
            let score = if prefix == *w {
                100
            } else if name.starts_with(w.as_str()) {
                80
            } else if name.contains(w.as_str()) {
                60
            } else if tags.iter().any(|t| t == w) {
                50
            } else if prefix.starts_with(w.as_str()) {
                45
            } else if desc.contains(w.as_str()) {
                30
            } else if tags.iter().any(|t| t.contains(w.as_str())) {
                25
            } else if sql.contains(w.as_str()) {
                10
            } else {
                0
            };
            if score == 0 {
                ok = false;
                break;
            }
            total += score;
        }
        if ok {
            scored.push((total, s));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
    scored.into_iter().map(|(_, s)| s).collect()
}

// ---------------------------------------------------------------------------
// Statement templates
// ---------------------------------------------------------------------------

/// `(group, name, sql)` skeletons for "Insert template".
pub fn statement_templates(engine: EngineKind) -> &'static [(&'static str, &'static str, &'static str)] {
    match engine {
        EngineKind::MySql => MYSQL_TEMPLATES,
        EngineKind::Oracle => ORACLE_TEMPLATES,
        _ => SQL_TEMPLATES,
    }
}

const MYSQL_TEMPLATES: &[(&str, &str, &str)] = &[
    ("Query", "SELECT", "SELECT col1, col2\nFROM table_name\nWHERE condition\nGROUP BY col1\nHAVING condition\nORDER BY col1\nLIMIT 100;"),
    ("Query", "SELECT with JOIN", "SELECT a.col1, b.col2\nFROM table_a AS a\nLEFT JOIN table_b AS b ON b.a_id = a.id\nWHERE condition;"),
    ("Query", "UNION", "SELECT col1 FROM table_a\nUNION ALL\nSELECT col1 FROM table_b;"),
    ("Query", "WITH (common table expression)", "WITH cte AS (\n  SELECT col1 FROM table_name\n)\nSELECT * FROM cte;"),
    ("Query", "EXPLAIN", "EXPLAIN SELECT * FROM table_name WHERE condition;"),
    ("Query", "DESCRIBE", "DESCRIBE table_name;"),
    ("Query", "DO", "DO expression;"),
    ("Query", "HANDLER", "HANDLER table_name OPEN;\nHANDLER table_name READ FIRST;\nHANDLER table_name CLOSE;"),
    ("Data", "INSERT", "INSERT INTO table_name (col1, col2)\nVALUES ('value1', 'value2');"),
    ("Data", "INSERT ... SELECT", "INSERT INTO table_name (col1, col2)\nSELECT col1, col2 FROM other_table WHERE condition;"),
    ("Data", "INSERT ... ON DUPLICATE KEY UPDATE", "INSERT INTO table_name (id, col1)\nVALUES (1, 'value')\nON DUPLICATE KEY UPDATE col1 = 'value';"),
    ("Data", "REPLACE", "REPLACE INTO table_name (col1, col2)\nVALUES ('value1', 'value2');"),
    ("Data", "UPDATE", "UPDATE table_name\nSET col1 = 'value'\nWHERE condition;"),
    ("Data", "DELETE", "DELETE FROM table_name\nWHERE condition;"),
    ("Data", "TRUNCATE", "TRUNCATE TABLE table_name;"),
    ("Data", "LOAD DATA", "LOAD DATA LOCAL INFILE 'C:/path/file.csv'\nINTO TABLE table_name\nFIELDS TERMINATED BY ',' ENCLOSED BY '\"'\nLINES TERMINATED BY '\\n'\nIGNORE 1 LINES;"),
    ("Data", "LOAD XML", "LOAD XML LOCAL INFILE 'C:/path/file.xml'\nINTO TABLE table_name\nROWS IDENTIFIED BY '<row>';"),
    ("Database", "CREATE DATABASE", "CREATE DATABASE IF NOT EXISTS db_name\nCHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci;"),
    ("Database", "ALTER DATABASE", "ALTER DATABASE db_name CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci;"),
    ("Database", "DROP DATABASE", "DROP DATABASE IF EXISTS db_name;"),
    ("Database", "USE", "USE db_name;"),
    ("Table", "CREATE TABLE", "CREATE TABLE table_name (\n  id INT NOT NULL AUTO_INCREMENT,\n  name VARCHAR(100) NOT NULL,\n  PRIMARY KEY (id)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;"),
    ("Table", "CREATE TEMPORARY TABLE", "CREATE TEMPORARY TABLE table_name AS\nSELECT * FROM other_table WHERE condition;"),
    ("Table", "ALTER TABLE", "ALTER TABLE table_name\n  ADD COLUMN col1 INT NULL,\n  MODIFY COLUMN col2 VARCHAR(200) NOT NULL,\n  DROP COLUMN col3;"),
    ("Table", "RENAME TABLE", "RENAME TABLE old_name TO new_name;"),
    ("Table", "DROP TABLE", "DROP TABLE IF EXISTS table_name;"),
    ("Table", "CREATE INDEX", "CREATE INDEX idx_name ON table_name (col1, col2);"),
    ("Table", "DROP INDEX", "DROP INDEX idx_name ON table_name;"),
    ("Table", "CREATE TABLESPACE", "CREATE TABLESPACE space_name ADD DATAFILE 'space_name.ibd' ENGINE=InnoDB;"),
    ("Object", "CREATE VIEW", "CREATE OR REPLACE VIEW view_name AS\nSELECT col1, col2 FROM table_name;"),
    ("Object", "ALTER VIEW", "ALTER VIEW view_name AS\nSELECT col1 FROM table_name;"),
    ("Object", "DROP VIEW", "DROP VIEW IF EXISTS view_name;"),
    ("Object", "CREATE PROCEDURE", "DELIMITER $$\nCREATE PROCEDURE procedure_name(IN p_id INT)\nBEGIN\n  SELECT p_id;\nEND$$\nDELIMITER ;"),
    ("Object", "ALTER PROCEDURE", "ALTER PROCEDURE procedure_name COMMENT 'text';"),
    ("Object", "DROP PROCEDURE", "DROP PROCEDURE IF EXISTS procedure_name;"),
    ("Object", "CALL", "CALL procedure_name(1);"),
    ("Object", "CREATE FUNCTION", "DELIMITER $$\nCREATE FUNCTION function_name(p_value INT)\nRETURNS INT\nDETERMINISTIC\nBEGIN\n  RETURN p_value * 2;\nEND$$\nDELIMITER ;"),
    ("Object", "ALTER FUNCTION", "ALTER FUNCTION function_name COMMENT 'text';"),
    ("Object", "DROP FUNCTION", "DROP FUNCTION IF EXISTS function_name;"),
    ("Object", "CREATE TRIGGER", "DELIMITER $$\nCREATE TRIGGER trigger_name BEFORE INSERT ON table_name\nFOR EACH ROW\nBEGIN\n  SET NEW.col1 = NEW.col1;\nEND$$\nDELIMITER ;"),
    ("Object", "DROP TRIGGER", "DROP TRIGGER IF EXISTS trigger_name;"),
    ("Object", "CREATE EVENT", "CREATE EVENT event_name\nON SCHEDULE EVERY 1 DAY\nDO DELETE FROM table_name WHERE condition;"),
    ("Object", "ALTER EVENT", "ALTER EVENT event_name DISABLE;"),
    ("Object", "DROP EVENT", "DROP EVENT IF EXISTS event_name;"),
    ("Object", "CREATE SERVER", "CREATE SERVER server_name FOREIGN DATA WRAPPER mysql\nOPTIONS (HOST 'host', DATABASE 'db_name', USER 'user', PORT 3306);"),
    ("Object", "ALTER SERVER", "ALTER SERVER server_name OPTIONS (PORT 3307);"),
    ("Object", "DROP SERVER", "DROP SERVER IF EXISTS server_name;"),
    ("Users", "CREATE USER", "CREATE USER 'user'@'%' IDENTIFIED BY 'password';"),
    ("Users", "ALTER USER", "ALTER USER 'user'@'%' PASSWORD EXPIRE;"),
    ("Users", "RENAME USER", "RENAME USER 'old'@'%' TO 'new'@'%';"),
    ("Users", "DROP USER", "DROP USER IF EXISTS 'user'@'%';"),
    ("Users", "CREATE ROLE", "CREATE ROLE IF NOT EXISTS 'role_name';"),
    ("Users", "SET PASSWORD", "SET PASSWORD FOR 'user'@'%' = 'password';"),
    ("Users", "GRANT", "GRANT SELECT, INSERT ON db_name.* TO 'user'@'%';"),
    ("Users", "REVOKE", "REVOKE INSERT ON db_name.* FROM 'user'@'%';"),
    ("Transaction", "START TRANSACTION", "START TRANSACTION;"),
    ("Transaction", "COMMIT", "COMMIT;"),
    ("Transaction", "ROLLBACK", "ROLLBACK;"),
    ("Transaction", "SAVEPOINT", "SAVEPOINT name;\nROLLBACK TO SAVEPOINT name;\nRELEASE SAVEPOINT name;"),
    ("Transaction", "SET TRANSACTION", "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED;"),
    ("Transaction", "XA", "XA START 'xid';\nXA END 'xid';\nXA PREPARE 'xid';\nXA COMMIT 'xid';"),
    ("Transaction", "LOCK TABLES", "LOCK TABLES table_name READ;\nUNLOCK TABLES;"),
    ("Prepared", "PREPARE / EXECUTE", "PREPARE stmt FROM 'SELECT * FROM table_name WHERE id = ?';\nSET @id = 1;\nEXECUTE stmt USING @id;\nDEALLOCATE PREPARE stmt;"),
    ("Server", "SET variable", "SET SESSION variable_name = value;"),
    ("Server", "SHOW DATABASES", "SHOW DATABASES;"),
    ("Server", "SHOW TABLES", "SHOW FULL TABLES FROM db_name;"),
    ("Server", "SHOW COLUMNS", "SHOW FULL COLUMNS FROM table_name;"),
    ("Server", "SHOW INDEX", "SHOW INDEX FROM table_name;"),
    ("Server", "SHOW CREATE TABLE", "SHOW CREATE TABLE table_name;"),
    ("Server", "SHOW TABLE STATUS", "SHOW TABLE STATUS FROM db_name;"),
    ("Server", "SHOW VARIABLES", "SHOW VARIABLES LIKE '%name%';"),
    ("Server", "SHOW STATUS", "SHOW STATUS LIKE '%name%';"),
    ("Server", "SHOW PROCESSLIST", "SHOW FULL PROCESSLIST;"),
    ("Server", "SHOW ENGINE STATUS", "SHOW ENGINE INNODB STATUS;"),
    ("Server", "SHOW GRANTS", "SHOW GRANTS FOR 'user'@'%';"),
    ("Server", "SHOW WARNINGS", "SHOW WARNINGS;"),
    ("Server", "KILL", "KILL QUERY thread_id;"),
    ("Server", "FLUSH", "FLUSH PRIVILEGES;"),
    ("Server", "RESET", "RESET PERSIST variable_name;"),
    ("Server", "ANALYZE TABLE", "ANALYZE TABLE table_name;"),
    ("Server", "CHECK TABLE", "CHECK TABLE table_name;"),
    ("Server", "CHECKSUM TABLE", "CHECKSUM TABLE table_name;"),
    ("Server", "OPTIMIZE TABLE", "OPTIMIZE TABLE table_name;"),
    ("Server", "REPAIR TABLE", "REPAIR TABLE table_name;"),
];

const SQL_TEMPLATES: &[(&str, &str, &str)] = &[
    ("Query", "SELECT", "SELECT col1, col2\nFROM table_name\nWHERE condition\nORDER BY col1;"),
    ("Query", "SELECT with JOIN", "SELECT a.col1, b.col2\nFROM table_a AS a\nLEFT JOIN table_b AS b ON b.a_id = a.id\nWHERE condition;"),
    ("Query", "WITH (common table expression)", "WITH cte AS (\n  SELECT col1 FROM table_name\n)\nSELECT * FROM cte;"),
    ("Data", "INSERT", "INSERT INTO table_name (col1, col2)\nVALUES ('value1', 'value2');"),
    ("Data", "UPDATE", "UPDATE table_name\nSET col1 = 'value'\nWHERE condition;"),
    ("Data", "DELETE", "DELETE FROM table_name\nWHERE condition;"),
    ("Table", "CREATE TABLE", "CREATE TABLE table_name (\n  id INTEGER NOT NULL PRIMARY KEY,\n  name VARCHAR(100) NOT NULL\n);"),
    ("Table", "ALTER TABLE", "ALTER TABLE table_name ADD col1 INTEGER NULL;"),
    ("Table", "DROP TABLE", "DROP TABLE table_name;"),
    ("Table", "CREATE INDEX", "CREATE INDEX idx_name ON table_name (col1);"),
    ("Object", "CREATE VIEW", "CREATE VIEW view_name AS\nSELECT col1 FROM table_name;"),
    ("Object", "DROP VIEW", "DROP VIEW view_name;"),
    ("Transaction", "ROLLBACK", "ROLLBACK;"),
    ("Transaction", "COMMIT", "COMMIT;"),
];

const ORACLE_TEMPLATES: &[(&str, &str, &str)] = &[
    ("Query", "SELECT", "SELECT col1, col2\nFROM table_name\nWHERE condition\nORDER BY col1\nFETCH FIRST 100 ROWS ONLY;"),
    ("Query", "SELECT with JOIN", "SELECT a.col1, b.col2\nFROM table_a a\nLEFT JOIN table_b b ON b.a_id = a.id\nWHERE condition;"),
    ("Query", "WITH (common table expression)", "WITH cte AS (\n  SELECT col1 FROM table_name\n)\nSELECT * FROM cte;"),
    ("Query", "Hierarchical query", "SELECT LEVEL, col1\nFROM table_name\nSTART WITH parent_id IS NULL\nCONNECT BY PRIOR id = parent_id;"),
    ("Data", "INSERT", "INSERT INTO table_name (col1, col2)\nVALUES ('value1', 'value2');"),
    ("Data", "UPDATE", "UPDATE table_name\nSET col1 = 'value'\nWHERE condition;"),
    ("Data", "DELETE", "DELETE FROM table_name\nWHERE condition;"),
    ("Data", "MERGE", "MERGE INTO target_table t\nUSING source_table s ON (t.id = s.id)\nWHEN MATCHED THEN UPDATE SET t.col1 = s.col1\nWHEN NOT MATCHED THEN INSERT (id, col1) VALUES (s.id, s.col1);"),
    ("Table", "CREATE TABLE", "CREATE TABLE table_name (\n  id NUMBER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,\n  name VARCHAR2(100) NOT NULL\n);"),
    ("Table", "ALTER TABLE", "ALTER TABLE table_name ADD (col1 NUMBER);"),
    ("Table", "DROP TABLE", "DROP TABLE table_name PURGE;"),
    ("Table", "CREATE INDEX", "CREATE INDEX idx_name ON table_name (col1);"),
    ("Object", "CREATE VIEW", "CREATE OR REPLACE VIEW view_name AS\nSELECT col1 FROM table_name;"),
    ("Object", "CREATE PROCEDURE", "CREATE OR REPLACE PROCEDURE procedure_name(p_id IN NUMBER) AS\nBEGIN\n  DBMS_OUTPUT.PUT_LINE(p_id);\nEND;\n/"),
    ("Object", "CREATE FUNCTION", "CREATE OR REPLACE FUNCTION function_name(p_value NUMBER) RETURN NUMBER AS\nBEGIN\n  RETURN p_value * 2;\nEND;\n/"),
    ("Object", "CREATE PACKAGE", "CREATE OR REPLACE PACKAGE package_name AS\n  PROCEDURE run;\nEND package_name;\n/\nCREATE OR REPLACE PACKAGE BODY package_name AS\n  PROCEDURE run IS\n  BEGIN\n    NULL;\n  END;\nEND package_name;\n/"),
    ("Object", "CREATE TRIGGER", "CREATE OR REPLACE TRIGGER trigger_name\nBEFORE INSERT ON table_name\nFOR EACH ROW\nBEGIN\n  :NEW.col1 := :NEW.col1;\nEND;\n/"),
    ("Object", "CREATE SEQUENCE", "CREATE SEQUENCE sequence_name START WITH 1 INCREMENT BY 1;"),
    ("Object", "CREATE SYNONYM", "CREATE OR REPLACE SYNONYM synonym_name FOR schema_name.object_name;"),
    ("Object", "CREATE MATERIALIZED VIEW", "CREATE MATERIALIZED VIEW mview_name\nBUILD IMMEDIATE REFRESH COMPLETE ON DEMAND AS\nSELECT col1 FROM table_name;"),
    ("Block", "Anonymous block", "DECLARE\n  v_count NUMBER;\nBEGIN\n  SELECT COUNT(*) INTO v_count FROM table_name;\n  DBMS_OUTPUT.PUT_LINE(v_count);\nEND;\n/"),
    ("Transaction", "COMMIT", "COMMIT;"),
    ("Transaction", "ROLLBACK", "ROLLBACK;"),
    ("Transaction", "SAVEPOINT", "SAVEPOINT name;\nROLLBACK TO SAVEPOINT name;"),
];

// ---------------------------------------------------------------------------
// Built-in snippets
// ---------------------------------------------------------------------------

fn builtin(engine: Option<EngineKind>, prefix: &str, name: &str, description: &str, tags: &[&str], sql: &str) -> Snippet {
    let key = format!("{engine:?}:{prefix}");
    Snippet {
        id: Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes()),
        name: name.to_string(),
        description: description.to_string(),
        sql: sql.trim().to_string(),
        tags: tags.iter().map(|t| t.to_string()).collect(),
        engine,
        prefix: prefix.to_string(),
        builtin: true,
    }
}

/// All built-in snippets.
pub fn builtin_snippets() -> Vec<Snippet> {
    let mut v = Vec::new();
    v.extend(generic_snippets());
    v.extend(mysql_snippets());
    v.extend(postgres_snippets());
    v.extend(sqlserver_snippets());
    v.extend(sqlite_snippets());
    v.extend(oracle_snippets());
    v
}

fn oracle_snippets() -> Vec<Snippet> {
    let e = Some(EngineKind::Oracle);
    let o = |prefix: &str, name: &str, desc: &str, tags: &[&str], sql: &str| builtin(e, prefix, name, desc, tags, sql);
    vec![
        o(
            "tsize",
            "Table sizes",
            "Biggest table segments of the current user.",
            &["size", "tables", "readonly"],
            "SELECT segment_name, segment_type, ROUND(SUM(bytes) / 1024 / 1024, 2) AS mb\nFROM user_segments\nGROUP BY segment_name, segment_type\nORDER BY mb DESC\nFETCH FIRST 50 ROWS ONLY",
        ),
        o(
            "tablespace",
            "Tablespace usage",
            "Size and free space of every tablespace (needs SELECT on the DBA views).",
            &["size", "tablespace", "readonly"],
            "SELECT d.tablespace_name, ROUND(d.bytes / 1024 / 1024) AS size_mb, ROUND(NVL(f.bytes, 0) / 1024 / 1024) AS free_mb\nFROM (SELECT tablespace_name, SUM(bytes) AS bytes FROM dba_data_files GROUP BY tablespace_name) d\nLEFT JOIN (SELECT tablespace_name, SUM(bytes) AS bytes FROM dba_free_space GROUP BY tablespace_name) f\n  ON f.tablespace_name = d.tablespace_name\nORDER BY 1",
        ),
        o(
            "sessions",
            "Active sessions",
            "Sessions running a statement now (needs SELECT on V$ views).",
            &["activity", "readonly"],
            "SELECT s.sid, s.serial#, s.username, s.status, s.event, s.last_call_et AS seconds, q.sql_text\nFROM v$session s\nLEFT JOIN v$sql q ON q.sql_id = s.sql_id AND q.child_number = s.sql_child_number\nWHERE s.type = 'USER' AND s.status = 'ACTIVE'\nORDER BY s.last_call_et DESC",
        ),
        o(
            "blocking",
            "Blocked sessions",
            "Sessions waiting for another session.",
            &["locks", "blocking", "readonly"],
            "SELECT sid AS blocked_session, blocking_session AS blocker, event, seconds_in_wait\nFROM v$session\nWHERE blocking_session IS NOT NULL",
        ),
        o(
            "locks",
            "Locked objects",
            "Objects with a lock held by a transaction.",
            &["locks", "readonly"],
            "SELECT o.owner, o.object_name, l.session_id, l.oracle_username, l.locked_mode\nFROM v$locked_object l\nJOIN all_objects o ON o.object_id = l.object_id\nORDER BY 1, 2",
        ),
        o(
            "topsql",
            "Slowest statements",
            "Statements of the shared pool by total time.",
            &["performance", "readonly"],
            "SELECT sql_id, executions, ROUND(elapsed_time / 1e6, 2) AS total_s, buffer_gets, SUBSTR(sql_text, 1, 120) AS statement\nFROM v$sql\nORDER BY elapsed_time DESC\nFETCH FIRST 20 ROWS ONLY",
        ),
        o(
            "invalid",
            "Invalid objects",
            "Objects that no longer compile.",
            &["plsql", "readonly"],
            "SELECT owner, object_type, object_name\nFROM all_objects\nWHERE status = 'INVALID' AND owner = SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')\nORDER BY 1, 2, 3",
        ),
        o(
            "errors",
            "Compile errors",
            "Errors of the stored programs of the current user.",
            &["plsql", "readonly"],
            "SELECT name, type, line, position, text\nFROM user_errors\nORDER BY name, type, sequence",
        ),
        o(
            "stale",
            "Table statistics",
            "When statistics were last gathered.",
            &["performance", "readonly"],
            "SELECT table_name, num_rows, last_analyzed\nFROM user_tables\nORDER BY last_analyzed NULLS FIRST",
        ),
        o(
            "gather",
            "Gather table statistics",
            "Refresh the optimizer statistics of one table.",
            &["performance", "admin"],
            "BEGIN\n  DBMS_STATS.GATHER_TABLE_STATS(USER, '${table:MY_TABLE}');\nEND;\n/",
        ),
        o(
            "fkidx",
            "Foreign keys without an index",
            "Single-column foreign keys whose column no index starts with.",
            &["indexes", "data-quality", "readonly"],
            "SELECT c.table_name, c.constraint_name, cc.column_name\nFROM user_constraints c\nJOIN user_cons_columns cc ON cc.constraint_name = c.constraint_name AND cc.position = 1\nWHERE c.constraint_type = 'R'\n  AND NOT EXISTS (SELECT 1 FROM user_ind_columns i\n                  WHERE i.table_name = c.table_name AND i.column_name = cc.column_name AND i.column_position = 1)",
        ),
        o(
            "version",
            "Server version",
            "Database product and version.",
            &["server", "readonly"],
            "SELECT banner FROM v$version",
        ),
    ]
}

/// Built-ins that apply to one engine (engine-specific plus generic).
pub fn builtins_for(engine: EngineKind) -> Vec<Snippet> {
    builtin_snippets().into_iter().filter(|s| s.applies_to(Some(engine))).collect()
}

fn generic_snippets() -> Vec<Snippet> {
    let g = |prefix: &str, name: &str, desc: &str, tags: &[&str], sql: &str| builtin(None, prefix, name, desc, tags, sql);
    vec![
        g(
            "dups",
            "Find duplicate rows",
            "Rows that share the same values in the given columns.",
            &["duplicates", "readonly", "data-quality"],
            "SELECT ${columns:col1, col2}, COUNT(*) AS cnt\nFROM ${table:my_table}\nGROUP BY ${columns:col1, col2}\nHAVING COUNT(*) > 1\nORDER BY cnt DESC",
        ),
        g(
            "nulls",
            "Count NULLs in a column",
            "Total rows versus rows where the column has a value.",
            &["null", "readonly", "data-quality"],
            "SELECT COUNT(*) AS total_rows,\n       COUNT(${column:col1}) AS non_null_rows,\n       COUNT(*) - COUNT(${column:col1}) AS null_rows\nFROM ${table:my_table}",
        ),
        g(
            "cnt",
            "Count rows",
            "Exact row count of a table.",
            &["count", "readonly"],
            "SELECT COUNT(*) AS row_count FROM ${table:my_table}",
        ),
        g(
            "distinct",
            "Distinct values with counts",
            "Frequency of every value of a column, most common first.",
            &["group", "readonly", "data-quality"],
            "SELECT ${column:col1}, COUNT(*) AS cnt\nFROM ${table:my_table}\nGROUP BY ${column:col1}\nORDER BY cnt DESC",
        ),
        g(
            "joinx",
            "Join template",
            "Two tables joined on a key.",
            &["join", "template"],
            "SELECT a.*, b.*\nFROM ${left:table_a} a\nJOIN ${right:table_b} b ON b.${fk:a_id} = a.${pk:id}",
        ),
        g(
            "insx",
            "Insert template",
            "INSERT with a column list.",
            &["insert", "template"],
            "INSERT INTO ${table:my_table} (${columns:col1, col2})\nVALUES (${values:'a', 'b'})",
        ),
        g(
            "updx",
            "Update template",
            "UPDATE restricted by a WHERE clause.",
            &["update", "template"],
            "UPDATE ${table:my_table}\nSET ${column:col1} = ${value:'new value'}\nWHERE ${condition:id = 1}",
        ),
        g(
            "delx",
            "Delete template",
            "DELETE restricted by a WHERE clause.",
            &["delete", "template"],
            "DELETE FROM ${table:my_table}\nWHERE ${condition:id = 1}",
        ),
    ]
}

fn mysql_snippets() -> Vec<Snippet> {
    let e = Some(EngineKind::MySql);
    let m = |prefix: &str, name: &str, desc: &str, tags: &[&str], sql: &str| builtin(e, prefix, name, desc, tags, sql);
    const SYS: &str = "('mysql','sys','performance_schema','information_schema')";
    vec![
        m(
            "tsize",
            "Table sizes",
            "Data and index size of the biggest tables.",
            &["size", "tables", "readonly"],
            &format!(
                "SELECT table_schema, table_name, table_rows,\n       ROUND(data_length / 1024 / 1024, 2) AS data_mb,\n       ROUND(index_length / 1024 / 1024, 2) AS index_mb,\n       ROUND((data_length + index_length) / 1024 / 1024, 2) AS total_mb\nFROM information_schema.tables\nWHERE table_type = 'BASE TABLE' AND table_schema NOT IN {SYS}\nORDER BY (data_length + index_length) DESC\nLIMIT 50"
            ),
        ),
        m(
            "dbsize",
            "Database sizes",
            "Total size of every database.",
            &["size", "databases", "readonly"],
            &format!(
                "SELECT table_schema AS db,\n       ROUND(SUM(data_length + index_length) / 1024 / 1024, 2) AS size_mb,\n       COUNT(*) AS tables\nFROM information_schema.tables\nWHERE table_schema NOT IN {SYS}\nGROUP BY table_schema\nORDER BY size_mb DESC"
            ),
        ),
        m(
            "runq",
            "Running queries",
            "Statements currently executing, longest first.",
            &["processlist", "performance", "readonly"],
            "SELECT id, user, host, db, command, time AS seconds, state, LEFT(info, 200) AS query\nFROM information_schema.processlist\nWHERE command <> 'Sleep'\nORDER BY time DESC",
        ),
        m(
            "locks",
            "InnoDB lock waits",
            "Which transaction is blocking which (needs the sys schema).",
            &["locks", "blocking", "readonly"],
            "SELECT wait_started, wait_age, locked_table, locked_index, locked_type,\n       waiting_pid, waiting_query, blocking_pid, blocking_query\nFROM sys.innodb_lock_waits",
        ),
        m(
            "trx",
            "Open transactions",
            "Active InnoDB transactions, oldest first.",
            &["transactions", "locks", "readonly"],
            "SELECT trx_id, trx_state, trx_started, trx_mysql_thread_id AS thread_id, trx_rows_locked, trx_rows_modified, trx_query\nFROM information_schema.innodb_trx\nORDER BY trx_started",
        ),
        m(
            "idxuse",
            "Indexes of a table",
            "Columns and cardinality of every index.",
            &["index", "readonly"],
            "SELECT index_name, non_unique, seq_in_index, column_name, cardinality, index_type\nFROM information_schema.statistics\nWHERE table_schema = DATABASE() AND table_name = '${table:my_table}'\nORDER BY index_name, seq_in_index",
        ),
        m(
            "unusedidx",
            "Unused indexes",
            "Indexes that were never used since the server started (needs the sys schema).",
            &["index", "performance", "readonly"],
            "SELECT object_schema, object_name, index_name\nFROM sys.schema_unused_indexes\nWHERE object_schema NOT IN ('mysql','sys','performance_schema')",
        ),
        m(
            "nopk",
            "Tables without a primary key",
            "Base tables that have no primary key constraint.",
            &["schema", "data-quality", "readonly"],
            &format!(
                "SELECT t.table_schema, t.table_name\nFROM information_schema.tables t\nLEFT JOIN information_schema.table_constraints c\n       ON c.table_schema = t.table_schema AND c.table_name = t.table_name AND c.constraint_type = 'PRIMARY KEY'\nWHERE t.table_type = 'BASE TABLE' AND c.constraint_name IS NULL\n  AND t.table_schema NOT IN {SYS}\nORDER BY t.table_schema, t.table_name"
            ),
        ),
        m(
            "fks",
            "Foreign keys of the database",
            "Every foreign key of the current database.",
            &["schema", "foreign-key", "readonly"],
            "SELECT table_name, column_name, constraint_name,\n       referenced_table_schema, referenced_table_name, referenced_column_name\nFROM information_schema.key_column_usage\nWHERE table_schema = DATABASE() AND referenced_table_name IS NOT NULL\nORDER BY table_name, constraint_name, ordinal_position",
        ),
        m(
            "cols",
            "Columns of a table",
            "Types, nullability, defaults and keys.",
            &["schema", "columns", "readonly"],
            "SELECT column_name, column_type, is_nullable, column_default, column_key, extra\nFROM information_schema.columns\nWHERE table_schema = DATABASE() AND table_name = '${table:my_table}'\nORDER BY ordinal_position",
        ),
        m(
            "findcol",
            "Find a column by name",
            "Search every database for columns containing a text.",
            &["schema", "search", "readonly"],
            &format!(
                "SELECT table_schema, table_name, column_name, column_type\nFROM information_schema.columns\nWHERE column_name LIKE '%${{name:id}}%' AND table_schema NOT IN {SYS}\nORDER BY table_schema, table_name, ordinal_position"
            ),
        ),
        m(
            "status",
            "Key server status counters",
            "Uptime, connections, threads and slow queries.",
            &["status", "monitoring", "readonly"],
            "SHOW GLOBAL STATUS WHERE variable_name IN ('Uptime','Threads_connected','Threads_running','Connections','Aborted_connects','Questions','Slow_queries','Innodb_buffer_pool_reads','Innodb_buffer_pool_read_requests')",
        ),
        m(
            "vars",
            "Search server variables",
            "SHOW VARIABLES filtered by a pattern.",
            &["variables", "config", "readonly"],
            "SHOW VARIABLES LIKE '%${pattern:buffer}%'",
        ),
        m(
            "bphit",
            "Buffer pool hit ratio",
            "Share of InnoDB reads served from memory.",
            &["innodb", "performance", "readonly"],
            "SELECT ROUND(100 * (1 - misses.v / NULLIF(req.v, 0)), 2) AS buffer_pool_hit_pct\nFROM (SELECT variable_value + 0 AS v FROM performance_schema.global_status WHERE variable_name = 'Innodb_buffer_pool_reads') misses,\n     (SELECT variable_value + 0 AS v FROM performance_schema.global_status WHERE variable_name = 'Innodb_buffer_pool_read_requests') req",
        ),
        m(
            "topq",
            "Top statements by total time",
            "Slowest normalized statements (needs performance_schema).",
            &["performance", "slow", "readonly"],
            "SELECT LEFT(digest_text, 120) AS statement, count_star AS calls,\n       ROUND(sum_timer_wait / 1e12, 3) AS total_s,\n       ROUND(avg_timer_wait / 1e12, 6) AS avg_s,\n       sum_rows_examined AS rows_examined\nFROM performance_schema.events_statements_summary_by_digest\nWHERE digest_text IS NOT NULL\nORDER BY sum_timer_wait DESC\nLIMIT 20",
        ),
        m(
            "frag",
            "Fragmented tables",
            "Tables with reclaimable space (run OPTIMIZE TABLE to recover it).",
            &["maintenance", "size", "readonly"],
            &format!(
                "SELECT table_schema, table_name, ROUND(data_free / 1024 / 1024, 2) AS free_mb,\n       ROUND((data_length + index_length) / 1024 / 1024, 2) AS total_mb\nFROM information_schema.tables\nWHERE data_free > 0 AND table_type = 'BASE TABLE' AND table_schema NOT IN {SYS}\nORDER BY data_free DESC\nLIMIT 50"
            ),
        ),
        m(
            "collate",
            "Table collations",
            "Collation of every table in the current database.",
            &["schema", "charset", "readonly"],
            "SELECT table_name, table_collation, engine, table_rows\nFROM information_schema.tables\nWHERE table_schema = DATABASE() AND table_type = 'BASE TABLE'\nORDER BY table_name",
        ),
        m(
            "users",
            "Accounts",
            "User accounts and their lock/expiry state.",
            &["security", "users", "readonly"],
            "SELECT user, host, account_locked, password_expired, plugin\nFROM mysql.user\nORDER BY user, host",
        ),
        m(
            "events",
            "Scheduled events",
            "Events and when they last ran.",
            &["events", "readonly"],
            "SELECT event_schema, event_name, status, event_type, interval_value, interval_field, last_executed\nFROM information_schema.events\nORDER BY event_schema, event_name",
        ),
        m(
            "binlogs",
            "Binary logs",
            "Binary log files and sizes.",
            &["replication", "readonly"],
            "SHOW BINARY LOGS",
        ),
        m(
            "replica",
            "Replica status",
            "Replication state (MySQL 8.0.22+; use SHOW SLAVE STATUS on older servers).",
            &["replication", "readonly"],
            "SHOW REPLICA STATUS",
        ),
        m(
            "killq",
            "Kill a running query",
            "Stops the statement of a connection id from the process list.",
            &["processlist", "admin"],
            "KILL QUERY ${id:0}",
        ),
        m(
            "copytbl",
            "Copy a table",
            "New table with the same structure and optionally the data.",
            &["ddl", "template"],
            "CREATE TABLE ${new_table:my_table_copy} LIKE ${table:my_table};\nINSERT INTO ${new_table:my_table_copy} SELECT * FROM ${table:my_table}",
        ),
    ]
}

fn postgres_snippets() -> Vec<Snippet> {
    let e = Some(EngineKind::Postgres);
    let p = |prefix: &str, name: &str, desc: &str, tags: &[&str], sql: &str| builtin(e, prefix, name, desc, tags, sql);
    vec![
        p(
            "tsize",
            "Table sizes",
            "Total, table and index size of the biggest tables.",
            &["size", "tables", "readonly"],
            "SELECT schemaname, relname AS table_name, n_live_tup AS est_rows,\n       pg_size_pretty(pg_total_relation_size(relid)) AS total,\n       pg_size_pretty(pg_relation_size(relid)) AS table_size,\n       pg_size_pretty(pg_indexes_size(relid)) AS index_size\nFROM pg_stat_user_tables\nORDER BY pg_total_relation_size(relid) DESC\nLIMIT 50",
        ),
        p(
            "dbsize",
            "Database sizes",
            "Size of every database on the server.",
            &["size", "databases", "readonly"],
            "SELECT datname AS db, pg_size_pretty(pg_database_size(datname)) AS size\nFROM pg_database\nWHERE NOT datistemplate\nORDER BY pg_database_size(datname) DESC",
        ),
        p(
            "runq",
            "Running queries",
            "Active statements, longest running first.",
            &["activity", "performance", "readonly"],
            "SELECT pid, usename, datname, state, now() - query_start AS runtime,\n       wait_event_type, wait_event, left(query, 200) AS query\nFROM pg_stat_activity\nWHERE state <> 'idle' AND pid <> pg_backend_pid()\nORDER BY query_start",
        ),
        p(
            "locks",
            "Blocked and blocking sessions",
            "Who waits for whom.",
            &["locks", "blocking", "readonly"],
            "SELECT blocked.pid AS blocked_pid, left(blocked.query, 120) AS blocked_query,\n       blocking.pid AS blocking_pid, left(blocking.query, 120) AS blocking_query,\n       now() - blocked.query_start AS waiting_for\nFROM pg_stat_activity blocked\nJOIN LATERAL unnest(pg_blocking_pids(blocked.pid)) AS b(pid) ON true\nJOIN pg_stat_activity blocking ON blocking.pid = b.pid",
        ),
        p(
            "xacts",
            "Long-running transactions",
            "Open transactions, oldest first.",
            &["transactions", "locks", "readonly"],
            "SELECT pid, usename, datname, xact_start, now() - xact_start AS age, state, left(query, 200) AS query\nFROM pg_stat_activity\nWHERE xact_start IS NOT NULL AND pid <> pg_backend_pid()\nORDER BY xact_start",
        ),
        p(
            "idxuse",
            "Index usage",
            "How often each index is scanned (least used first).",
            &["index", "performance", "readonly"],
            "SELECT schemaname, relname AS table_name, indexrelname AS index_name, idx_scan,\n       pg_size_pretty(pg_relation_size(indexrelid)) AS size\nFROM pg_stat_user_indexes\nORDER BY idx_scan ASC, pg_relation_size(indexrelid) DESC\nLIMIT 50",
        ),
        p(
            "unusedidx",
            "Unused indexes",
            "Non-unique indexes that were never scanned since the statistics reset.",
            &["index", "performance", "readonly"],
            "SELECT s.schemaname, s.relname AS table_name, s.indexrelname AS index_name,\n       pg_size_pretty(pg_relation_size(s.indexrelid)) AS size\nFROM pg_stat_user_indexes s\nJOIN pg_index i ON i.indexrelid = s.indexrelid\nWHERE s.idx_scan = 0 AND NOT i.indisunique AND NOT i.indisprimary\nORDER BY pg_relation_size(s.indexrelid) DESC",
        ),
        p(
            "cache",
            "Cache hit ratio",
            "Share of blocks served from shared buffers, per database.",
            &["performance", "monitoring", "readonly"],
            "SELECT datname, blks_hit, blks_read,\n       round(100.0 * blks_hit / NULLIF(blks_hit + blks_read, 0), 2) AS hit_pct\nFROM pg_stat_database\nWHERE datname IS NOT NULL\nORDER BY blks_read DESC",
        ),
        p(
            "dead",
            "Dead tuples and vacuum",
            "Tables that need vacuuming.",
            &["maintenance", "vacuum", "readonly"],
            "SELECT schemaname, relname, n_live_tup, n_dead_tup, last_vacuum, last_autovacuum, last_analyze, last_autoanalyze\nFROM pg_stat_user_tables\nORDER BY n_dead_tup DESC\nLIMIT 50",
        ),
        p(
            "cols",
            "Columns of a table",
            "Types, nullability and defaults.",
            &["schema", "columns", "readonly"],
            "SELECT column_name, data_type, character_maximum_length, is_nullable, column_default\nFROM information_schema.columns\nWHERE table_schema = '${schema:public}' AND table_name = '${table:my_table}'\nORDER BY ordinal_position",
        ),
        p(
            "fks",
            "Foreign keys",
            "Every foreign key constraint with its definition.",
            &["schema", "foreign-key", "readonly"],
            "SELECT conrelid::regclass AS table_name, conname AS constraint_name, pg_get_constraintdef(oid) AS definition\nFROM pg_constraint\nWHERE contype = 'f'\nORDER BY 1, 2",
        ),
        p(
            "nopk",
            "Tables without a primary key",
            "Ordinary tables that have no primary key.",
            &["schema", "data-quality", "readonly"],
            "SELECT n.nspname AS schema_name, c.relname AS table_name\nFROM pg_class c\nJOIN pg_namespace n ON n.oid = c.relnamespace\nWHERE c.relkind = 'r' AND n.nspname NOT IN ('pg_catalog', 'information_schema')\n  AND NOT EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid AND i.indisprimary)\nORDER BY 1, 2",
        ),
        p(
            "findcol",
            "Find a column by name",
            "Search all schemas for columns containing a text.",
            &["schema", "search", "readonly"],
            "SELECT table_schema, table_name, column_name, data_type\nFROM information_schema.columns\nWHERE column_name ILIKE '%${name:id}%' AND table_schema NOT IN ('pg_catalog', 'information_schema')\nORDER BY 1, 2, ordinal_position",
        ),
        p(
            "settings",
            "Search settings",
            "pg_settings filtered by name.",
            &["config", "readonly"],
            "SELECT name, setting, unit, context, short_desc\nFROM pg_settings\nWHERE name ILIKE '%${pattern:memory}%'\nORDER BY name",
        ),
        p(
            "ext",
            "Installed extensions",
            "Extensions and their versions.",
            &["extensions", "readonly"],
            "SELECT extname, extversion FROM pg_extension ORDER BY extname",
        ),
        p(
            "roles",
            "Roles",
            "Roles and their main attributes.",
            &["security", "users", "readonly"],
            "SELECT rolname, rolsuper, rolcreatedb, rolcreaterole, rolcanlogin, rolconnlimit\nFROM pg_roles\nORDER BY rolname",
        ),
        p(
            "repl",
            "Replication status",
            "Connected standbys (empty on a standalone server).",
            &["replication", "readonly"],
            "SELECT pid, usename, application_name, client_addr, state, sync_state, replay_lag\nFROM pg_stat_replication",
        ),
        p(
            "seqs",
            "Sequences",
            "Sequences and their last value.",
            &["schema", "sequences", "readonly"],
            "SELECT schemaname, sequencename, last_value, max_value\nFROM pg_sequences\nORDER BY schemaname, sequencename",
        ),
        p(
            "rows",
            "Estimated row counts",
            "Fast row estimates from the statistics collector.",
            &["count", "tables", "readonly"],
            "SELECT schemaname, relname, n_live_tup AS est_rows\nFROM pg_stat_user_tables\nORDER BY n_live_tup DESC\nLIMIT 100",
        ),
        p(
            "explain",
            "EXPLAIN ANALYZE a query",
            "Executes the query and shows the actual plan with buffers.",
            &["explain", "performance"],
            "EXPLAIN (ANALYZE, BUFFERS) ${query:SELECT 1}",
        ),
        p(
            "killq",
            "Cancel a running query",
            "Cancels the statement of a backend pid.",
            &["activity", "admin"],
            "SELECT pg_cancel_backend(${pid:0})",
        ),
        p(
            "kill",
            "Terminate a connection",
            "Closes the connection of a backend pid.",
            &["activity", "admin"],
            "SELECT pg_terminate_backend(${pid:0})",
        ),
    ]
}

fn sqlserver_snippets() -> Vec<Snippet> {
    let e = Some(EngineKind::SqlServer);
    let s = |prefix: &str, name: &str, desc: &str, tags: &[&str], sql: &str| builtin(e, prefix, name, desc, tags, sql);
    vec![
        s(
            "tsize",
            "Table sizes",
            "Rows and reserved size of the biggest tables of the current database.",
            &["size", "tables", "readonly"],
            "SELECT TOP (50) sch.name AS schema_name, t.name AS table_name,\n       MAX(p.rows) AS row_count,\n       CAST(SUM(a.total_pages) * 8 / 1024.0 AS DECIMAL(18, 2)) AS total_mb,\n       CAST(SUM(a.used_pages) * 8 / 1024.0 AS DECIMAL(18, 2)) AS used_mb\nFROM sys.tables t\nJOIN sys.schemas sch ON sch.schema_id = t.schema_id\nJOIN sys.indexes i ON i.object_id = t.object_id\nJOIN sys.partitions p ON p.object_id = i.object_id AND p.index_id = i.index_id\nJOIN sys.allocation_units a ON a.container_id = p.partition_id\nGROUP BY sch.name, t.name\nORDER BY SUM(a.total_pages) DESC",
        ),
        s(
            "dbsize",
            "Database sizes",
            "Size of every database's files.",
            &["size", "databases", "readonly"],
            "SELECT DB_NAME(database_id) AS db, CAST(SUM(size) * 8 / 1024.0 AS DECIMAL(18, 2)) AS size_mb\nFROM sys.master_files\nGROUP BY database_id\nORDER BY size_mb DESC",
        ),
        s(
            "files",
            "Database files",
            "Data and log files of the current database.",
            &["size", "readonly"],
            "SELECT name, type_desc, physical_name, CAST(size * 8 / 1024.0 AS DECIMAL(18, 2)) AS size_mb, growth, is_percent_growth\nFROM sys.database_files",
        ),
        s(
            "runq",
            "Running queries",
            "Requests currently executing, longest first.",
            &["activity", "performance", "readonly"],
            "SELECT r.session_id, r.status, r.command, r.start_time, r.total_elapsed_time AS elapsed_ms,\n       r.wait_type, r.blocking_session_id, DB_NAME(r.database_id) AS db,\n       SUBSTRING(t.text, 1, 200) AS query\nFROM sys.dm_exec_requests r\nCROSS APPLY sys.dm_exec_sql_text(r.sql_handle) t\nWHERE r.session_id <> @@SPID\nORDER BY r.total_elapsed_time DESC",
        ),
        s(
            "blocking",
            "Blocked sessions",
            "Requests waiting for another session.",
            &["locks", "blocking", "readonly"],
            "SELECT r.session_id AS blocked_session, r.blocking_session_id AS blocker, r.wait_type, r.wait_time AS wait_ms,\n       SUBSTRING(t.text, 1, 200) AS blocked_query\nFROM sys.dm_exec_requests r\nCROSS APPLY sys.dm_exec_sql_text(r.sql_handle) t\nWHERE r.blocking_session_id <> 0",
        ),
        s(
            "locks",
            "Current locks",
            "Locks held or requested in the current database.",
            &["locks", "readonly"],
            "SELECT request_session_id, resource_type, request_mode, request_status, resource_description\nFROM sys.dm_tran_locks\nWHERE resource_database_id = DB_ID()\nORDER BY request_session_id",
        ),
        s(
            "trx",
            "Open transactions",
            "Active transactions and the sessions that own them.",
            &["transactions", "readonly"],
            "SELECT st.session_id, at.transaction_id, at.name, at.transaction_begin_time, at.transaction_state\nFROM sys.dm_tran_session_transactions st\nJOIN sys.dm_tran_active_transactions at ON at.transaction_id = st.transaction_id\nORDER BY at.transaction_begin_time",
        ),
        s(
            "idxuse",
            "Index usage",
            "Seeks, scans, lookups and updates per index since the last restart.",
            &["index", "performance", "readonly"],
            "SELECT OBJECT_SCHEMA_NAME(i.object_id) AS schema_name, OBJECT_NAME(i.object_id) AS table_name, i.name AS index_name,\n       ISNULL(us.user_seeks, 0) AS seeks, ISNULL(us.user_scans, 0) AS scans,\n       ISNULL(us.user_lookups, 0) AS lookups, ISNULL(us.user_updates, 0) AS updates\nFROM sys.indexes i\nLEFT JOIN sys.dm_db_index_usage_stats us\n       ON us.object_id = i.object_id AND us.index_id = i.index_id AND us.database_id = DB_ID()\nWHERE OBJECTPROPERTY(i.object_id, 'IsUserTable') = 1 AND i.name IS NOT NULL\nORDER BY ISNULL(us.user_seeks, 0) + ISNULL(us.user_scans, 0) + ISNULL(us.user_lookups, 0)",
        ),
        s(
            "missidx",
            "Missing index suggestions",
            "Indexes the optimizer wished it had.",
            &["index", "performance", "readonly"],
            "SELECT TOP (25) d.statement AS table_name, d.equality_columns, d.inequality_columns, d.included_columns,\n       gs.user_seeks, gs.avg_user_impact\nFROM sys.dm_db_missing_index_details d\nJOIN sys.dm_db_missing_index_groups g ON g.index_handle = d.index_handle\nJOIN sys.dm_db_missing_index_group_stats gs ON gs.group_handle = g.index_group_handle\nORDER BY gs.user_seeks * gs.avg_user_impact DESC",
        ),
        s(
            "frag",
            "Index fragmentation",
            "Fragmented indexes of the current database (LIMITED scan).",
            &["index", "maintenance", "readonly"],
            "SELECT TOP (50) OBJECT_NAME(ips.object_id) AS table_name, i.name AS index_name,\n       ips.avg_fragmentation_in_percent, ips.page_count\nFROM sys.dm_db_index_physical_stats(DB_ID(), NULL, NULL, NULL, 'LIMITED') ips\nJOIN sys.indexes i ON i.object_id = ips.object_id AND i.index_id = ips.index_id\nWHERE ips.page_count > 100 AND i.name IS NOT NULL\nORDER BY ips.avg_fragmentation_in_percent DESC",
        ),
        s(
            "cols",
            "Columns of a table",
            "Types, nullability and identity.",
            &["schema", "columns", "readonly"],
            "SELECT c.column_id, c.name AS column_name, ty.name AS data_type, c.max_length, c.precision, c.scale, c.is_nullable, c.is_identity\nFROM sys.columns c\nJOIN sys.types ty ON ty.user_type_id = c.user_type_id\nWHERE c.object_id = OBJECT_ID('${schema:dbo}.${table:my_table}')\nORDER BY c.column_id",
        ),
        s(
            "fks",
            "Foreign keys",
            "Every foreign key of the current database.",
            &["schema", "foreign-key", "readonly"],
            "SELECT fk.name AS constraint_name,\n       OBJECT_SCHEMA_NAME(fk.parent_object_id) + '.' + OBJECT_NAME(fk.parent_object_id) AS table_name,\n       OBJECT_SCHEMA_NAME(fk.referenced_object_id) + '.' + OBJECT_NAME(fk.referenced_object_id) AS referenced_table,\n       fk.delete_referential_action_desc AS on_delete, fk.update_referential_action_desc AS on_update\nFROM sys.foreign_keys fk\nORDER BY table_name, constraint_name",
        ),
        s(
            "nopk",
            "Tables without a primary key",
            "User tables that have no primary key.",
            &["schema", "data-quality", "readonly"],
            "SELECT sch.name AS schema_name, t.name AS table_name\nFROM sys.tables t\nJOIN sys.schemas sch ON sch.schema_id = t.schema_id\nWHERE OBJECTPROPERTY(t.object_id, 'TableHasPrimaryKey') = 0\nORDER BY 1, 2",
        ),
        s(
            "topq",
            "Top queries by CPU",
            "Cached statements that used the most CPU.",
            &["performance", "slow", "readonly"],
            "SELECT TOP (20) qs.total_worker_time / 1000 AS cpu_ms, qs.execution_count,\n       qs.total_elapsed_time / 1000 AS elapsed_ms, qs.total_logical_reads AS logical_reads,\n       SUBSTRING(st.text, 1, 200) AS query\nFROM sys.dm_exec_query_stats qs\nCROSS APPLY sys.dm_exec_sql_text(qs.sql_handle) st\nORDER BY qs.total_worker_time DESC",
        ),
        s(
            "waits",
            "Wait statistics",
            "What the server waits on most.",
            &["performance", "monitoring", "readonly"],
            "SELECT TOP (20) wait_type, waiting_tasks_count, wait_time_ms, signal_wait_time_ms\nFROM sys.dm_os_wait_stats\nWHERE wait_time_ms > 0 AND wait_type NOT LIKE 'SLEEP%' AND wait_type NOT LIKE 'BROKER%'\nORDER BY wait_time_ms DESC",
        ),
        s(
            "backups",
            "Backup history",
            "The 20 most recent backups recorded in msdb.",
            &["backup", "readonly"],
            "SELECT TOP (20) database_name, type, backup_start_date, backup_finish_date,\n       CAST(backup_size / 1048576.0 AS DECIMAL(18, 2)) AS size_mb\nFROM msdb.dbo.backupset\nORDER BY backup_start_date DESC",
        ),
        s(
            "logins",
            "Server logins",
            "SQL, Windows and group logins.",
            &["security", "users", "readonly"],
            "SELECT name, type_desc, is_disabled, create_date\nFROM sys.server_principals\nWHERE type IN ('S', 'U', 'G')\nORDER BY name",
        ),
        s(
            "version",
            "Server version",
            "Version, edition and instance name.",
            &["status", "readonly"],
            "SELECT @@VERSION AS version, SERVERPROPERTY('Edition') AS edition,\n       SERVERPROPERTY('ProductVersion') AS product_version, SERVERPROPERTY('ServerName') AS server_name",
        ),
        s(
            "rows",
            "Row counts of all tables",
            "Fast row counts from partition metadata.",
            &["count", "tables", "readonly"],
            "SELECT sch.name AS schema_name, t.name AS table_name, SUM(p.rows) AS row_count\nFROM sys.tables t\nJOIN sys.schemas sch ON sch.schema_id = t.schema_id\nJOIN sys.partitions p ON p.object_id = t.object_id AND p.index_id IN (0, 1)\nGROUP BY sch.name, t.name\nORDER BY row_count DESC",
        ),
        s(
            "top",
            "Select top rows",
            "First rows of a table.",
            &["template", "readonly"],
            "SELECT TOP (${limit:100}) * FROM ${table:dbo.my_table}",
        ),
        s(
            "killq",
            "Kill a session",
            "Terminates a session by id.",
            &["activity", "admin"],
            "KILL ${spid:0}",
        ),
    ]
}

fn sqlite_snippets() -> Vec<Snippet> {
    let e = Some(EngineKind::Sqlite);
    let s = |prefix: &str, name: &str, desc: &str, tags: &[&str], sql: &str| builtin(e, prefix, name, desc, tags, sql);
    vec![
        s(
            "tables",
            "Tables and views",
            "Objects of the database.",
            &["schema", "readonly"],
            "SELECT name, type FROM sqlite_master WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY type, name",
        ),
        s(
            "schema",
            "Full schema",
            "CREATE statement of every object.",
            &["schema", "ddl", "readonly"],
            "SELECT type, name, tbl_name, sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY type, name",
        ),
        s(
            "cols",
            "Columns of a table",
            "Name, type, nullability, default and primary key position.",
            &["schema", "columns", "readonly"],
            "SELECT cid, name, type, \"notnull\", dflt_value, pk FROM pragma_table_info('${table:my_table}')",
        ),
        s(
            "idx",
            "Indexes of a table",
            "Index names and uniqueness.",
            &["index", "readonly"],
            "SELECT seq, name, \"unique\", origin, partial FROM pragma_index_list('${table:my_table}')",
        ),
        s(
            "fks",
            "Foreign keys of a table",
            "Outgoing foreign keys.",
            &["schema", "foreign-key", "readonly"],
            "SELECT id, seq, \"table\" AS referenced_table, \"from\", \"to\", on_update, on_delete FROM pragma_foreign_key_list('${table:my_table}')",
        ),
        s(
            "fkcheck",
            "Foreign key violations",
            "Rows that violate a foreign key.",
            &["data-quality", "foreign-key", "readonly"],
            "PRAGMA foreign_key_check",
        ),
        s(
            "integrity",
            "Integrity check",
            "Checks the database file for corruption.",
            &["maintenance", "readonly"],
            "PRAGMA integrity_check",
        ),
        s(
            "size",
            "Database size",
            "File size, free pages and page size.",
            &["size", "readonly"],
            "SELECT page_count * page_size AS bytes, page_size, page_count, freelist_count\nFROM pragma_page_count(), pragma_page_size(), pragma_freelist_count()",
        ),
        s(
            "indexes",
            "All indexes",
            "Every index with its table.",
            &["index", "readonly"],
            "SELECT name, tbl_name, sql FROM sqlite_master WHERE type = 'index' ORDER BY tbl_name, name",
        ),
        s(
            "triggers",
            "All triggers",
            "Triggers and their definition.",
            &["triggers", "readonly"],
            "SELECT name, tbl_name, sql FROM sqlite_master WHERE type = 'trigger' ORDER BY tbl_name, name",
        ),
        s(
            "version",
            "SQLite version",
            "Library version.",
            &["status", "readonly"],
            "SELECT sqlite_version() AS version",
        ),
        s(
            "plan",
            "Query plan",
            "EXPLAIN QUERY PLAN for a statement.",
            &["explain", "performance"],
            "EXPLAIN QUERY PLAN ${query:SELECT 1}",
        ),
        s(
            "vacuum",
            "Vacuum",
            "Rebuilds the file and reclaims free pages.",
            &["maintenance"],
            "VACUUM",
        ),
        s(
            "analyze",
            "Analyze",
            "Refreshes the statistics used by the query planner.",
            &["maintenance"],
            "ANALYZE",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn vals(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn variables_are_listed_in_order_with_defaults() {
        let sql = "SELECT ${cols:a, b} FROM ${table} WHERE ${cols} AND x = '${name:bob}' AND y = ${table:ignored}";
        assert_eq!(
            variables(sql),
            vec![
                ("cols".to_string(), "a, b".to_string()),
                ("table".to_string(), "ignored".to_string()),
                ("name".to_string(), "bob".to_string())
            ]
        );
        assert!(variables("SELECT 1").is_empty());
        // Not variables: no closing brace, invalid names, shell-like text.
        assert!(variables("SELECT '${'").is_empty());
        assert!(variables("SELECT '${a b}' , '${}'").is_empty());
    }

    #[test]
    fn expand_substitutes_defaults_and_values() {
        let sql = "SELECT * FROM ${t:users} WHERE id = ${id} AND n = '${n:x}' -- ${t}";
        assert_eq!(expand(sql, &BTreeMap::new()), "SELECT * FROM users WHERE id =  AND n = 'x' -- users");
        let out = expand(sql, &vals(&[("t", "orders"), ("id", "7")]));
        assert_eq!(out, "SELECT * FROM orders WHERE id = 7 AND n = 'x' -- orders");
        // Default containing a colon.
        assert_eq!(expand("${ts:2024-01-01 10:00:00}", &BTreeMap::new()), "2024-01-01 10:00:00");
        // Text without variables, and `$` alone, are untouched.
        assert_eq!(expand("SELECT '$1', '${'", &BTreeMap::new()), "SELECT '$1', '${'");
        // Unicode survives.
        assert_eq!(expand("SELECT 'é' ${a:ü}", &BTreeMap::new()), "SELECT 'é' ü");
    }

    #[test]
    fn builtins_are_well_formed() {
        let all = builtin_snippets();
        let ids: HashSet<_> = all.iter().map(|s| s.id).collect();
        assert_eq!(ids.len(), all.len(), "duplicate built-in ids");
        let mut prefixes = HashSet::new();
        for s in &all {
            assert!(s.builtin);
            assert!(!s.name.is_empty() && !s.sql.is_empty() && !s.description.is_empty(), "{}", s.name);
            assert!(!s.prefix.is_empty());
            assert!(prefixes.insert((s.engine, s.prefix.clone())), "duplicate prefix {}", s.prefix);
            // Every variable has a default, so the snippet is runnable as is.
            for (name, default) in variables(&s.sql) {
                assert!(!default.is_empty() || name == "columns", "{}: variable {name} has no default", s.name);
            }
            assert!(!expand(&s.sql, &BTreeMap::new()).contains("${"), "{}", s.name);
        }
        for (kind, min) in [
            (EngineKind::MySql, 20),
            (EngineKind::Postgres, 20),
            (EngineKind::SqlServer, 20),
            (EngineKind::Sqlite, 12),
            (EngineKind::Oracle, 12),
        ] {
            let n = all.iter().filter(|s| s.engine == Some(kind)).count();
            assert!(n >= min, "{kind:?} has only {n} built-ins");
        }
        // Ids are stable across calls.
        let again: Vec<_> = builtin_snippets().iter().map(|s| s.id).collect();
        assert_eq!(again, all.iter().map(|s| s.id).collect::<Vec<_>>());
    }

    #[test]
    fn builtins_use_the_right_dialect() {
        for s in builtin_snippets() {
            let sql = s.sql.to_lowercase();
            match s.engine {
                Some(EngineKind::SqlServer) => {
                    assert!(!sql.contains(" limit "), "{} uses LIMIT", s.name);
                    assert!(!sql.contains('`'), "{} uses backticks", s.name);
                }
                Some(EngineKind::Oracle) => assert!(!sql.contains(" limit ") && !sql.contains('`'), "{}", s.name),
                Some(EngineKind::Postgres) | Some(EngineKind::Sqlite) => assert!(!sql.contains('`'), "{} uses backticks", s.name),
                Some(EngineKind::MySql) => assert!(!sql.contains("pg_") && !sql.contains("sys.dm_"), "{}", s.name),
                Some(EngineKind::MongoDb | EngineKind::Redis) => panic!("{}: not an SQL database", s.name),
                None => {
                    // Engine-neutral: no LIMIT/TOP, no backticks.
                    assert!(!sql.contains(" limit ") && !sql.contains(" top ") && !sql.contains('`'), "{}", s.name);
                }
            }
        }
        assert!(builtins_for(EngineKind::Postgres).iter().all(|s| s.engine != Some(EngineKind::MySql)));
        assert!(builtins_for(EngineKind::Sqlite).iter().any(|s| s.engine.is_none()));
    }

    #[test]
    fn store_crud_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SnippetStore::load(dir.path()).unwrap();
        assert!(store.user.is_empty());
        let mut s = Snippet::new("Active users", "SELECT * FROM users WHERE active = 1");
        s.prefix = "au".into();
        s.tags = vec!["users".into()];
        s.engine = Some(EngineKind::MySql);
        let id = store.add(s).unwrap();
        assert!(dir.path().join("snippets.json").exists());

        let reloaded = SnippetStore::load(dir.path()).unwrap();
        assert_eq!(reloaded.user.len(), 1);
        assert_eq!(reloaded.get(id).unwrap().name, "Active users");
        assert!(!reloaded.get(id).unwrap().builtin);

        let mut edited = store.get(id).unwrap().clone();
        edited.name = "Active".into();
        store.update(edited).unwrap();
        assert_eq!(SnippetStore::load(dir.path()).unwrap().get(id).unwrap().name, "Active");

        store.delete(id).unwrap();
        assert!(SnippetStore::load(dir.path()).unwrap().user.is_empty());
        assert!(store.delete(id).is_err());
    }

    #[test]
    fn builtins_are_protected_and_not_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SnippetStore::load(dir.path()).unwrap();
        let b = store.builtins()[0].clone();
        assert!(store.delete(b.id).is_err());
        assert!(store.update(Snippet { name: "x".into(), ..b.clone() }).is_err());
        let copy = store.duplicate(b.id).unwrap();
        assert_ne!(copy, b.id);
        assert!(store.get(copy).unwrap().name.ends_with("(copy)"));
        assert!(!store.get(copy).unwrap().builtin);
        store.delete(copy).unwrap();
        // Nothing but user snippets on disk.
        store.add(Snippet::new("mine", "SELECT 1")).unwrap();
        let text = std::fs::read_to_string(dir.path().join("snippets.json")).unwrap();
        assert!(text.contains("mine") && !text.contains("Table sizes"));
        // A hand-edited file cannot create "builtin" snippets.
        let forged = text.replace("\"name\": \"mine\"", "\"name\": \"mine\", \"builtin\": true");
        std::fs::write(dir.path().join("snippets.json"), forged).unwrap();
        let again = SnippetStore::load(dir.path()).unwrap();
        assert!(!again.user[0].builtin);
    }

    #[test]
    fn validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SnippetStore::load(dir.path()).unwrap();
        assert!(store.add(Snippet::new("  ", "SELECT 1")).is_err());
        assert!(store.add(Snippet::new("x", " ")).is_err());
        assert!(store.update(Snippet::new("ghost", "SELECT 1")).is_err());
    }

    #[test]
    fn corrupt_file_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("snippets.json"), "{not json").unwrap();
        assert!(SnippetStore::load(dir.path()).is_err());
    }

    #[test]
    fn engine_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SnippetStore::load(dir.path()).unwrap();
        let mut mine = Snippet::new("pg only", "SELECT 1");
        mine.engine = Some(EngineKind::Postgres);
        store.add(mine).unwrap();
        store.add(Snippet::new("anywhere", "SELECT 2")).unwrap();
        let my: Vec<_> = store.all(Some(EngineKind::MySql)).iter().map(|s| s.name.clone()).collect();
        assert!(my.contains(&"anywhere".to_string()) && !my.contains(&"pg only".to_string()));
        assert!(store.all(Some(EngineKind::MySql)).iter().all(|s| s.engine != Some(EngineKind::SqlServer)));
        let pg: Vec<_> = store.all(Some(EngineKind::Postgres)).iter().map(|s| s.name.clone()).collect();
        assert!(pg.contains(&"pg only".to_string()));
        assert!(store.all(None).len() > store.all(Some(EngineKind::MySql)).len());
    }

    #[test]
    fn search_ranking() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnippetStore::load(dir.path()).unwrap();
        let r = store.search("table sizes", Some(EngineKind::MySql));
        assert_eq!(r[0].name, "Table sizes");
        let r = store.search("locks", Some(EngineKind::Postgres));
        assert!(r.iter().take(3).any(|s| s.prefix == "locks"));
        // exact prefix beats everything
        let r = store.search("tsize", Some(EngineKind::SqlServer));
        assert_eq!(r[0].prefix, "tsize");
        assert_eq!(r[0].engine, Some(EngineKind::SqlServer));
        assert!(store.search("zzzzzz-nothing", None).is_empty());
        assert_eq!(store.search("", Some(EngineKind::Sqlite)).len(), store.all(Some(EngineKind::Sqlite)).len());
        // all words must match
        assert!(store.search("duplicate bananas", None).is_empty());
        assert!(!store.search("duplicate rows", None).is_empty());
    }

    #[test]
    fn prefix_lookup_prefers_user_snippets() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SnippetStore::load(dir.path()).unwrap();
        assert_eq!(store.find_by_prefix("TSIZE", Some(EngineKind::MySql)).unwrap().engine, Some(EngineKind::MySql));
        assert_eq!(store.find_by_prefix("tsize", Some(EngineKind::Postgres)).unwrap().engine, Some(EngineKind::Postgres));
        assert!(store.find_by_prefix("", None).is_none());
        let mut mine = Snippet::new("my sizes", "SELECT 1");
        mine.prefix = "tsize".into();
        let id = store.add(mine).unwrap();
        assert_eq!(store.find_by_prefix("tsize", Some(EngineKind::MySql)).unwrap().id, id);
    }
}
