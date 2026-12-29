// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'schema_explorer_provider.dart';

// **************************************************************************
// RiverpodGenerator
// **************************************************************************

// GENERATED CODE - DO NOT MODIFY BY HAND
// ignore_for_file: type=lint, type=warning
/// Tracks which table is selected in the schema explorer.

@ProviderFor(SelectedSchemaTable)
final selectedSchemaTableProvider = SelectedSchemaTableProvider._();

/// Tracks which table is selected in the schema explorer.
final class SelectedSchemaTableProvider
    extends
        $NotifierProvider<
          SelectedSchemaTable,
          ({String database, String table})?
        > {
  /// Tracks which table is selected in the schema explorer.
  SelectedSchemaTableProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'selectedSchemaTableProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$selectedSchemaTableHash();

  @$internal
  @override
  SelectedSchemaTable create() => SelectedSchemaTable();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(({String database, String table})? value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<({String database, String table})?>(
        value,
      ),
    );
  }
}

String _$selectedSchemaTableHash() =>
    r'9b69ad080cfd89fa67df1968d3286feac22b495e';

/// Tracks which table is selected in the schema explorer.

abstract class _$SelectedSchemaTable
    extends $Notifier<({String database, String table})?> {
  ({String database, String table})? build();
  @$mustCallSuper
  @override
  void runBuild() {
    final ref =
        this.ref
            as $Ref<
              ({String database, String table})?,
              ({String database, String table})?
            >;
    final element =
        ref.element
            as $ClassProviderElement<
              AnyNotifier<
                ({String database, String table})?,
                ({String database, String table})?
              >,
              ({String database, String table})?,
              Object?,
              Object?
            >;
    element.handleCreate(ref, build);
  }
}

/// Tracks favorites (in-memory).

@ProviderFor(FavoriteTables)
final favoriteTablesProvider = FavoriteTablesProvider._();

/// Tracks favorites (in-memory).
final class FavoriteTablesProvider
    extends $NotifierProvider<FavoriteTables, Set<String>> {
  /// Tracks favorites (in-memory).
  FavoriteTablesProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'favoriteTablesProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$favoriteTablesHash();

  @$internal
  @override
  FavoriteTables create() => FavoriteTables();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(Set<String> value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<Set<String>>(value),
    );
  }
}

String _$favoriteTablesHash() => r'ce91b249aa1168a9cb5c9587d2c15d2fa315c53f';

/// Tracks favorites (in-memory).

abstract class _$FavoriteTables extends $Notifier<Set<String>> {
  Set<String> build();
  @$mustCallSuper
  @override
  void runBuild() {
    final ref = this.ref as $Ref<Set<String>, Set<String>>;
    final element =
        ref.element
            as $ClassProviderElement<
              AnyNotifier<Set<String>, Set<String>>,
              Set<String>,
              Object?,
              Object?
            >;
    element.handleCreate(ref, build);
  }
}

/// Tracks recently viewed tables (in-memory, last 20).

@ProviderFor(RecentTables)
final recentTablesProvider = RecentTablesProvider._();

/// Tracks recently viewed tables (in-memory, last 20).
final class RecentTablesProvider
    extends
        $NotifierProvider<
          RecentTables,
          List<({String database, String table})>
        > {
  /// Tracks recently viewed tables (in-memory, last 20).
  RecentTablesProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'recentTablesProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$recentTablesHash();

  @$internal
  @override
  RecentTables create() => RecentTables();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(List<({String database, String table})> value) {
    return $ProviderOverride(
      origin: this,
      providerOverride:
          $SyncValueProvider<List<({String database, String table})>>(value),
    );
  }
}

String _$recentTablesHash() => r'87d0565402472c969e42aea23c7a37dc5001b8b3';

/// Tracks recently viewed tables (in-memory, last 20).

abstract class _$RecentTables
    extends $Notifier<List<({String database, String table})>> {
  List<({String database, String table})> build();
  @$mustCallSuper
  @override
  void runBuild() {
    final ref =
        this.ref
            as $Ref<
              List<({String database, String table})>,
              List<({String database, String table})>
            >;
    final element =
        ref.element
            as $ClassProviderElement<
              AnyNotifier<
                List<({String database, String table})>,
                List<({String database, String table})>
              >,
              List<({String database, String table})>,
              Object?,
              Object?
            >;
    element.handleCreate(ref, build);
  }
}

/// Schema explorer search query.

@ProviderFor(SchemaSearchQuery)
final schemaSearchQueryProvider = SchemaSearchQueryProvider._();

/// Schema explorer search query.
final class SchemaSearchQueryProvider
    extends $NotifierProvider<SchemaSearchQuery, String> {
  /// Schema explorer search query.
  SchemaSearchQueryProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'schemaSearchQueryProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$schemaSearchQueryHash();

  @$internal
  @override
  SchemaSearchQuery create() => SchemaSearchQuery();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(String value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<String>(value),
    );
  }
}

String _$schemaSearchQueryHash() => r'a04733991dd6977523ed9f047e580546f3d619d6';

/// Schema explorer search query.

abstract class _$SchemaSearchQuery extends $Notifier<String> {
  String build();
  @$mustCallSuper
  @override
  void runBuild() {
    final ref = this.ref as $Ref<String, String>;
    final element =
        ref.element
            as $ClassProviderElement<
              AnyNotifier<String, String>,
              String,
              Object?,
              Object?
            >;
    element.handleCreate(ref, build);
  }
}
