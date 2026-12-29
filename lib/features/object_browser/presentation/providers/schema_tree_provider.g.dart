// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'schema_tree_provider.dart';

// **************************************************************************
// RiverpodGenerator
// **************************************************************************

// GENERATED CODE - DO NOT MODIFY BY HAND
// ignore_for_file: type=lint, type=warning

@ProviderFor(schemaFetcher)
final schemaFetcherProvider = SchemaFetcherProvider._();

final class SchemaFetcherProvider
    extends
        $FunctionalProvider<
          MysqlSchemaFetcher,
          MysqlSchemaFetcher,
          MysqlSchemaFetcher
        >
    with $Provider<MysqlSchemaFetcher> {
  SchemaFetcherProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'schemaFetcherProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$schemaFetcherHash();

  @$internal
  @override
  $ProviderElement<MysqlSchemaFetcher> $createElement(
    $ProviderPointer pointer,
  ) => $ProviderElement(pointer);

  @override
  MysqlSchemaFetcher create(Ref ref) {
    return schemaFetcher(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(MysqlSchemaFetcher value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<MysqlSchemaFetcher>(value),
    );
  }
}

String _$schemaFetcherHash() => r'91c61f0615ab8c61cfd08dcc76d3950d274136d8';

@ProviderFor(schemaDatabases)
final schemaDatabasesProvider = SchemaDatabasesFamily._();

final class SchemaDatabasesProvider
    extends
        $FunctionalProvider<
          AsyncValue<List<DatabaseNode>>,
          List<DatabaseNode>,
          FutureOr<List<DatabaseNode>>
        >
    with
        $FutureModifier<List<DatabaseNode>>,
        $FutureProvider<List<DatabaseNode>> {
  SchemaDatabasesProvider._({
    required SchemaDatabasesFamily super.from,
    required MySQLConnection super.argument,
  }) : super(
         retry: null,
         name: r'schemaDatabasesProvider',
         isAutoDispose: true,
         dependencies: null,
         $allTransitiveDependencies: null,
       );

  @override
  String debugGetCreateSourceHash() => _$schemaDatabasesHash();

  @override
  String toString() {
    return r'schemaDatabasesProvider'
        ''
        '($argument)';
  }

  @$internal
  @override
  $FutureProviderElement<List<DatabaseNode>> $createElement(
    $ProviderPointer pointer,
  ) => $FutureProviderElement(pointer);

  @override
  FutureOr<List<DatabaseNode>> create(Ref ref) {
    final argument = this.argument as MySQLConnection;
    return schemaDatabases(ref, argument);
  }

  @override
  bool operator ==(Object other) {
    return other is SchemaDatabasesProvider && other.argument == argument;
  }

  @override
  int get hashCode {
    return argument.hashCode;
  }
}

String _$schemaDatabasesHash() => r'f56760f812a8dda2e2d8c80fef3a9b4406a187a3';

final class SchemaDatabasesFamily extends $Family
    with
        $FunctionalFamilyOverride<
          FutureOr<List<DatabaseNode>>,
          MySQLConnection
        > {
  SchemaDatabasesFamily._()
    : super(
        retry: null,
        name: r'schemaDatabasesProvider',
        dependencies: null,
        $allTransitiveDependencies: null,
        isAutoDispose: true,
      );

  SchemaDatabasesProvider call(MySQLConnection conn) =>
      SchemaDatabasesProvider._(argument: conn, from: this);

  @override
  String toString() => r'schemaDatabasesProvider';
}

@ProviderFor(schemaTables)
final schemaTablesProvider = SchemaTablesFamily._();

final class SchemaTablesProvider
    extends
        $FunctionalProvider<
          AsyncValue<List<TableNode>>,
          List<TableNode>,
          FutureOr<List<TableNode>>
        >
    with $FutureModifier<List<TableNode>>, $FutureProvider<List<TableNode>> {
  SchemaTablesProvider._({
    required SchemaTablesFamily super.from,
    required (MySQLConnection, String) super.argument,
  }) : super(
         retry: null,
         name: r'schemaTablesProvider',
         isAutoDispose: true,
         dependencies: null,
         $allTransitiveDependencies: null,
       );

  @override
  String debugGetCreateSourceHash() => _$schemaTablesHash();

  @override
  String toString() {
    return r'schemaTablesProvider'
        ''
        '$argument';
  }

  @$internal
  @override
  $FutureProviderElement<List<TableNode>> $createElement(
    $ProviderPointer pointer,
  ) => $FutureProviderElement(pointer);

  @override
  FutureOr<List<TableNode>> create(Ref ref) {
    final argument = this.argument as (MySQLConnection, String);
    return schemaTables(ref, argument.$1, argument.$2);
  }

  @override
  bool operator ==(Object other) {
    return other is SchemaTablesProvider && other.argument == argument;
  }

  @override
  int get hashCode {
    return argument.hashCode;
  }
}

String _$schemaTablesHash() => r'134f620d9b3afb72ebb9b5cb5a4c12e4ccd45a0a';

final class SchemaTablesFamily extends $Family
    with
        $FunctionalFamilyOverride<
          FutureOr<List<TableNode>>,
          (MySQLConnection, String)
        > {
  SchemaTablesFamily._()
    : super(
        retry: null,
        name: r'schemaTablesProvider',
        dependencies: null,
        $allTransitiveDependencies: null,
        isAutoDispose: true,
      );

  SchemaTablesProvider call(MySQLConnection conn, String database) =>
      SchemaTablesProvider._(argument: (conn, database), from: this);

  @override
  String toString() => r'schemaTablesProvider';
}
