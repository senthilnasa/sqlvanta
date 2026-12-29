// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'results_provider.dart';

// **************************************************************************
// RiverpodGenerator
// **************************************************************************

// GENERATED CODE - DO NOT MODIFY BY HAND
// ignore_for_file: type=lint, type=warning
/// Watches the query execution state for a given tab and maps it to a
/// nullable [QueryResult]. Consumers show loading / error / data accordingly.

@ProviderFor(tabResults)
final tabResultsProvider = TabResultsFamily._();

/// Watches the query execution state for a given tab and maps it to a
/// nullable [QueryResult]. Consumers show loading / error / data accordingly.

final class TabResultsProvider
    extends
        $FunctionalProvider<
          AsyncValue<QueryResult?>,
          AsyncValue<QueryResult?>,
          AsyncValue<QueryResult?>
        >
    with $Provider<AsyncValue<QueryResult?>> {
  /// Watches the query execution state for a given tab and maps it to a
  /// nullable [QueryResult]. Consumers show loading / error / data accordingly.
  TabResultsProvider._({
    required TabResultsFamily super.from,
    required String super.argument,
  }) : super(
         retry: null,
         name: r'tabResultsProvider',
         isAutoDispose: true,
         dependencies: null,
         $allTransitiveDependencies: null,
       );

  @override
  String debugGetCreateSourceHash() => _$tabResultsHash();

  @override
  String toString() {
    return r'tabResultsProvider'
        ''
        '($argument)';
  }

  @$internal
  @override
  $ProviderElement<AsyncValue<QueryResult?>> $createElement(
    $ProviderPointer pointer,
  ) => $ProviderElement(pointer);

  @override
  AsyncValue<QueryResult?> create(Ref ref) {
    final argument = this.argument as String;
    return tabResults(ref, argument);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(AsyncValue<QueryResult?> value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<AsyncValue<QueryResult?>>(value),
    );
  }

  @override
  bool operator ==(Object other) {
    return other is TabResultsProvider && other.argument == argument;
  }

  @override
  int get hashCode {
    return argument.hashCode;
  }
}

String _$tabResultsHash() => r'5da01c6bd00ea9cc336db70c35ac708e3adb7b4c';

/// Watches the query execution state for a given tab and maps it to a
/// nullable [QueryResult]. Consumers show loading / error / data accordingly.

final class TabResultsFamily extends $Family
    with $FunctionalFamilyOverride<AsyncValue<QueryResult?>, String> {
  TabResultsFamily._()
    : super(
        retry: null,
        name: r'tabResultsProvider',
        dependencies: null,
        $allTransitiveDependencies: null,
        isAutoDispose: true,
      );

  /// Watches the query execution state for a given tab and maps it to a
  /// nullable [QueryResult]. Consumers show loading / error / data accordingly.

  TabResultsProvider call(String tabId) =>
      TabResultsProvider._(argument: tabId, from: this);

  @override
  String toString() => r'tabResultsProvider';
}
