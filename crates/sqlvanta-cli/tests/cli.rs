//! Data and schema comparison and the query formats, on SQLite files. No
//! server is needed.

use std::path::Path;
use std::process::{Command, Output};

fn cli(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sqlvanta-cli")).args(args).env("SQLVANTA_DATA_DIR", dir).output().expect("run the CLI")
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn database(dir: &Path, file: &str, sql: &str) -> String {
    let url = format!("sqlite:///{}", dir.join(file).display().to_string().replace('\\', "/"));
    let o = cli(dir, &["query", &url, "-e", sql]);
    assert!(o.status.success(), "{}", text(&o));
    url
}

#[test]
fn compares_sqlite_data_and_reports_differences_by_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let a = database(d, "a.db", "CREATE TABLE t (id integer PRIMARY KEY, n text); INSERT INTO t VALUES (1,'x'),(2,'y')");
    let b = database(d, "b.db", "CREATE TABLE t (id integer PRIMARY KEY, n text); INSERT INTO t VALUES (1,'z')");
    let diff = |extra: &[&str]| {
        let mut args = vec!["data-diff", &a, "main", &b, "main", "--all"];
        args.extend(extra);
        cli(d, &args)
    };
    let plain = diff(&[]);
    assert_eq!(plain.status.code(), Some(0), "{}", text(&plain));
    assert!(text(&plain).contains("INSERT INTO") && text(&plain).contains("UPDATE "), "{}", text(&plain));
    assert_eq!(diff(&["--exit-code"]).status.code(), Some(1));
    let applied = diff(&["--apply", "--yes"]);
    assert_eq!(applied.status.code(), Some(0), "{}", text(&applied));
    assert!(text(&applied).contains("synchronized"), "{}", text(&applied));
    assert_eq!(diff(&["--exit-code"]).status.code(), Some(0));

    // Schemas: the same, and an error is told apart from a difference.
    let schema = |target: &str, extra: &[&str]| {
        let mut args = vec!["schema-diff", &a, "main", target, "main"];
        args.extend(extra);
        cli(d, &args).status.code()
    };
    assert_eq!(schema(&b, &["--exit-code"]), Some(0));
    let c = database(d, "c.db", "CREATE TABLE other (i int)");
    assert_eq!(schema(&c, &[]), Some(0));
    assert_eq!(schema(&c, &["--exit-code"]), Some(1));
    assert_eq!(schema("nowhere", &["--exit-code"]), Some(2));
    assert_eq!(schema("nowhere", &[]), Some(1));
}

#[test]
fn refuses_a_format_that_would_be_ignored() {
    let dir = tempfile::tempdir().unwrap();
    for (url, format) in [("mongodb://127.0.0.1:1/x", "csv"), ("redis://127.0.0.1:1", "json")] {
        let o = cli(dir.path(), &["query", url, "-e", "x", "--format", format]);
        assert!(!o.status.success() && text(&o).contains("--format"), "{}", text(&o));
    }
}

#[test]
fn every_argument_has_help() {
    let dir = tempfile::tempdir().unwrap();
    let commands: [&[&str]; 13] = [
        &["test"],
        &["databases"],
        &["tables"],
        &["query"],
        &["dump"],
        &["restore"],
        &["schema-diff"],
        &["data-diff"],
        &["job", "run"],
        &["job", "list"],
        &["job", "set-password"],
        &["job", "set-mail-password"],
        &["job", "forget-password"],
    ];
    for command in commands {
        let mut args = command.to_vec();
        args.push("-h");
        let help = text(&cli(dir.path(), &args));
        // In the short help each argument is one line: its name, then the text.
        for line in help.lines().filter(|l| l.starts_with("  ")) {
            let words: Vec<&str> = line.split("  ").filter(|w| !w.trim().is_empty()).collect();
            assert!(words.len() > 1, "{command:?}: no help for {line:?}");
        }
    }
}
