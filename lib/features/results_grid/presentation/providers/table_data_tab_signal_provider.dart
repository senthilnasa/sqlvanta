import 'package:riverpod_annotation/riverpod_annotation.dart';

part 'table_data_tab_signal_provider.g.dart';

/// Incremented each time the user double-clicks a table in the object browser.
/// ResultsPanel watches this and switches to the Table Data tab.
/// Keyed by sessionId.
@riverpod
class TableDataTabSignal extends _$TableDataTabSignal {
  @override
  int build(String sessionId) => 0;

  void increment() => state = state + 1;
}
