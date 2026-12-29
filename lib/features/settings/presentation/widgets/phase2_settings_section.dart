import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../../../query_editor/presentation/providers/query_editor_providers.dart';
import '../../domain/entities/app_preferences.dart';
import '../providers/preferences_provider.dart';

/// Phase 2 settings section — embedded inside SettingsScreen.
///
/// Exposes:
///   • Monaco editor toggle (requires WebView2 on Windows)
///   • Native MySQL C API (FFI) toggle (requires libmysqlclient)
class Phase2SettingsSection extends ConsumerWidget {
  const Phase2SettingsSection({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final prefsAsync = ref.watch(preferencesProvider);

    return prefsAsync.when(
      loading: () => const SizedBox.shrink(),
      error: (_, _) => const SizedBox.shrink(),
      data: (prefs) => Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          // ── Monaco Editor ──────────────────────────────────────────────
          _Phase2Tile(
            icon: Icons.code,
            title: 'Monaco Editor (Phase 2)',
            subtitle:
                'Use the VS Code Monaco editor via WebView. '
                'Requires WebView2 Runtime on Windows.',
            value: prefs.useMonacoEditor,
            onChanged: (v) => ref
                .read(preferencesProvider.notifier)
                .save(prefs.copyWith(useMonacoEditor: v)),
          ),

          const SizedBox(height: 4),

          // ── Native MySQL C API ─────────────────────────────────────────
          _NativeMysqlTile(prefs: prefs),
        ],
      ),
    );
  }
}

// ── Native MySQL tile with availability indicator ─────────────────────────────

class _NativeMysqlTile extends ConsumerWidget {
  final AppPreferences prefs;
  const _NativeMysqlTile({required this.prefs});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final cs = Theme.of(context).colorScheme;
    final available = ref.watch(ffiAvailableProvider);

    return _Phase2Tile(
      icon: Icons.memory_outlined,
      title: 'Native MySQL C API (Phase 2)',
      subtitle: available
          ? 'libmysqlclient detected. Faster execution for large result sets.'
          : 'libmysqlclient not found on this machine. '
              'Install MySQL or MySQL Connector/C to enable.',
      subtitleColor: available ? null : cs.onSurfaceVariant.withAlpha(150),
      value: prefs.useFfiDriver && available,
      enabled: available,
      onChanged: available
          ? (v) => ref
              .read(preferencesProvider.notifier)
              .save(prefs.copyWith(useFfiDriver: v))
          : null,
      trailing: available
          ? Chip(
              label: const Text('Available'),
              labelStyle: TextStyle(fontSize: 10, color: Colors.green.shade700),
              backgroundColor: Colors.green.shade50,
              side: BorderSide(color: Colors.green.shade300),
              padding: EdgeInsets.zero,
              visualDensity: VisualDensity.compact,
            )
          : Chip(
              label: const Text('Not found'),
              labelStyle: TextStyle(
                fontSize: 10,
                color: cs.onSurfaceVariant,
              ),
              backgroundColor: cs.surfaceContainerHighest,
              side: BorderSide(color: cs.outlineVariant),
              padding: EdgeInsets.zero,
              visualDensity: VisualDensity.compact,
            ),
    );
  }
}

// ── Reusable toggle tile ──────────────────────────────────────────────────────

class _Phase2Tile extends StatelessWidget {
  final IconData icon;
  final String title;
  final String subtitle;
  final Color? subtitleColor;
  final bool value;
  final bool enabled;
  final ValueChanged<bool>? onChanged;
  final Widget? trailing;

  const _Phase2Tile({
    required this.icon,
    required this.title,
    required this.subtitle,
    required this.value,
    required this.onChanged,
    this.subtitleColor,
    this.enabled = true,
    this.trailing,
  });

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;

    return Container(
      decoration: BoxDecoration(
        color: cs.surfaceContainerLowest,
        borderRadius: BorderRadius.circular(8),
        border: Border.all(color: cs.outlineVariant),
      ),
      padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 10),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Icon(icon, size: 18, color: enabled ? cs.primary : cs.outlineVariant),
          const SizedBox(width: 12),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(
                  children: [
                    Expanded(
                      child: Text(
                        title,
                        style: TextStyle(
                          fontSize: 13,
                          fontWeight: FontWeight.w500,
                          color: enabled ? cs.onSurface : cs.onSurfaceVariant,
                        ),
                      ),
                    ),
                    if (trailing != null) ...[
                      const SizedBox(width: 8),
                      trailing!,
                    ],
                  ],
                ),
                const SizedBox(height: 3),
                Text(
                  subtitle,
                  style: TextStyle(
                    fontSize: 11,
                    color: subtitleColor ?? cs.onSurfaceVariant,
                  ),
                ),
              ],
            ),
          ),
          const SizedBox(width: 8),
          Switch(
            value: value,
            onChanged: enabled ? onChanged : null,
          ),
        ],
      ),
    );
  }
}
