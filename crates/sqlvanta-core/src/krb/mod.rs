//! The client side of a Kerberos (or Negotiate) exchange: SSPI on Windows,
//! the system's GSSAPI library elsewhere.

#[cfg(unix)]
mod gssapi;
#[cfg(windows)]
mod sspi;

#[cfg(unix)]
pub use gssapi::Context;
#[cfg(windows)]
pub use sspi::Context;

/// What one step of the exchange produced.
pub struct Step {
    /// To send to the server; may be empty at the end.
    pub token: Vec<u8>,
    /// Both sides are done: nothing more is expected.
    pub complete: bool,
}
