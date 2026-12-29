# SQLvanta — Build Progress

> This file tracks exactly what has been done and what remains.
> Any Claude session can read this and continue implementation.

---

## STATUS: Phase 1 — ✅ COMPLETE (dart analyze: No issues found)

---

## ✅ COMPLETED — Phase 1

### All files created, all `.g.dart` generated, `dart analyze lib/` → No issues.

---

### pubspec.yaml
All Phase 1 packages installed. Notable: `pluto_grid` resolved to `^8.1.0` (not ^8.4.2).

---

### Core Layer (`lib/core/`)
| File | Purpose |
|------|---------|
| `core/utils/result.dart` | `Result<S,F>` sealed union (`ResultSuccess`, `ResultFailure`) |
| `core/errors/failures.dart` | Sealed failures: `DatabaseFailure`, `NetworkFailure`, `SshFailure`, `AuthFailure`, `StorageFailure`, `ValidationFailure`, `UnexpectedFailure` |
| `core/errors/exceptions.dart` | Data layer exceptions |
| `core/utils/logger.dart` | `AppLogger` (wraps dart:developer) |
| `core/utils/platform_utils.dart` | `PlatformUtils.isWindows/isMacOS/isLinux` |
| `core/constants/app_constants.dart` | Window sizes, sidebar defaults |
| `core/constants/db_constants.dart` | Port 3306, row cap 1000, secure storage key prefix |
| `core/widgets/app_split_view.dart` | Resizable split pane (split_view package) |
| `core/widgets/app_status_bar.dart` | Bottom status bar |
| `core/widgets/app_icon_button.dart` | Icon + tooltip button |
| `core/widgets/empty_state_widget.dart` | Placeholder empty states |

---

### Database Layer (`lib/database/`) — **Drift, fully generated**
| File | Purpose |
|------|---------|
| `tables/connections_table.dart` | connections table (id, name, host, port, username, passwordKey, ...) |
| `tables/query_history_table.dart` | query_history table (FK → connections) |
| `tables/preferences_table.dart` | preferences key-value table |
| `daos/connections_dao.dart` | CRUD + sort order |
| `daos/query_history_dao.dart` | Recent history, favorites |
| `daos/preferences_dao.dart` | getByKey, setValue |
| `app_database.dart` | `@DriftDatabase`, `LazyDatabase` → `%APPDATA%/sqlvanta/app.db` |

---

### App Shell (`lib/app/`)
| File | Purpose |
|------|---------|
| `app/theme/app_colors.dart` | Color palette (dark/light, SQL syntax, connection tags) |
| `app/theme/app_text_styles.dart` | JetBrains Mono (editor), Inter (UI) |
| `app/theme/app_theme.dart` | FlexColorScheme light/dark |
| `app/router.dart` + `router.g.dart` | go_router: /connections, /workspace/:id, /settings |
| `app/app.dart` | `SQLvantaApp` ConsumerWidget |
| `main.dart` | window_manager init + ProviderScope |

---

### MySQL Infrastructure (`lib/mysql/`)
| File | Purpose |
|------|---------|
| `mysql_client_factory.dart` | Creates `MySQLConnection` from `ConnectionEntity` + password |
| `mysql_connection_tester.dart` | Opens conn, SELECT 1, measures latency |
| `mysql_schema_fetcher.dart` | INFORMATION_SCHEMA queries → `DatabaseInfo`, `TableInfo`, `ColumnInfo` |
| `mysql_query_executor.dart` | Executes SQL → `QueryResult`; auto-injects LIMIT for bare SELECTs |

---

### Feature: connections
- **Entity**: `ConnectionEntity` (Equatable, pure Dart)
- **Repository interface**: `ConnectionRepository`
- **Use cases**: `GetAllConnections`, `SaveConnection`, `DeleteConnection`, `TestConnection`
- **Data**: `ConnectionLocalDatasource` (Drift DAO), `ConnectionSecureStorage` (flutter_secure_storage)
- **Repository impl**: `ConnectionRepositoryImpl`
- **Providers** (generated): `connectionListProvider`, `selectedConnectionIdProvider`, `mysqlClientFactoryProvider`, etc.
- **UI**: `ConnectionManagerScreen` (two-panel), `ConnectionForm` (validated), `ConnectionListTile`, `ConnectionTestBanner`

---

### Feature: workspace
- **Entity**: `WorkspaceSession` (sessionId, connection, MySQLConnection, tabs, activeTabId)
- **Provider**: `workspaceProvider` — `Notifier<Map<String,WorkspaceSession>>`
- **Methods**: openConnection, closeSession, addTab, closeTab, setActiveTab, updateTabDatabase
- **Screen**: `WorkspaceScreen` (connection toolbar + tab bar + layout)
- **Widgets**: `WorkspaceTabBar`, `WorkspaceLayout` (split: object browser | editor / results)

---

### Feature: object_browser
- **Entities**: `DatabaseNode`, `TableNode`
- **Providers**: `schemaDatabasesProvider(conn)`, `schemaTablesProvider(conn, db)` — family, lazy-loaded
- **Widgets**: `ObjectBrowserPanel` (search + tree), `SchemaTreeView` (ExpansionTile lazy), `TreeNodeTile` (with context menu)

---

