// ignore_for_file: camel_case_types, non_constant_identifier_names
import 'dart:ffi';

// ── Opaque pointers ──────────────────────────────────────────────────────────

final class MYSQL extends Opaque {}

final class MYSQL_RES extends Opaque {}

/// A single row — each element is `Pointer<Char>` or null for SQL NULL.
typedef MYSQL_ROW = Pointer<Pointer<Char>>;

// ── Native function typedefs ─────────────────────────────────────────────────

typedef mysql_init_native = Pointer<MYSQL> Function(Pointer<MYSQL>);
typedef mysql_init_dart = Pointer<MYSQL> Function(Pointer<MYSQL>);

typedef mysql_real_connect_native = Pointer<MYSQL> Function(
  Pointer<MYSQL> mysql,
  Pointer<Char> host,
  Pointer<Char> user,
  Pointer<Char> passwd,
  Pointer<Char> db,
  Uint32 port,
  Pointer<Char> unixSocket,
  Uint64 clientFlag,
);
typedef mysql_real_connect_dart = Pointer<MYSQL> Function(
  Pointer<MYSQL> mysql,
  Pointer<Char> host,
  Pointer<Char> user,
  Pointer<Char> passwd,
  Pointer<Char> db,
  int port,
  Pointer<Char> unixSocket,
  int clientFlag,
);

typedef mysql_close_native = Void Function(Pointer<MYSQL>);
typedef mysql_close_dart = void Function(Pointer<MYSQL>);

typedef mysql_real_query_native = Int32 Function(
  Pointer<MYSQL>,
  Pointer<Char>,
  Uint64,
);
typedef mysql_real_query_dart = int Function(
  Pointer<MYSQL>,
  Pointer<Char>,
  int,
);

typedef mysql_store_result_native = Pointer<MYSQL_RES> Function(
  Pointer<MYSQL>,
);
typedef mysql_store_result_dart = Pointer<MYSQL_RES> Function(Pointer<MYSQL>);

typedef mysql_free_result_native = Void Function(Pointer<MYSQL_RES>);
typedef mysql_free_result_dart = void Function(Pointer<MYSQL_RES>);

typedef mysql_num_fields_native = Uint32 Function(Pointer<MYSQL_RES>);
typedef mysql_num_fields_dart = int Function(Pointer<MYSQL_RES>);

typedef mysql_num_rows_native = Uint64 Function(Pointer<MYSQL_RES>);
typedef mysql_num_rows_dart = int Function(Pointer<MYSQL_RES>);

typedef mysql_fetch_row_native = MYSQL_ROW Function(Pointer<MYSQL_RES>);
typedef mysql_fetch_row_dart = MYSQL_ROW Function(Pointer<MYSQL_RES>);

typedef mysql_fetch_lengths_native = Pointer<Uint64> Function(
  Pointer<MYSQL_RES>,
);
typedef mysql_fetch_lengths_dart = Pointer<Uint64> Function(
  Pointer<MYSQL_RES>,
);

/// Returns a pointer to an array of MYSQL_FIELD structs.
/// We only need the `name` char* at offset 0; skip the full struct definition.
typedef mysql_fetch_fields_native = Pointer<Void> Function(Pointer<MYSQL_RES>);
typedef mysql_fetch_fields_dart = Pointer<Void> Function(Pointer<MYSQL_RES>);

typedef mysql_errno_native = Uint32 Function(Pointer<MYSQL>);
typedef mysql_errno_dart = int Function(Pointer<MYSQL>);

typedef mysql_error_native = Pointer<Char> Function(Pointer<MYSQL>);
typedef mysql_error_dart = Pointer<Char> Function(Pointer<MYSQL>);

typedef mysql_affected_rows_native = Uint64 Function(Pointer<MYSQL>);
typedef mysql_affected_rows_dart = int Function(Pointer<MYSQL>);

typedef mysql_select_db_native = Int32 Function(
  Pointer<MYSQL>,
  Pointer<Char>,
);
typedef mysql_select_db_dart = int Function(Pointer<MYSQL>, Pointer<Char>);

typedef mysql_ping_native = Int32 Function(Pointer<MYSQL>);
typedef mysql_ping_dart = int Function(Pointer<MYSQL>);

typedef mysql_get_server_info_native = Pointer<Char> Function(Pointer<MYSQL>);
typedef mysql_get_server_info_dart = Pointer<Char> Function(Pointer<MYSQL>);

typedef mysql_options_native = Int32 Function(
  Pointer<MYSQL>,
  Int32 option,
  Pointer<Void> arg,
);
typedef mysql_options_dart = int Function(
  Pointer<MYSQL>,
  int option,
  Pointer<Void> arg,
);

// ── mysql_options() option codes ──────────────────────────────────────────────

const int mysqlOptConnectTimeout = 0;
const int mysqlOptCompress = 1;
const int mysqlOptNamedPipe = 2;
const int mysqlOptLocalInfile = 8;
const int mysqlSetCharsetName = 7;
const int mysqlOptSslKey = 25;
const int mysqlOptSslCert = 26;
const int mysqlOptSslCa = 27;

// ── mysql_real_connect() client flags ─────────────────────────────────────────

const int clientCompress = 32;
const int clientMultiStatements = 1 << 16;
const int clientMultiResults = 1 << 17;
