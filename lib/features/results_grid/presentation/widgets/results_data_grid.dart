import 'dart:convert';
import 'dart:io';

import 'package:bot_toast/bot_toast.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:path_provider/path_provider.dart';
import 'package:pluto_grid/pluto_grid.dart';

import '../../../../mysql/mysql_query_executor.dart';
import '../../../../mysql/mysql_schema_fetcher.dart';
import '../../../query_editor/presentation/providers/query_editor_providers.dart';
import '../../../workspace/presentation/providers/workspace_provider.dart';

// ── Column metadata used for smart editors ────────────────────────────────────

enum _ColKind { plain, date, datetime, time, enumCol, setCol, json, blob, spatial, fk }

class _ColMeta {
  final _ColKind kind;
  final List<String> enumValues; // for enumCol
  final String? fkTable; // for fk
  final String? fkColumn; // for fk
  final String? fkDatabase; // for fk

  const _ColMeta({
    required this.kind,
    this.enumValues = const [],
    this.fkTable,
    this.fkColumn,
    this.fkDatabase,
  });

  static const plain = _ColMeta(kind: _ColKind.plain);
}

// ── Main widget ───────────────────────────────────────────────────────────────

class ResultsDataGrid extends ConsumerStatefulWidget {
  final QueryResult result;
  final String? tabId;
  final String? sessionId;

  const ResultsDataGrid({
    super.key,
    required this.result,
    this.tabId,
    this.sessionId,
  });

  @override
  ConsumerState<ResultsDataGrid> createState() => _ResultsDataGridState();
}

class _ResultsDataGridState extends ConsumerState<ResultsDataGrid> {
  late List<PlutoColumn> _columns;
  late List<PlutoRow> _rows;

  late final List<Map<String, String>> _originalData;

  PlutoGridStateManager? _stateManager;
  bool _editMode = false;
  bool _saving = false;
  bool _metaLoading = false;

  /// columnField → metadata (null = not yet loaded)
  Map<String, _ColMeta>? _colMeta;

  /// rowIndex → {columnField → newValue}
  final Map<int, Map<String, String>> _changes = {};

  final _fetcher = const MysqlSchemaFetcher();

  // ── Lifecycle ────────────────────────────────────────────────────────────

  @override
  void initState() {
    super.initState();
    _buildGrid();
  }

  void _buildGrid() {
    _originalData = widget.result.rows.map((row) {
      final m = <String, String>{};
      for (var i = 0; i < widget.result.columns.length; i++) {
        m[widget.result.columns[i]] =
            row.length > i ? (row[i]?.toString() ?? '') : '';
      }
      return m;
    }).toList();

    _columns = widget.result.columns
        .map(
          (col) => PlutoColumn(
            title: col,
            field: col,
            type: PlutoColumnType.text(),
            readOnly: true,
            enableSorting: true,
            enableContextMenu: false,
            width: 120,
          ),
        )
        .toList();

    _rows = widget.result.rows.map((row) {
      final cells = <String, PlutoCell>{};
      for (var i = 0; i < widget.result.columns.length; i++) {
        final col = widget.result.columns[i];
        final val = row.length > i ? row[i] : null;
        cells[col] = PlutoCell(value: val?.toString() ?? '');
      }
      return PlutoRow(cells: cells);
    }).toList();
  }

  // ── Column metadata (fetched once when entering edit mode) ───────────────

  Future<void> _loadColumnMeta() async {
    if (_colMeta != null || _metaLoading) return;
    final table = _sourceTable;
    final database = _sourceDatabase;
    final session = widget.sessionId != null
        ? ref.read(workspaceProvider)[widget.sessionId!]
        : null;
    if (table == null || session == null) return;

    setState(() => _metaLoading = true);

    try {
      final db = database ?? '';
      // Fetch columns + FK constraints in parallel
      final colsFuture = _fetcher.fetchColumns(
        session.mysqlConnection,
        db,
        table,
      );
      final fksFuture = _fetcher.fetchForeignKeys(
        session.mysqlConnection,
        db,
      );

      final cols = await colsFuture;
      final fks = await fksFuture;

      // Build FK map: column → ForeignKeyInfo
      final fkMap = <String, ForeignKeyInfo>{};
      for (final fk in fks) {
        if (fk.table == table) fkMap[fk.column] = fk;
      }

      final meta = <String, _ColMeta>{};
      for (final col in cols) {
        final ct = (col.columnType ?? '').toLowerCase();

        // FK check first (a FK column can also be a date — FK wins for UX)
        if (fkMap.containsKey(col.name)) {
          final fk = fkMap[col.name]!;
          meta[col.name] = _ColMeta(
            kind: _ColKind.fk,
            fkTable: fk.refTable,
            fkColumn: fk.refColumn,
            fkDatabase: fk.refDatabase.isNotEmpty ? fk.refDatabase : db,
          );
          continue;
        }

        // ENUM
        if (ct.startsWith('enum(')) {
          final inner = ct.substring(5, ct.length - 1);
          final values = inner
              .split(',')
              .map((s) => s.trim().replaceAll("'", ''))
              .where((s) => s.isNotEmpty)
              .toList();
          meta[col.name] = _ColMeta(kind: _ColKind.enumCol, enumValues: values);
          continue;
        }

        // Date / Datetime / Time
        if (ct == 'date') {
          meta[col.name] = const _ColMeta(kind: _ColKind.date);
          continue;
        }
        if (ct.startsWith('datetime') || ct.startsWith('timestamp')) {
          meta[col.name] = const _ColMeta(kind: _ColKind.datetime);
          continue;
        }
        if (ct == 'time' || ct.startsWith('time(')) {
          meta[col.name] = const _ColMeta(kind: _ColKind.time);
          continue;
        }

        // SET
        if (ct.startsWith('set(')) {
          final inner = ct.substring(4, ct.length - 1);
          final values = inner
              .split(',')
              .map((s) => s.trim().replaceAll("'", ''))
              .where((s) => s.isNotEmpty)
              .toList();
          meta[col.name] = _ColMeta(kind: _ColKind.setCol, enumValues: values);
          continue;
        }

        // JSON
        if (ct == 'json') {
          meta[col.name] = const _ColMeta(kind: _ColKind.json);
          continue;
        }

        // BLOB / binary types
        if (ct.contains('blob') ||
            ct.startsWith('binary') ||
            ct.startsWith('varbinary')) {
          meta[col.name] = const _ColMeta(kind: _ColKind.blob);
          continue;
        }

        // Spatial types
        if (ct == 'point' ||
            ct == 'linestring' ||
            ct == 'polygon' ||
            ct == 'geometry' ||
            ct == 'geometrycollection' ||
            ct == 'multipoint' ||
            ct == 'multilinestring' ||
            ct == 'multipolygon') {
          meta[col.name] = const _ColMeta(kind: _ColKind.spatial);
          continue;
        }

        meta[col.name] = _ColMeta.plain;
      }

      if (mounted) setState(() => _colMeta = meta);
    } catch (_) {
      if (mounted) setState(() => _colMeta = {});
    } finally {
      if (mounted) setState(() => _metaLoading = false);
    }
  }

