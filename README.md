<div align="center">

  <img src="https://raw.githubusercontent.com/senthilnasa/sqlvanta/main/res/logo_head.png" alt="SQLvanta logo" width="160"/>

  # SQLvanta

  **A fast, native database client for MySQL, MariaDB, PostgreSQL, SQL Server and SQLite, written in Rust.**

  <p>
    <a href="https://github.com/senthilnasa/sqlvanta/stargazers"><img src="https://img.shields.io/github/stars/senthilnasa/sqlvanta?style=social" alt="Stars"/></a>
    <a href="https://sqlvanta.senthilnasa.me"><img src="https://img.shields.io/badge/Website-Live-brightgreen?style=flat&logo=google-chrome" alt="Website"/></a>
    <a href="https://github.com/senthilnasa/sqlvanta/actions/workflows/build.yml"><img src="https://github.com/senthilnasa/sqlvanta/actions/workflows/build.yml/badge.svg" alt="Build"/></a>
    <a href="https://github.com/senthilnasa/sqlvanta/issues"><img src="https://img.shields.io/github/issues/senthilnasa/sqlvanta" alt="Issues"/></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg" alt="MIT license"/></a>
  </p>

  *Native desktop app (Windows, macOS, Linux) · command-line tool · Docker images · no telemetry*

</div>

![Table data view](docs/assets/screenshots/table-data.png)

## What it is

