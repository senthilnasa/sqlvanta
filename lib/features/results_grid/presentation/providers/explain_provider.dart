import 'package:riverpod_annotation/riverpod_annotation.dart';

import '../../../../mysql/mysql_query_executor.dart';
import '../../../query_editor/presentation/providers/query_editor_providers.dart';
import '../../../workspace/presentation/providers/workspace_provider.dart';

part 'explain_provider.g.dart';

/// Per-tab EXPLAIN execution state.
@riverpod
class ExplainExecution extends _$ExplainExecution {
  @override
  AsyncValue<QueryResult?> build(String tabId) => const AsyncValue.data(null);

  Future<void> execute({
    required String sql,
    required String sessionId,
    String? database,
  }) async {
    state = const AsyncValue.loading();
    try {
      final session = ref.read(workspaceProvider)[sessionId];
      if (session == null) {
        state = AsyncValue.error('Session not found', StackTrace.current);
        return;
      }
      final trimmed = sql.trim();
      // Don't double-wrap if user already typed EXPLAIN
      final explainSql =
          trimmed.toUpperCase().startsWith('EXPLAIN')
              ? trimmed
              : 'EXPLAIN $trimmed';

      final result = await ref
          .read(queryExecutorProvider)
          .execute(session.mysqlConnection, explainSql, database: database);
      state = AsyncValue.data(result);
    } catch (e, s) {
      state = AsyncValue.error(e, s);
    }
  }

  void clear() => state = const AsyncValue.data(null);
}