  // ── Edit mode ────────────────────────────────────────────────────────────

  Future<void> _toggleEditMode() async {
    final entering = !_editMode;
    setState(() {
      _editMode = entering;
      if (!entering) _changes.clear();
    });
    _stateManager?.refColumns.originalList
        .forEach((col) => col.readOnly = !entering);
    _stateManager?.notifyListeners();

    if (entering) await _loadColumnMeta();
  }

  void _discardChanges() {
    setState(() {
      _changes.clear();
      _editMode = false;
      _buildGrid();
    });
    _stateManager?.refColumns.originalList.forEach((col) => col.readOnly = true);
    _stateManager?.notifyListeners();
  }

  void _onCellChanged(PlutoGridOnChangedEvent event) {
    if (!_editMode) return;
    final rowIdx = _rows.indexOf(event.row);
    if (rowIdx < 0) return;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      setState(() {
        _changes.putIfAbsent(rowIdx, () => {});
        _changes[rowIdx]![event.column.field] = event.value?.toString() ?? '';
      });
    });
  }

  // ── Smart cell editor — intercept taps in edit mode ──────────────────────

  void _onCellSelected(PlutoGridOnSelectedEvent event) {
    if (!_editMode || event.cell == null || event.row == null) return;

    final field = event.cell!.column.field;
    final meta = _colMeta?[field];
    if (meta == null || meta.kind == _ColKind.plain) return;

    // Prevent PlutoGrid from entering its own text-edit mode for these cells
    _stateManager?.setEditing(false);

    final rowIdx = _rows.indexOf(event.row!);
    final currentValue = _changes[rowIdx]?[field] ??
        (_originalData.length > rowIdx ? _originalData[rowIdx][field] ?? '' : '');

    switch (meta.kind) {
      case _ColKind.date:
        _showDatePicker(field, rowIdx, currentValue, timeIncluded: false);
      case _ColKind.datetime:
        _showDatePicker(field, rowIdx, currentValue, timeIncluded: true);
      case _ColKind.time:
        _showTimePicker(field, rowIdx, currentValue);
      case _ColKind.enumCol:
        _showEnumPicker(field, rowIdx, currentValue, meta.enumValues);
      case _ColKind.setCol:
        _showSetPicker(field, rowIdx, currentValue, meta.enumValues);
      case _ColKind.json:
        _showJsonDialog(field, rowIdx, currentValue);
      case _ColKind.blob:
        _showBlobViewer(field, currentValue);
      case _ColKind.spatial:
        _showSpatialViewer(field, currentValue);
      case _ColKind.fk:
        _showFkPicker(field, rowIdx, currentValue, meta);
      case _ColKind.plain:
        break;
    }
  }

  // ── Date picker ──────────────────────────────────────────────────────────

  Future<void> _showDatePicker(
    String field,
    int rowIdx,
    String current, {
    required bool timeIncluded,
  }) async {
    DateTime initial;
    try {
      initial = DateTime.parse(current.isEmpty ? '2000-01-01' : current);
    } catch (_) {
      initial = DateTime.now();
    }

    final picked = await showDatePicker(
      context: context,
      initialDate: initial,
      firstDate: DateTime(1900),
      lastDate: DateTime(2100),
      helpText: timeIncluded ? 'Pick date' : 'Pick date',
    );
    if (picked == null || !mounted) return;

    if (timeIncluded) {
      final time = await showTimePicker(
        context: context,
        initialTime: TimeOfDay.fromDateTime(initial),
        helpText: 'Pick time',
      );
      if (!mounted) return;
      final t = time ?? TimeOfDay.fromDateTime(initial);
      final formatted =
          '${picked.year.toString().padLeft(4, '0')}-'
          '${picked.month.toString().padLeft(2, '0')}-'
          '${picked.day.toString().padLeft(2, '0')} '
          '${t.hour.toString().padLeft(2, '0')}:'
          '${t.minute.toString().padLeft(2, '0')}:00';
      _applyEdit(field, rowIdx, formatted);
    } else {
      final formatted =
          '${picked.year.toString().padLeft(4, '0')}-'
          '${picked.month.toString().padLeft(2, '0')}-'
          '${picked.day.toString().padLeft(2, '0')}';
      _applyEdit(field, rowIdx, formatted);
    }
  }

  // ── TIME picker ──────────────────────────────────────────────────────────

  Future<void> _showTimePicker(
    String field,
    int rowIdx,
    String current,
  ) async {
    TimeOfDay initial = TimeOfDay.now();
    final parts = current.split(':');
    if (parts.length >= 2) {
      try {
        initial = TimeOfDay(
          hour: int.parse(parts[0]).clamp(0, 23).toInt(),
          minute: int.parse(parts[1]).clamp(0, 59).toInt(),
        );
      } catch (_) {}
    }
    final picked = await showTimePicker(
      context: context,
      initialTime: initial,
      helpText: 'Pick time for $field',
    );
    if (picked == null || !mounted) return;
    final formatted =
        '${picked.hour.toString().padLeft(2, '0')}:'
        '${picked.minute.toString().padLeft(2, '0')}:00';
    _applyEdit(field, rowIdx, formatted);
  }

  // ── SET picker ───────────────────────────────────────────────────────────

  Future<void> _showSetPicker(
    String field,
    int rowIdx,
    String current,
    List<String> values,
  ) async {
    final selected = current.isEmpty
        ? <String>{}
        : current.split(',').map((s) => s.trim()).toSet();

    final result = await showDialog<String>(
      context: context,
      builder: (ctx) => _SetPickerDialog(
        field: field,
        values: values,
        initialSelected: selected,
      ),
    );
    if (result == null || !mounted) return;
    _applyEdit(field, rowIdx, result);
  }

  // ── JSON dialog ──────────────────────────────────────────────────────────

  Future<void> _showJsonDialog(
    String field,
    int rowIdx,
    String current,
  ) async {
    final edited = await showDialog<String>(
      context: context,
      builder: (ctx) => _JsonEditorDialog(field: field, value: current),
    );
    if (edited == null || !mounted) return;
    _applyEdit(field, rowIdx, edited);
  }

  // ── BLOB viewer (read-only) ───────────────────────────────────────────────

  void _showBlobViewer(String field, String value) {
    showDialog<void>(
      context: context,
      builder: (ctx) => _BlobViewerDialog(field: field, value: value),
    );
  }

  // ── Spatial viewer (read-only) ────────────────────────────────────────────

  void _showSpatialViewer(String field, String value) {
    showDialog<void>(
      context: context,
      builder: (ctx) => _SpatialViewerDialog(field: field, value: value),
    );
  }

  // ── ENUM picker ──────────────────────────────────────────────────────────

  Future<void> _showEnumPicker(
    String field,
    int rowIdx,
    String current,
    List<String> values,
  ) async {
    final cs = Theme.of(context).colorScheme;
    final picked = await showDialog<String>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Row(
          children: [
            Icon(Icons.list, size: 18, color: cs.primary),
            const SizedBox(width: 8),
            Text(field, style: const TextStyle(fontSize: 15)),
          ],
        ),
        contentPadding: const EdgeInsets.symmetric(vertical: 8),
        content: SizedBox(
          width: 260,
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              // NULL option
              _EnumTile(
                label: 'NULL',
                selected: current.isEmpty,
                isNull: true,
                onTap: () => Navigator.pop(ctx, ''),
              ),
              const Divider(height: 1),
              ...values.map(
                (v) => _EnumTile(
                  label: v,
                  selected: v == current,
                  onTap: () => Navigator.pop(ctx, v),
                ),
              ),
            ],
          ),
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx),
            child: const Text('Cancel'),
          ),
        ],
      ),
    );
    if (picked == null || !mounted) return;
    _applyEdit(field, rowIdx, picked);
  }

  // ── FK picker dialog ─────────────────────────────────────────────────────

  Future<void> _showFkPicker(
    String field,
    int rowIdx,
    String current,
    _ColMeta meta,
  ) async {
    final session = widget.sessionId != null
        ? ref.read(workspaceProvider)[widget.sessionId!]
        : null;
    if (session == null) return;

    // Fetch the first 200 rows of the referenced table
    QueryResult? refResult;
    try {
      final executor = const MysqlQueryExecutor(maxRows: 200);
      refResult = await executor.execute(
        session.mysqlConnection,
        'SELECT * FROM `${meta.fkDatabase}`.`${meta.fkTable}` LIMIT 200',
      );
    } catch (e) {
      BotToast.showSimpleNotification(
        title: 'Could not load reference table',
        subTitle: e.toString(),
      );
      return;
    }

    if (!mounted) return;

    final picked = await showDialog<String>(
      context: context,
      builder: (ctx) => _FkPickerDialog(
        field: field,
        refTable: meta.fkTable ?? '',
        refColumn: meta.fkColumn ?? '',
        currentValue: current,
        refResult: refResult!,
      ),
    );
    if (picked == null || !mounted) return;
    _applyEdit(field, rowIdx, picked);
  }

  // ── Apply edit to state + grid ────────────────────────────────────────────

  void _applyEdit(String field, int rowIdx, String value) {
    setState(() {
      _changes.putIfAbsent(rowIdx, () => {})[field] = value;
    });
    // Push value into PlutoGrid cell so it renders immediately
    if (_stateManager != null && rowIdx < _rows.length) {
      final row = _rows[rowIdx];
      final cell = row.cells[field];
      if (cell != null) {
        _stateManager!.changeCellValue(cell, value, notify: true);
      }
    }
  }

  // ── SQL helpers ──────────────────────────────────────────────────────────

  String? get _sourceSql =>
      widget.tabId != null ? ref.read(editorContentProvider(widget.tabId!)) : null;

  String? get _sourceDatabase {
    final sql = _sourceSql;
    if (sql == null) return null;
    final m = RegExp(
      r'\bFROM\b\s+`?(\w+)`?\.`?\w+`?',
      caseSensitive: false,
    ).firstMatch(sql);
    return m?.group(1);
  }

  String? get _sourceTable {
    final sql = _sourceSql;
    if (sql == null) return null;
    final m = RegExp(
      r'\bFROM\b\s+(?:`?(\w+)`?\.)?`?(\w+)`?',
      caseSensitive: false,
    ).firstMatch(sql);
    return m?.group(2) ?? m?.group(1);
  }

  // ── Save changes ──────────────────────────────────────────────────────────

  Future<void> _saveChanges() async {
    final table = _sourceTable;
    if (table == null || _changes.isEmpty) {
      BotToast.showSimpleNotification(
        title: 'Cannot save',
        subTitle: 'Table name could not be detected from SQL',
      );
      return;
    }
    final session = widget.sessionId != null
        ? ref.read(workspaceProvider)[widget.sessionId!]
        : null;
    if (session == null) {
      BotToast.showSimpleNotification(title: 'No connection');
      return;
    }

    setState(() => _saving = true);

    final dbPrefix = _sourceDatabase != null ? '`$_sourceDatabase`.' : '';
    final pkField =
        widget.result.columns.isNotEmpty ? widget.result.columns.first : null;

    int saved = 0, failed = 0;
    for (final entry in _changes.entries) {
      final rowIdx = entry.key;
      final changedCols = entry.value;
      if (rowIdx >= _originalData.length || pkField == null) {
        failed++;
        continue;
      }
      final pkVal = _originalData[rowIdx][pkField];
      if (pkVal == null) {
        failed++;
        continue;
      }

      final setClauses = changedCols.entries
          .map((e) {
            final v = e.value;
            if (v.isEmpty || v.toUpperCase() == 'NULL') {
              return '`${e.key}` = NULL';
            }
            return '`${e.key}` = \'${v.replaceAll("'", "''")}\'';
          })
          .join(', ');

      final whereVal = pkVal.replaceAll("'", "''");
      final sql =
          'UPDATE $dbPrefix`$table` SET $setClauses WHERE `$pkField` = \'$whereVal\' LIMIT 1';

      try {
        await session.mysqlConnection.execute(sql);
        saved++;
      } catch (_) {
        failed++;
      }
    }

    setState(() {
      _saving = false;
      _changes.clear();
      _editMode = false;
    });
    _stateManager?.refColumns.originalList.forEach((col) => col.readOnly = true);
    _stateManager?.notifyListeners();

    BotToast.showSimpleNotification(
      title: failed == 0 ? '✓ Saved' : 'Partial save',
      subTitle: '$saved saved${failed > 0 ? ', $failed failed' : ''}',
    );
  }

  // ── Export CSV ────────────────────────────────────────────────────────────

  Future<void> _exportCsv() async {
    try {
      final dir = await getDownloadsDirectory() ?? await getTemporaryDirectory();
      final ts = DateTime.now().millisecondsSinceEpoch;
      final file = File('${dir.path}/sqlvanta_$ts.csv');

      final buf = StringBuffer();
      buf.writeln(widget.result.columns.map((c) => '"$c"').join(','));
      for (final row in widget.result.rows) {
        buf.writeln(
          row
              .map((v) => '"${(v?.toString() ?? '').replaceAll('"', '""')}"')
              .join(','),
        );
      }
      await file.writeAsString(buf.toString());
      BotToast.showSimpleNotification(title: 'Exported', subTitle: file.path);
    } catch (e) {
      BotToast.showSimpleNotification(
        title: 'Export failed',
        subTitle: e.toString(),
      );
    }
  }

  // ── Row context menu ──────────────────────────────────────────────────────

  void _showRowMenu(PlutoRow row, Offset offset) {
    final rowIdx = _rows.indexOf(row);
    if (rowIdx < 0 || rowIdx >= _originalData.length) return;

    showMenu<String>(
      context: context,
      position: RelativeRect.fromLTRB(
        offset.dx, offset.dy, offset.dx + 1, offset.dy + 1,
      ),
      items: [
        _menuItem('copy_insert', Icons.content_copy, 'Copy row as INSERT'),
        _menuItem('copy_update', Icons.edit_outlined, 'Copy row as UPDATE'),
        _menuItem('copy_values', Icons.format_list_bulleted, 'Copy cell values'),
      ],
    ).then((action) {
      if (action == null) return;
      switch (action) {
        case 'copy_insert':
          _copyAsInsert(rowIdx);
        case 'copy_update':
          _copyAsUpdate(rowIdx);
        case 'copy_values':
          _copyCellValues(rowIdx);
      }
    });
  }

  PopupMenuItem<String> _menuItem(String value, IconData icon, String label) =>
      PopupMenuItem(
        value: value,
        height: 36,
        child: Row(
          children: [
            Icon(icon, size: 14),
            const SizedBox(width: 8),
            Text(label, style: const TextStyle(fontSize: 12)),
          ],
        ),
      );

  void _copyAsInsert(int rowIdx) {
    final table = _sourceTable ?? 'table_name';
    final dbPrefix = _sourceDatabase != null ? '`$_sourceDatabase`.' : '';
    final cols = widget.result.columns.map((c) => '`$c`').join(', ');
    final vals = _originalData[rowIdx].values
        .map((v) => v.isEmpty ? 'NULL' : "'${v.replaceAll("'", "''")}'")
        .join(', ');
    Clipboard.setData(ClipboardData(
      text: 'INSERT INTO $dbPrefix`$table` ($cols) VALUES ($vals);',
    ));
    BotToast.showSimpleNotification(title: 'Copied as INSERT');
  }

  void _copyAsUpdate(int rowIdx) {
    final table = _sourceTable ?? 'table_name';
    final dbPrefix = _sourceDatabase != null ? '`$_sourceDatabase`.' : '';
    final data = _originalData[rowIdx];
    final pkField =
        widget.result.columns.isNotEmpty ? widget.result.columns.first : null;
    if (pkField == null) return;

    final setClauses = data.entries
        .where((e) => e.key != pkField)
        .map((e) {
          final v =
              e.value.isEmpty ? 'NULL' : "'${e.value.replaceAll("'", "''")}'";
          return '`${e.key}` = $v';
        })
        .join(', ');
    final pkVal = "'${(data[pkField] ?? '').replaceAll("'", "''")}'";
    Clipboard.setData(ClipboardData(
      text:
          'UPDATE $dbPrefix`$table` SET $setClauses WHERE `$pkField` = $pkVal LIMIT 1;',
    ));
    BotToast.showSimpleNotification(title: 'Copied as UPDATE');
  }

  void _copyCellValues(int rowIdx) {
    final text = _originalData[rowIdx].values.join('\t');
    Clipboard.setData(ClipboardData(text: text));
    BotToast.showSimpleNotification(title: 'Copied cell values');
  }

  // ── Build ─────────────────────────────────────────────────────────────────

  @override
  Widget build(BuildContext context) {
    if (_columns.isEmpty) {
      return const Center(
        child: Text('No data', style: TextStyle(fontSize: 12)),
      );
    }

    final theme = Theme.of(context);
    final cs = theme.colorScheme;
    final isDark = theme.brightness == Brightness.dark;

    return Column(
      children: [
        // ── Grid toolbar ───────────────────────────────────────────────────
        _GridToolbar(
          editMode: _editMode,
          changeCount: _changes.length,
          saving: _saving,
          metaLoading: _metaLoading,
          tableName: _sourceTable,
          rowCount: widget.result.rowCount,
          onToggleEdit: _toggleEditMode,
          onSave: _saveChanges,
          onDiscard: _discardChanges,
          onExport: _exportCsv,
          onToggleFilter: () => _stateManager?.setShowColumnFilter(
            !(_stateManager?.showColumnFilter ?? false),
          ),
        ),

        // ── Smart-editor hint strip (only in edit mode) ────────────────────
        if (_editMode && _colMeta != null)
          _SmartEditorHintBar(colMeta: _colMeta!),

        // ── PlutoGrid ──────────────────────────────────────────────────────
        Expanded(
          child: PlutoGrid(
            columns: _columns,
            rows: _rows,
            onLoaded: (event) {
              _stateManager = event.stateManager;
              event.stateManager.setShowColumnFilter(false);
            },
            onChanged: _onCellChanged,
            onSelected: _onCellSelected,
            onRowSecondaryTap: (event) => _showRowMenu(event.row, event.offset),
            configuration: PlutoGridConfiguration(
              style: isDark
                  ? const PlutoGridStyleConfig.dark()
                  : PlutoGridStyleConfig(
                      gridBorderColor: cs.outlineVariant,
                      gridBorderRadius: BorderRadius.zero,
                      activatedColor: cs.primaryContainer.withAlpha(80),
                      activatedBorderColor: cs.primary,
                      cellColorInEditState: cs.primaryContainer.withAlpha(50),
                      oddRowColor: cs.surfaceContainerLowest,
                    ),
              columnFilter: const PlutoGridColumnFilterConfig(
                filters: [...FilterHelper.defaultFilters],
              ),
            ),
          ),
        ),
      ],
    );
  }
}

// ── Smart editor hint strip ───────────────────────────────────────────────────

class _SmartEditorHintBar extends StatelessWidget {
  final Map<String, _ColMeta> colMeta;

  const _SmartEditorHintBar({required this.colMeta});

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;

    List<String> fieldsOf(_ColKind k) =>
        colMeta.entries.where((e) => e.value.kind == k).map((e) => e.key).toList();

    final dateFields = colMeta.entries
        .where((e) =>
            e.value.kind == _ColKind.date || e.value.kind == _ColKind.datetime)
        .map((e) => e.key)
        .toList();
    final timeFields    = fieldsOf(_ColKind.time);
    final enumFields    = fieldsOf(_ColKind.enumCol);
    final setFields     = fieldsOf(_ColKind.setCol);
    final jsonFields    = fieldsOf(_ColKind.json);
    final blobFields    = fieldsOf(_ColKind.blob);
    final spatialFields = fieldsOf(_ColKind.spatial);
    final fkFields      = fieldsOf(_ColKind.fk);

    if (dateFields.isEmpty &&
        timeFields.isEmpty &&
        enumFields.isEmpty &&
        setFields.isEmpty &&
        jsonFields.isEmpty &&
        blobFields.isEmpty &&
        spatialFields.isEmpty &&
        fkFields.isEmpty) {
      return const SizedBox.shrink();
    }

    return Container(
      color: cs.primaryContainer.withAlpha(40),
      padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 4),
      child: SingleChildScrollView(
        scrollDirection: Axis.horizontal,
        child: Row(
          children: [
            Icon(Icons.auto_fix_high, size: 12, color: cs.primary),
            const SizedBox(width: 5),
            Text(
              'Smart editors active — click a cell to use:',
              style: TextStyle(fontSize: 10, color: cs.onSurfaceVariant),
            ),
            const SizedBox(width: 8),
            if (dateFields.isNotEmpty)
              _HintChip(
                icon: Icons.calendar_today_outlined,
                label: dateFields.join(', '),
                color: Colors.blue.shade400,
              ),
            if (timeFields.isNotEmpty)
              _HintChip(
                icon: Icons.access_time_outlined,
                label: timeFields.join(', '),
                color: Colors.lightBlue.shade400,
              ),
            if (enumFields.isNotEmpty)
              _HintChip(
                icon: Icons.arrow_drop_down_circle_outlined,
                label: enumFields.join(', '),
                color: Colors.purple.shade400,
              ),
            if (setFields.isNotEmpty)
              _HintChip(
                icon: Icons.checklist_outlined,
                label: setFields.join(', '),
                color: Colors.deepPurple.shade400,
              ),
            if (jsonFields.isNotEmpty)
              _HintChip(
                icon: Icons.data_object,
                label: jsonFields.join(', '),
                color: Colors.orange.shade400,
              ),
            if (blobFields.isNotEmpty)
              _HintChip(
                icon: Icons.memory_outlined,
                label: '${blobFields.join(', ')} (view only)',
                color: Colors.grey.shade500,
              ),
            if (spatialFields.isNotEmpty)
              _HintChip(
                icon: Icons.place_outlined,
                label: '${spatialFields.join(', ')} (view only)',
                color: Colors.green.shade600,
              ),
            if (fkFields.isNotEmpty)
              _HintChip(
                icon: Icons.link,
                label: fkFields.join(', '),
                color: Colors.teal.shade400,
              ),
          ],
        ),
      ),
    );
  }
}

