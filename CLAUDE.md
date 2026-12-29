# SQLvanta — Architecture Reference

## Overview
SQLvanta is a production-grade open-source MySQL desktop client built with Flutter 3.x.
Target platforms: Windows (primary), macOS, Linux.
Architecture: Clean Architecture + feature-based modules + Riverpod 2.x.

## Tech Stack

| Concern | Package | Version |
|---------|---------|---------|
| State management | flutter_riverpod + riverpod_annotation | ^2.6.x |
| Navigation | go_router | ^14.x |
| Local DB | drift + sqlite3_flutter_libs | ^2.20.x |
| Passwords | flutter_secure_storage | ^9.x |
| MySQL | mysql_client | ^0.0.27 |
| Window | window_manager | ^0.4.x |
| Theming | flex_color_scheme | ^8.x |
| SQL Editor | flutter_code_editor + highlight | ^0.3.x |
| Data Grid | pluto_grid | ^8.1.x |
| Split panels | split_view | ^3.2.x |
| Monaco editor | webview_flutter | ^4.10.x (Phase 2) |
| Native MySQL C API | dart:ffi + ffi | Phase 2 (libmysqlclient) |
| Fonts | google_fonts | ^6.x (JetBrains Mono editor, Inter UI) |

## Architecture Layers (per feature)

```
Presentation → Domain ← Data
```

- **Domain**: pure Dart only — entities, repository interfaces, use cases. Zero Flutter/framework imports.
- **Data**: implements domain interfaces. Uses mysql_client, drift, flutter_secure_storage.
- **Presentation**: Riverpod providers + screens + widgets.

## Folder Structure

```
lib/
├── main.dart               Entry point: window_manager + ProviderScope
├── app/                    Router, theme, root SQLvantaApp widget
├── core/                   Shared utils, errors, widgets, constants
├── database/               Drift schema (tables, DAOs, AppDatabase)
├── mysql/                  MySQL infrastructure (factory, executor, schema fetcher, tester)
└── features/
    ├── connections/        Connection manager (CRUD, test, secure password storage)
    ├── workspace/          IDE shell (sessions, tabs, layout)
    ├── object_browser/     Database/table tree (lazy-loaded, PK/FK/UQ badges)
    ├── query_editor/       SQL editor, execution, history
    ├── query_builder/      Visual query builder
    ├── results_grid/       Data grid (pluto_grid), messages, info bar
    ├── schema_designer/    Visual ER Diagram (draggable tables, FK lines, zoom/pan, PNG export)
    ├── schema_explorer/    Interactive schema explorer (table details, relationships, SQL preview)
    └── settings/           Preferences (theme, font size, row cap, etc.)
```

## Code Generation

After modifying Drift tables, Riverpod providers, or Freezed classes:

```bash
dart run build_runner build --delete-conflicting-outputs
```

Generated `*.g.dart` files **ARE committed** to source control.

## Password Security

Passwords are stored **ONLY** in `flutter_secure_storage` (DPAPI on Windows, Keychain on macOS, libsecret on Linux).
The `connections` Drift table stores a `passwordKey` column — a reference string — never the actual password.
**NEVER** log, serialize, or commit passwords.

## Result Row Cap

`MysqlQueryExecutor` auto-injects `LIMIT 1000` for bare SELECT statements (configurable in Settings, max 10 000).
The `ResultsInfoBar` shows "(capped)" when the limit is hit.

## Naming Conventions

| Thing | Convention | Example |
|-------|-----------|---------|
| Files | snake_case | `connection_entity.dart` |
| Classes | PascalCase | `ConnectionEntity` |
| Providers | camelCase + Provider | `connectionListProvider` |
| Use cases | VerbNoun | `GetAllConnections`, `SaveConnection` |
| Entities | Noun + Entity | `ConnectionEntity` |
| Data models | Noun + Model | `ConnectionModel` |
| Notifiers (Riverpod gen) | PascalCase without Notifier | `class ConnectionList extends _$ConnectionList` |

## Routes (go_router)

| Path | Screen |
|------|--------|
| `/connections` | ConnectionManagerScreen |
| `/workspace/:sessionId` | WorkspaceScreen |
| `/settings` | SettingsScreen |

## Key Providers

```
appDatabaseProvider          → AppDatabase (singleton)
secureStorageProvider        → FlutterSecureStorage
connectionRepositoryProvider → ConnectionRepository
connectionListProvider       → AsyncNotifier<List<ConnectionEntity>>
selectedConnectionIdProvider → String? (selected in list)
workspaceProvider            → Map<String, WorkspaceSession>
editorContentProvider(tabId) → String (SQL content per tab)
queryExecutionProvider(tabId)→ AsyncValue<QueryResult?> per tab
tabResultsProvider(tabId)    → AsyncValue<QueryResult?> (mirrors execution)
preferencesProvider          → AsyncNotifier<AppPreferences>
schemaDatabasesProvider(conn)→ AsyncValue<List<DatabaseNode>>
schemaTablesProvider(conn,db)→ AsyncValue<List<TableNode>>
selectedSchemaTableProvider  → ({String database, String table})? (schema explorer)
favoriteTablesProvider       → Set<String> (in-memory bookmarks)
recentTablesProvider         → List<({String database, String table})> (last 20)
schemaSearchQueryProvider    → String (real-time search filter)
```

## Tab Types

```
TabType.query            → SQL editor + results grid
TabType.schemaDesigner   → Visual ER Diagram (Ctrl+Alt+D)
TabType.queryBuilder     → Visual query builder (Ctrl+K)
TabType.schemaExplorer   → Interactive schema explorer (Ctrl+E)
```

## Running

```bash
flutter run -d windows    # primary target
flutter run -d macos
flutter run -d linux
```

## Testing

```bash
flutter test                       # unit + widget tests
flutter test integration_test/     # integration tests
```

## Phase Roadmap

| Phase | Focus |
|-------|-------|
| **1** ✅ | Core shell, MySQL connections, object browser, query editor, results grid |
| **1.5** ✅ | Schema Explorer, enhanced ER Diagram, object browser PK/FK badges |
| **2** ✅ | Native MySQL C API via FFI, Monaco editor via WebView, inline table data editing, query history browser |
| **3** | Schema alteration tools, SSH tunneling, SSL, import/export wizards |
| **4** | Sync wizard, backup scheduler, schema compare, query EXPLAIN visualizer |
| **5** | Plugin system, automation, job scheduler, email alerts |

## Adding a New Feature

1. Create `lib/features/<name>/` with `data/`, `domain/`, `presentation/` subdirs
2. Define entity in `domain/entities/`
3. Define repository interface in `domain/repositories/`
4. Write use cases in `domain/usecases/`
5. Implement repository in `data/repositories/`
6. Register providers in `presentation/providers/` using `@riverpod`
7. Build screens/widgets in `presentation/screens/` and `presentation/widgets/`
8. Add route in `lib/app/router.dart`
9. Run `dart run build_runner build --delete-conflicting-outputs`
