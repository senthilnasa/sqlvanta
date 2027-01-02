<div align="center">

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/senthilnasa/sqlvanta/main/res/logo_head_dark.png"/>
    <img src="https://raw.githubusercontent.com/senthilnasa/sqlvanta/main/res/logo_head.png" alt="SQLvanta logo" width="160"/>
  </picture>

  # SQLvanta

  **A fast, native database client for MySQL, MariaDB, PostgreSQL, SQL Server, SQLite, Oracle, MongoDB and Redis, written in Rust.**

  <p>
    <a href="https://github.com/senthilnasa/sqlvanta/stargazers"><img src="https://img.shields.io/github/stars/senthilnasa/sqlvanta?style=social" alt="Stars"/></a>
    <a href="https://sqlvanta.senthilnasa.me"><img src="https://img.shields.io/badge/Website-Live-brightgreen?style=flat&logo=google-chrome" alt="Website"/></a>
    <a href="https://github.com/senthilnasa/sqlvanta/actions/workflows/build.yml"><img src="https://github.com/senthilnasa/sqlvanta/actions/workflows/build.yml/badge.svg" alt="Build"/></a>
    <a href="https://github.com/senthilnasa/sqlvanta/issues"><img src="https://img.shields.io/github/issues/senthilnasa/sqlvanta" alt="Issues"/></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg" alt="MIT license"/></a>
  </p>

  *Native desktop app (Windows, macOS, Linux) · command-line tool · Docker images · no telemetry*

</div>

![SQLvanta in 20 seconds: write a query with autocomplete, run it, chart the result, edit a row, open the ER diagram](docs/assets/demo.gif)

## Quick start

