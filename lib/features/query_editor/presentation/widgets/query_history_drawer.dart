import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:go_router/go_router.dart';

import '../../domain/entities/query_history_entry.dart';
import '../providers/query_editor_providers.dart';

class QueryHistoryDrawer extends ConsumerWidget {
  final String connectionId;
  final String tabId;
  final void Function(String sql) onSelectQuery;

  const QueryHistoryDrawer({
    super.key,
    required this.connectionId,
    required this.tabId,
    required this.onSelectQuery,
  });

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final ds = ref.watch(queryHistoryDatasourceProvider);
    final cs = Theme.of(context).colorScheme;

    return Drawer(
      child: Column(
        children: [
          // ── Header ──────────────────────────────────────────────────────
          Container(
            padding: const EdgeInsets.fromLTRB(16, 12, 8, 12),
            color: cs.surfaceContainerHighest,
            width: double.infinity,
            child: Row(
              children: [
                const Expanded(
                  child: Text(
                    'Query History',
                    style: TextStyle(fontWeight: FontWeight.w600),
                  ),
                ),
                Tooltip(
                  message: 'Open full history browser',
                  child: TextButton.icon(
                    icon: const Icon(Icons.open_in_full, size: 14),
                    label: const Text('All', style: TextStyle(fontSize: 12)),
                    style: TextButton.styleFrom(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 8,
                        vertical: 4,
                      ),
                      minimumSize: Size.zero,
                      tapTargetSize: MaterialTapTargetSize.shrinkWrap,
                    ),
                    onPressed: () {
                      Navigator.of(context).pop(); // close drawer
                      context.push(
                        '/history/$connectionId?tabId=$tabId',
                      );
                    },
                  ),
                ),
              ],
            ),
          ),
          const Divider(height: 1),

          // ── List ────────────────────────────────────────────────────────
          Expanded(
            child: FutureBuilder<List<QueryHistoryEntry>>(
              future: ds.getRecent(connectionId: connectionId),
              builder: (ctx, snap) {
                if (snap.connectionState == ConnectionState.waiting) {
                  return const Center(child: CircularProgressIndicator());
                }
                final entries = snap.data ?? [];
                if (entries.isEmpty) {
                  return const Center(
                    child: Text(
                      'No history yet',
                      style: TextStyle(fontSize: 12),
                    ),
                  );
                }
                return ListView.separated(
                  itemCount: entries.length,
                  separatorBuilder: (_, _) => const Divider(height: 1),
                  itemBuilder: (ctx, i) {
                    final e = entries[i];
                    return ListTile(
                      dense: true,
                      leading: Icon(
                        e.hadError
                            ? Icons.error_outline
                            : Icons.check_circle_outline,
                        size: 16,
                        color: e.hadError
                            ? Colors.red.shade400
                            : Colors.green.shade400,
                      ),
                      title: Text(
                        e.sqlText.replaceAll('\n', ' '),
                        maxLines: 2,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 12,
                          fontFamily: 'monospace',
                        ),
                      ),
                      subtitle: Text(
                        '${e.durationMs}ms · ${_formatDate(e.executedAt)}',
                        style: const TextStyle(fontSize: 11),
                      ),
                      onTap: () {
                        onSelectQuery(e.sqlText);
                        Navigator.of(ctx).pop();
                      },
                    );
                  },
                );
              },
            ),
          ),
        ],
      ),
    );
  }

  String _formatDate(DateTime dt) =>
      '${dt.month}/${dt.day} ${dt.hour}:${dt.minute.toString().padLeft(2, '0')}';
}
