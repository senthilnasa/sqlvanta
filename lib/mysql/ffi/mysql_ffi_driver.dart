import 'dart:ffi';
import 'dart:io';

import 'package:ffi/ffi.dart';

import 'mysql_ffi_bindings.dart';

// ── Platform library search ───────────────────────────────────────────────────

({DynamicLibrary? lib, String? error}) _openLibrary() {
  final candidates = <String>[];

  if (Platform.isWindows) {
    candidates.addAll([
      'libmysql.dll',
      r'C:\Program Files\MySQL\MySQL Server 8.4\lib\libmysql.dll',
      r'C:\Program Files\MySQL\MySQL Server 8.0\lib\libmysql.dll',
      r'C:\Program Files\MariaDB 11.4\lib\libmariadb.dll',
      r'C:\Program Files\MariaDB 10.11\lib\libmariadb.dll',
    ]);
  } else if (Platform.isMacOS) {
    candidates.addAll([
      '/opt/homebrew/opt/mysql-client/lib/libmysqlclient.dylib',
      '/opt/homebrew/lib/libmysqlclient.dylib',
      '/opt/homebrew/opt/mysql/lib/libmysqlclient.dylib',
      '/usr/local/opt/mysql-client/lib/libmysqlclient.dylib',
      '/opt/homebrew/opt/mariadb/lib/libmariadb.dylib',
    ]);
  } else if (Platform.isLinux) {
    candidates.addAll([
      'libmysqlclient.so.21',
      'libmysqlclient.so.20',
      'libmysqlclient.so',
      'libmariadb.so.3',
      '/usr/lib/x86_64-linux-gnu/libmysqlclient.so.21',
    ]);
  }

  for (final path in candidates) {
    try {
      return (lib: DynamicLibrary.open(path), error: null);
    } catch (_) {
      continue;
    }
  }
  return (lib: null, error: 'libmysqlclient not found. Searched: $candidates');
}

// ── Singleton library handle ──────────────────────────────────────────────────

DynamicLibrary? _cachedLib;
String? _loadError;

DynamicLibrary _lib() {
  if (_cachedLib != null) return _cachedLib!;
  final result = _openLibrary();
  if (result.lib == null) {
    _loadError = result.error;
    throw MysqlFfiException(_loadError!);
  }
  _cachedLib = result.lib!;
  return _cachedLib!;
}

bool get isFfiAvailable {
  try {
    _lib();
    return true;
  } catch (_) {
    return false;
  }
}

String? get ffiUnavailableReason => _loadError;

// ── Exceptions ────────────────────────────────────────────────────────────────

class MysqlFfiException implements Exception {
  final String message;
  const MysqlFfiException(this.message);
  @override
  String toString() => 'MysqlFfiException: $message';
}

// ── MYSQL_FIELD layout ────────────────────────────────────────────────────────

/// Byte size of a MYSQL_FIELD struct in libmysqlclient 8.x x64.
const int _kFieldStructSize = 104;

// ── Bound functions ───────────────────────────────────────────────────────────

/// Holds all native function pointers for a single DynamicLibrary handle.
/// lookupFunction requires concrete (non-generic) type arguments, so each
/// binding is spelled out individually.
class _Bindings {
  final mysql_init_dart init;
  final mysql_real_connect_dart realConnect;
  final mysql_options_dart options;
  final mysql_real_query_dart realQuery;
  final mysql_store_result_dart storeResult;
  final mysql_free_result_dart freeResult;
  final mysql_num_fields_dart numFields;
  final mysql_num_rows_dart numRows;
  final mysql_fetch_row_dart fetchRow;
  final mysql_fetch_lengths_dart fetchLengths;
  final mysql_fetch_fields_dart fetchFields;
  final mysql_affected_rows_dart affectedRows;
  final mysql_error_dart error;
  final mysql_close_dart close;
  final mysql_select_db_dart selectDb;
  final mysql_ping_dart ping;

