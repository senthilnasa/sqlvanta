//! Integration tests against a real MySQL server.
//!
//! Set `SQLVANTA_TEST_MYSQL_URL` (e.g. `mysql://root:secret@127.0.0.1:3306`)
//! to run them; without it they are skipped.

use std::collections::{BTreeMap, HashSet};

use mysql_async::prelude::*;
use mysql_async::{Conn, Pool, Row};
use sqlvanta_core::datagen::{generate_rows, insert_statements, InferOptions, Plan};
use sqlvanta_core::db::meta;
use sqlvanta_core::engine::Dialect;
use sqlvanta_core::profile::EngineKind;
use sqlvanta_core::snippets::{builtins_for, expand};

fn url() -> Option<String> {
    match std::env::var("SQLVANTA_TEST_MYSQL_URL") {
        Ok(u) if !u.trim().is_empty() => Some(u),
        _ => {
            eprintln!("SQLVANTA_TEST_MYSQL_URL not set: skipping");
            None
        }
    }
}

async fn connect(url: &str) -> (Pool, Conn) {
    let pool = Pool::new(url);
    let conn = pool.get_conn().await.expect("connect to the test MySQL server");
    (pool, conn)
}

fn temp_db_name(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

#[tokio::test]
async fn generated_rows_insert_into_mysql() {
    let Some(url) = url() else { return };
    let (pool, mut conn) = connect(&url).await;
    let db = temp_db_name("sqlvanta_dg");
    conn.query_drop(format!("CREATE DATABASE `{db}`")).await.unwrap();

    let result = async {
        conn.query_drop(format!(
            "CREATE TABLE `{db}`.`people` (
                id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
                email VARCHAR(40) NOT NULL UNIQUE,
                username VARCHAR(16) NOT NULL,
                first_name VARCHAR(30) NOT NULL,
                last_name VARCHAR(30) NULL,
                phone VARCHAR(20) NULL,
                city VARCHAR(12) NULL,
                code CHAR(3) NOT NULL,
                bio TEXT NULL,
                age TINYINT UNSIGNED NOT NULL,
                score SMALLINT NOT NULL,
                balance DECIMAL(8,2) NOT NULL,
                ratio DOUBLE NULL,
                active TINYINT(1) NOT NULL,
                status ENUM('new','it''s ok','done') NOT NULL,
                tags SET('a','b','c') NULL,
                born DATE NOT NULL,
                created_at DATETIME NOT NULL,
                updated_at TIMESTAMP NULL,
                at_time TIME NULL,
                yr YEAR NULL,
                settings JSON NULL,
                token BINARY(8) NOT NULL,
                avatar BLOB NULL,
                uid CHAR(36) NOT NULL,
                total INT GENERATED ALWAYS AS (age * 2) STORED
            )"
        ))
        .await
        .unwrap();

        let cols = meta::columns(&mut conn, &db, "people").await.unwrap();
        let plan = Plan::infer(&cols, &[], &BTreeMap::new(), &InferOptions::default());
        // auto_increment `id` and generated `total` are not inserted
        assert!(!plan.active_names().contains(&"id"));
        assert!(!plan.active_names().contains(&"total"));
        assert!(plan.warnings().is_empty(), "{:?}", plan.warnings());

        let rows = generate_rows(&plan, 500);
        assert_eq!(rows.len(), 500);
        let stmts = insert_statements(Dialect::MySql, &db, "people", &plan, &rows, 100);
        assert_eq!(stmts.len(), 5);
        for (sql, params) in &stmts {
            let values: Vec<mysql_async::Value> = params.iter().map(|c| c.to_value()).collect();
            conn.exec_drop(sql.as_str(), values).await.unwrap_or_else(|e| panic!("insert failed: {e}\n{}", &sql[..sql.len().min(300)]));
        }

        let (count, distinct_emails, distinct_names): (u64, u64, u64) = conn
            .query_first(format!("SELECT COUNT(*), COUNT(DISTINCT email), COUNT(DISTINCT username) FROM `{db}`.`people`"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(count, 500);
        assert_eq!(distinct_emails, 500, "unique column must not collide");
        assert!(distinct_names > 1);

        // Values are within the declared types.
        let bad: u64 = conn
            .query_first(format!(
                "SELECT COUNT(*) FROM `{db}`.`people` WHERE CHAR_LENGTH(city) > 12 OR age NOT BETWEEN 18 AND 90 OR balance < 0 OR active NOT IN (0,1)"
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bad, 0);
        let statuses: Vec<String> = conn.query(format!("SELECT DISTINCT status FROM `{db}`.`people`")).await.unwrap();
        let allowed: HashSet<&str> = ["new", "it's ok", "done"].into_iter().collect();
        assert!(statuses.iter().all(|s| allowed.contains(s.as_str())), "{statuses:?}");
        let nulls: u64 = conn.query_first(format!("SELECT COUNT(*) FROM `{db}`.`people` WHERE phone IS NULL")).await.unwrap().unwrap();
        assert!(nulls > 0 && nulls < 100, "nullable column should have a few NULLs, got {nulls}");
        let total: u64 = conn.query_first(format!("SELECT COUNT(*) FROM `{db}`.`people` WHERE total = age * 2")).await.unwrap().unwrap();
        assert_eq!(total, 500);

        // Same plan, same data: regenerating gives identical rows.
        assert_eq!(rows, generate_rows(&plan, 500));
    }
    .await;

    let _ = conn.query_drop(format!("DROP DATABASE IF EXISTS `{db}`")).await;
    drop(conn);
    let _ = pool.disconnect().await;
    result
}

/// Every read-only built-in MySQL snippet must be valid, runnable SQL.
#[tokio::test]
async fn builtin_mysql_snippets_run() {
    let Some(url) = url() else { return };
    let (pool, mut conn) = connect(&url).await;
    let db = temp_db_name("sqlvanta_sn");
    conn.query_drop(format!("CREATE DATABASE `{db}`")).await.unwrap();
    conn.query_drop(format!("USE `{db}`")).await.unwrap();
    conn.query_drop("CREATE TABLE my_table (col1 INT, col2 INT, id INT PRIMARY KEY)").await.unwrap();

    let mut failures = Vec::new();
    let mut ran = 0;
    for s in builtins_for(EngineKind::MySql) {
        // Only snippets that read; templates and admin actions need real objects.
        if !s.tags.iter().any(|t| t == "readonly") {
            continue;
        }
        let sql = expand(&s.sql, &BTreeMap::new());
        match conn.query::<Row, _>(sql.as_str()).await {
            Ok(_) => ran += 1,
            Err(e) => failures.push(format!("{} ({}): {e}", s.name, s.prefix)),
        }
    }

    let _ = conn.query_drop(format!("DROP DATABASE IF EXISTS `{db}`")).await;
    drop(conn);
    let _ = pool.disconnect().await;
    assert!(ran >= 20, "only {ran} snippets ran");
    assert!(failures.is_empty(), "snippets failed:\n{}", failures.join("\n"));
}
