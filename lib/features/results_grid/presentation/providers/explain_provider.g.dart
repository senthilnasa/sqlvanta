// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'explain_provider.dart';

// **************************************************************************
// RiverpodGenerator
// **************************************************************************

// GENERATED CODE - DO NOT MODIFY BY HAND
// ignore_for_file: type=lint, type=warning
/// Per-tab EXPLAIN execution state.

@ProviderFor(ExplainExecution)
final explainExecutionProvider = ExplainExecutionFamily._();

/// Per-tab EXPLAIN execution state.
final class ExplainExecutionProvider
    extends $NotifierProvider<ExplainExecution, AsyncValue<QueryResult?>> {
  /// Per-tab EXPLAIN execution state.
  ExplainExecutionProvider._({
    required ExplainExecutionFamily super.from,
    required String super.argument,
  }) : super(
         retry: null,
         name: r'explainExecutionProvider',
         isAutoDispose: true,
         dependencies: null,
         $allTransitiveDependencies: null,
       );

  @override
  String debugGetCreateSourceHash() => _$explainExecutionHash();

  @override
  String toString() {
    return r'explainExecutionProvider'
        ''
        '($argument)';
  }

  @$internal
  @override
  ExplainExecution create() => ExplainExecution();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(AsyncValue<QueryResult?> value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<AsyncValue<QueryResult?>>(value),
    );
  }

  @override
  bool operator ==(Object other) {
    return other is ExplainExecutionProvider && other.argument == argument;
  }

  @override
  int get hashCode {
    return argument.hashCode;
  }
}

String _$explainExecutionHash() => r'4a28d0384bcf9b54879f3a56b5051d3ae5a3dcc2';

/// Per-tab EXPLAIN execution state.

final class ExplainExecutionFamily extends $Family
    with
        $ClassFamilyOverride<
          ExplainExecution,
          AsyncValue<QueryResult?>,
          AsyncValue<QueryResult?>,
          AsyncValue<QueryResult?>,
          String
        > {
  ExplainExecutionFamily._()
    : super(
        retry: null,
        name: r'explainExecutionProvider',
        dependencies: null,
        $allTransitiveDependencies: null,
        isAutoDispose: true,
      );

  /// Per-tab EXPLAIN execution state.

  ExplainExecutionProvider call(String tabId) =>
      ExplainExecutionProvider._(argument: tabId, from: this);

  @override
  String toString() => r'explainExecutionProvider';
}

/// Per-tab EXPLAIN execution state.

abstract class _$ExplainExecution extends $Notifier<AsyncValue<QueryResult?>> {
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
