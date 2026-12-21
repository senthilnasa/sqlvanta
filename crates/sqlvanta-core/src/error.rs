use thiserror::Error;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// All errors produced by the core crate.
///
/// Messages are written to be shown directly to the user. They never contain
/// passwords: connection URLs are never formatted into errors, only
/// `host:port`.
#[derive(Debug, Error)]
pub enum Error {
    /// The server rejected a statement. `code` is the MySQL error number,
    /// `state` the SQLSTATE.
    #[error("{message} (error {code}, SQLSTATE {state})")]
    Server {
        code: u16,
        state: String,
        message: String,
    },

    #[error("Cannot connect to {target}: {reason}")]
    Connect { target: String, reason: String },

    #[error("Connection to {0} timed out")]
    Timeout(String),

    #[error("The connection was lost: {0}")]
    ConnectionLost(String),

    #[error("Not connected")]
    NotConnected,

    #[error("{0}")]
    Invalid(String),

    #[error("Operation not supported by {server}: {what}")]
    Unsupported { server: String, what: String },

    #[error("Operation cancelled")]
    Cancelled,

    #[error("The vault is locked")]
    VaultLocked,

    #[error("Wrong master password")]
    WrongMasterPassword,

    #[error("Vault error: {0}")]
    Vault(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("CSV error: {0}")]
    Csv(#[from] csv::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("Driver error: {0}")]
    Driver(String),
}

impl Error {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Error::Invalid(msg.into())
    }

    /// True when the error means the underlying connection is unusable and a
    /// reconnect should be attempted.
    pub fn is_connection_lost(&self) -> bool {
        matches!(
            self,
            Error::ConnectionLost(_) | Error::NotConnected | Error::Timeout(_)
        ) || matches!(self, Error::Server { code, .. } if *code == 2006 || *code == 2013 || *code == 4031)
    }

    /// The MySQL error code, when this is a server error.
    pub fn server_code(&self) -> Option<u16> {
        match self {
            Error::Server { code, .. } => Some(*code),
            _ => None,
        }
    }
}

impl From<mysql_async::Error> for Error {
    fn from(e: mysql_async::Error) -> Self {
        use mysql_async::Error as E;
        match e {
            E::Server(s) => Error::Server {
                code: s.code,
                state: s.state,
                message: s.message,
            },
            E::Io(io) => Error::ConnectionLost(io.to_string()),
            E::Driver(d) => match d {
                mysql_async::DriverError::ConnectionClosed => {
                    Error::ConnectionLost("connection closed by server".into())
                }
                other => Error::Driver(other.to_string()),
            },
            E::Url(u) => Error::Config(u.to_string()),
            other => Error::Driver(other.to_string()),
        }
    }
}

impl From<toml::de::Error> for Error {
    fn from(e: toml::de::Error) -> Self {
        Error::Config(e.to_string())
    }
}

impl From<toml::ser::Error> for Error {
    fn from(e: toml::ser::Error) -> Self {
        Error::Config(e.to_string())
    }
}
