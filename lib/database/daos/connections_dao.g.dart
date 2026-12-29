// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'connections_dao.dart';

// ignore_for_file: type=lint
mixin _$ConnectionsDaoMixin on DatabaseAccessor<AppDatabase> {
  $ConnectionsTable get connections => attachedDatabase.connections;
  ConnectionsDaoManager get managers => ConnectionsDaoManager(this);
}

class ConnectionsDaoManager {
  final _$ConnectionsDaoMixin _db;
  ConnectionsDaoManager(this._db);
  $$ConnectionsTableTableManager get connections =>
      $$ConnectionsTableTableManager(_db.attachedDatabase, _db.connections);
}
