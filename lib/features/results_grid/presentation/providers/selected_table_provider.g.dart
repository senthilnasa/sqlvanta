// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'selected_table_provider.dart';

// **************************************************************************
// RiverpodGenerator
// **************************************************************************

// GENERATED CODE - DO NOT MODIFY BY HAND
// ignore_for_file: type=lint, type=warning
/// Keyed by sessionId so each connection has independent state.

@ProviderFor(SelectedTable)
final selectedTableProvider = SelectedTableFamily._();

/// Keyed by sessionId so each connection has independent state.
final class SelectedTableProvider
    extends $NotifierProvider<SelectedTable, SelectedTableData?> {
  /// Keyed by sessionId so each connection has independent state.
  SelectedTableProvider._({
    required SelectedTableFamily super.from,
    required String super.argument,
  }) : super(
         retry: null,
         name: r'selectedTableProvider',
         isAutoDispose: true,
         dependencies: null,
         $allTransitiveDependencies: null,
       );

  @override
  String debugGetCreateSourceHash() => _$selectedTableHash();

  @override
  String toString() {
    return r'selectedTableProvider'
        ''
        '($argument)';
  }

  @$internal
  @override
  SelectedTable create() => SelectedTable();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(SelectedTableData? value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<SelectedTableData?>(value),
    );
  }

  @override
  bool operator ==(Object other) {
    return other is SelectedTableProvider && other.argument == argument;
  }

  @override
  int get hashCode {
    return argument.hashCode;
  }
}

String _$selectedTableHash() => r'4fc81cd05074505b1428b844a2f6cf7c97784127';

/// Keyed by sessionId so each connection has independent state.

final class SelectedTableFamily extends $Family
    with
        $ClassFamilyOverride<
          SelectedTable,
          SelectedTableData?,
          SelectedTableData?,
          SelectedTableData?,
          String
        > {
  SelectedTableFamily._()
    : super(
        retry: null,
        name: r'selectedTableProvider',
        dependencies: null,
        $allTransitiveDependencies: null,
        isAutoDispose: true,
      );

  /// Keyed by sessionId so each connection has independent state.

  SelectedTableProvider call(String sessionId) =>
      SelectedTableProvider._(argument: sessionId, from: this);

  @override
  String toString() => r'selectedTableProvider';
}

/// Keyed by sessionId so each connection has independent state.

abstract class _$SelectedTable extends $Notifier<SelectedTableData?> {
  late final _$args = ref.$arg as String;
  String get sessionId => _$args;

  SelectedTableData? build(String sessionId);
  @$mustCallSuper
  @override
  void runBuild() {
    final ref = this.ref as $Ref<SelectedTableData?, SelectedTableData?>;
    final element =
        ref.element
            as $ClassProviderElement<
              AnyNotifier<SelectedTableData?, SelectedTableData?>,
              SelectedTableData?,
              Object?,
              Object?
            >;
    element.handleCreate(ref, () => build(_$args));
  }
}