class _HintChip extends StatelessWidget {
  final IconData icon;
  final String label;
  final Color color;

  const _HintChip({required this.icon, required this.label, required this.color});

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.only(right: 6),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(icon, size: 11, color: color),
          const SizedBox(width: 3),
          Text(
            label,
            style: TextStyle(
              fontSize: 10,
              color: color,
              fontFamily: 'monospace',
            ),
          ),
        ],
      ),
    );
  }
}

// ── ENUM tile ─────────────────────────────────────────────────────────────────

class _EnumTile extends StatelessWidget {
  final String label;
  final bool selected;
  final bool isNull;
  final VoidCallback onTap;

  const _EnumTile({
    required this.label,
    required this.selected,
    required this.onTap,
    this.isNull = false,
  });

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;
    return InkWell(
      onTap: onTap,
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 10),
        color: selected ? cs.primaryContainer.withAlpha(80) : Colors.transparent,
        child: Row(
          children: [
            Icon(
              selected ? Icons.radio_button_checked : Icons.radio_button_off,
              size: 14,
              color: selected ? cs.primary : cs.outlineVariant,
            ),
            const SizedBox(width: 10),
            Text(
              label,
              style: TextStyle(
                fontSize: 13,
                fontFamily: isNull ? null : 'monospace',
                color: isNull
                    ? cs.onSurfaceVariant
                    : selected
                    ? cs.onSurface
                    : cs.onSurface,
                fontStyle: isNull ? FontStyle.italic : FontStyle.normal,
              ),
            ),
            if (selected) ...[
              const Spacer(),
              Icon(Icons.check, size: 14, color: cs.primary),
            ],
          ],
        ),
      ),
    );
  }
}

