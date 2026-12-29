// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'preferences_provider.dart';

// **************************************************************************
// RiverpodGenerator
// **************************************************************************

// GENERATED CODE - DO NOT MODIFY BY HAND
// ignore_for_file: type=lint, type=warning

@ProviderFor(preferencesDao)
final preferencesDaoProvider = PreferencesDaoProvider._();

final class PreferencesDaoProvider
    extends $FunctionalProvider<PreferencesDao, PreferencesDao, PreferencesDao>
    with $Provider<PreferencesDao> {
  PreferencesDaoProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'preferencesDaoProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$preferencesDaoHash();

  @$internal
  @override
  $ProviderElement<PreferencesDao> $createElement($ProviderPointer pointer) =>
      $ProviderElement(pointer);

  @override
  PreferencesDao create(Ref ref) {
    return preferencesDao(ref);
  }

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(PreferencesDao value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<PreferencesDao>(value),
    );
  }
}

String _$preferencesDaoHash() => r'de813eab0187a0799c7afde670abe223b014c3a4';

@ProviderFor(Preferences)
final preferencesProvider = PreferencesProvider._();

final class PreferencesProvider
    extends $AsyncNotifierProvider<Preferences, AppPreferences> {
  PreferencesProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'preferencesProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$preferencesHash();

  @$internal
  @override
  Preferences create() => Preferences();
}

String _$preferencesHash() => r'2c1aa84db816efa06cfac34846133166f36ca7ac';

abstract class _$Preferences extends $AsyncNotifier<AppPreferences> {
  FutureOr<AppPreferences> build();
  @$mustCallSuper
  @override
  void runBuild() {
    final ref = this.ref as $Ref<AsyncValue<AppPreferences>, AppPreferences>;
    final element =
        ref.element
            as $ClassProviderElement<
              AnyNotifier<AsyncValue<AppPreferences>, AppPreferences>,
              AsyncValue<AppPreferences>,
              Object?,
              Object?
            >;
    element.handleCreate(ref, build);
  }
}
