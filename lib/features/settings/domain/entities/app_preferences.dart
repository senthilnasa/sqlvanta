class AppPreferences {
  final String themeMode; // 'system' | 'light' | 'dark'
  final double editorFontSize;
  final int editorTabSize;
  final bool editorWordWrap;
  final int resultMaxRows;
  final String nullDisplayText;
  final double sidebarWidth;

  // ── Phase 2 options ───────────────────────────────────────────────────────

  /// Use Monaco editor (WebView) instead of flutter_code_editor.
  final bool useMonacoEditor;

  /// Use native MySQL C API via dart:ffi instead of the pure-Dart mysql_client.
  /// Requires libmysql installed and detectable on the system.
  final bool useFfiDriver;

  // ── Window state ──────────────────────────────────────────────────────────

  final double? windowWidth;
  final double? windowHeight;
  final double? windowX;
  final double? windowY;

  const AppPreferences({
    this.themeMode = 'system',
    this.editorFontSize = 14,
    this.editorTabSize = 2,
    this.editorWordWrap = false,
    this.resultMaxRows = 1000,
    this.nullDisplayText = 'NULL',
    this.sidebarWidth = 260,
    this.useMonacoEditor = false,
    this.useFfiDriver = false,
    this.windowWidth,
    this.windowHeight,
    this.windowX,
    this.windowY,
  });

  AppPreferences copyWith({
    String? themeMode,
    double? editorFontSize,
    int? editorTabSize,
    bool? editorWordWrap,
    int? resultMaxRows,
    String? nullDisplayText,
    double? sidebarWidth,
    bool? useMonacoEditor,
    bool? useFfiDriver,
    double? windowWidth,
    double? windowHeight,
    double? windowX,
    double? windowY,
  }) {
    return AppPreferences(
      themeMode: themeMode ?? this.themeMode,
      editorFontSize: editorFontSize ?? this.editorFontSize,
      editorTabSize: editorTabSize ?? this.editorTabSize,
      editorWordWrap: editorWordWrap ?? this.editorWordWrap,
      resultMaxRows: resultMaxRows ?? this.resultMaxRows,
      nullDisplayText: nullDisplayText ?? this.nullDisplayText,
      sidebarWidth: sidebarWidth ?? this.sidebarWidth,
      useMonacoEditor: useMonacoEditor ?? this.useMonacoEditor,
      useFfiDriver: useFfiDriver ?? this.useFfiDriver,
      windowWidth: windowWidth ?? this.windowWidth,
      windowHeight: windowHeight ?? this.windowHeight,
      windowX: windowX ?? this.windowX,
      windowY: windowY ?? this.windowY,
    );
  }
}