// ── FK picker dialog ──────────────────────────────────────────────────────────

class _FkPickerDialog extends StatefulWidget {
  final String field;
  final String refTable;
  final String refColumn;
  final String currentValue;
  final QueryResult refResult;

  const _FkPickerDialog({
    required this.field,
    required this.refTable,
    required this.refColumn,
    required this.currentValue,
    required this.refResult,
  });

  @override
  State<_FkPickerDialog> createState() => _FkPickerDialogState();
}

class _FkPickerDialogState extends State<_FkPickerDialog> {
  final _searchCtrl = TextEditingController();
  String _search = '';
  String? _selected;

  @override
  void initState() {
    super.initState();
    _selected = widget.currentValue.isEmpty ? null : widget.currentValue;
    _searchCtrl.addListener(() => setState(() => _search = _searchCtrl.text));
  }

  @override
  void dispose() {
    _searchCtrl.dispose();
    super.dispose();
  }

  List<List<dynamic>> get _filtered {
    if (_search.isEmpty) return widget.refResult.rows;
    final q = _search.toLowerCase();
    return widget.refResult.rows
        .where((row) => row.any((v) => (v?.toString() ?? '').toLowerCase().contains(q)))
        .toList();
  }

  // Column index of the referenced column
  int get _refColIdx {
    final idx = widget.refResult.columns.indexOf(widget.refColumn);
    return idx >= 0 ? idx : 0;
  }

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;
    final rows = _filtered;
    final cols = widget.refResult.columns;

