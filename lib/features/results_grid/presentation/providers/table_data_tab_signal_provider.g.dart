// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'table_data_tab_signal_provider.dart';

// **************************************************************************
// RiverpodGenerator
// **************************************************************************

// GENERATED CODE - DO NOT MODIFY BY HAND
// ignore_for_file: type=lint, type=warning
/// Incremented each time the user double-clicks a table in the object browser.
/// ResultsPanel watches this and switches to the Table Data tab.
/// Keyed by sessionId.

@ProviderFor(TableDataTabSignal)
final tableDataTabSignalProvider = TableDataTabSignalFamily._();

/// Incremented each time the user double-clicks a table in the object browser.
/// ResultsPanel watches this and switches to the Table Data tab.
/// Keyed by sessionId.
final class TableDataTabSignalProvider
    extends $NotifierProvider<TableDataTabSignal, int> {
  /// Incremented each time the user double-clicks a table in the object browser.
  /// ResultsPanel watches this and switches to the Table Data tab.
  /// Keyed by sessionId.
  TableDataTabSignalProvider._({
    required TableDataTabSignalFamily super.from,
    required String super.argument,
  }) : super(
         retry: null,
         name: r'tableDataTabSignalProvider',
         isAutoDispose: true,
         dependencies: null,
         $allTransitiveDependencies: null,
       );

  @override
  String debugGetCreateSourceHash() => _$tableDataTabSignalHash();

  @override
  String toString() {
    return r'tableDataTabSignalProvider'
        ''
        '($argument)';
  }

  @$internal
  @override
  TableDataTabSignal create() => TableDataTabSignal();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(int value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<int>(value),
    );
  }

  @override
  bool operator ==(Object other) {
    return other is TableDataTabSignalProvider && other.argument == argument;
  }

  @override
  int get hashCode {
    return argument.hashCode;
  }
}

String _$tableDataTabSignalHash() =>
    r'c833e7827e3e8458b1ef23e6f2a100006ff844af';

/// Incremented each time the user double-clicks a table in the object browser.
/// ResultsPanel watches this and switches to the Table Data tab.
/// Keyed by sessionId.

final class TableDataTabSignalFamily extends $Family
    with $ClassFamilyOverride<TableDataTabSignal, int, int, int, String> {
  TableDataTabSignalFamily._()
    : super(
        retry: null,
        name: r'tableDataTabSignalProvider',
        dependencies: null,
        $allTransitiveDependencies: null,
        isAutoDispose: true,
      );

  /// Incremented each time the user double-clicks a table in the object browser.
  /// ResultsPanel watches this and switches to the Table Data tab.
  /// Keyed by sessionId.

  TableDataTabSignalProvider call(String sessionId) =>
      TableDataTabSignalProvider._(argument: sessionId, from: this);

  @override
  String toString() => r'tableDataTabSignalProvider';
}

/// Incremented each time the user double-clicks a table in the object browser.
/// ResultsPanel watches this and switches to the Table Data tab.
/// Keyed by sessionId.

abstract class _$TableDataTabSignal extends $Notifier<int> {
  late final _$args = ref.$arg as String;
  String get sessionId => _$args;

  int build(String sessionId);
  @$mustCallSuper
  @override
  void runBuild() {
    final ref = this.ref as $Ref<int, int>;
    final element =
        ref.element
            as $ClassProviderElement<
              AnyNotifier<int, int>,
              int,
              Object?,
              Object?
            >;
    element.handleCreate(ref, () => build(_$args));
  }
}
