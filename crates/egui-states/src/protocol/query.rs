//! The failure kinds a client reports for a question it could not answer.

use serde::{Deserialize, Serialize};

/// Why the client answers a question with a failure, carried by
/// [`ClientHeader::QueryFailed`](super::ClientHeader::QueryFailed).
///
/// The payload of the message is empty for [`Self::TooLarge`] and the
/// message, encoded as a string, for [`Self::Protocol`]. The variant order
/// is the wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum QueryFailure {
    /// The client's answer is larger than a value may be.
    TooLarge,
    /// The client could not decode the question, or knows no query with its
    /// id.
    Protocol,
}
