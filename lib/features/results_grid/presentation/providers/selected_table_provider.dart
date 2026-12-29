import 'package:riverpod_annotation/riverpod_annotation.dart';

part 'selected_table_provider.g.dart';

/// Carries the DB + table that the user clicked in the object browser.
class SelectedTableData {
  final String database;
  final String table;
  const SelectedTableData({required this.database, required this.table});
}

/// Keyed by sessionId so each connection has independent state.
@riverpod
class SelectedTable extends _$SelectedTable {
  @override
  SelectedTableData? build(String sessionId) => null;

  void select(SelectedTableData? value) => state = value;
}
