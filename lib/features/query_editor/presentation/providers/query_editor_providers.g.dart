// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'query_editor_providers.dart';

// **************************************************************************
// RiverpodGenerator
// **************************************************************************

// GENERATED CODE - DO NOT MODIFY BY HAND
// ignore_for_file: type=lint, type=warning
/// Whether libmysqlclient is available on this machine.

@ProviderFor(ffiAvailable)
final ffiAvailableProvider = FfiAvailableProvider._();

/// Whether libmysqlclient is available on this machine.

final class FfiAvailableProvider extends $FunctionalProvider<bool, bool, bool>
    with $Provider<bool> {
  /// Whether libmysqlclient is available on this machine.
  FfiAvailableProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'ffiAvailableProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$ffiAvailableHash();

  @$internal
  @override
  $ProviderElement<bool> $createElement($ProviderPointer pointer) =>
      $ProviderElement(pointer);

  @override
  bool create(Ref ref) {
    return ffiAvailable(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(bool value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<bool>(value),
    );
  }
}

String _$ffiAvailableHash() => r'9f7430898e5b9a691e468ea36d618d97914e176f';

@ProviderFor(queryExecutor)
final queryExecutorProvider = QueryExecutorProvider._();

final class QueryExecutorProvider
    extends
        $FunctionalProvider<
          MysqlQueryExecutor,
          MysqlQueryExecutor,
          MysqlQueryExecutor
        >
    with $Provider<MysqlQueryExecutor> {
  QueryExecutorProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'queryExecutorProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$queryExecutorHash();

  @$internal
  @override
  $ProviderElement<MysqlQueryExecutor> $createElement(
    $ProviderPointer pointer,
  ) => $ProviderElement(pointer);

  @override
  MysqlQueryExecutor create(Ref ref) {
    return queryExecutor(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(MysqlQueryExecutor value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<MysqlQueryExecutor>(value),
    );
  }
}

String _$queryExecutorHash() => r'5d3234a622ab175c0f350836fd71f7176f66124c';

@ProviderFor(queryHistoryDatasource)
final queryHistoryDatasourceProvider = QueryHistoryDatasourceProvider._();

final class QueryHistoryDatasourceProvider
    extends
        $FunctionalProvider<
          QueryHistoryDatasource,
          QueryHistoryDatasource,
          QueryHistoryDatasource
        >
    with $Provider<QueryHistoryDatasource> {
  QueryHistoryDatasourceProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'queryHistoryDatasourceProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$queryHistoryDatasourceHash();

  @$internal
  @override
  $ProviderElement<QueryHistoryDatasource> $createElement(
    $ProviderPointer pointer,
  ) => $ProviderElement(pointer);

  @override
  QueryHistoryDatasource create(Ref ref) {
    return queryHistoryDatasource(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(QueryHistoryDatasource value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<QueryHistoryDatasource>(value),
    );
  }
}

String _$queryHistoryDatasourceHash() =>
    r'c2d7854a8596c28417469f18440f48fe6868ead6';

@ProviderFor(EditorContent)
final editorContentProvider = EditorContentFamily._();

final class EditorContentProvider
    extends $NotifierProvider<EditorContent, String> {
  EditorContentProvider._({
    required EditorContentFamily super.from,
    required String super.argument,
  }) : super(
         retry: null,
         name: r'editorContentProvider',
         isAutoDispose: true,
         dependencies: null,
         $allTransitiveDependencies: null,
       );

  @override
  String debugGetCreateSourceHash() => _$editorContentHash();

  @override
  String toString() {
    return r'editorContentProvider'
        ''
        '($argument)';
  }

  @$internal
  @override
  EditorContent create() => EditorContent();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(String value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<String>(value),
    );
  }

  @override
  bool operator ==(Object other) {
    return other is EditorContentProvider && other.argument == argument;
  }

  @override
  int get hashCode {
    return argument.hashCode;
  }
}

String _$editorContentHash() => r'5380fb29e11e1a37e06cf078014876bc93e3f2b6';

final class EditorContentFamily extends $Family
    with $ClassFamilyOverride<EditorContent, String, String, String, String> {
  EditorContentFamily._()
    : super(
        retry: null,
        name: r'editorContentProvider',
        dependencies: null,
        $allTransitiveDependencies: null,
        isAutoDispose: true,
      );

  EditorContentProvider call(String tabId) =>
      EditorContentProvider._(argument: tabId, from: this);

  @override
  String toString() => r'editorContentProvider';
}

abstract class _$EditorContent extends $Notifier<String> {
  late final _$args = ref.$arg as String;
  String get tabId => _$args;

  String build(String tabId);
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
    element.handleCreate(ref, () => build(_$args));
  }
}

@ProviderFor(QueryExecution)
final queryExecutionProvider = QueryExecutionFamily._();

final class QueryExecutionProvider
    extends $NotifierProvider<QueryExecution, AsyncValue<QueryResult?>> {
  QueryExecutionProvider._({
    required QueryExecutionFamily super.from,
    required String super.argument,
  }) : super(
         retry: null,
         name: r'queryExecutionProvider',
         isAutoDispose: true,
         dependencies: null,
         $allTransitiveDependencies: null,
       );

  @override
  String debugGetCreateSourceHash() => _$queryExecutionHash();

  @override
  String toString() {
    return r'queryExecutionProvider'
        ''
        '($argument)';
  }

  @$internal
  @override
  QueryExecution create() => QueryExecution();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(AsyncValue<QueryResult?> value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<AsyncValue<QueryResult?>>(value),
    );
  }

  @override
  bool operator ==(Object other) {
    return other is QueryExecutionProvider && other.argument == argument;
  }

  @override
  int get hashCode {
    return argument.hashCode;
  }
}

String _$queryExecutionHash() => r'42880c6a2ea02826d4e68d975280e4702248217c';

final class QueryExecutionFamily extends $Family
    with
        $ClassFamilyOverride<
          QueryExecution,
          AsyncValue<QueryResult?>,
          AsyncValue<QueryResult?>,
          AsyncValue<QueryResult?>,
          String
        > {
  QueryExecutionFamily._()
    : super(
        retry: null,
        name: r'queryExecutionProvider',
        dependencies: null,
        $allTransitiveDependencies: null,
        isAutoDispose: true,
      );

  QueryExecutionProvider call(String tabId) =>
      QueryExecutionProvider._(argument: tabId, from: this);

  @override
  String toString() => r'queryExecutionProvider';
}

abstract class _$QueryExecution extends $Notifier<AsyncValue<QueryResult?>> {
  late final _$args = ref.$arg as String;
  String get tabId => _$args;

  AsyncValue<QueryResult?> build(String tabId);
  @$mustCallSuper
  @override
  void runBuild() {
    final ref =
        this.ref as $Ref<AsyncValue<QueryResult?>, AsyncValue<QueryResult?>>;
    final element =
        ref.element
            as $ClassProviderElement<
              AnyNotifier<AsyncValue<QueryResult?>, AsyncValue<QueryResult?>>,
              AsyncValue<QueryResult?>,
              Object?,
              Object?
            >;
    element.handleCreate(ref, () => build(_$args));
  }
}