SQLvanta is a free, open-source alternative to SQLyog, Navicat and TablePlus. Version 2 is a full rewrite
in Rust (the earlier Flutter client is in the git history). The UI is built with
[egui](https://github.com/emilk/egui), so the app is a single native binary with no web view, and it
starts in well under a second.

| Query editor | ER diagram |
| :---: | :---: |
| ![Query editor](docs/assets/screenshots/query-editor.png) | ![ER diagram](docs/assets/screenshots/er-diagram.png) |
| **Server dashboard** | **Connection manager** |
| ![Dashboard](docs/assets/screenshots/dashboard.png) | ![Connections](docs/assets/screenshots/connections.png) |

## Features

**Connections**
- MySQL 5.7+/8.x, MariaDB 10.x/11.x, PostgreSQL 12+, SQL Server 2017+ and SQLite 3, several open at once.
- TLS modes (disabled, preferred, verify CA, verify identity) with a custom CA file.
- SSH tunnels (password or private key), with trust-on-first-use host-key checking.
- A connection dialog with Server, SSH, SSL and Advanced pages; query tabs, and connections with a saved password, can be restored at the next start.
- Read-only connections, per-connection colour tags, folders, init SQL, a connection test, and automatic reconnects for query tabs.
- Saved passwords are encrypted in a local vault (Argon2id + XChaCha20-Poly1305) behind a master password, with auto-lock after inactivity.
- Connections can also come from environment variables (`SQLVANTA_CONNECTIONS`), for scripts and containers.

**SQL editor**
- Syntax highlighting, line numbers, code folding, and formatting (F12).
- Schema-aware autocomplete for databases, tables, columns, aliases, functions, keywords and snippets.
- Run the statement at the cursor (F9), the selection (Ctrl+F9) or everything (Shift+F9), including `DELIMITER` blocks and `GO` batches. Each statement gets its timing, row count and warnings, and a failed statement is highlighted in the editor.
- Cancel a running query (Esc), with a statement timeout and row limit.
- Before running, asks for confirmation on `DROP`/`TRUNCATE` and on `DELETE`/`UPDATE` without `WHERE`.
- Execute and edit the result (F8). Transactions with savepoints and isolation levels from the menu.
- A query profiler, and EXPLAIN as a plan tree that flags full table scans; JSON plans on MySQL and PostgreSQL.
- Numbered result tabs, Profiler, Messages, Table Data, Info and History panes below the editor (Alt+1 to Alt+9).
- Query history with search, favourites, `.sql` file open/save, and multiple tabs.

**Data**
- Paged, sortable grid, form and text views, with filters (=, ≠, <, >, LIKE, IN, IS NULL…) or a raw `WHERE`.
- Lists for `ENUM`/`SET`, a calendar for dates, a picker for foreign keys, and a viewer for text, JSON, images and hex.
- Inline editing, adding and deleting rows. Changes are saved in one transaction, can be previewed as SQL first, and roll back if a row changed underneath.
- Copy as TSV, CSV, SQL or JSON, and export to CSV, TSV, fixed width, JSON, JSON Lines, XML, SQL `INSERT`, Markdown, HTML or XLSX.
- Import CSV, JSON, XML and Excel files, tables or queries of another connection, and ODBC sources (Windows), into any engine. New tables are created with detected types; column mapping, preview, and insert/ignore/replace/upsert modes.
- Data search across databases, tables and columns.
- Test-data generator: names, emails, addresses, dates, patterns, foreign-key-aware values and more, with a preview, a seed and batched inserts.

**Schema**
- Object browser with filter (names or regular expressions), multiple selection, drag and drop, and a full right-click menu: databases/schemas, tables, views, procedures, functions, triggers and events.
- Visual table designer: columns, indexes, foreign keys and check constraints, with a SQL preview before applying. On SQLite it rebuilds the table safely when `ALTER TABLE` can't make the change.
- Create, alter, rename, duplicate, truncate and drop tables and databases; edit views, routines, triggers and events as SQL.
- **ER diagram** across databases and across connections:
  - Layout: drag nodes, or use automatic layered, force-directed or grid layout, with clusters per database.
  - Relationships: foreign-key edges with crow's-foot ends, plus virtual relations you draw yourself.
  - Export to SVG and PNG; save and load layouts.
- **Visual query builder:**
  - Add tables by drag and drop; joins are suggested from foreign keys.
  - Pick columns, aggregates, WHERE/HAVING, ORDER BY, GROUP BY and limits.
  - Generates SQL in each engine's dialect.

**Administration** (MySQL/MariaDB unless noted)
- Users and privileges down to columns and routines: create, clone, rename, drop, limits, grant and revoke. Basic role management on PostgreSQL and SQL Server.
- Process list with auto-refresh and kill query/connection (also PostgreSQL and SQL Server).
- Server dashboard: live queries/s, connections, traffic and buffer-pool hit-ratio charts, plus status and variables. Works on all engines, with fewer metrics on SQLite.
- Backup to `.sql` / `.sql.gz` covering structure, data, views, routines, triggers and events, with DEFINER stripping and consistent snapshots. Restore with progress and a report of failed statements.
- Scheduled jobs: backups with retention, data synchronization, imports, and queries mailed as reports. They run in the app, or without it through Windows Task Scheduler or `sqlvanta-cli job run`.
- Copy tables or a database to another server.
- Table diagnostics, flush, redundant-index finder, and schema documentation as HTML.
- SQLite: online file backup and restore.
- Schema synchronization for MySQL/MariaDB, including across servers: pick objects, see both definitions side by side, then run or save the script.
- Data synchronization and visual data compare between two servers of the same type (one-way or two-way), with row-by-row choices.
- Snippet library: about 90 built-in snippets for the four engines, plus your own with `${variables}`.

**Interface**
- The classic three-pane layout of SQLyog: menus, toolbar, object browser on the left, editor above the results, with the same function keys.
- Dark, light or system theme, adjustable font size, and keyboard shortcuts (Help → Keyboard shortcuts).
- Tabs that warn before closing with unsaved changes, toasts, and a status bar showing the engine, TLS, SSH and read-only state.

## Install

Download a build from the [latest release](https://github.com/senthilnasa/sqlvanta/releases/latest):

| Platform | Installer | Without installing |
| --- | --- | --- |
| Windows x64 | [sqlvanta-windows-x64-setup.exe](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-windows-x64-setup.exe) | [sqlvanta-windows-x64.zip](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-windows-x64.zip) |
| macOS (Apple silicon) | [sqlvanta-macos-arm64.dmg](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-macos-arm64.dmg) | [sqlvanta-macos-arm64.tar.gz](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-macos-arm64.tar.gz) |
| macOS (Intel) | [sqlvanta-macos-x64.dmg](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-macos-x64.dmg) | [sqlvanta-macos-x64.tar.gz](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-macos-x64.tar.gz) |
| Debian, Ubuntu x64 | [sqlvanta-linux-x64.deb](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-linux-x64.deb) | [sqlvanta-linux-x64.tar.gz](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-linux-x64.tar.gz) |
| Fedora x64 | [sqlvanta-linux-x64.rpm](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-linux-x64.rpm) | [sqlvanta-linux-x64.tar.gz](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-linux-x64.tar.gz) |

- **Windows:** run the setup file. It installs for the current user and needs no administrator rights.
- **macOS:** open the disk image and drag SQLvanta to Applications.
- **Debian, Ubuntu:** `sudo apt install ./sqlvanta-linux-x64.deb`
- **Fedora:** `sudo dnf install ./sqlvanta-linux-x64.rpm`

Every download contains `sqlvanta` (desktop app) and `sqlvanta-cli`. Uninstalling keeps your saved connections and
settings. Nothing is code-signed with a paid certificate yet, so Windows SmartScreen and macOS Gatekeeper ask for
confirmation on first launch; on a Mac, allow it under System Settings > Privacy & Security.

The installers are built by the `Build & Release` workflow from the files in [packaging](packaging). Pushing a tag
that matches the version in `Cargo.toml`, such as `v2.0.0`, publishes them as a release.

## Build from source

Requires a stable Rust toolchain ([rustup](https://rustup.rs), 1.85 or newer). On Linux you also need the
usual X11/Wayland and OpenGL runtime libraries. On Windows you need the MSVC build tools.

```bash
git clone https://github.com/senthilnasa/sqlvanta.git
cd sqlvanta
cargo run --release -p sqlvanta          # desktop app
cargo run --release -p sqlvanta-cli -- --help
cargo test --workspace                   # unit tests (integration tests skip without servers)
```

Release binaries are written to `target/release/sqlvanta` and `target/release/sqlvanta-cli`.

## Command line

```bash
sqlvanta-cli test   "mysql://root@127.0.0.1:3306/"          # version, TLS, latency
sqlvanta-cli query  "postgres://app@db/shop" -e "select * from orders limit 5" --format csv
sqlvanta-cli query  "Production" -f report.sql --format json     # a saved connection by name
sqlvanta-cli dump   "mysql://root@db/" shop crm -o nightly.sql.gz
sqlvanta-cli restore "mysql://root@staging/" nightly.sql.gz --database shop_copy
sqlvanta-cli schema-diff "mysql://root@db/" shop "mysql://root@staging/" shop > sync.sql
sqlvanta-cli data-diff   "mysql://root@db/" shop "mysql://root@staging/" shop customers
sqlvanta-cli job list                                       # scheduled jobs of the app
sqlvanta-cli job run "Nightly backup"
```

Passwords come from the URL, `SQLVANTA_PASSWORD`, an environment profile, the vault
(`SQLVANTA_MASTER_PASSWORD` or a prompt), or an interactive prompt. They are never printed.
Destructive commands ask for confirmation unless you pass `--yes`.

## Docker

`docker-compose.yml` starts MySQL 8.4, MariaDB 11.4, PostgreSQL 17 and SQL Server 2022 with health checks,
named volumes and a sample `sqlvanta_demo` database. Every port is bound to 127.0.0.1 only.

```bash
cp .env.example .env        # then set your own passwords in .env
docker compose up -d --wait mysql mariadb postgres mssql

# CLI in a container
docker compose --profile cli run --rm cli query "mysql://root@mysql/sqlvanta_demo" -e "show tables"

# Desktop app in a container (Linux host with X11)
xhost +local: && docker compose --profile gui up app
```

The `Dockerfile` has two targets, `cli` and `app`. Both run as an unprivileged user and keep their data in the
`/data` volume:

```bash
docker build --target cli -t sqlvanta-cli .
docker build --target app -t sqlvanta .
```

## Configuration

| Variable | Purpose |
| --- | --- |
| `SQLVANTA_DATA_DIR` | Where settings, connections, the vault, history, snippets and schedules are stored (default: the OS app-data folder). |
| `SQLVANTA_CONNECTIONS` | Comma-separated `name=url` list of connections to add at startup. |
| `SQLVANTA_PASSWORD_<n>` | Password for the n-th entry of `SQLVANTA_CONNECTIONS`. |
| `SQLVANTA_PASSWORD` | Password for CLI targets. |
| `SQLVANTA_MASTER_PASSWORD` | Vault master password for the CLI (otherwise prompted). |
| `RUST_LOG` | Log level (`info`, `debug`, …). The app also writes `sqlvanta.log` in the data folder. |
| `SQLVANTA_SCREENSHOT` | Save one rendered frame as PNG and exit (startup checks and documentation). |

## Architecture

```
crates/
  sqlvanta-core   engine-independent library: no UI
    engine/       Session/Connection dispatch over the four drivers, capabilities, SQL dialects
      postgres.rs   tokio-postgres + rustls
      mssql.rs      tiberius + rustls
      sqlite.rs     rusqlite (bundled SQLite)
    db/           MySQL/MariaDB driver (mysql_async): metadata, DDL, data editing, users, admin
    sql/          statement splitter, classifier (destructive / read-only), formatter, quoting
    backup.rs     dump & restore          compare/   schema and data diff
    io/           import & export         complete.rs  autocomplete
    datagen.rs    test data               snippets.rs, schedule.rs, dashboard.rs
    vault.rs      encrypted credentials   tunnel.rs  SSH (russh)   store.rs  profiles & history
  sqlvanta-cli    clap-based command-line tool
  sqlvanta-app    egui/eframe desktop application (tabs/, widgets/, explorer, connections)
```

Every database call is async (Tokio) and runs off the UI thread. The UI polls task handles each frame and
never blocks. Statements are built from bound parameters or quoted identifiers, data types, engines and
collations are checked against whitelists, and errors and logs never contain passwords.

## Engine support

| Feature | MySQL / MariaDB | PostgreSQL | SQL Server | SQLite |
| --- | :---: | :---: | :---: | :---: |
| Browse, edit, query, export | ✓ | ✓ | ✓ | ✓ |
| Table designer | ✓ | ✓ | ✓ | ✓ (rebuilds when needed) |
| ER diagram, query builder, autocomplete, test data | ✓ | ✓ | ✓ | ✓ |
| EXPLAIN | JSON tree | JSON tree | estimated plan (text) | query plan |
| Procedures / functions / triggers | ✓ | ✓ | ✓ | triggers |
| Events | ✓ | – | – | – |
| Process list / kill | ✓ | ✓ | ✓ (kill ends the session) | – |
| Dashboard | ✓ | ✓ | ✓ | basic |
| Users & privileges | ✓ | basic | basic | – |
| SQL dump / restore, scheduled backups | ✓ | – | – | file backup/restore |
| Schema synchronization | ✓ | – | – | – |
| Data synchronization, visual data compare | ✓ | ✓ | ✓ | ✓ |
| Import (files, other connections, ODBC) | ✓ | ✓ | ✓ | ✓ |

Features an engine doesn't support are hidden or show a short note, rather than failing.

## Known limitations

- PostgreSQL, SQL Server and SQLite have no logical dump or schema synchronization yet. Use `pg_dump`,
  `sqlpackage` or the SQLite file backup in the meantime.
- Data synchronization needs the same engine and table names on both sides, and a key in each table.
- Moments with a UTC offset are written as UTC into columns that cannot keep an offset.
- SQL Server: cancelling a query kills its session, because the driver has no attention signal, and the tab then
  reconnects. Only estimated plans are shown.
- PostgreSQL: inserted rows don't report generated ids. Neither PostgreSQL nor SQL Server can reorder columns in
  the designer.
- SQLite uses one shared connection per database file, so a long query in one tab blocks the others until it
  finishes or is cancelled.
- Scheduled jobs run while the app is open, or through Windows Task Scheduler; other systems can call `sqlvanta-cli job run` from cron.
- Autocomplete is heuristic. Columns of CTEs and derived tables are not resolved.
- Not implemented compared with commercial tools: Oracle, MongoDB and Redis drivers; Kerberos/LDAP or cloud IAM
  authentication; SSH agent forwarding and jump hosts; result charts; AI assistance; team sharing of connections;
  a web or mobile version (the old Flutter client had experimental ones).

## Contributing

Issues and pull requests are welcome. Before opening a PR, run:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Integration tests run against real servers when these variables are set (CI sets all of them with
`docker compose`): `SQLVANTA_TEST_MYSQL_URL`, `SQLVANTA_TEST_MARIADB_URL`, `SQLVANTA_TEST_POSTGRES_URL` and
`SQLVANTA_TEST_MSSQL_URL`. They only create and drop their own `sqlvanta_it_*` / `sv_t_*` objects.

## License

[MIT](LICENSE) © senthilnasa