    return Dialog(
      child: ConstrainedBox(
        constraints: const BoxConstraints(
          maxWidth: 640,
          maxHeight: 520,
        ),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            // ── Header ────────────────────────────────────────────────────
            Container(
              padding: const EdgeInsets.fromLTRB(16, 14, 16, 10),
              decoration: BoxDecoration(
                color: cs.surfaceContainerHighest,
                borderRadius: const BorderRadius.vertical(top: Radius.circular(12)),
              ),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(
                    children: [
                      Icon(Icons.link, size: 16, color: cs.primary),
                      const SizedBox(width: 8),
                      Expanded(
                        child: Text(
                          'Select value for  ${widget.field}',
                          style: const TextStyle(
                            fontWeight: FontWeight.w600,
                            fontSize: 14,
                          ),
                        ),
                      ),
                      IconButton(
                        icon: const Icon(Icons.close, size: 16),
                        onPressed: () => Navigator.pop(context),
                        padding: EdgeInsets.zero,
                        constraints: const BoxConstraints(),
                      ),
                    ],
                  ),
                  const SizedBox(height: 2),
                  Text(
                    '→  ${widget.refTable}.${widget.refColumn}  (${widget.refResult.rowCount} rows)',
                    style: TextStyle(fontSize: 11, color: cs.onSurfaceVariant),
                  ),
                  const SizedBox(height: 10),
                  // Search
                  TextField(
                    controller: _searchCtrl,
                    autofocus: true,
                    decoration: InputDecoration(
                      hintText: 'Search…',
                      prefixIcon: const Icon(Icons.search, size: 16),
                      suffixIcon: _search.isNotEmpty
                          ? IconButton(
                              icon: const Icon(Icons.clear, size: 14),
                              onPressed: () => _searchCtrl.clear(),
                            )
                          : null,
                      isDense: true,
                      border: const OutlineInputBorder(),
                      contentPadding: const EdgeInsets.symmetric(
                        vertical: 7,
                        horizontal: 10,
                      ),
                    ),
                  ),
                ],
              ),
            ),

