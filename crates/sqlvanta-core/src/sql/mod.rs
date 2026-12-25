//! SQL text utilities: identifier/literal quoting, statement splitting,
//! classification (read-only vs destructive) and formatting.

pub mod classify;
pub mod encoding;
pub mod format;
pub mod ident;
mod lex;
mod redact;
pub mod splitter;
pub mod text;
pub mod txn;

pub use classify::{classify, classify_for, Danger, StatementKind};
pub use format::format_sql;
pub use ident::{qualified, quote_ident, quote_literal, BACKSLASH_ESCAPES_ON};
pub use splitter::{comment_text, split_statements, Statement};
