import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../../../connections/presentation/providers/connection_providers.dart';
import '../../domain/entities/query_history_entry.dart';
import '../providers/query_editor_providers.dart';

/// Full-page query history browser.
///
/// Shows all saved queries for a connection with search, filter (errors /
/// favourites), delete, copy, and re-run capabilities.
class QueryHistoryScreen extends ConsumerStatefulWidget {
  /// The connection whose history to show.
  final String connectionId;

  /// If provided, tapping a query populates this tab's editor and navigates back.
  final String? targetTabId;

  const QueryHistoryScreen({
    super.key,
    required this.connectionId,
    this.targetTabId,
  });

  @override
  ConsumerState<QueryHistoryScreen> createState() => _QueryHistoryScreenState();
}

class _QueryHistoryScreenState extends ConsumerState<QueryHistoryScreen> {
  final _searchCtrl = TextEditingController();
  String _search = '';
  _Filter _filter = _Filter.all;
  bool _loading = true;
  List<QueryHistoryEntry> _all = [];
  List<QueryHistoryEntry> _visible = [];

  @override
  void initState() {
    super.initState();
    _load();
    _searchCtrl.addListener(() {
      setState(() {
        _search = _searchCtrl.text;
        _applyFilter();
      });
    });
  }

  @override
  void dispose() {
    _searchCtrl.dispose();
    super.dispose();
  }

  Future<void> _load() async {
    setState(() => _loading = true);
    final ds = ref.read(queryHistoryDatasourceProvider);
    final entries = await ds.getRecent(
      connectionId: widget.connectionId,
      limit: 500,
    );
    if (!mounted) return;
    setState(() {
      _all = entries;
      _loading = false;
      _applyFilter();
    });
  }

  void _applyFilter() {
    var list = _all;
    if (_filter == _Filter.errors) {
      list = list.where((e) => e.hadError).toList();
    } else if (_filter == _Filter.favourites) {
      list = list.where((e) => e.isFavorite).toList();
    }
    if (_search.isNotEmpty) {
      final q = _search.toLowerCase();
      list = list.where((e) => e.sqlText.toLowerCase().contains(q)).toList();
    }
    _visible = list;
  }

  Future<void> _toggleFavourite(QueryHistoryEntry entry) async {
    final dao = ref.read(appDatabaseProvider).queryHistoryDao;
    await dao.toggleFavorite(entry.id, isFavorite: !entry.isFavorite);
    await _load();
  }

  Future<void> _deleteEntry(QueryHistoryEntry entry) async {
    final dao = ref.read(appDatabaseProvider).queryHistoryDao;
    await dao.deleteEntry(entry.id);
    await _load();
  }

  Future<void> _clearAll() async {
    final ok = await showDialog<bool>(
      context: context,
      builder:
          (ctx) => AlertDialog(
            title: const Text('Clear history?'),
            content: const Text(
              'This will permanently delete all query history for this connection.',
            ),
            actions: [
              TextButton(
                onPressed: () => Navigator.pop(ctx, false),
                child: const Text('Cancel'),
              ),
              FilledButton(
                onPressed: () => Navigator.pop(ctx, true),
                child: const Text('Clear'),
              ),
            ],
          ),
    );
    if (ok != true || !mounted) return;
    final dao = ref.read(appDatabaseProvider).queryHistoryDao;
    await dao.deleteForConnection(widget.connectionId);
    await _load();
  }

  void _selectEntry(QueryHistoryEntry entry) {
    if (widget.targetTabId != null) {
      ref
          .read(editorContentProvider(widget.targetTabId!).notifier)
          .update(entry.sqlText);
      Navigator.of(context).pop();
    }
  }

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;

