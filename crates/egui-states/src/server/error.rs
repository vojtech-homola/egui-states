//! Error type returned by the native server API.

use std::fmt;

use crate::file_transfer::TransferError;

use super::QueryError;

/// Result type returned by the native server API.
pub type Result<T> = std::result::Result<T, ServerError>;

#[derive(Clone, Debug, Eq, PartialEq)]
/// Error reported by the native state server.
///
/// It carries a human-readable message and implements [`std::error::Error`] for
/// use with ordinary Rust error propagation and reporting.
pub struct ServerError {
    message: String,
}

impl ServerError {
    /// Creates an error with a human-readable message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the error message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ServerError {}

impl From<String> for ServerError {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for ServerError {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

/// A failed transfer call ends a server callback like any other error.
impl From<TransferError> for ServerError {
    fn from(value: TransferError) -> Self {
        Self::new(value.to_string())
    }
}

/// A failed question ends a server callback like any other error.
impl From<QueryError> for ServerError {
    fn from(value: QueryError) -> Self {
        Self::new(value.to_string())
    }
}
