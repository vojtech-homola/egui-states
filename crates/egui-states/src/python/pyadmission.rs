//! The connect request handed to the Python connect-request callback, and
//! the clients the server's events and its list of clients describe.

use std::sync::Arc;

use pyo3::prelude::*;

use crate::protocol::Role;
use crate::server_core::admission::{ClientInfo, Request};

/// The number of `role` in the Python `Role` enum.
fn role_code(role: Role) -> u8 {
    match role {
        Role::Active => 0,
        Role::Passive => 1,
    }
}

/// Native state of a client asking to connect; see
/// `egui_states.ConnectRequest`.
#[pyclass(frozen, name = "_ConnectRequest", module = "egui_states._core")]
pub(crate) struct PyConnectRequest(Arc<Request>);

impl PyConnectRequest {
    pub(crate) fn new(request: Arc<Request>) -> Self {
        Self(request)
    }
}

#[pymethods]
impl PyConnectRequest {
    fn address(&self) -> &str {
        self.0.address()
    }

    /// The number of the role the client asks for in the Python `Role` enum.
    fn role(&self) -> u8 {
        role_code(self.0.role())
    }

    fn description(&self) -> &str {
        self.0.description()
    }

    fn is_pending(&self) -> bool {
        self.0.is_pending()
    }

    /// Answers the request; only the first answer to a pending one counts.
    fn answer(&self, accept: bool) {
        self.0.answer(accept);
    }
}

/// Native state of a client connection; see `egui_states.ClientInfo`.
#[pyclass(frozen, name = "_ClientInfo", module = "egui_states._core")]
pub(crate) struct PyClientInfo(ClientInfo);

impl PyClientInfo {
    pub(crate) fn new(client: ClientInfo) -> Self {
        Self(client)
    }
}

#[pymethods]
impl PyClientInfo {
    /// The number of the connection, which identifies it.
    fn serial(&self) -> u64 {
        self.0.serial()
    }

    fn address(&self) -> &str {
        self.0.address()
    }

    /// The number of the granted role in the Python `Role` enum.
    fn role(&self) -> u8 {
        role_code(self.0.role())
    }

    fn description(&self) -> &str {
        self.0.description()
    }
}