  _Bindings.from(DynamicLibrary lib)
    : init = lib.lookupFunction<mysql_init_native, mysql_init_dart>(
        'mysql_init',
      ),
      realConnect =
          lib.lookupFunction<mysql_real_connect_native, mysql_real_connect_dart>(
            'mysql_real_connect',
          ),
      options = lib.lookupFunction<mysql_options_native, mysql_options_dart>(
        'mysql_options',
      ),
      realQuery =
          lib.lookupFunction<mysql_real_query_native, mysql_real_query_dart>(
            'mysql_real_query',
          ),
      storeResult =
          lib.lookupFunction<mysql_store_result_native, mysql_store_result_dart>(
            'mysql_store_result',
          ),
      freeResult =
          lib.lookupFunction<mysql_free_result_native, mysql_free_result_dart>(
            'mysql_free_result',
          ),
      numFields =
          lib.lookupFunction<mysql_num_fields_native, mysql_num_fields_dart>(
            'mysql_num_fields',
          ),
      numRows = lib.lookupFunction<mysql_num_rows_native, mysql_num_rows_dart>(
        'mysql_num_rows',
      ),
      fetchRow =
          lib.lookupFunction<mysql_fetch_row_native, mysql_fetch_row_dart>(
            'mysql_fetch_row',
          ),
      fetchLengths =
          lib.lookupFunction<
            mysql_fetch_lengths_native,
            mysql_fetch_lengths_dart
          >('mysql_fetch_lengths'),
      fetchFields =
          lib.lookupFunction<
            mysql_fetch_fields_native,
            mysql_fetch_fields_dart
          >('mysql_fetch_fields'),
      affectedRows =
          lib.lookupFunction<
            mysql_affected_rows_native,
            mysql_affected_rows_dart
          >('mysql_affected_rows'),
      error = lib.lookupFunction<mysql_error_native, mysql_error_dart>(
        'mysql_error',
      ),
      close = lib.lookupFunction<mysql_close_native, mysql_close_dart>(
        'mysql_close',
      ),
      selectDb =
          lib.lookupFunction<mysql_select_db_native, mysql_select_db_dart>(
            'mysql_select_db',
          ),
      ping = lib.lookupFunction<mysql_ping_native, mysql_ping_dart>(
        'mysql_ping',
      );
}

// ── Connection ────────────────────────────────────────────────────────────────

class MysqlFfiConnection {
  final Pointer<MYSQL> _handle;
  final _Bindings _b;

  MysqlFfiConnection._(this._handle, this._b);

  // ── Query execution ─────────────────────────────────────────────────────────

  FfiQueryResult execute(String sql, {String? database}) {
    if (database != null) {
      final dbPtr = database.toNativeUtf8();
      try {
        _b.selectDb(_handle, dbPtr.cast());
      } finally {
        malloc.free(dbPtr);
      }
    }

    final sqlPtr = sql.toNativeUtf8();
    final sqlLen = sqlPtr.length;
    try {
      if (_b.realQuery(_handle, sqlPtr.cast(), sqlLen) != 0) {
        return FfiQueryResult.error(
          _b.error(_handle).cast<Utf8>().toDartString(),
        );
      }
    } finally {
      malloc.free(sqlPtr);
    }

    final res = _b.storeResult(_handle);
    if (res.address == 0) {
      return FfiQueryResult.dml(_b.affectedRows(_handle));
    }

    try {
      final nFields = _b.numFields(res);
      final nRows = _b.numRows(res);

      // ── Column names ──────────────────────────────────────────────────────
      // mysql_fetch_fields returns Pointer<Void> pointing to an array of
      // MYSQL_FIELD structs.  Cast to Pointer<Uint8> for byte arithmetic,
      // then read the first pointer-sized member (char *name) of each struct.
      final fieldsBytes = _b.fetchFields(res).cast<Uint8>();
      final columns = List<String>.generate(nFields, (i) {
        final structStart = fieldsBytes + i * _kFieldStructSize;
        // Read the char* at byte offset 0 inside the struct.
        final namePtr = structStart.cast<Pointer<Char>>().value;
        return namePtr.cast<Utf8>().toDartString();
      });

      // ── Rows ──────────────────────────────────────────────────────────────
      final rows = <List<String?>>[];
      for (var r = 0; r < nRows; r++) {
        final rowPtr = _b.fetchRow(res);
        if (rowPtr.address == 0) break;
        final lengthsPtr = _b.fetchLengths(res);
        rows.add(
          List<String?>.generate(nFields, (c) {
            final cell = rowPtr[c];
            if (cell.address == 0) return null;
            return cell.cast<Utf8>().toDartString(length: lengthsPtr[c]);
          }),
        );
      }

      return FfiQueryResult.select(columns, rows);
    } finally {
      _b.freeResult(res);
    }
  }

