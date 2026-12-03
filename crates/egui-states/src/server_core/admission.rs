//! Which client the server lets in when one is already connected.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::oneshot;

use crate::protocol::Role;

/// How long a connect-request callback may take by default.
pub(crate) const DEFAULT_CONNECT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// What the server does with a client that asks for the active role while
/// an active client is connected.
///
/// The server serves one active client at a time. A connect-request
/// callback, when registered, decides instead of the policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ClientPolicy {
    /// The new client takes over the connection. The connected client is
    /// closed and reports `CloseReason::Replaced`.
    #[default]
    Replace,
    /// The connected client keeps the connection. The new client is refused
    /// and reports `CloseReason::Busy`.
    Reject,
    /// The new client joins as a passive client, or is refused as
    /// `CloseReason::Full` when the server admits no more. Needs
    /// `max_passive_clients` above 0.
    Passive,
}

impl ClientPolicy {
    /// The policy of a number, the value of the Python `ClientPolicy`.
    #[cfg(feature = "python")]
    pub(crate) fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Replace),
            1 => Some(Self::Reject),
            2 => Some(Self::Passive),
            _ => None,
        }
    }
}

/// Numbers the connections of every server in the process.
static SERIALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A client connection, as the server's callbacks and its list of clients
/// see it.
///
/// Two infos are equal when they describe the same connection: a client
/// that connects again is a new connection with a new info, even from the
/// same address, and a connection of one server never equals one of
/// another server in the same process.
#[derive(Clone)]
pub struct ClientInfo {
    /// The number of the connection, unique in the process: it never
    /// repeats, across servers and across a stop and a start.
    serial: u64,
    address: String,
    role: Role,
    description: String,
}

impl ClientInfo {
    pub(crate) fn new(serial: u64, address: String, role: Role, description: String) -> Self {
        Self {
            serial,
            address,
            role,
            description,
        }
    }

    /// A number no connection of any server in the process has had.
    pub(crate) fn next_serial() -> u64 {
        SERIALS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// The number of the connection.
    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }

    /// Returns the client's address, as `ip:port`.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Returns the role the server granted the client.
    pub fn role(&self) -> Role {
        self.role
    }

    /// Returns the client's description of itself; empty when it gave none.
    /// It is a label the client chose, not an identity.
    pub fn description(&self) -> &str {
        &self.description
    }
}

impl PartialEq for ClientInfo {
    fn eq(&self, other: &Self) -> bool {
        self.serial == other.serial
    }
}

impl Eq for ClientInfo {}

impl std::hash::Hash for ClientInfo {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.serial.hash(state);
    }
}

impl std::fmt::Debug for ClientInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientInfo")
            .field("address", &self.address)
            .field("role", &self.role)
            .field("description", &self.description)
            .finish()
    }
}

/// Who the server lets in while another client is connected.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AdmissionSettings {
    /// What happens to a newcomer when no connect-request callback decides.
    pub(crate) policy: ClientPolicy,
    /// How long the connect-request callback may take to decide.
    pub(crate) request_timeout: Duration,
    /// How many passive clients the server admits; 0 admits none.
    pub(crate) max_passive: usize,
}

impl Default for AdmissionSettings {
    fn default() -> Self {
        Self {
            policy: ClientPolicy::default(),
            request_timeout: DEFAULT_CONNECT_REQUEST_TIMEOUT,
            max_passive: 0,
        }
    }
}

/// A client that passed the handshake and waits for the connect-request
/// callback to decide on it.
///
/// The Rust server hands it to its callback as `ConnectRequest`, the Python
/// server as its `ConnectRequest` class.
pub(crate) struct Request {
    address: String,
    role: Role,
    description: String,
    pending: AtomicBool,
    reply: Mutex<Option<oneshot::Sender<bool>>>,
}

impl Request {
    /// A pending request for the client at `address`, which asks for `role`
    /// and describes itself with `description`, and the receiver of its
    /// answer.
    pub(crate) fn new(
        address: String,
        role: Role,
        description: String,
    ) -> (Arc<Self>, oneshot::Receiver<bool>) {
        let (reply, answer) = oneshot::channel();
        let request = Self {
            address,
            role,
            description,
            pending: AtomicBool::new(true),
            reply: Mutex::new(Some(reply)),
        };
        (Arc::new(request), answer)
    }

    /// The client's address.
    pub(crate) fn address(&self) -> &str {
        &self.address
    }

    /// The role the client asks for.
    pub(crate) fn role(&self) -> Role {
        self.role
    }

    /// The client's description of itself; empty when it gave none.
    pub(crate) fn description(&self) -> &str {
        &self.description
    }

    /// Whether the server still waits for the answer.
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    /// Answers the request; only the first answer to a pending request counts.
    pub(crate) fn answer(&self, accept: bool) {
        let reply = self.reply.lock().take();
        self.pending.store(false, Ordering::Release);
        if let Some(reply) = reply {
            let _ = reply.send(accept);
        }
    }

    /// Ends the request without an answer: the client left, the time ran out,
    /// or the server stopped. A later answer is ignored.
    pub(crate) fn end(&self) {
        self.pending.store(false, Ordering::Release);
        self.reply.lock().take();
    }
}

#[cfg(test)]
mod request_tests {
    use super::*;

    #[test]
    fn only_the_first_answer_to_a_pending_request_counts() {
        let (request, mut answer) = Request::new("peer".to_string(), Role::Active, String::new());
        assert!(request.is_pending());
        assert_eq!(request.address(), "peer");
        request.answer(false);
        request.answer(true);
        assert!(!request.is_pending());
        assert_eq!(answer.try_recv(), Ok(false));

        let (request, mut answer) = Request::new("peer".to_string(), Role::Active, String::new());
        request.end();
        request.answer(true);
        assert!(!request.is_pending());
        assert!(answer.try_recv().is_err(), "an ended request was answered");
    }
}

#[cfg(all(test, feature = "python"))]
mod tests {
    use super::*;

    /// The numbers are the values of the Python `ClientPolicy` enum.
    #[test]
    fn python_codes_name_the_policies() {
        for (code, policy) in [
            ClientPolicy::Replace,
            ClientPolicy::Reject,
            ClientPolicy::Passive,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(ClientPolicy::from_code(code as u8), Some(policy));
        }
        assert_eq!(ClientPolicy::from_code(3), None);
    }
}
