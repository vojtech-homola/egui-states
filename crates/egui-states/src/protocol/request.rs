//! The failure kinds of a request that ended without an answer.

use serde::{Deserialize, Serialize};

/// Why a request ended without an answer, carried by
/// [`ServerHeader::RequestFailed`](super::ServerHeader::RequestFailed).
///
/// The payload of the message is empty for [`Self::NoHandler`] and the
/// message, encoded as a string, for the other kinds. The variant order is the
/// wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RequestFailure {
    /// The server has no handler for the request.
    NoHandler,
    /// The handler refused the request on purpose; the message is its reason.
    Rejected,
    /// The handler failed, or its answer could not be sent.
    Handler,
    /// The server could not decode the request, or knows no request with
    /// its id.
    Protocol,
}
