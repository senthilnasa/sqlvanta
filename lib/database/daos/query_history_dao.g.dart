// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'query_history_dao.dart';

// ignore_for_file: type=lint
mixin _$QueryHistoryDaoMixin on DatabaseAccessor<AppDatabase> {
  $ConnectionsTable get connections => attachedDatabase.connections;
  $QueryHistoryTable get queryHistory => attachedDatabase.queryHistory;
  QueryHistoryDaoManager get managers => QueryHistoryDaoManager(this);
}

class QueryHistoryDaoManager {
  final _$QueryHistoryDaoMixin _db;
  QueryHistoryDaoManager(this._db);
  $$ConnectionsTableTableManager get connections =>
      $$ConnectionsTableTableManager(_db.attachedDatabase, _db.connections);
  $$QueryHistoryTableTableManager get queryHistory =>
      $$QueryHistoryTableTableManager(_db.attachedDatabase, _db.queryHistory);
}
