// GENERATED CODE - DO NOT MODIFY BY HAND

part of 'workspace_provider.dart';

// **************************************************************************
// RiverpodGenerator
// **************************************************************************

// GENERATED CODE - DO NOT MODIFY BY HAND
// ignore_for_file: type=lint, type=warning
/// Tracks which server tab is currently active in the IDE shell.

@ProviderFor(ActiveSessionId)
final activeSessionIdProvider = ActiveSessionIdProvider._();

/// Tracks which server tab is currently active in the IDE shell.
final class ActiveSessionIdProvider
    extends $NotifierProvider<ActiveSessionId, String?> {
  /// Tracks which server tab is currently active in the IDE shell.
  ActiveSessionIdProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'activeSessionIdProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$activeSessionIdHash();

  @$internal
  @override
  ActiveSessionId create() => ActiveSessionId();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(String? value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<String?>(value),
    );
  }
}

String _$activeSessionIdHash() => r'124eb060ae65b9f1650c76df48f96be89f66563a';

/// Tracks which server tab is currently active in the IDE shell.

abstract class _$ActiveSessionId extends $Notifier<String?> {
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

@ProviderFor(Workspace)
final workspaceProvider = WorkspaceProvider._();

final class WorkspaceProvider
    extends $NotifierProvider<Workspace, Map<String, WorkspaceSession>> {
  WorkspaceProvider._()
    : super(
        from: null,
        argument: null,
        retry: null,
        name: r'workspaceProvider',
        isAutoDispose: true,
        dependencies: null,
        $allTransitiveDependencies: null,
      );

  @override
  String debugGetCreateSourceHash() => _$workspaceHash();

  @$internal
  @override
  Workspace create() => Workspace();

  /// {@macro riverpod.override_with_value}
  Override overrideWithValue(Map<String, WorkspaceSession> value) {
    return $ProviderOverride(
      origin: this,
      providerOverride: $SyncValueProvider<Map<String, WorkspaceSession>>(
        value,
      ),
    );
  }
}

String _$workspaceHash() => r'6b411f62dfbb140c3425261d8b3ad697040b28b3';

abstract class _$Workspace extends $Notifier<Map<String, WorkspaceSession>> {
  Map<String, WorkspaceSession> build();
  @$mustCallSuper
  @override
  void runBuild() {
    final ref =
        this.ref
            as $Ref<
              Map<String, WorkspaceSession>,
              Map<String, WorkspaceSession>
            >;
    final element =
        ref.element
            as $ClassProviderElement<
              AnyNotifier<
                Map<String, WorkspaceSession>,
                Map<String, WorkspaceSession>
              >,
              Map<String, WorkspaceSession>,
              Object?,
              Object?
            >;
    element.handleCreate(ref, build);
  }
}