    return Scaffold(
      appBar: AppBar(
        title: const Text('Query History'),
        actions: [
          IconButton(
            icon: const Icon(Icons.delete_sweep_outlined),
            tooltip: 'Clear all history',
            onPressed: _clearAll,
          ),
          IconButton(
            icon: const Icon(Icons.refresh),
            tooltip: 'Refresh',
            onPressed: _load,
          ),
        ],
      ),
      body: Column(
        children: [
          // ── Search + filter bar ──────────────────────────────────────────
          Padding(
            padding: const EdgeInsets.fromLTRB(12, 8, 12, 4),
            child: Row(
              children: [
                Expanded(
                  child: TextField(
                    controller: _searchCtrl,
                    autofocus: true,
                    decoration: InputDecoration(
                      hintText: 'Search queries…',
                      prefixIcon: const Icon(Icons.search, size: 18),
                      suffixIcon:
                          _search.isNotEmpty
                              ? IconButton(
                                icon: const Icon(Icons.clear, size: 16),
                                onPressed: () {
                                  _searchCtrl.clear();
                                },
                              )
                              : null,
                      isDense: true,
                      border: const OutlineInputBorder(),
                      contentPadding: const EdgeInsets.symmetric(
                        vertical: 8,
                        horizontal: 10,
                      ),
                    ),
                  ),
                ),
                const SizedBox(width: 8),
                _FilterChip(
                  label: 'All',
                  selected: _filter == _Filter.all,
                  onTap: () => setState(() {
                    _filter = _Filter.all;
                    _applyFilter();
                  }),
                ),
                const SizedBox(width: 4),
                _FilterChip(
                  label: 'Errors',
                  selected: _filter == _Filter.errors,
                  color: cs.error,
                  onTap: () => setState(() {
                    _filter = _Filter.errors;
                    _applyFilter();
                  }),
                ),
                const SizedBox(width: 4),
                _FilterChip(
                  label: '★ Saved',
                  selected: _filter == _Filter.favourites,
                  color: Colors.amber.shade700,
                  onTap: () => setState(() {
                    _filter = _Filter.favourites;
                    _applyFilter();
                  }),
                ),
              ],
            ),
          ),

          // ── Count bar ────────────────────────────────────────────────────
          Padding(
            padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 2),
            child: Row(
              children: [
                Text(
                  '${_visible.length} quer${_visible.length == 1 ? 'y' : 'ies'}',
                  style: TextStyle(
                    fontSize: 11,
                    color: cs.onSurfaceVariant,
                  ),
                ),
              ],
            ),
          ),

          const Divider(height: 1),

          // ── List ─────────────────────────────────────────────────────────
          Expanded(
            child:
                _loading
                    ? const Center(child: CircularProgressIndicator())
                    : _visible.isEmpty
                    ? Center(
                      child: Text(
                        'No queries found',
                        style: TextStyle(
                          fontSize: 13,
                          color: cs.onSurfaceVariant,
                        ),
                      ),
                    )
                    : ListView.separated(
                      itemCount: _visible.length,
                      separatorBuilder: (_, _) => const Divider(height: 1),
                      itemBuilder: (ctx, i) =>
                          _HistoryTile(
                            entry: _visible[i],
                            onSelect:
                                widget.targetTabId != null
                                    ? () => _selectEntry(_visible[i])
                                    : null,
                            onToggleFavourite:
                                () => _toggleFavourite(_visible[i]),
                            onDelete: () => _deleteEntry(_visible[i]),
                          ),
                    ),
          ),
        ],
      ),
    );
  }
}

// ── Filter ────────────────────────────────────────────────────────────────────

enum _Filter { all, errors, favourites }

class _FilterChip extends StatelessWidget {
  final String label;
  final bool selected;
  final Color? color;
  final VoidCallback onTap;

  const _FilterChip({
    required this.label,
    required this.selected,
    required this.onTap,
    this.color,
  });

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;
    final fg = color ?? cs.primary;
    return InkWell(
      borderRadius: BorderRadius.circular(20),
      onTap: onTap,
      child: AnimatedContainer(
        duration: const Duration(milliseconds: 120),
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
        decoration: BoxDecoration(
          color: selected ? fg.withAlpha(30) : Colors.transparent,
          borderRadius: BorderRadius.circular(20),
          border: Border.all(
            color: selected ? fg : cs.outlineVariant,
            width: selected ? 1.5 : 1,
          ),
        ),
        child: Text(
          label,
          style: TextStyle(
            fontSize: 11,
            fontWeight: selected ? FontWeight.w600 : FontWeight.normal,
            color: selected ? fg : cs.onSurfaceVariant,
          ),
        ),
      ),
    );
  }
}

