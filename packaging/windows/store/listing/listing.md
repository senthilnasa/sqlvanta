# Microsoft Store listing

Text for Partner Center. Screenshots are next to this file (1600 x 900).

## Properties

- Category: Developer tools > Database
- Price: Free
- Privacy policy: https://sqlvanta.senthilnasa.me/code-signing.html#privacy
- Website: https://sqlvanta.senthilnasa.me/
- Support: https://github.com/senthilnasa/sqlvanta/issues
- Declarations: uses generative AI (yes), data in OneDrive backups (no)

## Short description

Free, open-source database client for MySQL, MariaDB, PostgreSQL, SQL Server, SQLite, Oracle, MongoDB and Redis. Write queries with autocomplete, edit table data and draw ER diagrams in one fast desktop app.

## Description

SQLvanta is a free, open-source database client for people who work with databases every day. It is a native Windows program that starts quickly, and it keeps the classic layout: databases on the left, the query editor on top and results below.

Connect to MySQL, MariaDB, PostgreSQL, SQL Server, SQLite, Oracle, MongoDB and Redis, with several servers open at once. Write SQL with autocomplete that knows your tables and columns, run one statement or a whole script, and edit the results directly in the grid.

Design tables and foreign keys, draw ER diagrams and export them as PNG or SVG, compare and synchronize two databases, turn results into charts, and back up your data by hand, or SQL databases on a schedule.

Your passwords are encrypted on your computer behind a master password that you choose. There is no account and no telemetry.

You need a database server or an SQLite file to connect to. Oracle connections also need the free Oracle Instant Client.

## Product features

- MySQL, MariaDB, PostgreSQL, SQL Server, SQLite, Oracle, MongoDB and Redis in one program
- SQL editor with autocomplete, formatting and query history
- Edit table data in a grid
- ER diagrams with PNG and SVG export
- Table designer with indexes and foreign keys
- Compare and synchronize schemas and data
- Backups, and scheduled jobs for SQL databases
- SSH tunnels and TLS connections
- Saved passwords encrypted behind a master password
- Optional AI, off by default: an assistant, and one-click access for Claude, ChatGPT and other AI apps with permissions you choose
- Command-line tool included
- Light and dark theme

## Keywords

SQL client, database client, SQL editor, ER diagram, database manager, database GUI, SQL query tool

## Screenshot captions

1. Write a query with autocomplete and see the result below
2. ER diagram of a database, with export as PNG or SVG
3. View and edit table data
4. Connect to a server directly, over SSH or with TLS

## Restricted capability: runFullTrust

SQLvanta is a Win32 desktop program in Rust, packaged as MSIX. It runs as a normal desktop process: connects to database servers the user enters, reads and writes SQL, CSV and backup files the user picks, uses the Windows credential store and Task Scheduler (jobs the user sets up), and includes a command-line tool. When the user presses Connect next to an installed AI app, it adds its entry to that app's MCP settings; Disconnect removes it. No administrator rights, services or drivers.

## Notes for certification

No account is needed. On first start, choose any master password with at least 8 characters. To try the program without a server, create a connection with the database type SQLite and choose a file. The AI assistant is optional and off by default; it needs the user's own key or a local service. The source code is public: https://github.com/senthilnasa/sqlvanta