  Duration ping() {
    final sw = Stopwatch()..start();
    final rc = _b.ping(_handle);
    sw.stop();
    if (rc != 0) {
      throw MysqlFfiException(_b.error(_handle).cast<Utf8>().toDartString());
    }
    return sw.elapsed;
  }

  void close() => _b.close(_handle);
}

// ── Result ────────────────────────────────────────────────────────────────────

class FfiQueryResult {
  final List<String> columns;
  final List<List<String?>> rows;
  final int? affectedRows;
  final String? errorMessage;

  const FfiQueryResult._({
    this.columns = const [],
    this.rows = const [],
    this.affectedRows,
    this.errorMessage,
  });

  factory FfiQueryResult.select(List<String> cols, List<List<String?>> rows) =>
      FfiQueryResult._(columns: cols, rows: rows);

  factory FfiQueryResult.dml(int affected) =>
      FfiQueryResult._(affectedRows: affected);

  factory FfiQueryResult.error(String msg) =>
      FfiQueryResult._(errorMessage: msg);

  bool get isError => errorMessage != null;
  bool get hasData => columns.isNotEmpty;
}

// ── Driver / factory ──────────────────────────────────────────────────────────

class MysqlFfiDriver {
  const MysqlFfiDriver();

  MysqlFfiConnection connect({
    required String host,
    required int port,
    required String user,
    required String password,
    String? database,
    int connectTimeoutSecs = 30,
  }) {
    final lib = _lib();
    final b = _Bindings.from(lib);

    final handle = b.init(nullptr);
    if (handle.address == 0) {
      throw const MysqlFfiException('mysql_init() returned NULL');
    }

    // Connect timeout
    final timeoutPtr = malloc<Uint32>()..value = connectTimeoutSecs;
    try {
      b.options(handle, mysqlOptConnectTimeout, timeoutPtr.cast());
    } finally {
      malloc.free(timeoutPtr);
    }

    // Default charset
    final charsetPtr = 'utf8mb4'.toNativeUtf8();
    try {
      b.options(handle, mysqlSetCharsetName, charsetPtr.cast());
    } finally {
      malloc.free(charsetPtr);
    }

    final hostPtr = host.toNativeUtf8();
    final userPtr = user.toNativeUtf8();
    final passPtr = password.toNativeUtf8();
    final dbPtr = database?.toNativeUtf8();

    try {
      final result = b.realConnect(
        handle,
        hostPtr.cast(),
        userPtr.cast(),
        passPtr.cast(),
        dbPtr?.cast() ?? nullptr,
        port,
        nullptr,
        clientMultiStatements | clientMultiResults,
      );

      if (result.address == 0) {
        throw MysqlFfiException(b.error(handle).cast<Utf8>().toDartString());
      }
    } finally {
      malloc.free(hostPtr);
      malloc.free(userPtr);
      malloc.free(passPtr);
      if (dbPtr != null) malloc.free(dbPtr);
    }

    return MysqlFfiConnection._(handle, b);
  }
}