1. **Install it.** Windows: [Microsoft Store](https://apps.microsoft.com/detail/9N1Q00257CWZ). macOS: `brew install --cask senthilnasa/tap/sqlvanta`.
   Linux and everything else: [Install](#install).
2. **Connect.** Start SQLvanta, choose your database type, fill in the host, user and password, and press **Test connection**, then
   **Connect**. For SQLite, just choose the file.
3. **Run a query.** Click a database on the left, type `SELECT`, pick a table from the suggestions and press **F9**.

Something unclear? [Tell us where you got stuck](https://github.com/senthilnasa/sqlvanta/discussions), it helps the next person.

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

- **Eight databases in one app:** MySQL, MariaDB, PostgreSQL, SQL Server, SQLite, Oracle, MongoDB and Redis, with TLS, SSH and HTTP tunnels.
- **SQL editor** with autocomplete, formatting, history, query plans, and a question before a dangerous statement runs.
- **Data grid** with editing, filters, charts, and import and export (CSV, Excel, JSON, SQL and more).
- **ER diagram, query builder and table designer.**
- **Backups, scheduled jobs, and schema and data synchronization** between servers.
- **Users, process list and a live dashboard.**
- **AI, if you want it:** an assistant that works with your ChatGPT plan, and [one-click connection](#ai-apps-mcp) for Claude, ChatGPT,
  Cursor and VS Code, read only unless you allow more.
- **Passwords in an encrypted vault.** No telemetry.
- **Seven languages**, and a light and a dark theme.

<details>
<summary><b>All features in detail</b></summary>

**Connections**
- MySQL 5.7+/8.x, MariaDB 10.x/11.x, PostgreSQL 12+, SQL Server 2017+, SQLite 3, Oracle Database 21c and 23ai, MongoDB and Redis / Valkey, several open at once, and the same server more than once, each time in a tab of its own. Oracle needs the free [Oracle Instant Client](#oracle).
- TLS modes (disabled, preferred, required, verify CA, verify identity) with a custom CA file.
- SSH tunnels with a password, a private key or an SSH agent, through any number of jump hosts, with host keys you confirm on first use. Servers can be imported from `~/.ssh/config`.
- [HTTP tunnel](#http-tunnel) for a database whose port is closed, as on shared web hosting: a PHP script you upload to your web server passes the connection on.
- Sign-in beyond passwords: see [Sign-in methods](#sign-in-methods).
- Team connections in a shared file (a network or synchronized folder). Passwords stay personal, or are encrypted with a team passphrase.
- A connection dialog with Server, SSH, HTTP, SSL and Advanced pages; query tabs, and connections with a saved password, can be restored at the next start.
- Read-only connections, per-connection colour tags, folders, init SQL, a connection test, and automatic reconnects for query tabs.
- Saved passwords are encrypted in a local vault (Argon2id + XChaCha20-Poly1305) behind a master password, with auto-lock after inactivity (Tools → Preferences → Security, where the password can also be changed).
- Connections can also come from environment variables (`SQLVANTA_CONNECTIONS`), for scripts and containers.

**SQL editor**
- Syntax highlighting, line numbers, code folding, and formatting (F12).
- Schema-aware autocomplete for databases, tables, columns, aliases, functions, keywords and snippets.
- Run the statement at the cursor (F9), the selection (Ctrl+F9) or everything (Shift+F9), including `DELIMITER` blocks and `GO` batches. Each statement gets its timing, row count and warnings, and a failed statement is highlighted in the editor.
- Cancel a running query (Esc), with a statement timeout (on every SQL engine) and row limit.
- Before running, asks for confirmation on `DROP`/`TRUNCATE` and on `DELETE`/`UPDATE` without `WHERE`.
- Find and replace with whole word, regular expressions and "in selection"; line bookmarks (Ctrl+F2, Ctrl+F3).
- Execute and edit the result (F8). Transactions with savepoints and isolation levels from the menu.
- A query profiler, and EXPLAIN as a plan tree that flags full table scans; JSON plans on MySQL and PostgreSQL.
- Numbered result tabs, Profiler, Messages, Table Data, Info and History panes below the editor (Alt+1 to Alt+9).
- Query history with search, favourites, `.sql` file open/save, and multiple tabs.

**Data**
- Paged, sortable grid, form, text and chart views (Ctrl+L), with filters (=, ≠, <, >, LIKE, IN, IS NULL…) or a raw `WHERE`.
- Lists for `ENUM`/`SET`, a calendar for dates, a picker for foreign keys, and a viewer for text, JSON, images and hex.
- Inline editing, adding and deleting rows. Changes are saved in one transaction, can be previewed as SQL first, and roll back if a row changed underneath.
- **Charts** of any result or table page (Ctrl+Shift+G): column, bar, line, area, scatter, pie, donut and single values, chosen automatically and adjustable. Hover, zoom and filter by the legend; export to PNG or SVG.
- Copy as TSV, CSV, SQL or JSON, and export to CSV, TSV, fixed width, JSON, JSON Lines, XML, SQL `INSERT`, Markdown, HTML or XLSX.
- Import CSV, JSON, XML and Excel files, tables or queries of another connection, and ODBC sources (Windows), into any engine. New tables are created with detected types; column mapping, preview, and insert, insert-new-rows-only and upsert modes, plus replace on MySQL, MariaDB and SQLite.
- Data search across databases, tables and columns.
- Test-data generator: names, emails, addresses, dates, patterns, foreign-key-aware values and more, with a preview, a seed and batched inserts.

**Schema**
- Object browser with filter (names or regular expressions), multiple selection, drag and drop, and a full right-click menu: databases/schemas, tables, views, procedures, functions, triggers and events.
- Visual table designer: columns, indexes, foreign keys and check constraints, with a SQL preview before applying. On SQLite it rebuilds the table safely when `ALTER TABLE` can't make the change.
- Create, alter, rename, duplicate, truncate and drop tables; rename, truncate, empty and drop databases on MySQL/MariaDB and SQL Server and schemas on PostgreSQL (altering a database is MySQL/MariaDB only); create and edit views, routines, triggers and events as SQL.
- **ER diagram** across databases and across connections:
  - Layout: drag nodes, or use automatic layered, force-directed or grid layout, with clusters per database.
  - Relationships: foreign-key edges with crow's-foot ends, plus virtual relations you draw yourself.
  - Export the whole diagram to SVG and PNG, or print it; save and load layouts.
- **Visual query builder:**
  - Add tables by drag and drop; joins are suggested from foreign keys.
  - Pick columns, aggregates, WHERE/HAVING, ORDER BY, GROUP BY and limits.
  - Generates SQL in each engine's dialect.

**MongoDB**
- Databases, collections, views and indexes in the browser. Documents as a table, tree, JSON or chart, with filter, projection, sort and paging.
- Insert, edit, duplicate and delete documents as Extended JSON, so types are kept, with a warning when someone else changed the document.
- Query tabs with a subset of mongosh syntax (`find`, `aggregate`, commands), history, cancel and explain.
- Index management, validation rules, a schema overview from a sample, users and roles, server status, and running operations with kill.
- Import and export of JSON, JSON Lines and CSV; backup and restore as a zip of Extended JSON Lines with indexes and options.

**Redis / Valkey**
- Key browser that uses `SCAN`, never `KEYS`, with pattern and type filters and a tree by separator.
- Editors for strings (text, JSON, hex), hashes, lists, sets and sorted sets; streams can be read, added to and trimmed by entry. Set or remove expiry times.
- Console with history and completion. Dangerous commands ask first, and are refused on read-only connections.
- Server information, slow log, clients with kill, pub/sub, ACL users, and export/import of keys as JSON.

**AI assistant** (optional, off by default)
- Writes, explains and fixes SQL, MongoDB statements and Redis commands, and suggests improvements such as indexes (Ctrl+Shift+A), with your ChatGPT plan ("Continue with ChatGPT", no key needed), your own Anthropic key or any OpenAI-compatible endpoint, including local ones (Ollama, LM Studio) and OpenAI, Gemini or Azure through their compatible addresses. "Fix with AI" sits beside a failed statement or command, and "Explain table" or "Explain collection" in the browser. It works in SQL and MongoDB query tabs and in the Redis console.
- It sends your question, the SQL concerned and the names, types, keys, indexes and comments of the tables involved to the service you chose, only when you ask; sample rows only if you allow it. It never runs anything by itself.
- For MongoDB it sends collection names, indexes, and field names and types from a few documents. For Redis it sends key name patterns (`user:123` as `user:*`) with types and counts. Document and key values go only if you allow sample data.
- The model is picked from the server's own list or typed. Ollama is told how much to read, so a long request is never cut silently; you are told when something is shortened or left out.
- Follows `HTTPS_PROXY` and `NO_PROXY`, and trusts the operating system's certificates.

**Administration** (MySQL/MariaDB unless noted)
- Users and privileges down to columns and routines: create, clone, rename, drop, limits, grant and revoke.
- Users, roles and permissions on PostgreSQL (role attributes, memberships, default privileges, safe drop of roles that own objects), SQL Server (logins, database users and roles, GRANT/DENY, orphaned users) and Oracle (users, quotas, roles, system, object and column privileges), with the SQL shown before it runs.
- Process list with auto-refresh and kill query/connection (also PostgreSQL, SQL Server and Oracle).
- Server dashboard: live connections, queries or transactions per second and buffer-pool hit-ratio charts, plus status and variables. Traffic: bytes on MySQL, MariaDB and Oracle, network packets on SQL Server; PostgreSQL counts no network traffic, so it charts rows and data read, found in buffers and written to temporary files (for the current database). Works on all engines, with fewer metrics on SQLite.
- Backup to `.sql` / `.sql.gz` covering structure, data, views, routines, triggers and events, with DEFINER stripping and consistent snapshots; also for PostgreSQL, SQL Server, SQLite and Oracle, with what each engine has. Restore with progress and a report of failed statements.
- Scheduled jobs: backups with retention, data synchronization, imports, and queries mailed as reports (always, on error, or only when the query returns rows). They run in the app, or without it through Windows Task Scheduler or `sqlvanta-cli job run`.
- Copy tables or a database to another server of the same type: MySQL/MariaDB, PostgreSQL, SQL Server, SQLite and Oracle. PostgreSQL, SQL Server and SQLite copy in one transaction. Oracle copies a schema, or tables of it, into an existing schema.
- Table diagnostics on every SQL engine: check, analyze, optimize, vacuum or rebuild, as the engine has them. Flush, redundant-index finder, and schema documentation as HTML.
- SQLite: online file backup and restore.
- Schema synchronization on every SQL engine, between databases or servers of the same type: pick objects, see both definitions side by side, then run or save the script.
- Data synchronization and visual data compare between two servers of the same type (one-way or two-way), with row-by-row choices.
- Snippet library: built-in snippets for every SQL engine, plus your own with `${variables}`.

**Interface**
- The classic three-pane layout of SQLyog: menus, toolbar, object browser on the left, editor above the results, with the same function keys.
- Dark, light or system theme, adjustable font size, and keyboard shortcuts (Help → Keyboard shortcuts).
- Interface in English, Spanish, French, German, Portuguese (Brazil), Hindi or Tamil: it follows the system language, or
  choose one under Preferences → Fonts & colours → Language. It changes at once. The translations have not been reviewed by
  native speakers yet; [corrections are welcome](CONTRIBUTING.md#translating).
- Tabs that warn before closing with unsaved changes, toasts, and a status bar showing the engine, TLS, tunnel and read-only state.
- A popup when a newer version is out, with the right download for your system. It asks GitHub for the latest release at start and once a day, and sends nothing about you; turn it off in the popup or in Tools > Preferences > Others.

</details>

## Install

**Windows:** get it from the [Microsoft Store](https://apps.microsoft.com/detail/9N1Q00257CWZ) (recommended: signed by Microsoft, updates by itself), or use the installer below.

Download a build from the [latest release](https://github.com/senthilnasa/sqlvanta/releases/latest):

| Platform | Installer | Without installing |
| --- | --- | --- |
| Windows x64 | [sqlvanta-windows-x64-setup.exe](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-windows-x64-setup.exe) | [sqlvanta-windows-x64.zip](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-windows-x64.zip) |
| macOS (Apple silicon) | [sqlvanta-macos-arm64.dmg](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-macos-arm64.dmg) | [sqlvanta-macos-arm64.tar.gz](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-macos-arm64.tar.gz) |
| macOS (Intel) | [sqlvanta-macos-x64.dmg](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-macos-x64.dmg) | [sqlvanta-macos-x64.tar.gz](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-macos-x64.tar.gz) |
| Debian, Ubuntu x64 | [sqlvanta-linux-x64.deb](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-linux-x64.deb) | [sqlvanta-linux-x64.tar.gz](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-linux-x64.tar.gz) |
| Fedora x64 | [sqlvanta-linux-x64.rpm](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-linux-x64.rpm) | [sqlvanta-linux-x64.tar.gz](https://github.com/senthilnasa/sqlvanta/releases/latest/download/sqlvanta-linux-x64.tar.gz) |

- **Windows, without the Store:** run the setup file. It installs for the current user and needs no administrator rights.
- **macOS:** open the disk image and drag SQLvanta to Applications, or use Homebrew: `brew install --cask senthilnasa/tap/sqlvanta`
- **Debian, Ubuntu:** `sudo apt install ./sqlvanta-linux-x64.deb`
- **Fedora:** `sudo dnf install ./sqlvanta-linux-x64.rpm`

Every download contains `sqlvanta` (desktop app) and `sqlvanta-cli`. Uninstalling keeps your saved connections and
settings. From version 2.5.0 the Mac app is signed and notarized by Apple; for older versions follow
[these steps](https://sqlvanta.senthilnasa.me/download.html#mac-warning). The Windows installer is not signed yet, so
Windows SmartScreen asks for confirmation on first launch.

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

## Sign-in methods

| Method | MySQL / MariaDB | PostgreSQL | SQL Server | Oracle | MongoDB |
| --- | :---: | :---: | :---: | :---: | :---: |
| Password | ✓ | ✓ | ✓ | ✓ | ✓ (SCRAM) |
| LDAP / PAM | ✓ | ✓ (also RADIUS) | – | – | – |
| Kerberos | – | ✓ | – | – | – |
| Windows account, NTLM | – | – | ✓ (Windows only) | – | – |
| AWS IAM, Google Cloud IAM | ✓ | ✓ | – | – | – |
| Microsoft Entra ID | ✓ | ✓ | ✓ | – | – |
| Client certificate | ✓ | ✓ | – | – | ✓ (X.509) |

Passwords and tokens for LDAP, PAM and cloud sign-in are only sent over an encrypted connection.

## Oracle

Oracle connections need the free 64-bit [Oracle Instant Client](https://www.oracle.com/database/technologies/instant-client/downloads.html)
(Basic or Basic Light). Unpack it and set its folder in Tools > Preferences > Others > Oracle client folder, or in
`SQLVANTA_ORACLE_CLIENT`. On Linux the libraries must also be on `LD_LIBRARY_PATH` or registered with `ldconfig`.
Every other database works without it. To sign in as an administrator, write the user name as `sys as sysdba`.

## HTTP tunnel

For a database that only the web server can reach (its port closed, no SSH), as on many shared hosts.

1. On the connection's **Server** page enter the database's host and port as the web server reaches it, often `localhost` and `3306`.
2. On the **HTTP** page tick **Use HTTP tunneling** and press **Save tunnel script…**. The app makes a random key and writes it, with that host and port, into `sqlvanta_tunnel.php`.
3. Upload the script, enter its `https://` address and press **Test connection**.

Database drivers, transactions and database TLS work through it unchanged: the script only relays bytes. It needs PHP 7.4 or later (tested with 7.4 and 8.4 on Apache with mod_php or PHP-FPM, and nginx with PHP-FPM) and nothing else.

- The script reaches that one host and port only, and answers only requests signed with its key (HMAC-SHA256, each accepted once, within five minutes of its clock). The key is never sent. A script that still has the placeholder key refuses everything.
- Keep the script private: it holds the key. Delete it from the server when it is no longer used.
- `https://` is required and the certificate is checked; `http://` is accepted for this computer only. `HTTPS_PROXY` and `NO_PROXY` are followed.
- The key is stored like an SSH password (vault or credential store) and is left out of team files and exports.
- **Each open database connection holds one PHP process** while it is open, and sending needs one more. SQLvanta keeps several connections; on a host that allows only a few PHP processes, close tabs you do not need. The script itself allows 16 (`MAX_SESSIONS`).
- A server that limits how long a request may run (such as PHP-FPM's `request_terminate_timeout`) ends long-lived connections.
- For a database that listens on a Unix socket only, set `DB_SOCKET` in the script. If PHP may not write to the system's temporary folder, set `STATE_DIR`.

With the command line, give the address in the URL (percent-encoded if it holds `&`) and the key in `SQLVANTA_TUNNEL_KEY`, never in the URL:

```sh
SQLVANTA_TUNNEL_KEY=… sqlvanta-cli test "mysql://user@localhost:3306/shop?http_tunnel=https://example.com/sqlvanta_tunnel.php"
```

A saved connection uses its saved key, unless the variable is set; `sqlvanta-cli job set-password --ssh "<name>"` stores it for unattended runs.

## Command line

```bash
sqlvanta-cli test   "mysql://root@127.0.0.1:3306/"          # version, TLS, latency
sqlvanta-cli query  "postgres://app@db/shop" -e "select * from orders limit 5" --format csv
sqlvanta-cli query  "Production" -f report.sql --format json     # a saved connection by name
sqlvanta-cli dump   "mysql://root@db/" shop crm -o nightly.sql.gz
sqlvanta-cli restore "mysql://root@staging/" nightly.sql.gz --database shop_copy
sqlvanta-cli schema-diff "mysql://root@db/" shop "mysql://root@staging/" shop > sync.sql    # --exit-code: 1 if different, 2 on error
sqlvanta-cli data-diff   "mysql://root@db/" shop "mysql://root@staging/" shop customers       # every SQL engine; --exit-code too
sqlvanta-cli query  "oracle://app@db:1521/FREEPDB1" -e "select * from orders"
sqlvanta-cli query  "mongodb://app@db/shop" -e "db.orders.find({ total: { $gt: 100 } })"   # no --format (jsonl only); Redis: none
sqlvanta-cli query  "redis://db:6379/0" -e "hgetall user:1"
sqlvanta-cli job list                                       # scheduled jobs of the app
sqlvanta-cli job run "Nightly backup"
sqlvanta-cli job set-password "Production"                  # for unattended runs (--ssh: the SSH secret or tunnel key)
sqlvanta-cli job set-mail-password "Nightly backup"         # the SMTP password of the job's mail
sqlvanta-cli job forget-password "Production"
```

URLs start with `mysql://`, `postgres://`, `sqlserver://`, `sqlite://`, `oracle://` (`?sid=NAME` for a SID), `mongodb://`,
`mongodb+srv://`, `redis://`, `rediss://` or `valkey://`. `dump` takes schema names on PostgreSQL and Oracle, and no name on
SQLite. `schema-diff` needs the same engine on both sides, and compares schemas on PostgreSQL and Oracle.

Passwords come from the URL, `SQLVANTA_PASSWORD`, an environment profile, the vault
(`SQLVANTA_MASTER_PASSWORD` or a prompt), or an interactive prompt. They are never printed.

A job that runs without you takes each password from the operating system's credential store (the `set-password`
commands, or "Unattended passwords" in the job editor) or from an environment variable named in the job. This is also
needed for a scheduled job on a team connection, which the app otherwise refuses to save.
Destructive commands ask for confirmation unless you pass `--yes`.
The key of a new SSH server is confirmed on the terminal; where nothing can be asked (scripts, jobs) the
connection is refused unless you pass `--accept-new-host-key`.

## AI apps (MCP)

`sqlvanta-cli mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server over standard input and output,
so that ChatGPT (desktop app), Codex, Claude, Cursor, VS Code and other apps can use your databases. Nothing is exposed until you
allow it, under **Tools > Connect an AI app** or on the command line. The same page connects Claude Desktop, Claude Code,
ChatGPT with Codex, Cursor and VS Code with one click, and so does `sqlvanta-cli mcp connect claude-desktop` (or
`claude-code`, `chatgpt`, `cursor`, `vscode`). No API key is needed.

```bash
sqlvanta-cli mcp allow "Production"            # read only
sqlvanta-cli mcp allow "Scratch" --can edit    # also edit, delete, create or drop, separated by commas
sqlvanta-cli mcp allow "Scratch" --write       # all changes
sqlvanta-cli mcp deny "Scratch"                # stops working at once
sqlvanta-cli mcp list
sqlvanta-cli job set-password "Production"     # the server never asks for a password
```

ChatGPT desktop app, Codex CLI and its IDE extension share `~/.codex/config.toml`; add this and restart the app, or enter
the command in ChatGPT under **Settings > MCP servers > Add server** (STDIO). ChatGPT in the browser cannot reach programs
on your computer.

```toml
[mcp_servers.sqlvanta]
command = "sqlvanta-cli"
args = ["mcp"]
```

Codex CLI, instead of editing the file:

```bash
codex mcp add sqlvanta -- sqlvanta-cli mcp
```

Claude Code:

```bash
claude mcp add --scope user sqlvanta -- sqlvanta-cli mcp
```

Claude Desktop (`claude_desktop_config.json`) and Cursor (`mcp.json`); use the full path of `sqlvanta-cli` if the app
does not find it. `sqlvanta-cli mcp config` and the preferences page give these with the right path.

```json
{ "mcpServers": { "sqlvanta": { "command": "sqlvanta-cli", "args": ["mcp"] } } }
```

VS Code (`.vscode/mcp.json`):

```json
{ "servers": { "sqlvanta": { "type": "stdio", "command": "sqlvanta-cli", "args": ["mcp"] } } }
```

The tools list connections, databases and tables, describe tables, show definitions, search names, run queries and
explain them, and (only for connections with write access) change data or schema. Protocol revisions 2026-07-28 and
2024-11-05 to 2025-11-25 are spoken.

**Security notes**

- What a tool returns goes to the AI app and its model. Allow only connections whose data may go there.
- Text stored in a database can try to instruct the model. The server marks results as data and says so to the model,
  but cannot make the model obey that: keep your app's confirmation of tool calls on, above all for `execute`.
- Queries are read only in two ways: one checked statement, and a read-only transaction on the server (MySQL, MariaDB,
  PostgreSQL, Oracle) that is rolled back. SQLite files are opened read only. SQL Server has no read-only transaction,
  so everything runs in a transaction that is rolled back; that does not undo what leaves the transaction, such as
  sequence values or what a linked server does. A function with side effects outside the database can get past any of
  this. The strongest protection is a database user that may only read.
- A connection marked read-only in SQLvanta is never writable. Changes need the permission for their kind: edit, delete,
  create or drop. Triggers, functions and cascading keys can change more than the statement says. Otherwise access is as
  wide as the database user's rights, except that users, rights, server settings, functions, procedures, triggers (but SQLite's) and events are left to you.
- Passwords come from the credential store (`job set-password`), the vault through `SQLVANTA_MASTER_PASSWORD`, or the
  environment. Passwords, host names and connection strings are not put into results or errors, except where they are
  data in your tables. SSH servers with unknown keys are refused.
- The app cannot change which connections are allowed. An AI app that can also run commands or edit files on your
  computer could, as you could: the list is `mcp.json` in the data folder.
- What was run is kept in `mcp-activity.jsonl` in the data folder (passwords removed, about 2 MiB at most) and shown in
  the preferences.
- No network port is opened.

Results are limited to 200 rows by default (5,000 at most) and about 200 KB, values to 4,000 characters, and calls to
30 seconds by default (300 at most). MongoDB (find, aggregate without `$out`/`$merge`) and Redis (common read commands)
are read only.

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
| `SQLVANTA_ORACLE_CLIENT` | Folder of the Oracle Instant Client. |
| `SQLVANTA_TUNNEL_KEY` | Key of the [HTTP tunnel](#http-tunnel): for the command line, and for connections that have none saved. |
| `RUST_LOG` | Log level (`info`, `debug`, …). The app also writes `sqlvanta.log` in the data folder. |
| `SQLVANTA_SCREENSHOT` | Debug builds only: save one rendered frame as PNG and exit. |

## Architecture

```
crates/
  sqlvanta-core   engine-independent library: no UI
    engine/       Session/Connection dispatch over the SQL drivers, capabilities, SQL dialects
      postgres.rs   tokio-postgres + rustls
      mssql.rs      tiberius + rustls
      sqlite.rs     rusqlite (bundled SQLite)
      oracle/       ODPI-C, with Instant Client loaded at run time
    mongo/, kv/   MongoDB and Redis: sessions, data, files, administration
    db/           MySQL/MariaDB driver (mysql_async): metadata, DDL, data editing, users, admin
    sql/          statement splitter, classifier (destructive / read-only), formatter, quoting
    backup/       dump & restore          compare/   schema (generic/ per engine) and data diff
    users/        users and permissions   auth.rs, cloud/, krb/   sign-in methods
    chart/        chart model             assist/    AI assistant (optional)
    shared.rs     team connections        ssh_config.rs  import of ~/.ssh/config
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

| Feature | MySQL / MariaDB | PostgreSQL | SQL Server | SQLite | Oracle |
| --- | :---: | :---: | :---: | :---: | :---: |
| Browse, edit, query, charts, export | ✓ | ✓ | ✓ | ✓ | ✓ |
| Table designer | ✓ | ✓ | ✓ | ✓ (rebuilds when needed) | ✓ |
| ER diagram, query builder, autocomplete, test data | ✓ | ✓ | ✓ | ✓ | ✓ |
| EXPLAIN | JSON tree | JSON tree | estimated plan (text) | query plan | estimated plan (text) |
| Create and edit views, procedures, functions, triggers | ✓ | ✓ | ✓ | views and triggers | ✓; packages are edit only |
| Events | ✓ | – | – | – | – |
| Process list / kill | ✓ | ✓ | ✓ (kill ends the session) | – | ✓ (kill ends the session) |
| Dashboard | ✓ | ✓ | ✓ | basic | ✓ |
| Users & privileges | ✓ | ✓ | ✓ | – | ✓ |
| SQL dump / restore, scheduled backups | ✓ | ✓ | ✓ | ✓, and file backup | ✓ |
| Schema synchronization | ✓ | ✓ | ✓ | ✓ | ✓ |
| Data synchronization, visual data compare | ✓ | ✓ | ✓ | ✓ | ✓ |
| Import (files, other connections, ODBC) | ✓ | ✓ | ✓ | ✓ | ✓ |

MongoDB and Redis have their own tools, described under [Features](#features), and none of the SQL ones.

Features an engine doesn't support are hidden or show a short note, rather than failing.

## Known limitations

- SQL backups leave out owners and privileges on PostgreSQL, permissions on SQL Server and grants on Oracle. Foreign tables
  (PostgreSQL), CLR and encrypted objects, XML and spatial indexes (SQL Server), and database links and scheduler jobs
  (Oracle) are not included. For full server backups use the tools of the database.
- Schema synchronization leaves out grants, partitioning and storage settings, and ignores column order on PostgreSQL and
  SQL Server. Changes it cannot make safely, such as replacing a type that is in use, are refused with a reason.
  PostgreSQL functions and aggregates that are created again lose their grants. MySQL, MariaDB and Oracle commit each
  structure change at once, so a failed run is not rolled back there.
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
- Query results can be edited when each row can be found again for certain: the whole primary key is in the result and the table is used once. Otherwise they are read-only, with the reason in a tooltip.
- SQL Server results are paged for a single SELECT with its own ORDER BY.
- Copying on Oracle: the target schema (a user) has to exist. Oracle commits each definition, so a copy that stops
  leaves what it created, and says what. Grants are not copied. Code that names the source schema in its text keeps
  using it, and is listed. Into another user's schema the `CREATE ANY` and `INSERT ANY TABLE` privileges are needed, and
  reading another user's schema needs `SELECT_CATALOG_ROLE`; connecting as the schema's own user needs neither. Rows go
  in one `INSERT` at a time, roughly 1,000 a second on a local server. "Drop if exists" also removes foreign keys of
  other tables that point to a dropped table. Values of object types, collections and `BFILE`
  cannot be copied: with "Abort on error" such a table stops the copy before anything is written.
- Oracle: tested with 21c and 23ai from Linux. Query results can be edited only for a single table with a primary key.
- MongoDB: query tabs have no JavaScript variables, functions or loops, and databases cannot be renamed. CSV files keep no
  types; use JSON to keep them.
- AI assistant: MongoDB field names that look like data are sent as `*`, and Redis key patterns keep only common words and first parts shared by several keys. Both rules are guesses; read **Context** before sending if names are sensitive. Smaller local models often get MongoDB joins or Redis syntax wrong, and only the form of a Redis command is checked, not its arguments.
- Redis Cluster is not supported. MongoDB and Redis host names cannot be verified through an SSH or HTTP tunnel.
- Kerberos and NTLM for SQL Server work on Windows only. Cloud sign-in has been tested against simulated services only.
- HTTP proxies for database connections and SSH agent forwarding are not supported.
- The HTTP tunnel is slower to set up than a direct connection and depends on the web server's limits on PHP processes and request time.
- Translations: error messages from SQLvanta's core and from servers are shown in English, text already on screen when the
  language changes (notices, tab names) keeps the old language, and some counted texts have no separate singular form.
- There is no web or mobile version (the old Flutter client had experimental ones).

## Contributing

Issues and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md), and ask questions in
[Discussions](https://github.com/senthilnasa/sqlvanta/discussions). Before opening a PR, run:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Integration tests run against real servers when these variables are set (CI sets all of them with
`docker compose`): `SQLVANTA_TEST_MYSQL_URL`, `SQLVANTA_TEST_MARIADB_URL`, `SQLVANTA_TEST_POSTGRES_URL` and
`SQLVANTA_TEST_MSSQL_URL`. `SQLVANTA_TEST_ORACLE_URL`, `SQLVANTA_TEST_MONGODB_URL` and `SQLVANTA_TEST_REDIS_URL` add
those engines; the SSH, HTTP tunnel, LDAP and Kerberos variables are described at the top of the files in `crates/sqlvanta-core/tests`.
The tests only create and drop their own objects, whose names start with `sqlvanta_` or `sv_`.

## Microsoft Store package

The `Build & Release` workflow also builds `store-package.msix`. It is kept with the workflow run, not on the release page,
because Windows only installs it after Microsoft has signed it in the Store. Set these repository variables to the values
that Partner Center shows under "Product identity"; without them the package is a test package:

| Variable | Value in Partner Center |
| --- | --- |
| `STORE_IDENTITY` | Package/Identity/Name |
| `STORE_PUBLISHER` | Package/Identity/Publisher |
| `STORE_PUBLISHER_NAME` | Package/Properties/PublisherDisplayName |

## Code signing policy

Mac releases are signed and notarized by Apple from version 2.5.0. The Windows installer is not signed yet, so Windows shows
"Unknown publisher". To check a download, compare its SHA-256 checksum with the one shown on
[GitHub Releases](https://github.com/senthilnasa/sqlvanta/releases). See the full
[code signing and privacy policy](https://sqlvanta.senthilnasa.me/code-signing.html).

- Committer, reviewer and approver: [senthilnasa](https://github.com/senthilnasa)
- Only files that the public [Build & Release](https://github.com/senthilnasa/sqlvanta/actions/workflows/build.yml) workflow
  builds from this repository are published.
- Privacy: SQLvanta connects only to the servers you set up. The exception is the update check, which asks GitHub for the latest
  release and can be turned off. The AI assistant is off by default and sends data only to the service you choose, when you ask. AI apps
  that you connect see only the connections you turn on.

## License

[MIT](LICENSE) © senthilnasa
