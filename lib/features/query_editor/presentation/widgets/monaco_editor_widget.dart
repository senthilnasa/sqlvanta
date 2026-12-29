import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:webview_flutter/webview_flutter.dart';

import '../providers/query_editor_providers.dart';
import '../../../settings/presentation/providers/preferences_provider.dart';

/// Monaco editor widget powered by WebView (Phase 2).
///
/// Mirrors the same content-provider interface as [CodeEditorWidget]:
/// - reads/writes [editorContentProvider(tabId)]
/// - fires [onExecute], [onExplain], [onFormat] via F9/F5/F12 keyboard commands
class MonacoEditorWidget extends ConsumerStatefulWidget {
  final String tabId;
  final String sessionId;
  final VoidCallback onExecute;
  final VoidCallback onExplain;
  final VoidCallback onFormat;
  final VoidCallback onOpenHistory;

  const MonacoEditorWidget({
    super.key,
    required this.tabId,
    required this.sessionId,
    required this.onExecute,
    required this.onExplain,
    required this.onFormat,
    required this.onOpenHistory,
  });

  @override
  ConsumerState<MonacoEditorWidget> createState() => _MonacoEditorWidgetState();
}

class _MonacoEditorWidgetState extends ConsumerState<MonacoEditorWidget> {
  late final WebViewController _wvc;
  bool _editorReady = false;

  // True while we push content from Riverpod → Monaco, to avoid echoing back.
  bool _selfUpdating = false;

  @override
  void initState() {
    super.initState();
    _wvc = WebViewController()
      ..setJavaScriptMode(JavaScriptMode.unrestricted)
      ..addJavaScriptChannel('MonacoChannel', onMessageReceived: _onMessage)
      ..setNavigationDelegate(
        NavigationDelegate(
          onPageFinished: (_) {
            // Push theme/options immediately once the page DOM is ready.
            // Monaco itself sends 'ready' after the AMD load completes.
            _pushPrefs();
          },
        ),
      )
      ..loadFlutterAsset('assets/monaco/index.html');
  }

  // ── JS → Flutter ────────────────────────────────────────────────────────────

  void _onMessage(JavaScriptMessage msg) {
    final Map<String, dynamic> data;
    try {
      data = json.decode(msg.message) as Map<String, dynamic>;
    } catch (_) {
      return;
    }

    switch (data['type'] as String?) {
      case 'ready':
        _editorReady = true;
        final sql = ref.read(editorContentProvider(widget.tabId));
        _pushContent(sql);
        _pushPrefs();

      case 'content':
        if (_selfUpdating) return;
        final value = (data['value'] as String?) ?? '';
        ref.read(editorContentProvider(widget.tabId).notifier).update(value);

      case 'execute':
        widget.onExecute();

      case 'explain':
        widget.onExplain();

      case 'format':
        widget.onFormat();

      case 'history':
        widget.onOpenHistory();
    }
  }

  // ── Flutter → JS ────────────────────────────────────────────────────────────

  void _pushContent(String sql) {
    if (!_editorReady) return;
    // JSON-encode to safely escape quotes, newlines, backslashes.
    final encoded = jsonEncode(sql);
    _selfUpdating = true;
    _wvc
        .runJavaScript('setContent($encoded)')
        .then((_) => _selfUpdating = false)
        .catchError((_) => _selfUpdating = false);
  }

  void _pushPrefs() {
    if (!_editorReady) return;
    final isDark = Theme.of(context).brightness == Brightness.dark;
    _wvc.runJavaScript("setTheme('${isDark ? 'dark' : 'light'}')");

    final prefs = ref.read(preferencesProvider).value;
    if (prefs != null) {
      _wvc.runJavaScript('setFontSize(${prefs.editorFontSize})');
      _wvc.runJavaScript('setWordWrap(${prefs.editorWordWrap})');
      _wvc.runJavaScript('setTabSize(${prefs.editorTabSize})');
    }
  }

  // ── Build ────────────────────────────────────────────────────────────────────

  @override
  Widget build(BuildContext context) {
    // Sync external writes (e.g. history drawer paste) → Monaco
    ref.listen(editorContentProvider(widget.tabId), (_, next) {
      if (!_selfUpdating) _pushContent(next);
    });

    // Sync font-size / word-wrap / theme changes from Settings
    ref.listen(preferencesProvider, (_, next) {
      next.whenData((_) => _pushPrefs());
    });

    return WebViewWidget(controller: _wvc);
  }
}
