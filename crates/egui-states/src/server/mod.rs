//! Native Rust server API, available with the `server` feature.
//!
//! Applications normally use bindings produced by
//! `generate_rust`. For manual construction, create a
//! [`StateServer`](crate::server::StateServer), register every state handle,
//! call [`StateServer::finalize`](crate::server::StateServer::finalize), and
//! then [`StateServer::start`](crate::server::StateServer::start). Retain every
//! [`CallbackHandle`](crate::server::CallbackHandle) for as long as its
//! callback should remain registered.
//!
//! Only `StateServer` clones keep the server alive: dropping the last one stops
//! it, even while state handles or callback handles remain. Callbacks may
//! therefore capture state handles freely. A callback that captures a
//! `StateServer` clone keeps the server running until its `CallbackHandle` is
//! dropped.

mod admission;
mod argument_text;
mod callbacks;
mod collections;
mod data;
mod error;
mod file_transfer;
mod image;
mod options;
mod query;
mod request;
mod state_server;
mod values;

pub use crate::file_transfer::{
    TransferError, TransferHandle, TransferMeta, TransferProfile, TransferProgress, TransferStatus,
};
pub use crate::protocol::role::Role;
pub use crate::server_core::admission::{ClientInfo, ClientPolicy};
pub use admission::ConnectRequest;
pub use callbacks::CallbackHandle;
pub use callbacks::CallbackResult;
pub use callbacks::HandlerResult;
pub use collections::{MapState, VecState};
pub use data::{Data, DataElement, DataMulti, DataMultiTake, DataTake, HeaderValue};
pub use error::{Result, ServerError};
pub use file_transfer::{Download, OfferedFile, TransferOffer, Upload};
pub use image::{Image, ImageColor, ImageFormat, ImageMulti};
pub use options::ServerOptions;
pub use query::{Query, QueryError};
pub use request::Request;
pub use state_server::StateServer;
pub use values::{Signal, Static, Value, ValueTake};