            // ── Column headers ────────────────────────────────────────────
            Container(
              color: cs.surfaceContainerHigh,
              padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 6),
              child: Row(
                children: cols.map((c) {
                  final isRef = c == widget.refColumn;
                  return Expanded(
                    child: Text(
                      c,
                      style: TextStyle(
                        fontSize: 11,
                        fontWeight: FontWeight.w600,
                        color: isRef ? cs.primary : cs.onSurfaceVariant,
                      ),
                      overflow: TextOverflow.ellipsis,
                    ),
                  );
                }).toList(),
              ),
            ),

            const Divider(height: 1),

            // ── Row list ──────────────────────────────────────────────────
            Flexible(
              child: rows.isEmpty
                  ? const Center(
                      child: Padding(
                        padding: EdgeInsets.all(24),
                        child: Text('No rows match'),
                      ),
                    )
                  : ListView.separated(
                      itemCount: rows.length,
                      separatorBuilder: (_, _) => const Divider(height: 1),
                      itemBuilder: (ctx, i) {
                        final row = rows[i];
                        final refVal = _refColIdx < row.length
                            ? (row[_refColIdx]?.toString() ?? '')
                            : '';
                        final isSelected = refVal == _selected;

                        return InkWell(
                          onTap: () => setState(() => _selected = refVal),
                          onDoubleTap: () => Navigator.pop(context, refVal),
                          child: Container(
                            color: isSelected
                                ? cs.primaryContainer.withAlpha(80)
                                : Colors.transparent,
                            padding: const EdgeInsets.symmetric(
                              horizontal: 12,
                              vertical: 8,
                            ),
                            child: Row(
                              children: List.generate(cols.length, (c) {
                                final val = c < row.length
                                    ? (row[c]?.toString() ?? 'NULL')
                                    : 'NULL';
                                final isRef = cols[c] == widget.refColumn;
                                return Expanded(
                                  child: Text(
                                    val,
                                    style: TextStyle(
                                      fontSize: 12,
                                      fontFamily: 'monospace',
                                      color: isRef
                                          ? cs.primary
                                          : val == 'NULL'
                                          ? cs.onSurfaceVariant.withAlpha(150)
                                          : cs.onSurface,
                                      fontStyle: val == 'NULL'
                                          ? FontStyle.italic
                                          : FontStyle.normal,
                                    ),
                                    overflow: TextOverflow.ellipsis,
                                  ),
                                );
                              }),
                            ),
                          ),
                        );
                      },
                    ),
            ),

            const Divider(height: 1),

            // ── Footer ────────────────────────────────────────────────────
            Padding(
              padding: const EdgeInsets.fromLTRB(12, 10, 12, 12),
              child: Row(
                children: [
                  // NULL button
                  TextButton.icon(
                    icon: const Icon(Icons.block, size: 14),
                    label: const Text('Set NULL', style: TextStyle(fontSize: 12)),
                    onPressed: () => Navigator.pop(context, ''),
                    style: TextButton.styleFrom(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 10,
                        vertical: 6,
                      ),
                    ),
                  ),
                  const Spacer(),
                  Text(
                    _selected != null
                        ? 'Selected: $_selected'
                        : 'Double-tap or press Select',
                    style: TextStyle(fontSize: 11, color: cs.onSurfaceVariant),
                  ),
                  const SizedBox(width: 12),
                  FilledButton(
                    onPressed: _selected != null
                        ? () => Navigator.pop(context, _selected)
                        : null,
                    style: FilledButton.styleFrom(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 16,
                        vertical: 8,
                      ),
                      textStyle: const TextStyle(fontSize: 12),
                    ),
                    child: const Text('Select'),
                  ),
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }
}

// ── Grid toolbar ──────────────────────────────────────────────────────────────

class _GridToolbar extends StatelessWidget {
  final bool editMode;
  final int changeCount;
  final bool saving;
  final bool metaLoading;
  final String? tableName;
  final int rowCount;
  final VoidCallback onToggleEdit;
  final VoidCallback onSave;
  final VoidCallback onDiscard;
  final VoidCallback onExport;
  final VoidCallback onToggleFilter;

  const _GridToolbar({
    required this.editMode,
    required this.changeCount,
    required this.saving,
    required this.metaLoading,
    required this.tableName,
    required this.rowCount,
    required this.onToggleEdit,
    required this.onSave,
    required this.onDiscard,
    required this.onExport,
    required this.onToggleFilter,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final cs = theme.colorScheme;

    return Container(
      height: 32,
      padding: const EdgeInsets.symmetric(horizontal: 8),
      decoration: BoxDecoration(
        color: cs.surfaceContainerHighest,
        border: Border(bottom: BorderSide(color: theme.dividerColor)),
      ),
      child: Row(
        children: [
          // Edit toggle
          _Btn(
            icon: editMode ? Icons.edit_off_outlined : Icons.edit_outlined,
            label: editMode ? 'Exit Edit' : 'Edit',
            color: editMode ? cs.error : cs.primary,
            onPressed: onToggleEdit,
          ),

          // Meta loading spinner
          if (editMode && metaLoading) ...[
            const SizedBox(width: 6),
            SizedBox(
              width: 12,
              height: 12,
              child: CircularProgressIndicator(
                strokeWidth: 1.5,
                color: cs.primary,
              ),
            ),
            const SizedBox(width: 4),
            Text(
              'Detecting column types…',
              style: TextStyle(fontSize: 10, color: cs.onSurfaceVariant),
            ),
          ],

          // Save / Discard
          if (editMode && changeCount > 0) ...[
            const SizedBox(width: 4),
            _SaveButton(saving: saving, count: changeCount, onPressed: onSave),
            const SizedBox(width: 4),
            _Btn(icon: Icons.undo, label: 'Discard', onPressed: onDiscard),
          ],

          // Table name pill
          if (tableName != null) ...[
            const SizedBox(width: 8),
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 2),
              decoration: BoxDecoration(
                color: cs.secondaryContainer,
                borderRadius: BorderRadius.circular(10),
              ),
              child: Row(
                mainAxisSize: MainAxisSize.min,
                children: [
                  Icon(
                    Icons.table_rows_outlined,
                    size: 11,
                    color: cs.onSecondaryContainer,
                  ),
                  const SizedBox(width: 4),
                  Text(
                    tableName!,
                    style: TextStyle(fontSize: 11, color: cs.onSecondaryContainer),
                  ),
                ],
              ),
            ),
          ],

          const Spacer(),

          _Btn(
            icon: Icons.filter_list,
            label: 'Filter',
            tooltip: 'Toggle column filter',
            onPressed: onToggleFilter,
          ),
          const SizedBox(width: 4),
          Text(
            '$rowCount row${rowCount == 1 ? '' : 's'}',
            style: TextStyle(fontSize: 11, color: cs.onSurfaceVariant),
          ),
          const SizedBox(width: 8),
          _Btn(
            icon: Icons.download_outlined,
            label: 'CSV',
            tooltip: 'Export to CSV',
            onPressed: onExport,
          ),
        ],
      ),
    );
  }
}

class _SaveButton extends StatelessWidget {
  final bool saving;
  final int count;
  final VoidCallback onPressed;
  const _SaveButton({
    required this.saving,
    required this.count,
    required this.onPressed,
  });

