//! SQL pretty printing.

use serde::{Deserialize, Serialize};
use sqlformat::{FormatOptions, Indent, QueryParams};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KeywordCase {
    #[default]
    Upper,
    Lower,
    Unchanged,
}

/// Preferences of the SQL formatter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FormatStyle {
    pub keyword_case: KeywordCase,
    /// Spaces per level.
    pub indent: u8,
    /// Indent with tabs instead.
    pub tabs: bool,
    /// One column, table or condition per line.
    pub stacked: bool,
    /// Line breaks between statements.
    pub lines_between: u8,
}

impl Default for FormatStyle {
    fn default() -> Self {
        Self { keyword_case: KeywordCase::Upper, indent: 2, tabs: false, stacked: true, lines_between: 2 }
    }
}

/// Format a script in the given style.
pub fn format_sql_with(sql: &str, s: &FormatStyle) -> String {
    let opts = FormatOptions {
        indent: if s.tabs { Indent::Tabs } else { Indent::Spaces(s.indent.clamp(1, 8)) },
        uppercase: match s.keyword_case {
            KeywordCase::Upper => Some(true),
            KeywordCase::Lower => Some(false),
            KeywordCase::Unchanged => None,
        },
        lines_between_queries: s.lines_between.clamp(1, 4),
        // Not stacked: keep lists on the line of their clause while they fit.
        max_inline_arguments: (!s.stacked).then_some(100),
        max_inline_top_level: (!s.stacked).then_some(100),
        max_inline_block: if s.stacked { 50 } else { 100 },
        ..Default::default()
    };
    sqlformat::format(sql, &QueryParams::None, &opts)
}

/// Format with the default style.
pub fn format_sql(sql: &str) -> String {
    format_sql_with(sql, &FormatStyle::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        let f = format_sql("select a,b from t where a=1");
        assert!(f.contains("SELECT"));
        assert!(f.contains("FROM"));
        assert!(f.contains('\n'));
    }

    #[test]
    fn styles() {
        let q = "select a,b from t where a=1";
        let lower = format_sql_with(q, &FormatStyle { keyword_case: KeywordCase::Lower, ..Default::default() });
        assert!(lower.starts_with("select"), "{lower}");
        let wide = format_sql_with(q, &FormatStyle { stacked: false, ..Default::default() });
        assert!(wide.contains("a, b"), "{wide}");
        assert!(wide.lines().count() < format_sql(q).lines().count(), "{wide}");
        let tabs = format_sql_with(q, &FormatStyle { tabs: true, ..Default::default() });
        assert!(tabs.contains('\t'), "{tabs}");
    }
}
