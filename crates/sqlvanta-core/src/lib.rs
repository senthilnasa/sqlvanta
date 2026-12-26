//! SQLvanta core: everything that talks to MySQL / MariaDB, plus the local
//! application state (connection profiles, encrypted credential vault, query
//! history and settings).
//!
//! The crate is UI-agnostic. Both the desktop application (`sqlvanta-app`)
//! and the command line tool (`sqlvanta-cli`) are thin layers over it.

pub mod assist;
pub mod auth;
pub mod backup;
pub mod chart;
pub mod cloud;
pub mod compare;
pub mod complete;
pub mod config;
pub mod copy;
pub mod dashboard;
pub mod datagen;
pub mod db;
pub mod engine;
pub mod error;
pub mod http_tunnel;
pub mod io;
pub mod jobs;
mod krb;
pub mod kv;
pub mod mail;
pub mod mcp;
pub mod mongo;
pub mod msix;
mod nosql_url;
pub mod profile;
pub mod schedule;
pub mod search;
pub mod shared;
pub mod snippets;
pub mod sql;
pub mod ssh_config;
pub mod store;
pub mod transfer;
pub mod tunnel;
pub mod update;
pub mod users;
pub mod vault;

pub use error::{Error, Result};

/// Choose the TLS implementation for the drivers that take the process-wide
/// default. The drivers bring two, and rustls panics rather than guess between
/// them. This one also knows the post-quantum key exchange.
pub(crate) fn init_tls() {
    // An error only says that it was chosen before.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}
