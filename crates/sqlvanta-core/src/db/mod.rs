//! MySQL / MariaDB implementation (the reference engine) and the
//! engine-independent data types shared by every driver.

pub mod admin;
pub mod data;
pub mod ddl;
pub mod edit;
pub mod maintenance;
pub mod meta;
pub mod ops;
pub mod optimize;
pub mod query;
pub mod rename;
pub mod scripts;
pub mod session;
pub mod users;
pub mod value;

pub use query::{CancelToken, ExecOptions, ResultSet, StatementOutcome};
pub use session::{Flavor, ServerInfo, Session, TestReport};
pub use value::{Cell, ColumnMeta};
