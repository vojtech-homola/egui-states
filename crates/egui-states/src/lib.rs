//! Typed state synchronization between an [`egui`](https://docs.rs/egui) client
//! and a Rust or Python server.
//!
//! # Workflow
//!
//! 1. Describe the UI state as a Rust struct and derive [`State`](derive@State).
//! 2. Construct the client state tree with [`ClientBuilder`].
//! 3. Generate matching Python or Rust server bindings from the same type in a
//!    build script.
//! 4. Start the server and call [`Client::connect`]. The peers compare their
//!    wire-protocol version and any configured application version or token
//!    before synchronizing values over a WebSocket connection. A generated
//!    layout hash is available for applications that want to use it as the
//!    application version.
//!
//! ```no_run
//! use egui_states::{ClientBuilder, Value};
//!
//! #[derive(egui_states::State)]
//! struct AppState {
//!     counter: Value<i32>,
//! }
//!
//! // In an eframe app, pass `CreationContext::egui_ctx` instead.
//! let context = egui::Context::default();
//! let (state, client) = ClientBuilder::<AppState>::new(context, 8091).build();
//! client.connect();
//! state.counter.set_signal(state.counter.get() + 1);
//! ```
//!
//! # State kinds
//!
//! - [`Value`] and [`ValueAtomic`] are bidirectional values.
//! - [`Static`] and [`StaticAtomic`] are controlled by the server and read by
//!   the client.
//! - The atomic variants hold a small [`Atomic`] value (a number, `bool` or
//!   fieldless enum with `#[derive(Atomic)]`), and their `get` is one atomic
//!   load instead of a lock, for values the UI reads every frame. The crate
//!   needs a target with 64-bit atomics, as every desktop target and wasm32
//!   has.
//! - [`Signal`] is a client-to-server event without retained client state.
//! - [`Request`] sends a request to one server handler and receives its
//!   answer.
//! - [`Query`] is the reverse: a question from the server that the UI
//!   answers.
//! - [`ValueTake`], [`DataTake`], and [`DataMultiTake`] are one-shot
//!   server-to-client transfers.
//! - [`VecState`] and [`MapState`] are server-controlled collections.
//! - [`Data`] and [`DataMulti`] efficiently transfer numeric buffers.
//! - [`Image`] updates one egui texture, while [`ImageMulti`] manages a sparse
//!   collection of textures indexed by `u32` keys.
//! - [`Download`] and [`Upload`] transfer files between the peers, next to the
//!   synchronized state; a transfer only uses the capacity state messages leave
//!   free.
//!
//! # Cargo features
//!
//! `client` is enabled by default. Enable `server` for the native Rust server
//! API, `python` when building the PyO3 extension module, or `build_scripts` for
//! `generate_python` and `generate_rust`. Native and WebAssembly egui clients
//! use the same state API. `tls` encrypts the connection with TLS: the server's
//! `ServerOptions::tls` and, on native clients, `ClientBuilder::tls`.
//!
//! See the [project README](https://github.com/vojtech-homola/egui-states) for
//! complete setup instructions and runnable examples.

extern crate self as egui_states;

// The client's atomic values, the transfers and the server use 64-bit
// atomics; every desktop target and wasm32 has them.
#[cfg(not(target_has_atomic = "64"))]
compile_error!("egui_states needs a target with 64-bit atomics");

#[cfg(test)]
mod test_support;
/// Test access to internals the benchmarks reach through `bench_support`.
#[cfg(all(test, feature = "server", feature = "client"))]
mod bench_support_test {
    pub(crate) fn discard(upload: &crate::server::Upload<impl crate::server::TransferMeta>) {
        upload.discard_offers();
    }
}

mod event;
#[cfg(any(feature = "client", feature = "server", feature = "python"))]
mod file_transfer;
mod hashing;
mod protocol;
mod typed;

/// Internal entry points for the benchmarks; not a public API.
#[cfg(feature = "bench")]
#[doc(hidden)]
pub mod bench_support;
/// Build-time generators for typed Rust and Python server bindings.
#[cfg(feature = "build_scripts")]
pub mod build_scripts;
#[cfg(feature = "client")]
mod client;
/// Python extension-module support used by the `egui-states` Python package.
#[cfg(feature = "python")]
pub mod python;
/// Native Rust server API.
#[cfg(feature = "server")]
pub mod server;
#[cfg(any(feature = "server", feature = "python"))]
mod server_core;
#[cfg(all(
    feature = "tls",
    not(target_arch = "wasm32"),
    any(feature = "client", feature = "server", feature = "python")
))]
mod tls;
// Only the client uses the platform verifier and only the server generates
// certificates, but Cargo cannot enable a dependency for two features
// together, so a build of one side gets the other's dependency too.
#[cfg(all(
    feature = "tls",
    not(target_arch = "wasm32"),
    not(any(feature = "server", feature = "python"))
))]
use rcgen as _;
#[cfg(all(feature = "tls", not(target_arch = "wasm32"), not(feature = "client")))]
use rustls_platform_verifier as _;

#[cfg(all(feature = "client", feature = "tls"))]
pub use client::tls::Tls;
#[cfg(feature = "client")]
pub use client::{
    client::ClientBuilder,
    client::{Client, CloseReason, ConnectionState, DEFAULT_CONNECT_TIMEOUT, Reconnect},
    states::{
        atomics::Atomic,
        data::{Data, DataMulti},
        data_take::{DataMultiTake, DataTake},
        file_transfer::{Download, DownloadOffer, LocalFile, OfferedFile, Upload},
        header::HeaderValue,
        image::{Image, ImageMulti},
        initial_value::{InitValue, InitialValue},
        map::MapState,
        query::{QUERY_QUEUE, Query},
        request::{Request, RequestError, RequestStatus},
        values::{
            Changed, Diff, DiffAtomic, Signal, Static, StaticAtomic, VALUE_TAKE_QUEUE, Value,
            ValueAtomic, ValueTake,
        },
        vec::VecState,
    },
    states_creator::StatesCreator,
};
#[cfg(feature = "client")]
pub use file_transfer::{TransferError, TransferMeta, TransferProgress, TransferStatus};

/// A root or nested group of client-side states.
///
/// Prefer deriving this trait with [`State`](derive@State). Field names become
/// segments in the synchronized state path, starting below `root`.
#[cfg(feature = "client")]
pub trait State {
    /// Stable Rust type name used for the corresponding generated server type.
    ///
    /// The derive uses the Rust struct name. Regenerate server bindings after
    /// changing it so both source APIs use the same generated type names.
    const NAME: &'static str;

    /// Constructs the state and registers all of its children with `creator`.
    fn new(c: &mut impl StatesCreator) -> Self;
}

pub use egui_states_macros::typed;
#[cfg(feature = "client")]
pub use egui_states_macros::{Atomic, InitialValue, State};
pub use protocol::role::Role;
/// Serde re-export used by [`typed`] and generated implementations.
///
/// Generated derives refer to this module, so applications using [`typed`] do
/// not need to add a separate direct Serde dependency.
pub use serde;
pub use typed::{ObjectType, RustDerive, Typed, TypedGuard, VariantFields};

// Wire protocol version advertised during the WebSocket handshake. A mismatch
// rejects the connection; bump this only for an incompatible message change.
pub(crate) const PROTOCOL_VERSION: u16 = 8;

/// The `log` target of everything the library logs, on the server and the
/// client, so an application filters all of it by one name.
#[cfg(any(feature = "client", feature = "server", feature = "python"))]
pub(crate) const LOG_TARGET: &str = "egui_states";
