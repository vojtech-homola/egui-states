//! The role of a connection: what a client may do on it.

use serde::{Deserialize, Serialize};

/// The longest client description the server accepts, in bytes of UTF-8.
pub(crate) const MAX_DESCRIPTION: usize = 128;

/// What a client may do on its connection.
///
/// A client asks for a role when it connects, and the server grants one,
/// which can differ from the one asked for. A connection keeps its role for
/// as long as it lives.
// The variant order is the wire format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Role {
    /// The client changes states, sends signals, requests and transfers,
    /// and answers the server's questions; its acknowledgements pace the
    /// server. At most one connection is active.
    #[default]
    Active,
    /// The client only watches: it receives the server's states, but its
    /// writes change nothing.
    Passive,
}