// ── Tile ──────────────────────────────────────────────────────────────────────

class _HistoryTile extends StatelessWidget {
  final QueryHistoryEntry entry;
  final VoidCallback? onSelect;
  final VoidCallback onToggleFavourite;
  final VoidCallback onDelete;

  const _HistoryTile({
    required this.entry,
    required this.onSelect,
    required this.onToggleFavourite,
    required this.onDelete,
  });

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;
    final isError = entry.hadError;

    return InkWell(
      onTap: onSelect,
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 8),
        child: Row(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            // Status icon
            Padding(
              padding: const EdgeInsets.only(top: 2, right: 10),
              child: Icon(
                isError ? Icons.error_outline : Icons.check_circle_outline,
                size: 16,
                color:
                    isError
                        ? cs.error
                        : Colors.green.shade500,
              ),
            ),

            // SQL + meta
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(
                    entry.sqlText.replaceAll('\n', ' ').trim(),
                    maxLines: 3,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(
                      fontFamily: 'monospace',
                      fontSize: 12,
                    ),
                  ),
                  const SizedBox(height: 3),
                  Row(
                    children: [
                      if (entry.databaseName != null) ...[
                        Icon(
                          Icons.storage_outlined,
                          size: 11,
                          color: cs.onSurfaceVariant,
                        ),
                        const SizedBox(width: 3),
                        Text(
                          entry.databaseName!,
                          style: TextStyle(
                            fontSize: 10,
                            color: cs.onSurfaceVariant,
                          ),
                        ),
                        const SizedBox(width: 8),
                      ],
                      Text(
                        '${entry.durationMs} ms',
                        style: TextStyle(
                          fontSize: 10,
                          color: cs.onSurfaceVariant,
                        ),
                      ),
                      const SizedBox(width: 8),
                      Text(
                        _formatDate(entry.executedAt),
                        style: TextStyle(
                          fontSize: 10,
                          color: cs.onSurfaceVariant,
                        ),
                      ),
                      if (isError && entry.errorMessage != null) ...[
                        const SizedBox(width: 8),
                        Expanded(
                          child: Text(
                            entry.errorMessage!,
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: TextStyle(fontSize: 10, color: cs.error),
                          ),
                        ),
                      ],
                    ],
                  ),
                ],
              ),
            ),

            // Actions
            Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                _ActionBtn(
                  icon:
                      entry.isFavorite
                          ? Icons.star
                          : Icons.star_border_outlined,
                  tooltip:
                      entry.isFavorite ? 'Remove from saved' : 'Save query',
                  color: entry.isFavorite ? Colors.amber.shade600 : null,
                  onTap: onToggleFavourite,
                ),
                _ActionBtn(
                  icon: Icons.copy_outlined,
                  tooltip: 'Copy SQL',
                  onTap: () {
                    Clipboard.setData(ClipboardData(text: entry.sqlText));
                  },
                ),
                _ActionBtn(
                  icon: Icons.delete_outline,
                  tooltip: 'Delete',
                  color: cs.error,
                  onTap: onDelete,
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }

  String _formatDate(DateTime dt) {
    final now = DateTime.now();
    final diff = now.difference(dt);
    if (diff.inMinutes < 1) return 'just now';
    if (diff.inMinutes < 60) return '${diff.inMinutes}m ago';
    if (diff.inHours < 24) return '${diff.inHours}h ago';
    if (diff.inDays < 7) return '${diff.inDays}d ago';
    return '${dt.month}/${dt.day}/${dt.year}';
  }
}

class _ActionBtn extends StatelessWidget {
  final IconData icon;
  final String tooltip;
  final Color? color;
  final VoidCallback onTap;

  const _ActionBtn({
    required this.icon,
    required this.tooltip,
    required this.onTap,
    this.color,
  });

  @override
  Widget build(BuildContext context) {
    final c = color ?? Theme.of(context).colorScheme.onSurfaceVariant;
    return Tooltip(
      message: tooltip,
      child: InkWell(
        borderRadius: BorderRadius.circular(4),
        onTap: onTap,
        child: Padding(
          padding: const EdgeInsets.all(6),
          child: Icon(icon, size: 16, color: c),
        ),
      ),
    );
  }
}
