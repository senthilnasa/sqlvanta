//! `sqlvanta-cli mcp`: a Model Context Protocol server, so that AI apps can use
//! the databases the person allows. [`access`] is the list of those, [`guard`]
//! checks what may be sent, [`tools`] does the work and [`server`] speaks the
//! protocol.

pub mod access;
pub mod activity;
pub mod connect;
pub mod guard;
mod nosql;
mod run;
pub mod server;
pub mod tools;