### Feature: query_editor
- **Entities**: `QueryTab`, `QueryHistoryEntry`
- **Datasource**: `QueryHistoryDatasource` (Drift DAO wrapper)
- **Providers**: `editorContentProvider(tabId)`, `queryExecutionProvider(tabId)` — per-tab isolated
- **Widgets**: `CodeEditorWidget` (flutter_code_editor + SQL grammar), `EditorToolbar` (F5=Run, Format, History), `QueryEditorPanel` (shortcuts + drawer), `QueryHistoryDrawer`

---

### Feature: results_grid
- **Domain**: `QueryResult` (columns, rows, affectedRows, duration, errorMessage) — in `lib/mysql/mysql_query_executor.dart`
- **Provider**: `tabResultsProvider(tabId)` — mirrors `queryExecutionProvider`
- **Widgets**: `ResultsPanel` (Data | Messages tabs), `ResultsDataGrid` (pluto_grid, read-only), `ResultsMessagesView`, `ResultsInfoBar`

---

### Feature: settings
- **Entity**: `AppPreferences` (themeMode, editorFontSize, editorTabSize, editorWordWrap, resultMaxRows, nullDisplayText, sidebarWidth)
- **Provider**: `preferencesProvider` — `AsyncNotifier<AppPreferences>` with `.save(prefs)` method
- **Screen**: `SettingsScreen` (theme dropdown, font size slider, tab size, word wrap, max rows slider, null text)

---

### Project Files
- `CLAUDE.md` — architecture reference for Claude agents
- `PROGRESS.md` — this file

---

### Feature: schema_designer (ER Diagram) — Enhanced
- **Widget**: `SchemaDesignerPanel` — visual ERD canvas with zoom/pan/drag
- **Enhancements**: PK/FK/UNI badges on table cards, gradient headers, "Fit All" button, Export as PNG via RepaintBoundary, NOT NULL indicators, full column type display

---

### Feature: schema_explorer (NEW — Interactive Schema Explorer)
- **TabType**: `TabType.schemaExplorer` — opens as a workspace tab
- **Keyboard shortcut**: Ctrl+E, also in Query menu
- **Provider**: `schema_explorer_provider.dart` — SelectedSchemaTable, FavoriteTables, RecentTables, SchemaSearchQuery, TableDetail model
- **Panel**: `SchemaExplorerPanel` — full-featured schema exploration tool
  - **Left sidebar**: Database picker, real-time search, Favorites section, Recents section, Tables/Views list with row count
  - **Table detail header**: Table name, database badge, stat chips (columns/PK/FK/refs), favorite toggle, copy name
  - **Columns tab**: Indexed column list with PK/FK/UQ/AI badges, data type (full column type), nullable indicator, FK reference links (clickable → navigates to referenced table)
  - **Relationships tab**: Outgoing FK references + incoming "Referenced By" section, clickable navigation cards
  - **SQL Preview tab**: CREATE TABLE DDL with copy-to-clipboard button, monospace display
  - **Constraints tab**: PK/FK/UNIQUE constraints with colored icons, column lists, reference info
  - **Export**: Schema JSON export to clipboard

---

### MySQL Infrastructure Enhancements
- `ColumnInfo` now includes `columnKey` (PRI/MUL/UNI) and `columnType` (full type string)
- `ColumnInfo` has `isPrimaryKey`, `isForeignKey`, `isUniqueKey` getters
- `ConstraintInfo` class for structured constraint data
- `fetchConstraints()` — PK/FK/UNIQUE from information_schema
- `fetchCreateTable()` — SHOW CREATE TABLE DDL
- `fetchReferencedBy()` — reverse FK lookup (who references this table)

---

### Object Browser Enhancements
- Column list now shows PK/FK/UQ badges with colored indicators
- Uses `columnKey` property instead of auto_increment heuristic
- Full column type display (e.g., `varchar(255)` instead of `varchar`)
- NOT NULL indicator uses block icon

---

## 🔲 REMAINING — Phase 2 and beyond

### Immediate polish — ✅ ALL COMPLETE
- ✅ `ThemeMode` wired from `preferencesProvider` into `SQLvantaApp`
- ✅ Window state persistence: position + size saved to preferences on move/resize, restored on startup (DB opened early in `main()`, passed as `ProviderScope` override)
- ✅ Connection form: existing password loaded from secure storage when editing (`_selectConnection` reads `secureStorageProvider`)
- ✅ In-app update checker: GitHub Releases API, platform asset download, BotToast on update found
- ✅ Version read from `PackageInfo.fromPlatform()` via `appVersionProvider` (no hardcoding)

### Phase 2
- Native MySQL C API via Dart FFI (replace `mysql_client` pure-Dart)
- Monaco Editor via WebView (replace `flutter_code_editor`)
- Inline table data editing (spreadsheet mode)
- Query EXPLAIN visualizer

### Phase 3
- SSH tunneling (libssh2 via FFI)
- SSL/TLS full support (CA cert loading)
- Import/Export wizards (CSV, JSON, SQL dump)
- Schema alteration UI (ALTER TABLE)

### Phase 4
- Data sync wizard
- Backup scheduler
- Schema compare (side-by-side diff + script generation)

### Phase 5
- Plugin system
- Job scheduler / automation
- Email alerts

---

## HOW TO REGENERATE CODE

```bash
dart run build_runner build --delete-conflicting-outputs
```

Run from `/c/Development/sqlvanta` in bash (or `c:\Development\sqlvanta` in PowerShell).

---

## HOW TO RUN

```bash
flutter run -d windows
```

---

## FULL ARCHITECTURE PLAN

See `C:\Users\senth\.claude\plans\soft-meandering-newell.md`