  @override
  Widget build(BuildContext context) {
    return FilledButton.icon(
      icon: saving
          ? const SizedBox(
              width: 11,
              height: 11,
              child: CircularProgressIndicator(strokeWidth: 2, color: Colors.white),
            )
          : const Icon(Icons.save_outlined, size: 13),
      label: Text(
        'Save $count change${count > 1 ? 's' : ''}',
        style: const TextStyle(fontSize: 11),
      ),
      onPressed: saving ? null : onPressed,
      style: FilledButton.styleFrom(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 4),
        minimumSize: Size.zero,
        tapTargetSize: MaterialTapTargetSize.shrinkWrap,
      ),
    );
  }
}

class _Btn extends StatelessWidget {
  final IconData icon;
  final String label;
  final String? tooltip;
  final Color? color;
  final VoidCallback onPressed;

  const _Btn({
    required this.icon,
    required this.label,
    this.tooltip,
    this.color,
    required this.onPressed,
  });

  @override
  Widget build(BuildContext context) {
    final c = color ?? Theme.of(context).colorScheme.onSurfaceVariant;
    return Tooltip(
      message: tooltip ?? label,
      child: InkWell(
        onTap: onPressed,
        borderRadius: BorderRadius.circular(4),
        child: Padding(
          padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 4),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(icon, size: 14, color: c),
              const SizedBox(width: 3),
              Text(label, style: TextStyle(fontSize: 11, color: c)),
            ],
          ),
        ),
      ),
    );
  }
}

// ── SET picker dialog ─────────────────────────────────────────────────────────

class _SetPickerDialog extends StatefulWidget {
  final String field;
  final List<String> values;
  final Set<String> initialSelected;

  const _SetPickerDialog({
    required this.field,
    required this.values,
    required this.initialSelected,
  });

  @override
  State<_SetPickerDialog> createState() => _SetPickerDialogState();
}

class _SetPickerDialogState extends State<_SetPickerDialog> {
  late Set<String> _selected;

  @override
  void initState() {
    super.initState();
    _selected = Set.from(widget.initialSelected);
  }

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;
    return AlertDialog(
      title: Row(
        children: [
          Icon(Icons.checklist_outlined, size: 18, color: cs.primary),
          const SizedBox(width: 8),
          Text(widget.field, style: const TextStyle(fontSize: 15)),
        ],
      ),
      contentPadding: const EdgeInsets.symmetric(vertical: 8),
      content: SizedBox(
        width: 280,
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            // NULL option
            CheckboxListTile(
              dense: true,
              title: Text(
                'NULL',
                style: TextStyle(
                  fontSize: 13,
                  fontStyle: FontStyle.italic,
                  color: cs.onSurfaceVariant,
                ),
              ),
              value: _selected.isEmpty,
              onChanged: (_) => setState(() => _selected.clear()),
              controlAffinity: ListTileControlAffinity.leading,
            ),
            const Divider(height: 1),
            ...widget.values.map((v) => CheckboxListTile(
                  dense: true,
                  title: Text(
                    v,
                    style: const TextStyle(
                      fontSize: 13,
                      fontFamily: 'monospace',
                    ),
                  ),
                  value: _selected.contains(v),
                  onChanged: (checked) => setState(() {
                    if (checked == true) {
                      _selected.add(v);
                    } else {
                      _selected.remove(v);
                    }
                  }),
                  controlAffinity: ListTileControlAffinity.leading,
                )),
          ],
        ),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(context),
          child: const Text('Cancel'),
        ),
        FilledButton(
          onPressed: () =>
              Navigator.pop(context, _selected.isEmpty ? '' : _selected.join(',')),
          child: const Text('OK'),
        ),
      ],
    );
  }
}

// ── JSON editor dialog ────────────────────────────────────────────────────────

class _JsonEditorDialog extends StatefulWidget {
  final String field;
  final String value;

  const _JsonEditorDialog({required this.field, required this.value});

  @override
  State<_JsonEditorDialog> createState() => _JsonEditorDialogState();
}

class _JsonEditorDialogState extends State<_JsonEditorDialog> {
  late TextEditingController _ctrl;
  String? _parseError;

  @override
  void initState() {
    super.initState();
    _ctrl = TextEditingController(text: _prettyPrint(widget.value));
    _ctrl.addListener(_validate);
  }

  @override
  void dispose() {
    _ctrl.dispose();
    super.dispose();
  }

  String _prettyPrint(String raw) {
    if (raw.isEmpty) return raw;
    try {
      final obj = jsonDecode(raw);
      return const JsonEncoder.withIndent('  ').convert(obj);
    } catch (_) {
      return raw;
    }
  }

