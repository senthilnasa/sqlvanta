//! SQL pretty printing.

use sqlformat::{FormatOptions, Indent, QueryParams};

/// Format a script with upper-case keywords and two-space indentation.
pub fn format_sql(sql: &str) -> String {
    let opts = FormatOptions {
        indent: Indent::Spaces(2),
        uppercase: Some(true),
        lines_between_queries: 2,
        ..Default::default()
    };
    sqlformat::format(sql, &QueryParams::None, &opts)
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
}
