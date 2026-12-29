import '../mysql_query_executor.dart';
import 'mysql_ffi_driver.dart';

/// Wraps [MysqlFfiConnection] with the same interface as [MysqlQueryExecutor]
/// so the rest of the app is unaware of which driver is active.
class MysqlFfiQueryExecutor {
  final int maxRows;

  const MysqlFfiQueryExecutor({this.maxRows = 1000});

  Future<QueryResult> execute(
    MysqlFfiConnection conn,
    String sql, {
    String? database,
    int? rowLimit,
  }) async {
    final effectiveLimit = rowLimit ?? maxRows;
    final finalSql = _injectLimit(sql.trim(), effectiveLimit);

    final sw = Stopwatch()..start();
    final ffiResult = conn.execute(finalSql, database: database);
    sw.stop();

    if (ffiResult.isError) {
      return QueryResult(
        duration: sw.elapsed,
        errorMessage: ffiResult.errorMessage,
      );
    }

    if (!ffiResult.hasData) {
      return QueryResult(
        duration: sw.elapsed,
        affectedRows: ffiResult.affectedRows,
      );
    }

    // Convert List<String?> rows to List<dynamic>
    final rows =
        ffiResult.rows.map((r) => r.map((v) => v as dynamic).toList()).toList();

    return QueryResult(
      columns: ffiResult.columns,
      rows: rows,
      duration: sw.elapsed,
      affectedRows: ffiResult.affectedRows,
    );
  }

  String _injectLimit(String sql, int limit) {
    final upper = sql.toUpperCase();
    if (upper.startsWith('SELECT') &&
        !RegExp(r'\bLIMIT\b', caseSensitive: false).hasMatch(sql)) {
      final trimmed =
          sql.endsWith(';') ? sql.substring(0, sql.length - 1) : sql;
      return '$trimmed\nLIMIT $limit';
    }
    return sql;
  }
}