  void _validate() {
    final text = _ctrl.text.trim();
    if (text.isEmpty) {
      setState(() => _parseError = null);
      return;
    }
    try {
      jsonDecode(text);
      setState(() => _parseError = null);
    } catch (e) {
      setState(() => _parseError = e.toString());
    }
  }

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;
    return Dialog(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 600, maxHeight: 560),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            // Header
            Container(
              padding: const EdgeInsets.fromLTRB(16, 14, 16, 12),
              decoration: BoxDecoration(
                color: cs.surfaceContainerHighest,
                borderRadius:
                    const BorderRadius.vertical(top: Radius.circular(12)),
              ),
              child: Row(
                children: [
                  Icon(Icons.data_object, size: 16, color: cs.primary),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Text(
                      widget.field,
                      style: const TextStyle(
                          fontWeight: FontWeight.w600, fontSize: 14),
                    ),
                  ),
                  Text(
                    'JSON',
                    style: TextStyle(
                        fontSize: 11,
                        color: cs.primary,
                        fontWeight: FontWeight.w600),
                  ),
                  const SizedBox(width: 8),
                  IconButton(
                    icon: const Icon(Icons.close, size: 16),
                    onPressed: () => Navigator.pop(context),
                    padding: EdgeInsets.zero,
                    constraints: const BoxConstraints(),
                  ),
                ],
              ),
            ),
            // Editor
            Flexible(
              child: Padding(
                padding: const EdgeInsets.all(12),
                child: TextField(
                  controller: _ctrl,
                  maxLines: null,
                  expands: true,
                  style: const TextStyle(fontSize: 12, fontFamily: 'monospace'),
                  decoration: InputDecoration(
                    border: const OutlineInputBorder(),
                    isDense: true,
                    errorText: _parseError,
                    errorMaxLines: 3,
                  ),
                ),
              ),
            ),
            // Footer
            Padding(
              padding: const EdgeInsets.fromLTRB(12, 4, 12, 12),
              child: Row(
                children: [
                  TextButton.icon(
                    icon: const Icon(Icons.format_align_left, size: 14),
                    label: const Text('Format', style: TextStyle(fontSize: 12)),
                    onPressed: () =>
                        _ctrl.text = _prettyPrint(_ctrl.text),
                  ),
                  TextButton.icon(
                    icon: const Icon(Icons.block, size: 14),
                    label: const Text('Set NULL', style: TextStyle(fontSize: 12)),
                    onPressed: () => Navigator.pop(context, ''),
                  ),
                  const Spacer(),
                  TextButton(
                    onPressed: () => Navigator.pop(context),
                    child: const Text('Cancel'),
                  ),
                  const SizedBox(width: 8),
                  FilledButton(
                    onPressed: _parseError == null
                        ? () => Navigator.pop(context, _ctrl.text.trim())
                        : null,
                    child: const Text('Apply'),
                  ),
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }
}

// ── BLOB viewer dialog ────────────────────────────────────────────────────────

class _BlobViewerDialog extends StatelessWidget {
  final String field;
  final String value;

  const _BlobViewerDialog({required this.field, required this.value});

  String _hexDump(String raw) {
    final bytes = raw.codeUnits;
    final buf = StringBuffer();
    for (var i = 0; i < bytes.length; i++) {
      if (i > 0 && i % 16 == 0) buf.writeln();
      buf.write(bytes[i].toRadixString(16).padLeft(2, '0'));
      buf.write(' ');
    }
    return buf.toString().trim();
  }

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;
    final bytes = value.codeUnits.length;
    return Dialog(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 560, maxHeight: 480),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            // Header
            Container(
              padding: const EdgeInsets.fromLTRB(16, 14, 16, 12),
              decoration: BoxDecoration(
                color: cs.surfaceContainerHighest,
                borderRadius:
                    const BorderRadius.vertical(top: Radius.circular(12)),
              ),
              child: Row(
                children: [
                  Icon(Icons.memory_outlined,
                      size: 16, color: cs.tertiary),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Text(
                      field,
                      style: const TextStyle(
                          fontWeight: FontWeight.w600, fontSize: 14),
                    ),
                  ),
                  Container(
                    padding:
                        const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
                    decoration: BoxDecoration(
                      color: cs.tertiaryContainer,
                      borderRadius: BorderRadius.circular(4),
                    ),
                    child: Text(
                      'BLOB  $bytes bytes',
                      style: TextStyle(
                          fontSize: 10, color: cs.onTertiaryContainer),
                    ),
                  ),
                  const SizedBox(width: 8),
                  IconButton(
                    icon: const Icon(Icons.close, size: 16),
                    onPressed: () => Navigator.pop(context),
                    padding: EdgeInsets.zero,
                    constraints: const BoxConstraints(),
                  ),
                ],
              ),
            ),
            // Hex view
            Flexible(
              child: SingleChildScrollView(
                padding: const EdgeInsets.all(12),
                child: SelectableText(
                  bytes == 0 ? '(empty)' : _hexDump(value),
                  style: TextStyle(
                    fontSize: 11,
                    fontFamily: 'monospace',
                    color: cs.onSurface,
                  ),
                ),
              ),
            ),
            const Divider(height: 1),
            Padding(
              padding: const EdgeInsets.fromLTRB(12, 8, 12, 12),
              child: Row(
                children: [
                  Text(
                    'Read-only — editing BLOB columns is not supported.',
                    style:
                        TextStyle(fontSize: 11, color: cs.onSurfaceVariant),
                  ),
                  const Spacer(),
                  TextButton(
                    onPressed: () => Navigator.pop(context),
                    child: const Text('Close'),
                  ),
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }
}

// ── Spatial viewer dialog ─────────────────────────────────────────────────────

class _SpatialViewerDialog extends StatelessWidget {
  final String field;
  final String value;

  const _SpatialViewerDialog({required this.field, required this.value});

  /// Detect the geometry type from the leading WKB type byte or the WKT prefix.
  String _geometryLabel(String raw) {
    final upper = raw.trim().toUpperCase();
    for (final t in [
      'POINT',
      'LINESTRING',
      'POLYGON',
      'MULTIPOINT',
      'MULTILINESTRING',
      'MULTIPOLYGON',
      'GEOMETRYCOLLECTION',
      'GEOMETRY',
    ]) {
      if (upper.startsWith(t)) return t;
    }
    return 'GEOMETRY';
  }

  bool get _isWkt {
    final t = value.trim().toUpperCase();
    return t.startsWith('POINT') ||
        t.startsWith('LINESTRING') ||
        t.startsWith('POLYGON') ||
        t.startsWith('MULTIPOINT') ||
        t.startsWith('MULTILINESTRING') ||
        t.startsWith('MULTIPOLYGON') ||
        t.startsWith('GEOMETRYCOLLECTION');
  }

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;
    final label = _geometryLabel(value);
    return Dialog(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 520, maxHeight: 440),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            // Header
            Container(
              padding: const EdgeInsets.fromLTRB(16, 14, 16, 12),
              decoration: BoxDecoration(
                color: cs.surfaceContainerHighest,
                borderRadius:
                    const BorderRadius.vertical(top: Radius.circular(12)),
              ),
              child: Row(
                children: [
                  Icon(Icons.place_outlined, size: 16, color: cs.secondary),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Text(
                      field,
                      style: const TextStyle(
                          fontWeight: FontWeight.w600, fontSize: 14),
                    ),
                  ),
                  Container(
                    padding:
                        const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
                    decoration: BoxDecoration(
                      color: cs.secondaryContainer,
                      borderRadius: BorderRadius.circular(4),
                    ),
                    child: Text(
                      label,
                      style: TextStyle(
                          fontSize: 10, color: cs.onSecondaryContainer),
                    ),
                  ),
                  const SizedBox(width: 8),
                  IconButton(
                    icon: const Icon(Icons.close, size: 16),
                    onPressed: () => Navigator.pop(context),
                    padding: EdgeInsets.zero,
                    constraints: const BoxConstraints(),
                  ),
                ],
              ),
            ),
            // WKT / binary content
            Flexible(
              child: SingleChildScrollView(
                padding: const EdgeInsets.all(12),
                child: _isWkt
                    ? SelectableText(
                        value,
                        style: const TextStyle(
                            fontSize: 12, fontFamily: 'monospace'),
                      )
                    : Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Row(
                            children: [
                              Icon(Icons.info_outline,
                                  size: 14, color: cs.onSurfaceVariant),
                              const SizedBox(width: 6),
                              Expanded(
                                child: Text(
                                  'Column contains raw WKB binary data. '
                                  'Use ST_AsText() in your query to view as WKT.',
                                  style: TextStyle(
                                      fontSize: 11,
                                      color: cs.onSurfaceVariant),
                                ),
                              ),
                            ],
                          ),
                          const SizedBox(height: 10),
                          SelectableText(
                            value.isEmpty ? '(empty)' : value,
                            style: TextStyle(
                                fontSize: 11,
                                fontFamily: 'monospace',
                                color: cs.onSurface.withAlpha(180)),
                          ),
                        ],
                      ),
              ),
            ),
            const Divider(height: 1),
            Padding(
              padding: const EdgeInsets.fromLTRB(12, 8, 12, 12),
              child: Row(
                children: [
                  Text(
                    'Read-only — use ST_AsText() / ST_GeomFromText() to edit.',
                    style:
                        TextStyle(fontSize: 11, color: cs.onSurfaceVariant),
                  ),
                  const Spacer(),
                  TextButton(
                    onPressed: () => Navigator.pop(context),
                    child: const Text('Close'),
                  ),
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }
}
