//! Schema and data comparison between two databases (possibly on two
//! different servers).
//!
//! * [`schema`]: structural diff of tables, views, routines, triggers and
//!   events plus a synchronisation script.
//! * [`data`]: row-level diff of one table by primary key plus
//!   `INSERT` / `UPDATE` / `DELETE` statements.

pub mod data;
pub mod schema;

pub use data::{compare_table, DataCompareOptions, DataDiff};
pub use schema::{compare_schemas, DiffItem, DiffStatus, SchemaCompareOptions, SchemaDiff};
