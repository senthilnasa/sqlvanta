// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'connection_providers.dart';

// **************************************************************************
// RiverpodGenerator
// **************************************************************************

// GENERATED CODE - DO NOT MODIFY BY HAND
// ignore_for_file: type=lint, type=warning

@ProviderFor(appDatabase)
final appDatabaseProvider = AppDatabaseProvider._();

final class AppDatabaseProvider
    extends $FunctionalProvider<AppDatabase, AppDatabase, AppDatabase>
    with $Provider<AppDatabase> {
  AppDatabaseProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'appDatabaseProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$appDatabaseHash();

  @$internal
  @override
  $ProviderElement<AppDatabase> $createElement($ProviderPointer pointer) =>
      $ProviderElement(pointer);

  @override
  AppDatabase create(Ref ref) {
    return appDatabase(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(AppDatabase value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<AppDatabase>(value),
    );
  }
}

String _$appDatabaseHash() => r'd45cc0b6c7795466b6a12d864805fefa097f39cd';

@ProviderFor(secureStorage)
final secureStorageProvider = SecureStorageProvider._();

final class SecureStorageProvider
    extends
        $FunctionalProvider<
          FlutterSecureStorage,
          FlutterSecureStorage,
          FlutterSecureStorage
        >
    with $Provider<FlutterSecureStorage> {
  SecureStorageProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'secureStorageProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$secureStorageHash();

  @$internal
  @override
  $ProviderElement<FlutterSecureStorage> $createElement(
    $ProviderPointer pointer,
  ) => $ProviderElement(pointer);

  @override
  FlutterSecureStorage create(Ref ref) {
    return secureStorage(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(FlutterSecureStorage value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<FlutterSecureStorage>(value),
    );
  }
}

String _$secureStorageHash() => r'5f0f1e7075cbfc89c9f88bceffd63f21bf812b87';

@ProviderFor(connectionLocalDatasource)
final connectionLocalDatasourceProvider = ConnectionLocalDatasourceProvider._();

final class ConnectionLocalDatasourceProvider
    extends
        $FunctionalProvider<
          ConnectionLocalDatasource,
          ConnectionLocalDatasource,
          ConnectionLocalDatasource
        >
    with $Provider<ConnectionLocalDatasource> {
  ConnectionLocalDatasourceProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'connectionLocalDatasourceProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$connectionLocalDatasourceHash();

  @$internal
  @override
  $ProviderElement<ConnectionLocalDatasource> $createElement(
    $ProviderPointer pointer,
  ) => $ProviderElement(pointer);

  @override
  ConnectionLocalDatasource create(Ref ref) {
    return connectionLocalDatasource(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(ConnectionLocalDatasource value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<ConnectionLocalDatasource>(value),
    );
  }
}

String _$connectionLocalDatasourceHash() =>
    r'8c2b1d3892211a588d0f2a9fa8593eb33f4320f3';

@ProviderFor(connectionSecureStorage)
final connectionSecureStorageProvider = ConnectionSecureStorageProvider._();

final class ConnectionSecureStorageProvider
    extends
        $FunctionalProvider<
          ConnectionSecureStorage,
          ConnectionSecureStorage,
          ConnectionSecureStorage
        >
    with $Provider<ConnectionSecureStorage> {
  ConnectionSecureStorageProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'connectionSecureStorageProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$connectionSecureStorageHash();

  @$internal
  @override
  $ProviderElement<ConnectionSecureStorage> $createElement(
    $ProviderPointer pointer,
  ) => $ProviderElement(pointer);

  @override
  ConnectionSecureStorage create(Ref ref) {
    return connectionSecureStorage(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(ConnectionSecureStorage value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<ConnectionSecureStorage>(value),
    );
  }
}

String _$connectionSecureStorageHash() =>
    r'4aee142ca84860a80b467df1b1b9d83d8cb72869';

@ProviderFor(mysqlClientFactory)
final mysqlClientFactoryProvider = MysqlClientFactoryProvider._();

final class MysqlClientFactoryProvider
    extends
        $FunctionalProvider<
          MysqlClientFactory,
          MysqlClientFactory,
          MysqlClientFactory
        >
    with $Provider<MysqlClientFactory> {
  MysqlClientFactoryProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'mysqlClientFactoryProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$mysqlClientFactoryHash();

  @$internal
  @override
  $ProviderElement<MysqlClientFactory> $createElement(
    $ProviderPointer pointer,
  ) => $ProviderElement(pointer);

  @override
  MysqlClientFactory create(Ref ref) {
    return mysqlClientFactory(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(MysqlClientFactory value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<MysqlClientFactory>(value),
    );
  }
}

String _$mysqlClientFactoryHash() =>
    r'836cb58a9c87a914551db672e445b74f80a02e6d';

@ProviderFor(mysqlConnectionTester)
final mysqlConnectionTesterProvider = MysqlConnectionTesterProvider._();

final class MysqlConnectionTesterProvider
    extends
        $FunctionalProvider<
          MysqlConnectionTester,
          MysqlConnectionTester,
          MysqlConnectionTester
        >
    with $Provider<MysqlConnectionTester> {
  MysqlConnectionTesterProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'mysqlConnectionTesterProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$mysqlConnectionTesterHash();

  @$internal
  @override
  $ProviderElement<MysqlConnectionTester> $createElement(
    $ProviderPointer pointer,
  ) => $ProviderElement(pointer);

  @override
  MysqlConnectionTester create(Ref ref) {
    return mysqlConnectionTester(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(MysqlConnectionTester value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<MysqlConnectionTester>(value),
    );
  }
}

String _$mysqlConnectionTesterHash() =>
    r'b4e109a8d1de40f5bec8d6ccfa53681ebfe08fef';

@ProviderFor(connectionRepository)
final connectionRepositoryProvider = ConnectionRepositoryProvider._();

final class ConnectionRepositoryProvider
    extends
        $FunctionalProvider<
          ConnectionRepository,
          ConnectionRepository,
          ConnectionRepository
        >
    with $Provider<ConnectionRepository> {
  ConnectionRepositoryProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'connectionRepositoryProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$connectionRepositoryHash();

  @$internal
  @override
  $ProviderElement<ConnectionRepository> $createElement(
    $ProviderPointer pointer,
  ) => $ProviderElement(pointer);

  @override
  ConnectionRepository create(Ref ref) {
    return connectionRepository(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(ConnectionRepository value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<ConnectionRepository>(value),
    );
  }
}

String _$connectionRepositoryHash() =>
    r'6b146142468149a7bcdeb6e52df58279bcb37d39';

@ProviderFor(getAllConnections)
final getAllConnectionsProvider = GetAllConnectionsProvider._();

final class GetAllConnectionsProvider
    extends
        $FunctionalProvider<
          GetAllConnections,
          GetAllConnections,
          GetAllConnections
        >
    with $Provider<GetAllConnections> {
  GetAllConnectionsProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'getAllConnectionsProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$getAllConnectionsHash();

  @$internal
  @override
  $ProviderElement<GetAllConnections> $createElement(
    $ProviderPointer pointer,
  ) => $ProviderElement(pointer);

  @override
  GetAllConnections create(Ref ref) {
    return getAllConnections(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(GetAllConnections value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<GetAllConnections>(value),
    );
  }
}

String _$getAllConnectionsHash() => r'80326d48dff724dc9bcf0fd03ff2b7391bcfcae2';

@ProviderFor(saveConnection)
final saveConnectionProvider = SaveConnectionProvider._();

final class SaveConnectionProvider
    extends $FunctionalProvider<SaveConnection, SaveConnection, SaveConnection>
    with $Provider<SaveConnection> {
  SaveConnectionProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'saveConnectionProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$saveConnectionHash();

  @$internal
  @override
  $ProviderElement<SaveConnection> $createElement($ProviderPointer pointer) =>
      $ProviderElement(pointer);

  @override
  SaveConnection create(Ref ref) {
    return saveConnection(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(SaveConnection value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<SaveConnection>(value),
    );
  }
}

String _$saveConnectionHash() => r'e6063dcd068f85c4819db256f7607119b60d625e';

@ProviderFor(deleteConnection)
final deleteConnectionProvider = DeleteConnectionProvider._();

final class DeleteConnectionProvider
    extends
        $FunctionalProvider<
          DeleteConnection,
          DeleteConnection,
          DeleteConnection
        >
    with $Provider<DeleteConnection> {
  DeleteConnectionProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'deleteConnectionProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$deleteConnectionHash();

  @$internal
  @override
  $ProviderElement<DeleteConnection> $createElement($ProviderPointer pointer) =>
      $ProviderElement(pointer);

  @override
  DeleteConnection create(Ref ref) {
    return deleteConnection(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(DeleteConnection value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<DeleteConnection>(value),
    );
  }
}

String _$deleteConnectionHash() => r'2054eca8acde98f8e0caf816103ce0ec811cb605';

@ProviderFor(testConnection)
final testConnectionProvider = TestConnectionProvider._();

final class TestConnectionProvider
    extends $FunctionalProvider<TestConnection, TestConnection, TestConnection>
    with $Provider<TestConnection> {
  TestConnectionProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'testConnectionProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$testConnectionHash();

  @$internal
  @override
  $ProviderElement<TestConnection> $createElement($ProviderPointer pointer) =>
      $ProviderElement(pointer);

  @override
  TestConnection create(Ref ref) {
    return testConnection(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(TestConnection value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<TestConnection>(value),
    );
  }
}

String _$testConnectionHash() => r'38115e84c2125ee542c20605c71426e9a195e11a';

@ProviderFor(ConnectionList)
final connectionListProvider = ConnectionListProvider._();

final class ConnectionListProvider
    extends $AsyncNotifierProvider<ConnectionList, List<ConnectionEntity>> {
  ConnectionListProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'connectionListProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$connectionListHash();

  @$internal
  @override
  ConnectionList create() => ConnectionList();
}

String _$connectionListHash() => r'5e2c147a0957d4cd360f4db7815c3a581b1135d4';

abstract class _$ConnectionList extends $AsyncNotifier<List<ConnectionEntity>> {
  FutureOr<List<ConnectionEntity>> build();
  @$mustCallSuper
  @override
  void runBuild() {
    final ref =
        this.ref
            as $Ref<AsyncValue<List<ConnectionEntity>>, List<ConnectionEntity>>;
    final element =
        ref.element
            as $ClassProviderElement<
              AnyNotifier<
                AsyncValue<List<ConnectionEntity>>,
                List<ConnectionEntity>
              >,
              AsyncValue<List<ConnectionEntity>>,
              Object?,
              Object?
            >;
    element.handleCreate(ref, build);
  }
}

@ProviderFor(SelectedConnectionId)
final selectedConnectionIdProvider = SelectedConnectionIdProvider._();

final class SelectedConnectionIdProvider
    extends $NotifierProvider<SelectedConnectionId, String?> {
  SelectedConnectionIdProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'selectedConnectionIdProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$selectedConnectionIdHash();

  @$internal
  @override
  SelectedConnectionId create() => SelectedConnectionId();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(String? value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<String?>(value),
    );
  }
}

String _$selectedConnectionIdHash() =>
    r'1bff0e0c02df17f4d1c9b4c3905b822baa2daca6';

abstract class _$SelectedConnectionId extends $Notifier<String?> {
  String? build();
  @$mustCallSuper
  @override
  void runBuild() {
    final ref = this.ref as $Ref<String?, String?>;
    final element =
        ref.element
            as $ClassProviderElement<
              AnyNotifier<String?, String?>,
              String?,
              Object?,
              Object?
            >;
    element.handleCreate(ref, build);
  }
}
