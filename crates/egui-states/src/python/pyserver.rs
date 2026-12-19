use parking_lot::RwLock;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use bytes::Bytes;
use pyo3::IntoPyObjectExt;
use pyo3::buffer::PyBuffer;
use pyo3::exceptions::{
    PyIndexError, PyKeyError, PyOverflowError, PyRuntimeError, PyTypeError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::{PyByteArray, PyDict, PyList, PyString};

use crate::ObjectType;
use crate::hashing::NoHashMap;

/// A signal event: id, value, whether it blocks, and the previous value.
type SignalEvent<'py> = (u64, Bound<'py, PyAny>, bool, Option<Bound<'py, PyAny>>);
use crate::file_transfer::TransferProfile;
use crate::file_transfer::engine::Engine;
use crate::protocol::cut_failure_message;
use crate::protocol::data::header_type_id;
use crate::protocol::request::RequestFailure;
use crate::python::pyadmission::{PyClientInfo, PyConnectRequest};
use crate::python::value_parsing::{ValueCreator, ValueParser};
use crate::python::{
    pydata::{contiguous_bytes, data_buffer, data_slice},
    pyimage,
    pyparsing::{self, Place},
    pytransfer::{self, Offer, PyTransferHandle, PyTransferOffer, SendTarget, duration},
    pytypes::{PyObjectClass, PyObjectType},
};
use crate::server_core::admission::{
    AdmissionSettings, ClientInfo, ClientPolicy, DEFAULT_CONNECT_REQUEST_TIMEOUT, Request,
};
use crate::server_core::file_transfer::{TransferEndpoint, finished_transfer};
use crate::server_core::http::web::LoadError;
use crate::server_core::net::heartbeat::{self, Heartbeat};
use crate::server_core::server::{Server, ServerConfig, StateRef, TlsSettings};
use crate::server_core::signals::{self, Claim, SignalsManager};
use crate::server_core::states::data::{Data, DataMulti, DataSlice};
use crate::server_core::states::data_take::{DataMultiTake, DataTake};
use crate::server_core::states::image::{multi::ImageMulti, single::Image};
use crate::server_core::states::query::{Outcome, QueryCore, QueryFault, TIMEOUT_MESSAGE};
use crate::server_core::states::request::RequestCore;
use crate::server_core::states::value::{SignalCore, ValueCore, ValueStaticCore, ValueTakeCore};
use crate::server_core::states::{map::ValueMap, vec::ValueList};

/// How long `query_ask` waits without the GIL before it checks for signals.
const QUERY_WAIT_SLICE: Duration = Duration::from_millis(100);
/// The kind `query_ask` returns for a timeout.
const QUERY_TIMEOUT: u8 = 6;

/// `(kind, message)` of a question that ended with `fault`, for `query_ask`:
/// the `QueryErrorKind` plus one.
fn query_failure<'py>(py: Python<'py>, fault: &QueryFault) -> PyResult<(u8, Bound<'py, PyAny>)> {
    let kind = match fault {
        QueryFault::NotConnected => 1,
        QueryFault::Disconnected => 2,
        QueryFault::Cancelled => 3,
        QueryFault::TooLarge => 4,
        QueryFault::Protocol(_) => 5,
    };
    Ok((kind, fault.to_string().into_bound_py_any(py)?))
}

/// A registered state and, where Python converts its values, their type.
enum PyState {
    Value(Arc<ValueCore>, PyObjectType),
    ValueTake(Arc<ValueTakeCore>, PyObjectType),
    Static(Arc<ValueStaticCore>, PyObjectType),
    Signal(Arc<SignalCore>, PyObjectType),
    /// A request keeps the type of its answer; the type of the request is
    /// with the signal types.
    Request(Arc<RequestCore>, PyObjectType),
    /// A query keeps the types of its question and its answer.
    Query(Arc<QueryCore>, PyObjectType, PyObjectType),
    Map(Arc<ValueMap>, PyObjectType),
    Vec(Arc<ValueList>, PyObjectType),
    /// The image and Data kinds keep their header type, `None` without one.
    Image(Arc<Image>, Option<PyObjectType>),
    ImageMulti(Arc<ImageMulti>, Option<PyObjectType>),
    Data(Arc<Data>, Option<PyObjectType>),
    DataTake(Arc<DataTake>, Option<PyObjectType>),
    DataMulti(Arc<DataMulti>, Option<PyObjectType>),
    DataMultiTake(Arc<DataMultiTake>, Option<PyObjectType>),
    /// The transfer endpoints keep their metadata type, `None` without one.
    Download(Arc<TransferEndpoint>, Option<PyObjectType>),
    Upload(Arc<TransferEndpoint>, Option<PyObjectType>),
}

impl PyState {
    fn name(&self) -> &str {
        match self {
            Self::Value(state, _) => &state.name,
            Self::ValueTake(state, _) => &state.name,
            Self::Static(state, _) => &state.name,
            Self::Signal(state, _) => &state.name,
            Self::Request(state, _) => &state.name,
            Self::Query(state, ..) => &state.name,
            Self::Map(state, _) => &state.name,
            Self::Vec(state, _) => &state.name,
            Self::Image(state, _) => &state.name,
            Self::ImageMulti(state, _) => &state.name,
            Self::Data(state, _) => &state.name,
            Self::DataTake(state, _) => &state.name,
            Self::DataMulti(state, _) => &state.name,
            Self::DataMultiTake(state, _) => &state.name,
            Self::Download(state, _) | Self::Upload(state, _) => &state.name,
        }
    }
}

struct ValuesInner {
    states: NoHashMap<u64, PyState>,
    /// Types of what reaches signal callbacks: values, signals and the
    /// reserved server events.
    signals_types: NoHashMap<u64, PyObjectType>,
}

/// Looks up a state of one kind; a state of another kind is reported like a
/// missing one.
macro_rules! lookup {
    ($self:ident, $id:expr, $pattern:pat => $found:expr, $error:expr) => {
        match $self.get_values()?.states.get(&$id) {
            Some($pattern) => Ok($found),
            _ => Err(PyValueError::new_err($error)),
        }
    };
}

#[pyclass]
pub(crate) struct StateServerCore {
    server: RwLock<Server>,
    signals: SignalsManager,
    inner: OnceLock<ValuesInner>,
    temps: RwLock<Option<NoHashMap<u64, PyObjectType>>>,
    /// The answer types of the requests, until the server is finalized.
    answer_types: RwLock<NoHashMap<u64, PyObjectType>>,
    /// The question and answer types of the queries, until the server is
    /// finalized; questions do not go through the signal types.
    query_types: RwLock<NoHashMap<u64, (PyObjectType, PyObjectType)>>,
}

impl StateServerCore {
    #[inline]
    fn get_values(&self) -> PyResult<&ValuesInner> {
        match self.inner.get() {
            Some(inner) => Ok(inner),
            None => Err(PyValueError::new_err("Server is not initialized.")),
        }
    }

    #[inline]
    fn inner_values(&self, value_id: u64) -> PyResult<(&Arc<ValueCore>, &PyObjectType)> {
        lookup!(self, value_id, PyState::Value(value, object_type) => (value, object_type), "Value with ID not found.")
    }

    #[inline]
    fn inner_value_take(&self, value_id: u64) -> PyResult<(&Arc<ValueTakeCore>, &PyObjectType)> {
        lookup!(self, value_id, PyState::ValueTake(value, object_type) => (value, object_type), "ValueTake with ID not found.")
    }

    #[inline]
    fn inner_request(&self, value_id: u64) -> PyResult<(&Arc<RequestCore>, &PyObjectType)> {
        lookup!(self, value_id, PyState::Request(request, answer) => (request, answer), "Request with ID not found.")
    }

    #[inline]
    fn inner_query(
        &self,
        value_id: u64,
    ) -> PyResult<(&Arc<QueryCore>, &PyObjectType, &PyObjectType)> {
        lookup!(self, value_id, PyState::Query(query, question, answer) => (query, question, answer), "Query with ID not found.")
    }

    #[inline]
    fn inner_static(&self, value_id: u64) -> PyResult<(&Arc<ValueStaticCore>, &PyObjectType)> {
        lookup!(self, value_id, PyState::Static(value, object_type) => (value, object_type), "Static value with ID not found.")
    }

    #[inline]
    fn inner_vec(&self, value_id: u64) -> PyResult<(&Arc<ValueList>, &PyObjectType)> {
        lookup!(self, value_id, PyState::Vec(list, value_type) => (list, value_type), "Vec with ID not found.")
    }

    #[inline]
    fn inner_map(&self, value_id: u64) -> PyResult<(&Arc<ValueMap>, &PyObjectType, &PyObjectType)> {
        lookup!(
            self,
            value_id,
            PyState::Map(map, PyObjectType::Map(key_type, value_type)) => (map, &**key_type, &**value_type),
            "Map with ID not found or type mismatch."
        )
    }

    #[inline]
    fn inner_image(&self, value_id: u64) -> PyResult<(&Arc<Image>, &Option<PyObjectType>)> {
        lookup!(self, value_id, PyState::Image(image, header) => (image, header), "Image with ID not found.")
    }

    #[inline]
    fn inner_image_multi(
        &self,
        value_id: u64,
    ) -> PyResult<(&Arc<ImageMulti>, &Option<PyObjectType>)> {
        lookup!(self, value_id, PyState::ImageMulti(images, header) => (images, header), "ImageMulti with ID not found.")
    }

    /// Registers a `Download` (`download`) or `Upload` endpoint with the
    /// metadata type `meta`, `None` for none.
    fn add_transfer(
        &self,
        py: Python,
        name: String,
        meta: Option<&Bound<PyObjectClass>>,
        download: bool,
    ) -> PyResult<u64> {
        let meta = meta.map(|meta| meta.borrow().object_type.clone_py(py));
        let meta_type = header_type(py, meta.as_ref())?.unwrap_or(0);
        let mut server = self.server.write();
        let added = if download {
            server.add_download(&name, meta_type)
        } else {
            server.add_upload(&name, meta_type)
        };
        let kind = if download { "Download" } else { "Upload" };
        let value_id =
            added.map_err(|e| PyValueError::new_err(format!("Failed to add {kind}: {e}")))?;
        drop(server);
        self.keep_header_type(value_id, meta);
        Ok(value_id)
    }

    /// The engine and metadata type of a transfer endpoint; `download`
    /// selects the kind.
    fn transfer_endpoint(
        &self,
        value_id: u64,
        download: bool,
    ) -> PyResult<(Engine, &Option<PyObjectType>)> {
        let meta = match self.get_values()?.states.get(&value_id) {
            Some(PyState::Download(_, meta)) if download => meta,
            Some(PyState::Upload(_, meta)) if !download => meta,
            _ => {
                let kind = if download { "Download" } else { "Upload" };
                return Err(PyValueError::new_err(format!("{kind} with ID not found.")));
            }
        };
        Ok((self.server.read().transfers().clone(), meta))
    }

    /// Keeps an image or Data state's header type until the registry is
    /// finalized.
    fn keep_header_type(&self, value_id: u64, header: Option<PyObjectType>) {
        if let (Some(header), Some(types)) = (header, self.temps.write().as_mut()) {
            types.insert(value_id, header);
        }
    }

    #[inline]
    fn inner_data(&self, value_id: u64) -> PyResult<(&Arc<Data>, &Option<PyObjectType>)> {
        lookup!(self, value_id, PyState::Data(data, header) => (data, header), "Data with ID not found.")
    }

    #[inline]
    fn inner_data_multi(
        &self,
        value_id: u64,
    ) -> PyResult<(&Arc<DataMulti>, &Option<PyObjectType>)> {
        lookup!(self, value_id, PyState::DataMulti(data, header) => (data, header), "DataMulti with ID not found.")
    }

    #[inline]
    fn inner_data_take(&self, value_id: u64) -> PyResult<(&Arc<DataTake>, &Option<PyObjectType>)> {
        lookup!(self, value_id, PyState::DataTake(data, header) => (data, header), "DataTake with ID not found.")
    }

    #[inline]
    fn inner_data_multi_take(
        &self,
        value_id: u64,
    ) -> PyResult<(&Arc<DataMultiTake>, &Option<PyObjectType>)> {
        lookup!(self, value_id, PyState::DataMultiTake(data, header) => (data, header), "DataMultiTake with ID not found.")
    }
}

/// The header type id of an image or Data state with header type `header`.
fn header_type(py: Python, header: Option<&PyObjectType>) -> PyResult<Option<u32>> {
    match header {
        None => Ok(None),
        Some(header) => Ok(header_type_id(&header.get_core_type(py)?)),
    }
}

/// Encodes the header a Python call passed as `(header,)`, `None` for none.
///
/// A state without a header type gets empty bytes, which its core rejects
/// with its error for a header on such a state.
pub(crate) fn encode_header(
    header: Option<(Bound<PyAny>,)>,
    header_type: &Option<PyObjectType>,
) -> PyResult<Option<Bytes>> {
    let Some((header,)) = header else {
        return Ok(None);
    };
    let Some(object_type) = header_type else {
        return Ok(Some(Bytes::new()));
    };
    let mut creator = ValueCreator::new();
    pyparsing::serialize_py(&header, object_type, &mut creator)?;
    Ok(Some(creator.finalize()))
}

/// Encodes a header passed alone, as [`encode_header`] does.
fn encode_single_header(
    header: &Bound<PyAny>,
    header_type: &Option<PyObjectType>,
) -> PyResult<Bytes> {
    Ok(encode_header(Some((header.clone(),)), header_type)?.unwrap_or_default())
}

/// Decodes a stored header; `None` for a state without a header type.
///
/// The caller copies the header out of the core first: decoding constructs
/// Python objects, whose code may hand the GIL to a thread that then waits
/// for the same storage lock.
pub(crate) fn decode_header<'py>(
    py: Python<'py>,
    header: Bytes,
    header_type: &Option<PyObjectType>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    match header_type {
        Some(object_type) => {
            let mut parser = ValueParser::new(header);
            pyparsing::deserialize_py(py, &mut parser, object_type).map(Some)
        }
        None => Ok(None),
    }
}

/// Raises an [`OSError`] subclass for a file that cannot be read, keeping its
/// kind (a missing file raises `FileNotFoundError`), and `ValueError` for the
/// rest.
fn load_error(error: LoadError) -> PyErr {
    match error {
        LoadError::Io(e) => PyErr::from(e),
        LoadError::MissingPath(_) => PyRuntimeError::new_err(error.to_string()),
        LoadError::Invalid(message) => PyValueError::new_err(message),
    }
}

#[pymethods]
impl StateServerCore {
    #[new]
    #[pyo3(signature = (
        version=None,
        heartbeat_timeout=Some(heartbeat::DEFAULT_TIMEOUT.as_secs_f64()),
        web_path=None,
        allowed_origins=Vec::new(),
        transfer_profile=1,
        client_policy=0,
        max_passive_clients=0,
        connect_request_timeout=DEFAULT_CONNECT_REQUEST_TIMEOUT.as_secs_f64(),
        tls=false,
        tls_cert=None,
        tls_key=None,
    ))]
    // One parameter per keyword argument of the Python constructor.
    #[allow(clippy::too_many_arguments)]
    fn new(
        version: Option<u64>,
        heartbeat_timeout: Option<f64>,
        web_path: Option<PathBuf>,
        allowed_origins: Vec<String>,
        transfer_profile: u8,
        client_policy: u8,
        max_passive_clients: usize,
        connect_request_timeout: f64,
        tls: bool,
        tls_cert: Option<PathBuf>,
        tls_key: Option<PathBuf>,
    ) -> PyResult<Self> {
        let heartbeat = Heartbeat::from_secs(heartbeat_timeout).map_err(PyValueError::new_err)?;
        let transfer_profile = TransferProfile::from_code(transfer_profile).ok_or_else(|| {
            PyValueError::new_err(format!("unknown transfer profile {transfer_profile}"))
        })?;
        let client_policy = ClientPolicy::from_code(client_policy).ok_or_else(|| {
            PyValueError::new_err(format!("unknown client policy {client_policy}"))
        })?;
        let connect_request_timeout = Duration::try_from_secs_f64(connect_request_timeout)
            .ok()
            .filter(|timeout| !timeout.is_zero())
            .ok_or_else(|| {
                PyValueError::new_err(format!(
                    "the connect request timeout must be a positive number of seconds, got {connect_request_timeout}"
                ))
            })?;
        let config = ServerConfig::new(
            version,
            heartbeat,
            web_path.as_deref(),
            &allowed_origins,
            transfer_profile,
            AdmissionSettings {
                policy: client_policy,
                request_timeout: connect_request_timeout,
                max_passive: max_passive_clients,
            },
            TlsSettings {
                enabled: tls,
                cert: tls_cert.as_deref(),
                key: tls_key.as_deref(),
            },
        )
        .map_err(load_error)?;
        let server = Server::new(config);
        let signals = server.get_signals_manager();

        let mut types = NoHashMap::default();

        // register reserved signal types
        let logging_object_type = PyObjectType::Tuple(vec![PyObjectType::U8, PyObjectType::String]);
        types.insert(signals::LOGGING_ID, logging_object_type);
        // The client of these events comes as attachment; see `client_event`.
        types.insert(signals::ON_CONNECT_ID, PyObjectType::Empty);
        types.insert(signals::ON_DISCONNECT_ID, PyObjectType::Empty);
        types.insert(signals::CLIENT_MESSAGE_ID, PyObjectType::String);
        types.insert(signals::ON_CONNECT_REQUEST_ID, PyObjectType::Empty);

        Ok(Self {
            server: RwLock::new(server),
            signals,
            inner: OnceLock::new(),
            temps: RwLock::new(Some(types)),
            answer_types: RwLock::new(NoHashMap::default()),
            query_types: RwLock::new(NoHashMap::default()),
        })
    }

    fn finalize(&self, py: Python) -> PyResult<()> {
        let (core_states, mut types) =
            match (self.server.write().finalize(), self.temps.write().take()) {
                (Some(core_states), Some(types)) => (core_states, types),
                (None, None) => return Ok(()),
                _ => {
                    return Err(PyValueError::new_err(
                        "Inconsistent state during finalization.",
                    ));
                }
            };

        let missing = |kind: &str, id: u64| {
            PyValueError::new_err(format!("Missing type information for {kind} ID {id}"))
        };
        let mut states = NoHashMap::default();
        let mut transfer_events = Vec::new();
        for (id, state) in core_states.states {
            // Values, value takes and signals keep their types for signal
            // callbacks; the other kinds take theirs.
            let state = match state {
                StateRef::Value(state) => PyState::Value(
                    state,
                    types
                        .get(&id)
                        .ok_or_else(|| missing("value", id))?
                        .clone_py(py),
                ),
                StateRef::ValueTake(state) => PyState::ValueTake(
                    state,
                    types
                        .get(&id)
                        .ok_or_else(|| missing("value take", id))?
                        .clone_py(py),
                ),
                StateRef::Signal(state) => PyState::Signal(
                    state,
                    types
                        .get(&id)
                        .ok_or_else(|| missing("signal", id))?
                        .clone_py(py),
                ),
                StateRef::Static(state) => PyState::Static(
                    state,
                    types
                        .remove(&id)
                        .ok_or_else(|| missing("static value", id))?,
                ),
                StateRef::Map(state) => {
                    PyState::Map(state, types.remove(&id).ok_or_else(|| missing("map", id))?)
                }
                StateRef::Vec(state) => {
                    PyState::Vec(state, types.remove(&id).ok_or_else(|| missing("list", id))?)
                }
                StateRef::Image(state) => PyState::Image(state, types.remove(&id)),
                StateRef::ImageMulti(state) => PyState::ImageMulti(state, types.remove(&id)),
                StateRef::Data(state) => PyState::Data(state, types.remove(&id)),
                StateRef::DataTake(state) => PyState::DataTake(state, types.remove(&id)),
                StateRef::DataMulti(state) => PyState::DataMulti(state, types.remove(&id)),
                StateRef::DataMultiTake(state) => PyState::DataMultiTake(state, types.remove(&id)),
                StateRef::Download(state) => {
                    transfer_events.push(id);
                    PyState::Download(state, types.remove(&id))
                }
                StateRef::Upload(state) => {
                    transfer_events.push(id);
                    PyState::Upload(state, types.remove(&id))
                }
                StateRef::Request(state) => {
                    // The request type stays for decoding the requests.
                    if !types.contains_key(&id) {
                        return Err(missing("request", id));
                    }
                    let answer = self
                        .answer_types
                        .write()
                        .remove(&id)
                        .ok_or_else(|| missing("request answer", id))?;
                    PyState::Request(state, answer)
                }
                StateRef::Query(state) => {
                    let (question, answer) = self
                        .query_types
                        .write()
                        .remove(&id)
                        .ok_or_else(|| missing("query", id))?;
                    PyState::Query(state, question, answer)
                }
            };
            states.insert(id, state);
        }

        // A transfer endpoint's events carry their kind.
        for id in transfer_events {
            types.insert(id, PyObjectType::U8);
        }
        let inner = ValuesInner {
            states,
            signals_types: types,
        };
        if self.inner.set(inner).is_err() {
            return Err(PyValueError::new_err("Server has already been finalized."));
        }
        Ok(())
    }

    // The lifecycle calls run without the GIL: `stop` joins the server
    // thread, and the others wait for a `stop` in progress, so callbacks can
    // still call into the server meanwhile.

    #[pyo3(signature = (port, ip_addr=None, token=None))]
    fn start(
        &self,
        py: Python,
        port: u16,
        ip_addr: Option<[u8; 4]>,
        token: Option<String>,
    ) -> PyResult<()> {
        let addr = match ip_addr {
            Some(addr) => {
                SocketAddrV4::new(Ipv4Addr::new(addr[0], addr[1], addr[2], addr[3]), port)
            }
            None => SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        };
        py.detach(|| self.server.read().start(addr, token))
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }

    fn address(&self, py: Python) -> Option<((u8, u8, u8, u8), u16)> {
        // A tuple, not `[u8; 4]`, which PyO3 would convert to `bytes`.
        py.detach(|| self.server.read().address()).map(|addr| {
            let [a, b, c, d] = addr.ip().octets();
            ((a, b, c, d), addr.port())
        })
    }

    fn stop(&self, py: Python) {
        py.detach(|| self.server.read().stop());
    }

    fn is_running(&self, py: Python) -> bool {
        py.detach(|| self.server.read().is_running())
    }

    /// Whether the active client is connected.
    fn is_connected(&self) -> bool {
        self.server.read().is_connected()
    }

    /// Disconnects the active client, or with `serial` only the client of
    /// that connection, active or passive, if it is still connected.
    #[pyo3(signature = (serial=None))]
    fn disconnect_client(&self, serial: Option<u64>) {
        self.server.read().disconnect_client(serial);
    }

    /// The connected clients: the active one first, then the passive ones in
    /// the order they joined.
    fn clients(&self) -> Vec<PyClientInfo> {
        self.server
            .read()
            .clients()
            .into_iter()
            .map(PyClientInfo::new)
            .collect()
    }

    #[pyo3(signature = (path=None, *, mount="/", max_size=None))]
    fn start_web(
        &self,
        py: Python,
        path: Option<PathBuf>,
        mount: &str,
        max_size: Option<u64>,
    ) -> PyResult<()> {
        let web = self.server.read().web();
        py.detach(|| web.start(mount, path.as_deref(), max_size))
            .map_err(load_error)
    }

    #[pyo3(signature = (*, mount="/"))]
    fn stop_web(&self, py: Python, mount: &str) -> PyResult<()> {
        let web = self.server.read().web();
        py.detach(|| web.stop(mount)).map_err(load_error)
    }

    #[pyo3(signature = (*, mount="/"))]
    fn is_web_running(&self, mount: &str) -> PyResult<bool> {
        self.server
            .read()
            .web()
            .is_running(mount)
            .map_err(load_error)
    }

    #[pyo3(signature = (*, mount="/"))]
    fn web_path(&self, mount: &str) -> PyResult<Option<PathBuf>> {
        self.server.read().web().path(mount).map_err(load_error)
    }

    fn tls_fingerprint(&self) -> Option<String> {
        self.server.read().tls_fingerprint()
    }

    fn update(&self, duration: Option<f32>) -> PyResult<()> {
        self.server
            .read()
            .update(duration)
            .map_err(|_| PyRuntimeError::new_err("Update failed."))
    }

    fn id_to_name(&self, value_id: u64) -> PyResult<String> {
        match self.get_values()?.states.get(&value_id) {
            Some(state) => Ok(state.name().to_string()),
            None => Err(PyRuntimeError::new_err("Value not found.")),
        }
    }

    // values -----------------------------------------------------------
    fn value_get<'py>(&self, py: Python<'py>, value_id: u64) -> PyResult<Bound<'py, PyAny>> {
        let (value, object_type) = self.inner_values(value_id)?;
        let mut parser = ValueParser::new(value.get());
        pyparsing::deserialize_py(py, &mut parser, object_type)
    }

    fn value_set(&self, value_id: u64, value: &Bound<PyAny>, set_signal: bool) -> PyResult<()> {
        let (val, object_type) = self.inner_values(value_id)?;
        let mut creator = ValueCreator::new();
        pyparsing::serialize_py(value, object_type, &mut creator)?;
        let data = creator.finalize();
        val.set(data, set_signal).map_err(PyValueError::new_err)
    }

    // values take ------------------------------------------------------
    fn value_take_set(
        &self,
        py: Python,
        value_id: u64,
        value: &Bound<PyAny>,
        blocking: bool,
    ) -> PyResult<()> {
        let (val, object_type) = self.inner_value_take(value_id)?;
        let mut creator = ValueCreator::new();
        pyparsing::serialize_py(value, object_type, &mut creator)?;
        let data = creator.finalize();
        py.detach(|| val.set(data, blocking).map_err(PyValueError::new_err))
    }

    // static values ----------------------------------------------------
    fn static_get<'py>(&self, py: Python<'py>, value_id: u64) -> PyResult<Bound<'py, PyAny>> {
        let (value, object_type) = self.inner_static(value_id)?;
        let mut parser = ValueParser::new(value.get());
        pyparsing::deserialize_py(py, &mut parser, object_type)
    }

    fn static_set(&self, value_id: u64, value: &Bound<PyAny>) -> PyResult<()> {
        let (val, object_type) = self.inner_static(value_id)?;
        let mut creator = ValueCreator::new();
        pyparsing::serialize_py(value, object_type, &mut creator)?;
        let data = creator.finalize();
        val.set(data).map_err(PyValueError::new_err)
    }

    // signals ----------------------------------------------------------
    fn signal_set(&self, value_id: u64, value: &Bound<PyAny>) -> PyResult<()> {
        match self.get_values()?.states.get(&value_id) {
            Some(PyState::Signal(val, object_type)) => {
                let mut creator = ValueCreator::new();
                pyparsing::serialize_py(value, object_type, &mut creator)?;
                let data = creator.finalize();
                val.set(data);
                Ok(())
            }
            _ => Err(pyo3::exceptions::PyValueError::new_err(format!(
                "Signal with ID {} not found",
                value_id
            ))),
        }
    }

    // requests ---------------------------------------------------------
    /// Records whether a Python handler answers the requests of `value_id`.
    fn request_set_handler(&self, value_id: u64, has_handler: bool) -> PyResult<()> {
        let (request, _) = self.inner_request(value_id)?;
        request.set_handler(has_handler);
        Ok(())
    }

    /// Whether the worker should run the handler for the request it
    /// delivers: false once the client cancelled it or disconnected.
    fn request_begin(&self, value_id: u64) -> PyResult<bool> {
        let (request, _) = self.inner_request(value_id)?;
        Ok(request.begin())
    }

    /// Sends the answer to the request the calling worker delivers.
    ///
    /// An answer that does not encode as the answer type, or is too large,
    /// fails the request with a handler error and raises.
    fn request_answer(&self, py: Python, value_id: u64, value: &Bound<PyAny>) -> PyResult<()> {
        let (request, object_type) = self.inner_request(value_id)?;
        let mut creator = ValueCreator::new();
        if let Err(error) = pyparsing::serialize_py(value, object_type, &mut creator) {
            request.fail(
                RequestFailure::Handler,
                &format!("the answer could not be sent: {error}"),
            );
            return Err(error);
        }
        let data = creator.finalize();
        py.detach(|| request.answer(&data)).map_err(|error| {
            PyValueError::new_err(format!("the answer could not be sent: {error}"))
        })
    }

    /// Ends the request the calling worker delivers without an answer;
    /// `kind` is 0 for no handler, 1 for a rejection, 2 for a handler error
    /// and 3 for a request that could not be decoded.
    ///
    /// Text that is not valid Unicode, such as a lone surrogate of a file
    /// name, reaches the client with replacement characters, so the failure
    /// is always sent.
    fn request_fail(&self, value_id: u64, kind: u8, message: &Bound<PyString>) -> PyResult<()> {
        let (request, _) = self.inner_request(value_id)?;
        let failure = match kind {
            0 => RequestFailure::NoHandler,
            1 => RequestFailure::Rejected,
            2 => RequestFailure::Handler,
            3 => RequestFailure::Protocol,
            _ => {
                return Err(PyValueError::new_err(format!(
                    "unknown request failure {kind}"
                )));
            }
        };
        request.fail(failure, &message.to_string_lossy());
        Ok(())
    }

    // queries ----------------------------------------------------------
    /// Asks the client `question` and waits for the answer, for at most
    /// `timeout` seconds.
    ///
    /// Returns `(0, answer)`, or `(kind, message)` without one: kind 1 to 5
    /// is the `QueryErrorKind` plus one, and 6 a timeout. A question of the
    /// wrong type raises, as does a timeout that is not a finite number of
    /// at least 0. The wait runs without the GIL, in slices of 100 ms with
    /// signal checks between them; an exception a signal handler raises
    /// withdraws the question like a timeout and propagates.
    fn query_ask<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
        question: &Bound<PyAny>,
        timeout: Option<f64>,
    ) -> PyResult<(u8, Bound<'py, PyAny>)> {
        let (query, question_type, answer_type) = self.inner_query(value_id)?;
        let timeout = duration(timeout)?;
        let mut creator = ValueCreator::new();
        pyparsing::serialize_py(question, question_type, &mut creator)?;
        let data = creator.finalize();
        // A deadline too far to represent is no deadline.
        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        let number = match py.detach(|| query.enqueue(data)) {
            Ok(number) => number,
            Err(fault) => return query_failure(py, &fault),
        };
        let outcome = loop {
            let slice = Instant::now() + QUERY_WAIT_SLICE;
            let until = deadline.map_or(slice, |deadline| deadline.min(slice));
            if let Some(outcome) = py.detach(|| query.wait(number, Some(until))) {
                break Some(outcome);
            }
            if let Err(error) = py.check_signals() {
                // An outcome decided in the meantime is dropped.
                py.detach(|| query.withdraw(number));
                return Err(error);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                break py.detach(|| query.withdraw(number));
            }
        };
        match outcome {
            None => Ok((QUERY_TIMEOUT, TIMEOUT_MESSAGE.into_bound_py_any(py)?)),
            Some(Outcome::Failed(fault)) => query_failure(py, &fault),
            Some(Outcome::Answer(_)) if matches!(answer_type, PyObjectType::Empty) => {
                Ok((0, py.None().into_bound(py)))
            }
            Some(Outcome::Answer(answer)) => {
                let mut parser = ValueParser::new(answer);
                match pyparsing::deserialize_py(py, &mut parser, answer_type) {
                    Ok(answer) => Ok((0, answer)),
                    Err(error) => {
                        let message = format!("the answer could not be decoded: {error}");
                        let message = cut_failure_message(&message).into_owned();
                        query_failure(py, &QueryFault::Protocol(message))
                    }
                }
            }
        }
    }

    /// Puts `question` to the client without waiting; false when it is too
    /// large, no client is connected or the capacity is full. A question of
    /// the wrong type raises.
    fn query_send(&self, py: Python, value_id: u64, question: &Bound<PyAny>) -> PyResult<bool> {
        let (query, question_type, _) = self.inner_query(value_id)?;
        let mut creator = ValueCreator::new();
        pyparsing::serialize_py(question, question_type, &mut creator)?;
        let data = creator.finalize();
        Ok(py.detach(|| query.send(data)))
    }

    /// Whether a question is shown on the client or waits for its turn.
    fn query_is_busy(&self, py: Python, value_id: u64) -> PyResult<bool> {
        let (query, ..) = self.inner_query(value_id)?;
        Ok(py.detach(|| query.is_busy()))
    }

    /// Withdraws every question; every waiting `query_ask` returns kind 3.
    fn query_cancel(&self, py: Python, value_id: u64) -> PyResult<()> {
        let (query, ..) = self.inner_query(value_id)?;
        py.detach(|| query.cancel());
        Ok(())
    }

    // signal callbacks -------------------------------------------------
    fn signal_register(&self, value_id: u64, register: bool, with_previous: bool) {
        self.signals.set_register(value_id, register, with_previous);
    }

    /// Waits for the next change and decodes it, as `(id, value, has_previous,
    /// previous)`, or returns `None` once [`Self::signals_close`] was called.
    ///
    /// The replaced value is present only for a `Value` whose registration asked for
    /// it, and is never decoded otherwise. Presence is reported by its own flag rather
    /// than by `previous is None`: an optional state deserializes a perfectly ordinary
    /// previous value of `None`, which would otherwise be indistinguishable from
    /// carrying no previous value at all.
    fn signal_get<'py>(
        &self,
        py: Python<'py>,
        last_id: Option<u64>,
    ) -> PyResult<Option<SignalEvent<'py>>> {
        let Claim::Ready(id, data, previous) = py.detach(|| self.signals.claim(last_id, None))
        else {
            return Ok(None);
        };

        let parsed = match self.get_values() {
            Ok(values) => match values.signals_types.get(&id) {
                Some(object_type) => {
                    let mut parser = ValueParser::new(data);
                    pyparsing::deserialize_py(py, &mut parser, object_type).and_then(|value| {
                        // The new and previous values share the state's single type.
                        match previous {
                            None => Ok((value, None)),
                            Some(previous) => {
                                let mut parser = ValueParser::new(previous);
                                pyparsing::deserialize_py(py, &mut parser, object_type)
                                    .map(|previous| (value, Some(previous)))
                            }
                        }
                    })
                }
                None => Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "Signal with ID {} not found",
                    id
                ))),
            },
            Err(error) => Err(error),
        };

        match parsed {
            Ok((py_value, py_previous)) => {
                let has_previous = py_previous.is_some();
                Ok(Some((id, py_value, has_previous, py_previous)))
            }
            Err(error) => {
                // A request that cannot be decoded is answered, while its
                // delivery still holds the request, or the client waits for
                // good.
                if let Ok(values) = self.get_values()
                    && let Some(PyState::Request(request, _)) = values.states.get(&id)
                {
                    request.fail(
                        RequestFailure::Protocol,
                        &format!("the request could not be decoded: {error}"),
                    );
                }
                // `id` is blocked until it comes back as the next `last_id`.
                // Failing here means the caller never learns it exists, so
                // release it or that value's signals are stuck for good.
                self.signals.release(id);
                // The worker names the state in its report.
                let _ = error.value(py).setattr("_egui_value_id", id);
                Err(error)
            }
        }
    }

    /// Makes every current and future `signal_get` return `None`, so that
    /// callback workers exit. Called when the owning Python server is released.
    fn signals_close(&self) {
        self.signals.close();
    }

    fn signal_set_to_queue(&self, value_id: u64) {
        self.signals.set_to_queue(value_id);
    }

    fn signal_set_to_single(&self, value_id: u64) {
        self.signals.set_to_single(value_id);
    }

    // lists ------------------------------------------------------------
    fn list_set(&self, value_id: u64, py_list: &Bound<PyList>) -> PyResult<()> {
        let (list, value_type) = self.inner_vec(value_id)?;
        let mut vec = Vec::with_capacity(py_list.len());
        for (index, item) in py_list.iter().enumerate() {
            let mut creator = ValueCreator::new();
            pyparsing::serialize_py_in(&item, value_type, &mut creator, Place::Index(index))?;
            let data = creator.finalize();
            vec.push(data);
        }
        list.set(vec).map_err(PyValueError::new_err)
    }

    fn list_get<'py>(&self, py: Python<'py>, value_id: u64) -> PyResult<Bound<'py, PyList>> {
        let (list, value_type) = self.inner_vec(value_id)?;
        let vec = list.get();
        let py_list = PyList::empty(py);
        for item in vec.iter() {
            let mut parser = ValueParser::new(item.clone());
            let py_value = pyparsing::deserialize_py(py, &mut parser, value_type)?;
            py_list.append(py_value)?;
        }
        Ok(py_list)
    }

    // An item index may be negative to count from the end. The list resolves
    // it under its own lock, so another thread cannot change the length in
    // between; the item is converted before that lock is taken.
    fn list_set_item(
        &self,
        value_id: u64,
        index: &Bound<PyAny>,
        item: &Bound<PyAny>,
    ) -> PyResult<()> {
        let index = item_index(index)?;
        let (list, value_type) = self.inner_vec(value_id)?;
        let mut creator = ValueCreator::new();
        pyparsing::serialize_py(item, value_type, &mut creator)?;
        let data = creator.finalize();
        list.set_item_py(index, data).map_err(list_error)
    }

    fn list_get_item<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
        index: &Bound<PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let index = item_index(index)?;
        let (list, value_type) = self.inner_vec(value_id)?;
        let data = list.get_item(index).map_err(list_error)?;
        let mut parser = ValueParser::new(data);
        let py_value = pyparsing::deserialize_py(py, &mut parser, value_type)?;
        Ok(py_value)
    }

    fn list_del_item<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
        index: &Bound<PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let index = item_index(index)?;
        let (list, value_type) = self.inner_vec(value_id)?;
        let data = list.remove_item(index).map_err(list_error)?;
        let mut parser = ValueParser::new(data);
        let py_value = pyparsing::deserialize_py(py, &mut parser, value_type)?;
        Ok(py_value)
    }

    /// Unlike the item methods, an index too large for `isize` is an
    /// `OverflowError`, as for `list.insert`.
    fn list_insert_item(&self, value_id: u64, index: isize, item: &Bound<PyAny>) -> PyResult<()> {
        let (list, value_type) = self.inner_vec(value_id)?;
        let mut creator = ValueCreator::new();
        pyparsing::serialize_py(item, value_type, &mut creator)?;
        let data = creator.finalize();
        list.insert_item(index, data).map_err(list_error)
    }

    fn list_append_item(&self, value_id: u64, item: &Bound<PyAny>) -> PyResult<()> {
        let (list, value_type) = self.inner_vec(value_id)?;
        let mut creator = ValueCreator::new();
        pyparsing::serialize_py(item, value_type, &mut creator)?;
        let data = creator.finalize();
        list.append_item(data).map_err(PyValueError::new_err)
    }

    fn list_len(&self, value_id: u64) -> PyResult<usize> {
        match self.get_values()?.states.get(&value_id) {
            Some(PyState::Vec(list, _)) => Ok(list.len()),
            _ => Err(pyo3::exceptions::PyValueError::new_err(
                "List with ID not found.",
            )),
        }
    }

    // maps -------------------------------------------------------------
    fn map_set(&self, value_id: u64, py_dict: &Bound<PyDict>) -> PyResult<()> {
        let (map, key_type, value_type) = self.inner_map(value_id)?;
        let mut new_map = HashMap::with_capacity(py_dict.len());
        for (key, value) in py_dict.iter() {
            let mut key_creator = ValueCreator::new();
            pyparsing::serialize_py_in(&key, key_type, &mut key_creator, Place::Key)?;
            let key_data = key_creator.finalize();

            let mut value_creator = ValueCreator::new();
            let place = Place::Value(&key);
            pyparsing::serialize_py_in(&value, value_type, &mut value_creator, place)?;
            let value_data = value_creator.finalize();

            new_map.insert(key_data, value_data);
        }
        map.set(new_map).map_err(PyValueError::new_err)
    }

    fn map_get<'py>(&self, py: Python<'py>, value_id: u64) -> PyResult<Bound<'py, PyDict>> {
        let (map, key_type, value_type) = self.inner_map(value_id)?;
        let data_map = map.get();
        let py_dict = PyDict::new(py);
        for (key_data, value_data) in data_map.iter() {
            let mut key_parser = ValueParser::new(key_data.clone());
            let py_key = pyparsing::deserialize_py(py, &mut key_parser, key_type)?;

            let mut value_parser = ValueParser::new(value_data.clone());
            let py_value = pyparsing::deserialize_py(py, &mut value_parser, value_type)?;

            py_dict.set_item(py_key, py_value)?;
        }
        Ok(py_dict)
    }

    fn map_set_item(
        &self,
        value_id: u64,
        key: &Bound<PyAny>,
        value: &Bound<PyAny>,
    ) -> PyResult<()> {
        let (map, key_type, value_type) = self.inner_map(value_id)?;
        let mut key_creator = ValueCreator::new();
        pyparsing::serialize_py_in(key, key_type, &mut key_creator, Place::Key)?;
        let key_data = key_creator.finalize();

        let mut value_creator = ValueCreator::new();
        pyparsing::serialize_py(value, value_type, &mut value_creator)?;
        let value_data = value_creator.finalize();

        map.set_item(key_data, value_data)
            .map_err(PyValueError::new_err)
    }

    fn map_get_item<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
        key: &Bound<PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let (map, key_type, value_type) = self.inner_map(value_id)?;
        let mut key_creator = ValueCreator::new();
        pyparsing::serialize_py(key, key_type, &mut key_creator)?;
        let key_data = key_creator.finalize();
        match map.get_item(&key_data) {
            Some(value_data) => {
                let mut value_parser = ValueParser::new(value_data);
                let py_value = pyparsing::deserialize_py(py, &mut value_parser, value_type)?;
                Ok(py_value)
            }
            None => Err(missing_key(key)),
        }
    }

    /// Whether the map holds `key`. A key that is not of the map's key type
    /// is not in it, as for a dict: converting it fails with a `TypeError`,
    /// a `ValueError` or an `OverflowError`. Any other error is raised, as it
    /// comes from the code of the key and not from its type.
    fn map_contains(&self, value_id: u64, key: &Bound<PyAny>) -> PyResult<bool> {
        let (map, key_type, _) = self.inner_map(value_id)?;
        let mut key_creator = ValueCreator::new();
        if let Err(error) = pyparsing::serialize_py(key, key_type, &mut key_creator) {
            let py = key.py();
            let not_a_key = error.is_instance_of::<PyTypeError>(py)
                || error.is_instance_of::<PyValueError>(py)
                || error.is_instance_of::<PyOverflowError>(py);
            return if not_a_key { Ok(false) } else { Err(error) };
        }
        Ok(map.get_item(&key_creator.finalize()).is_some())
    }

    fn map_del_item<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
        key: &Bound<PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let (map, key_type, value_type) = self.inner_map(value_id)?;
        let mut key_creator = ValueCreator::new();
        pyparsing::serialize_py(key, key_type, &mut key_creator)?;
        let key_data = key_creator.finalize();

        match map
            .remove_item(&key_data)
            .map_err(|_| PyRuntimeError::new_err("Failed to remove item from map."))?
        {
            Some(value_data) => {
                let mut value_parser = ValueParser::new(value_data);
                let py_value = pyparsing::deserialize_py(py, &mut value_parser, value_type)?;
                Ok(py_value)
            }
            None => Err(missing_key(key)),
        }
    }

    fn map_len(&self, value_id: u64) -> PyResult<usize> {
        match self.get_values()?.states.get(&value_id) {
            Some(PyState::Map(map, _)) => Ok(map.len()),
            _ => Err(pyo3::exceptions::PyValueError::new_err(
                "Map with ID not found.",
            )),
        }
    }

    // images -----------------------------------------------------------
    // An image method takes its new header as `(header,)`, or `None` to keep
    // the current one, as a Data method does.
    fn image_size(&self, value_id: u64) -> PyResult<(usize, usize)> {
        let size = self.inner_image(value_id)?.0.get_size();
        Ok((size[0], size[1]))
    }

    /// The pixels, `(height, width)` and channel count, `None` until the
    /// image is set.
    #[allow(clippy::type_complexity)]
    fn image_get<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
    ) -> PyResult<Option<(Bound<'py, PyByteArray>, (usize, usize), usize)>> {
        Ok(self
            .inner_image(value_id)?
            .0
            .get_image(|image| image.map(|image| pyimage::stored_image(py, image))))
    }

    fn image_get_header<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let (image, header_type) = self.inner_image(value_id)?;
        match image.get_image(|image| image.map(|image| Bytes::copy_from_slice(image.header()))) {
            Some(header) => decode_header(py, header, header_type),
            None => Ok(None),
        }
    }

    /// The image as [`Self::image_get`] returns it and its header, under one
    /// storage lock; the header is decoded after the lock is released.
    #[allow(clippy::type_complexity)]
    fn image_get_with_header<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
    ) -> PyResult<
        Option<(
            (Bound<'py, PyByteArray>, (usize, usize), usize),
            Option<Bound<'py, PyAny>>,
        )>,
    > {
        let (image, header_type) = self.inner_image(value_id)?;
        let entry = image.get_image(|image| {
            image.map(|image| {
                let header = Bytes::copy_from_slice(image.header());
                (pyimage::stored_image(py, image), header)
            })
        });
        entry
            .map(|(image, header)| Ok((image, decode_header(py, header, header_type)?)))
            .transpose()
    }

    fn image_is_idle(&self, value_id: u64) -> PyResult<bool> {
        Ok(self.inner_image(value_id)?.0.is_idle())
    }

    #[pyo3(signature = (value_id, image, header=None, wait=false))]
    fn image_set(
        &self,
        py: Python,
        value_id: u64,
        image: PyBuffer<u8>,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let (image_val, header_type) = self.inner_image(value_id)?;
        let header = encode_header(header, header_type)?;
        py.detach(|| {
            let image_data = pyimage::image_data(&image)?;
            image_val
                .set_image(image_data, header.as_deref(), wait)
                .map_err(PyValueError::new_err)
        })
    }

    #[pyo3(signature = (value_id, shape, color, header=None, wait=false))]
    fn image_set_all(
        &self,
        py: Python,
        value_id: u64,
        shape: [usize; 2],
        color: &Bound<'_, PyAny>,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let fill = pyimage::image_color(color)?;
        let (image, header_type) = self.inner_image(value_id)?;
        let header = encode_header(header, header_type)?;
        py.detach(|| {
            image
                .set_all_image(shape, fill, header.as_deref(), wait)
                .map_err(PyValueError::new_err)
        })
    }

    #[pyo3(signature = (value_id, image, origin, header=None, force=false, max_lines=None, wait=false))]
    #[allow(clippy::too_many_arguments)]
    fn image_update(
        &self,
        py: Python,
        value_id: u64,
        image: PyBuffer<u8>,
        origin: [u32; 2],
        header: Option<(Bound<PyAny>,)>,
        force: bool,
        max_lines: Option<i64>,
        wait: bool,
    ) -> PyResult<()> {
        let max_lines = pyimage::max_lines(max_lines)?;
        let (image_val, header_type) = self.inner_image(value_id)?;
        let header = encode_header(header, header_type)?;
        py.detach(|| {
            let image_data = pyimage::image_data(&image)?;
            image_val
                .update_image(
                    &[origin[0] as usize, origin[1] as usize],
                    image_data,
                    header.as_deref(),
                    force,
                    max_lines,
                    wait,
                )
                .map_err(PyValueError::new_err)
        })
    }

    fn image_set_header(&self, py: Python, value_id: u64, header: &Bound<PyAny>) -> PyResult<()> {
        let (image, header_type) = self.inner_image(value_id)?;
        let header = encode_single_header(header, header_type)?;
        py.detach(|| image.set_header(&header).map_err(PyValueError::new_err))
    }

    // image multi ------------------------------------------------------
    fn image_multi_size(&self, value_id: u64, index: u32) -> PyResult<(usize, usize)> {
        let size = self
            .inner_image_multi(value_id)?
            .0
            .get_size(index)
            .ok_or_else(|| PyValueError::new_err("ImageMulti index not found."))?;
        Ok((size[0], size[1]))
    }

    fn image_multi_get<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
        index: u32,
    ) -> PyResult<(Bound<'py, PyByteArray>, (usize, usize), usize)> {
        self.inner_image_multi(value_id)?
            .0
            .get_image(index, |image| {
                let image =
                    image.ok_or_else(|| PyValueError::new_err("ImageMulti index not found."))?;
                Ok(pyimage::stored_image(py, image))
            })
    }

    fn image_multi_get_header<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
        index: u32,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let (images, header_type) = self.inner_image_multi(value_id)?;
        let header = images.get_image(index, |image| {
            image
                .map(|image| Bytes::copy_from_slice(image.header()))
                .ok_or_else(|| PyValueError::new_err("ImageMulti index not found."))
        })?;
        decode_header(py, header, header_type)
    }

    /// The image of `index` as [`Self::image_multi_get`] returns it and its
    /// header, read together.
    #[allow(clippy::type_complexity)]
    fn image_multi_get_with_header<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
        index: u32,
    ) -> PyResult<(
        (Bound<'py, PyByteArray>, (usize, usize), usize),
        Option<Bound<'py, PyAny>>,
    )> {
        let (images, header_type) = self.inner_image_multi(value_id)?;
        let (image, header) = images.get_image(index, |image| {
            image
                .map(|image| {
                    let header = Bytes::copy_from_slice(image.header());
                    (pyimage::stored_image(py, image), header)
                })
                .ok_or_else(|| PyValueError::new_err("ImageMulti index not found."))
        })?;
        Ok((image, decode_header(py, header, header_type)?))
    }

    #[pyo3(signature = (value_id, index=None))]
    fn image_multi_is_idle(&self, value_id: u64, index: Option<u32>) -> PyResult<bool> {
        let images = self.inner_image_multi(value_id)?.0;
        Ok(match index {
            Some(index) => images.is_index_idle(index),
            None => images.is_idle(),
        })
    }

    #[pyo3(signature = (value_id, index, image, header=None, wait=false))]
    fn image_multi_set(
        &self,
        py: Python,
        value_id: u64,
        index: u32,
        image: PyBuffer<u8>,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let (images, header_type) = self.inner_image_multi(value_id)?;
        let header = encode_header(header, header_type)?;
        py.detach(|| {
            let image_data = pyimage::image_data(&image)?;
            images
                .set_image(index, image_data, header.as_deref(), wait)
                .map_err(PyValueError::new_err)
        })
    }

    #[pyo3(signature = (value_id, index, shape, color, header=None, wait=false))]
    #[allow(clippy::too_many_arguments)]
    fn image_multi_set_all(
        &self,
        py: Python,
        value_id: u64,
        index: u32,
        shape: [usize; 2],
        color: &Bound<'_, PyAny>,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let fill = pyimage::image_color(color)?;
        let (images, header_type) = self.inner_image_multi(value_id)?;
        let header = encode_header(header, header_type)?;
        py.detach(|| {
            images
                .set_all_image(index, shape, fill, header.as_deref(), wait)
                .map_err(PyValueError::new_err)
        })
    }

    #[pyo3(signature = (value_id, index, image, origin, header=None, force=false, max_lines=None, wait=false))]
    #[allow(clippy::too_many_arguments)]
    fn image_multi_update(
        &self,
        py: Python,
        value_id: u64,
        index: u32,
        image: PyBuffer<u8>,
        origin: [u32; 2],
        header: Option<(Bound<PyAny>,)>,
        force: bool,
        max_lines: Option<i64>,
        wait: bool,
    ) -> PyResult<()> {
        let max_lines = pyimage::max_lines(max_lines)?;
        let (images, header_type) = self.inner_image_multi(value_id)?;
        let header = encode_header(header, header_type)?;
        py.detach(|| {
            let image_data = pyimage::image_data(&image)?;
            images
                .update_image(
                    index,
                    &[origin[0] as usize, origin[1] as usize],
                    image_data,
                    header.as_deref(),
                    force,
                    max_lines,
                    wait,
                )
                .map_err(PyValueError::new_err)
        })
    }

    fn image_multi_set_header(
        &self,
        py: Python,
        value_id: u64,
        index: u32,
        header: &Bound<PyAny>,
    ) -> PyResult<()> {
        let (images, header_type) = self.inner_image_multi(value_id)?;
        let header = encode_single_header(header, header_type)?;
        py.detach(|| {
            images
                .set_header(index, &header)
                .map_err(PyValueError::new_err)
        })
    }

    fn image_multi_remove_index(&self, py: Python, value_id: u64, index: u32) -> PyResult<()> {
        py.detach(|| {
            self.inner_image_multi(value_id)?
                .0
                .remove_index(index)
                .map_err(PyValueError::new_err)
        })
    }

    fn image_multi_reset(&self, py: Python, value_id: u64) -> PyResult<()> {
        py.detach(|| {
            self.inner_image_multi(value_id)?
                .0
                .reset_images()
                .map_err(PyValueError::new_err)
        })
    }

    fn image_multi_len(&self, value_id: u64) -> PyResult<usize> {
        Ok(self.inner_image_multi(value_id)?.0.len())
    }

    fn image_multi_contains(&self, value_id: u64, index: u32) -> PyResult<bool> {
        Ok(self.inner_image_multi(value_id)?.0.contains(index))
    }

    fn image_multi_indices(&self, value_id: u64) -> PyResult<Vec<u32>> {
        Ok(self.inner_image_multi(value_id)?.0.indices())
    }

    // data -------------------------------------------------------------
    // A Data method takes its new header as `(header,)`, or `None` to keep
    // the current one; the header is encoded before the GIL is released.
    // A getter returns `None` while the data is not set.
    fn data_get<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
    ) -> PyResult<Option<Bound<'py, PyByteArray>>> {
        Ok(self
            .inner_data(value_id)?
            .0
            .get(|data| data.map(|data| PyByteArray::new(py, data))))
    }

    fn data_get_header<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let (data, header_type) = self.inner_data(value_id)?;
        match data.header(|header| header.map(Bytes::copy_from_slice)) {
            Some(header) => decode_header(py, header, header_type),
            None => Ok(None),
        }
    }

    /// The buffer and its header under one storage lock; the header is decoded
    /// after the lock is released.
    #[allow(clippy::type_complexity)]
    fn data_get_with_header<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
    ) -> PyResult<Option<(Bound<'py, PyByteArray>, Option<Bound<'py, PyAny>>)>> {
        let (data, header_type) = self.inner_data(value_id)?;
        let entry = data.get_with_header(|entry| {
            entry.map(|(data, header)| (PyByteArray::new(py, data), Bytes::copy_from_slice(header)))
        });
        entry
            .map(|(bytes, header)| Ok((bytes, decode_header(py, header, header_type)?)))
            .transpose()
    }

    fn data_is_idle(&self, value_id: u64) -> PyResult<bool> {
        Ok(self.inner_data(value_id)?.0.is_idle())
    }

    #[allow(clippy::too_many_arguments)]
    fn data_set(
        &self,
        py: Python,
        value_id: u64,
        data: &Bound<PyAny>,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let buffer = data_buffer(data)?;
        let (data_value, header_type) = self.inner_data(value_id)?;
        let header = encode_header(header, header_type)?;
        let elements = DataSlice {
            header: header.as_deref(),
            ..data_slice(&buffer, data_value.data_type)?
        };

        py.detach(|| {
            data_value
                .set(elements, wait)
                .map_err(PyValueError::new_err)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn data_add(
        &self,
        py: Python,
        value_id: u64,
        data: &Bound<PyAny>,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let buffer = data_buffer(data)?;
        let (data_value, header_type) = self.inner_data(value_id)?;
        let header = encode_header(header, header_type)?;
        let elements = DataSlice {
            header: header.as_deref(),
            ..data_slice(&buffer, data_value.data_type)?
        };

        py.detach(|| {
            data_value
                .add(elements, wait)
                .map_err(PyValueError::new_err)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn data_replace(
        &self,
        py: Python,
        value_id: u64,
        data: &Bound<PyAny>,
        index: usize,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let buffer = data_buffer(data)?;
        let (data_value, header_type) = self.inner_data(value_id)?;
        let header = encode_header(header, header_type)?;
        let elements = DataSlice {
            header: header.as_deref(),
            ..data_slice(&buffer, data_value.data_type)?
        };

        py.detach(|| {
            data_value
                .replace(elements, index, wait)
                .map_err(PyValueError::new_err)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn data_remove(
        &self,
        py: Python,
        value_id: u64,
        index: usize,
        count: usize,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let (data_value, header_type) = self.inner_data(value_id)?;
        let header = encode_header(header, header_type)?;
        py.detach(|| {
            data_value
                .remove(index, count, header.as_deref(), wait)
                .map_err(PyValueError::new_err)
        })
    }

    fn data_clear(
        &self,
        py: Python,
        value_id: u64,
        header: Option<(Bound<PyAny>,)>,
    ) -> PyResult<()> {
        let (data_value, header_type) = self.inner_data(value_id)?;
        let header = encode_header(header, header_type)?;
        py.detach(|| {
            data_value
                .clear(header.as_deref())
                .map_err(PyValueError::new_err)
        })
    }

    fn data_set_header(&self, py: Python, value_id: u64, header: &Bound<PyAny>) -> PyResult<()> {
        let (data_value, header_type) = self.inner_data(value_id)?;
        let header = encode_single_header(header, header_type)?;
        py.detach(|| {
            data_value
                .set_header(&header)
                .map_err(PyValueError::new_err)
        })
    }

    fn data_reset(&self, py: Python, value_id: u64) -> PyResult<()> {
        py.detach(|| {
            self.inner_data(value_id)?
                .0
                .reset()
                .map_err(PyValueError::new_err)
        })
    }

    // data take -------------------------------------------------------
    #[allow(clippy::too_many_arguments)]
    fn data_take_set(
        &self,
        py: Python,
        value_id: u64,
        data: &Bound<PyAny>,
        blocking: bool,
        cache: bool,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let buffer = data_buffer(data)?;
        let (data_value, header_type) = self.inner_data_take(value_id)?;
        let header = encode_header(header, header_type)?;
        let elements = DataSlice {
            header: header.as_deref(),
            ..data_slice(&buffer, data_value.data_type)?
        };

        py.detach(|| {
            data_value
                .set(elements, blocking, cache, wait)
                .map_err(PyValueError::new_err)
        })
    }

    fn data_take_is_idle(&self, value_id: u64) -> PyResult<bool> {
        Ok(self.inner_data_take(value_id)?.0.is_idle())
    }

    // data multi -------------------------------------------------------
    fn data_multi_get<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
        index: u32,
    ) -> PyResult<Bound<'py, PyByteArray>> {
        let (data_multi, _) = self.inner_data_multi(value_id)?;
        data_multi.get(index, |data| match data {
            Some(data) => Ok(PyByteArray::new(py, data)),
            None => Err(PyValueError::new_err("DataMulti index not found.")),
        })
    }

    fn data_multi_get_header<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
        index: u32,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let (data_multi, header_type) = self.inner_data_multi(value_id)?;
        let header = data_multi
            .header(index, |header| header.map(Bytes::copy_from_slice))
            .ok_or_else(|| PyValueError::new_err("DataMulti index not found."))?;
        decode_header(py, header, header_type)
    }

    /// The buffer at `index` and its header under one storage lock; the
    /// header is decoded after the lock is released.
    fn data_multi_get_with_header<'py>(
        &self,
        py: Python<'py>,
        value_id: u64,
        index: u32,
    ) -> PyResult<(Bound<'py, PyByteArray>, Option<Bound<'py, PyAny>>)> {
        let (data_multi, header_type) = self.inner_data_multi(value_id)?;
        let (bytes, header) = data_multi
            .get_with_header(index, |entry| {
                entry.map(|(data, header)| {
                    (PyByteArray::new(py, data), Bytes::copy_from_slice(header))
                })
            })
            .ok_or_else(|| PyValueError::new_err("DataMulti index not found."))?;
        Ok((bytes, decode_header(py, header, header_type)?))
    }

    #[pyo3(signature = (value_id, index=None))]
    fn data_multi_is_idle(&self, value_id: u64, index: Option<u32>) -> PyResult<bool> {
        let data = self.inner_data_multi(value_id)?.0;
        Ok(match index {
            Some(index) => data.is_index_idle(index),
            None => data.is_idle(),
        })
    }

    fn data_multi_len(&self, value_id: u64) -> PyResult<usize> {
        Ok(self.inner_data_multi(value_id)?.0.len())
    }

    fn data_multi_contains(&self, value_id: u64, index: u32) -> PyResult<bool> {
        Ok(self.inner_data_multi(value_id)?.0.contains(index))
    }

    fn data_multi_indices(&self, value_id: u64) -> PyResult<Vec<u32>> {
        Ok(self.inner_data_multi(value_id)?.0.indices())
    }

    #[allow(clippy::too_many_arguments)]
    fn data_multi_set(
        &self,
        py: Python,
        value_id: u64,
        index: u32,
        data: &Bound<PyAny>,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let buffer = data_buffer(data)?;
        let (data_value, header_type) = self.inner_data_multi(value_id)?;
        let header = encode_header(header, header_type)?;
        let elements = DataSlice {
            header: header.as_deref(),
            ..data_slice(&buffer, data_value.data_type)?
        };

        py.detach(|| {
            data_value
                .set(index, elements, wait)
                .map_err(PyValueError::new_err)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn data_multi_add(
        &self,
        py: Python,
        value_id: u64,
        index: u32,
        data: &Bound<PyAny>,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let buffer = data_buffer(data)?;
        let (data_value, header_type) = self.inner_data_multi(value_id)?;
        let header = encode_header(header, header_type)?;
        let elements = DataSlice {
            header: header.as_deref(),
            ..data_slice(&buffer, data_value.data_type)?
        };

        py.detach(|| {
            data_value
                .add(index, elements, wait)
                .map_err(PyValueError::new_err)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn data_multi_replace(
        &self,
        py: Python,
        value_id: u64,
        index: u32,
        data: &Bound<PyAny>,
        data_index: usize,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let buffer = data_buffer(data)?;
        let (data_value, header_type) = self.inner_data_multi(value_id)?;
        let header = encode_header(header, header_type)?;
        let elements = DataSlice {
            header: header.as_deref(),
            ..data_slice(&buffer, data_value.data_type)?
        };

        py.detach(|| {
            data_value
                .replace(index, data_index, elements, wait)
                .map_err(PyValueError::new_err)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn data_multi_remove(
        &self,
        py: Python,
        value_id: u64,
        index: u32,
        data_index: usize,
        count: usize,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let (data_value, header_type) = self.inner_data_multi(value_id)?;
        let header = encode_header(header, header_type)?;
        py.detach(|| {
            data_value
                .remove(index, data_index, count, header.as_deref(), wait)
                .map_err(PyValueError::new_err)
        })
    }

    fn data_multi_clear(
        &self,
        py: Python,
        value_id: u64,
        index: u32,
        header: Option<(Bound<PyAny>,)>,
    ) -> PyResult<()> {
        let (data_value, header_type) = self.inner_data_multi(value_id)?;
        let header = encode_header(header, header_type)?;
        py.detach(|| {
            data_value
                .clear(index, header.as_deref())
                .map_err(PyValueError::new_err)
        })
    }

    fn data_multi_set_header(
        &self,
        py: Python,
        value_id: u64,
        index: u32,
        header: &Bound<PyAny>,
    ) -> PyResult<()> {
        let (data_value, header_type) = self.inner_data_multi(value_id)?;
        let header = encode_single_header(header, header_type)?;
        py.detach(|| {
            data_value
                .set_header(index, &header)
                .map_err(PyValueError::new_err)
        })
    }

    fn data_multi_remove_index(&self, py: Python, value_id: u64, index: u32) -> PyResult<()> {
        py.detach(|| {
            self.inner_data_multi(value_id)?
                .0
                .remove_index(index)
                .map_err(PyValueError::new_err)
        })
    }

    fn data_multi_reset(&self, py: Python, value_id: u64) -> PyResult<()> {
        py.detach(|| {
            self.inner_data_multi(value_id)?
                .0
                .reset()
                .map_err(PyValueError::new_err)
        })
    }

    // data multi take --------------------------------------------------
    #[allow(clippy::too_many_arguments)]
    fn data_multi_take_set(
        &self,
        py: Python,
        value_id: u64,
        index: u32,
        data: &Bound<PyAny>,
        blocking: bool,
        cache: bool,
        header: Option<(Bound<PyAny>,)>,
        wait: bool,
    ) -> PyResult<()> {
        let buffer = data_buffer(data)?;
        let (data_value, header_type) = self.inner_data_multi_take(value_id)?;
        let header = encode_header(header, header_type)?;
        let elements = DataSlice {
            header: header.as_deref(),
            ..data_slice(&buffer, data_value.data_type)?
        };

        py.detach(|| {
            data_value
                .set(index, elements, blocking, cache, wait)
                .map_err(PyValueError::new_err)
        })
    }

    #[pyo3(signature = (value_id, index=None))]
    fn data_multi_take_is_idle(&self, value_id: u64, index: Option<u32>) -> PyResult<bool> {
        let take = self.inner_data_multi_take(value_id)?.0;
        Ok(match index {
            Some(index) => take.is_index_idle(index),
            None => take.is_idle(),
        })
    }

    fn data_multi_take_remove_index(&self, py: Python, value_id: u64, index: u32) -> PyResult<()> {
        py.detach(|| {
            self.inner_data_multi_take(value_id)?
                .0
                .remove_index(index)
                .map_err(PyValueError::new_err)
        })
    }

    fn data_multi_take_reset(&self, py: Python, value_id: u64) -> PyResult<()> {
        py.detach(|| {
            self.inner_data_multi_take(value_id)?
                .0
                .reset()
                .map_err(PyValueError::new_err)
        })
    }

    // add states -------------------------------------------------------
    // ------------------------------------------------------------------
    fn add_value(
        &self,
        py: Python,
        name: String,
        object_type: &Bound<PyObjectClass>,
        initial_value: &Bound<PyAny>,
        queue: bool,
    ) -> PyResult<u64> {
        let object_type = object_type.borrow().object_type.clone_py(py);
        let type_id = object_type.get_core_type(py)?.get_hash();

        let mut creator = ValueCreator::new();
        pyparsing::serialize_py(initial_value, &object_type, &mut creator)?;
        let data = creator.finalize();

        let value_id = self
            .server
            .write()
            .add_value(&name, type_id, data, queue)
            .map_err(|e| {
                pyo3::exceptions::PyValueError::new_err(format!("Failed to add Value: {}", e))
            })?;

        if let Some(types_map) = self.temps.write().as_mut() {
            types_map.insert(value_id, object_type);
        }
        Ok(value_id)
    }

    fn add_value_take(
        &self,
        py: Python,
        name: String,
        object_type: &Bound<PyObjectClass>,
    ) -> PyResult<u64> {
        let object_type = object_type.borrow().object_type.clone_py(py);
        let type_id = object_type.get_core_type(py)?.get_hash();

        let value_id = self
            .server
            .write()
            .add_value_take(&name, type_id)
            .map_err(|e| {
                pyo3::exceptions::PyValueError::new_err(format!("Failed to add ValueTake: {}", e))
            })?;

        if let Some(types_map) = self.temps.write().as_mut() {
            types_map.insert(value_id, object_type);
        }
        Ok(value_id)
    }

    fn add_static(
        &self,
        py: Python,
        name: String,
        object_type: &Bound<PyObjectClass>,
        initial_value: &Bound<PyAny>,
    ) -> PyResult<u64> {
        let object_type = object_type.borrow().object_type.clone_py(py);
        let type_id = object_type.get_hash(py)?;

        let mut creator = ValueCreator::new();
        pyparsing::serialize_py(initial_value, &object_type, &mut creator)?;
        let data = creator.finalize();

        let value_id = self
            .server
            .write()
            .add_static(&name, type_id, data)
            .map_err(|e| PyValueError::new_err(format!("Failed to add Static: {}", e)))?;

        if let Some(types_map) = self.temps.write().as_mut() {
            types_map.insert(value_id, object_type);
        }
        Ok(value_id)
    }

    fn add_signal(
        &self,
        py: Python,
        name: String,
        object_type: &Bound<PyObjectClass>,
        queue: bool,
    ) -> PyResult<u64> {
        let object_type = object_type.borrow().object_type.clone_py(py);
        let type_id = object_type.get_hash(py)?;

        let value_id = self
            .server
            .write()
            .add_signal(&name, type_id, queue)
            .map_err(|e| PyValueError::new_err(format!("Failed to add Signal: {}", e)))?;

        if let Some(types_map) = self.temps.write().as_mut() {
            types_map.insert(value_id, object_type);
        }
        Ok(value_id)
    }

    fn add_request(
        &self,
        py: Python,
        name: String,
        request_type: &Bound<PyObjectClass>,
        answer_type: &Bound<PyObjectClass>,
    ) -> PyResult<u64> {
        let request_type = request_type.borrow().object_type.clone_py(py);
        let answer_type = answer_type.borrow().object_type.clone_py(py);
        let req_id = request_type.get_hash(py)?;
        let resp_id = answer_type.get_hash(py)?;

        let value_id = self
            .server
            .write()
            .add_request(&name, req_id, resp_id)
            .map_err(|e| PyValueError::new_err(format!("Failed to add Request: {}", e)))?;

        if let Some(types_map) = self.temps.write().as_mut() {
            types_map.insert(value_id, request_type);
        }
        self.answer_types.write().insert(value_id, answer_type);
        Ok(value_id)
    }

    fn add_query(
        &self,
        py: Python,
        name: String,
        question_type: &Bound<PyObjectClass>,
        answer_type: &Bound<PyObjectClass>,
        capacity: usize,
    ) -> PyResult<u64> {
        let question_type = question_type.borrow().object_type.clone_py(py);
        let answer_type = answer_type.borrow().object_type.clone_py(py);
        let question_id = question_type.get_hash(py)?;
        let answer_id = answer_type.get_hash(py)?;

        let value_id = self
            .server
            .write()
            .add_query(&name, question_id, answer_id, capacity)
            .map_err(|e| PyValueError::new_err(format!("Failed to add Query: {}", e)))?;
        self.query_types
            .write()
            .insert(value_id, (question_type, answer_type));
        Ok(value_id)
    }

    fn add_vec(
        &self,
        py: Python,
        name: String,
        object_type: &Bound<PyObjectClass>,
    ) -> PyResult<u64> {
        let object_type = object_type.borrow().object_type.clone_py(py);
        let type_id = object_type.get_hash(py)?;

        let value_id = self
            .server
            .write()
            .add_vec(&name, type_id)
            .map_err(|e| PyValueError::new_err(format!("Failed to add ValueVec: {}", e)))?;

        if let Some(types_map) = self.temps.write().as_mut() {
            types_map.insert(value_id, object_type);
        }
        Ok(value_id)
    }

    fn add_map(
        &self,
        py: Python,
        name: String,
        key_type: &Bound<PyObjectClass>,
        value_type: &Bound<PyObjectClass>,
    ) -> PyResult<u64> {
        let key_object_type = key_type.borrow().object_type.clone_py(py);
        let value_object_type = value_type.borrow().object_type.clone_py(py);

        let type_id = ObjectType::map_hash(
            &key_object_type.get_core_type(py)?,
            &value_object_type.get_core_type(py)?,
        );
        let object_type = PyObjectType::Map(Box::new(key_object_type), Box::new(value_object_type));

        let value_id = self
            .server
            .write()
            .add_map(&name, type_id)
            .map_err(|e| PyValueError::new_err(format!("Failed to add ValueMap: {}", e)))?;

        if let Some(types_map) = self.temps.write().as_mut() {
            types_map.insert(value_id, object_type);
        }
        Ok(value_id)
    }

    fn add_image(
        &self,
        py: Python,
        name: String,
        header: Option<&Bound<PyObjectClass>>,
        low_priority: bool,
    ) -> PyResult<u64> {
        let header = header.map(|header| header.borrow().object_type.clone_py(py));
        let header_type = header_type(py, header.as_ref())?;
        let value_id = self
            .server
            .write()
            .add_image(&name, header_type, low_priority)
            .map_err(|e| PyValueError::new_err(format!("Failed to add Image: {}", e)))?;
        self.keep_header_type(value_id, header);
        Ok(value_id)
    }

    fn add_image_multi(
        &self,
        py: Python,
        name: String,
        header: Option<&Bound<PyObjectClass>>,
        low_priority: bool,
    ) -> PyResult<u64> {
        let header = header.map(|header| header.borrow().object_type.clone_py(py));
        let header_type = header_type(py, header.as_ref())?;
        let value_id = self
            .server
            .write()
            .add_image_multi(&name, header_type, low_priority)
            .map_err(|e| PyValueError::new_err(format!("Failed to add ImageMulti: {}", e)))?;
        self.keep_header_type(value_id, header);
        Ok(value_id)
    }

    fn add_data(
        &self,
        py: Python,
        name: String,
        data_type: u8,
        header: Option<&Bound<PyObjectClass>>,
        low_priority: bool,
    ) -> PyResult<u64> {
        let header = header.map(|header| header.borrow().object_type.clone_py(py));
        let header_type = header_type(py, header.as_ref())?;
        let value_id = self
            .server
            .write()
            .add_data(&name, data_type, header_type, low_priority)
            .map_err(|e| PyValueError::new_err(format!("Failed to add Data: {}", e)))?;
        self.keep_header_type(value_id, header);
        Ok(value_id)
    }

    fn add_data_multi(
        &self,
        py: Python,
        name: String,
        data_type: u8,
        header: Option<&Bound<PyObjectClass>>,
        low_priority: bool,
    ) -> PyResult<u64> {
        let header = header.map(|header| header.borrow().object_type.clone_py(py));
        let header_type = header_type(py, header.as_ref())?;
        let value_id = self
            .server
            .write()
            .add_data_multi(&name, data_type, header_type, low_priority)
            .map_err(|e| PyValueError::new_err(format!("Failed to add DataMulti: {}", e)))?;
        self.keep_header_type(value_id, header);
        Ok(value_id)
    }

    // file transfers -----------------------------------------------------

    #[pyo3(signature = (value_id, path, name, meta, wait, timeout))]
    #[allow(clippy::too_many_arguments)]
    fn transfer_send_file(
        &self,
        py: Python,
        value_id: u64,
        path: PathBuf,
        name: Option<String>,
        meta: Option<(Bound<PyAny>,)>,
        wait: bool,
        timeout: Option<f64>,
    ) -> PyResult<PyTransferHandle> {
        let (engine, meta_type) = self.transfer_endpoint(value_id, true)?;
        let target = SendTarget {
            engine,
            endpoint: value_id,
            meta_type,
        };
        pytransfer::send(py, target, Offer::File(path, name), meta, wait, timeout)
    }

    #[pyo3(signature = (value_id, paths, name, root, meta, wait, timeout))]
    #[allow(clippy::too_many_arguments)]
    fn transfer_send_files(
        &self,
        py: Python,
        value_id: u64,
        paths: Vec<PathBuf>,
        name: String,
        root: Option<PathBuf>,
        meta: Option<(Bound<PyAny>,)>,
        wait: bool,
        timeout: Option<f64>,
    ) -> PyResult<PyTransferHandle> {
        let (engine, meta_type) = self.transfer_endpoint(value_id, true)?;
        let target = SendTarget {
            engine,
            endpoint: value_id,
            meta_type,
        };
        let offer = Offer::Files(paths, name, root);
        pytransfer::send(py, target, offer, meta, wait, timeout)
    }

    #[pyo3(signature = (value_id, data, name, meta, wait, timeout))]
    #[allow(clippy::too_many_arguments)]
    fn transfer_send_bytes(
        &self,
        py: Python,
        value_id: u64,
        data: &Bound<PyAny>,
        name: String,
        meta: Option<(Bound<PyAny>,)>,
        wait: bool,
        timeout: Option<f64>,
    ) -> PyResult<PyTransferHandle> {
        let buffer = data_buffer(data)?;
        let bytes = contiguous_bytes(&buffer)?.to_vec();
        drop(buffer);
        let (engine, meta_type) = self.transfer_endpoint(value_id, true)?;
        let target = SendTarget {
            engine,
            endpoint: value_id,
            meta_type,
        };
        pytransfer::send(py, target, Offer::Bytes(bytes, name), meta, wait, timeout)
    }

    /// The most recent transfer of a `Download` (`download`) or `Upload`.
    fn transfer_last(
        &self,
        py: Python,
        value_id: u64,
        download: bool,
    ) -> PyResult<Option<PyTransferHandle>> {
        let (engine, meta_type) = self.transfer_endpoint(value_id, download)?;
        Ok(engine
            .last(value_id)
            .map(|shared| PyTransferHandle::new(py, shared, meta_type)))
    }

    /// Takes the offer waiting on an `Upload`, once.
    fn transfer_take_offer(&self, py: Python, value_id: u64) -> PyResult<Option<PyTransferOffer>> {
        let (engine, meta_type) = self.transfer_endpoint(value_id, false)?;
        Ok(engine
            .take_offer(value_id)
            .map(|offer| PyTransferOffer::new(py, offer, meta_type)))
    }

    /// Adds (`present`) or removes the receiver of an `Upload`'s offers.
    fn transfer_set_receiver(&self, value_id: u64, present: bool) -> PyResult<()> {
        let (engine, _) = self.transfer_endpoint(value_id, false)?;
        engine.set_receiver(value_id, present);
        Ok(())
    }

    /// The client of the server event `id` whose callbacks are running:
    /// a connect, a disconnect or a client message; `None` outside of them.
    fn client_event(&self, id: u64) -> Option<PyClientInfo> {
        self.signals
            .attachment(id)
            .and_then(|attachment| attachment.downcast::<ClientInfo>().ok())
            .map(|client| PyClientInfo::new((*client).clone()))
    }

    /// The connect request the connect-request callbacks are running for;
    /// `None` outside of them.
    fn connect_request(&self) -> Option<PyConnectRequest> {
        self.signals
            .attachment(signals::ON_CONNECT_REQUEST_ID)
            .and_then(|attachment| attachment.downcast::<Request>().ok())
            .map(PyConnectRequest::new)
    }

    /// The finished transfer of the event the endpoint's callbacks are
    /// running for; `None` outside of them.
    fn transfer_finished(
        &self,
        py: Python,
        value_id: u64,
        download: bool,
    ) -> PyResult<Option<PyTransferHandle>> {
        let (_, meta_type) = self.transfer_endpoint(value_id, download)?;
        let finished = finished_transfer(&self.signals, value_id);
        Ok(finished.map(|shared| PyTransferHandle::new(py, shared, meta_type)))
    }

    fn add_download(
        &self,
        py: Python,
        name: String,
        meta: Option<&Bound<PyObjectClass>>,
    ) -> PyResult<u64> {
        self.add_transfer(py, name, meta, true)
    }

    fn add_upload(
        &self,
        py: Python,
        name: String,
        meta: Option<&Bound<PyObjectClass>>,
    ) -> PyResult<u64> {
        self.add_transfer(py, name, meta, false)
    }

    fn add_data_take(
        &self,
        py: Python,
        name: String,
        data_type: u8,
        header: Option<&Bound<PyObjectClass>>,
        low_priority: bool,
    ) -> PyResult<u64> {
        let header = header.map(|header| header.borrow().object_type.clone_py(py));
        let header_type = header_type(py, header.as_ref())?;
        let value_id = self
            .server
            .write()
            .add_data_take(&name, data_type, header_type, low_priority)
            .map_err(|e| PyValueError::new_err(format!("Failed to add DataTake: {}", e)))?;
        self.keep_header_type(value_id, header);
        Ok(value_id)
    }

    fn add_data_multi_take(
        &self,
        py: Python,
        name: String,
        data_type: u8,
        header: Option<&Bound<PyObjectClass>>,
        low_priority: bool,
    ) -> PyResult<u64> {
        let header = header.map(|header| header.borrow().object_type.clone_py(py));
        let header_type = header_type(py, header.as_ref())?;
        let value_id = self
            .server
            .write()
            .add_data_multi_take(&name, data_type, header_type, low_priority)
            .map_err(|e| PyValueError::new_err(format!("Failed to add DataMultiTake: {}", e)))?;
        self.keep_header_type(value_id, header);
        Ok(value_id)
    }
}

/// The error of a Vec operation: a missing index is an `IndexError`, as for a
/// Python list; anything else, such as an oversized item, a `ValueError`.
fn list_error(error: impl Into<String>) -> PyErr {
    let error = error.into();
    if error == "Index out of bounds" {
        PyIndexError::new_err("list index out of range")
    } else {
        PyValueError::new_err(error)
    }
}

/// The index of a Vec item as Python passed it. One too large for `isize` is
/// an `IndexError` with the message of a Python list, not the
/// `OverflowError` of the conversion.
fn item_index(index: &Bound<PyAny>) -> PyResult<isize> {
    index.extract::<isize>().map_err(|error| {
        if error.is_instance_of::<PyOverflowError>(index.py()) {
            PyIndexError::new_err("cannot fit 'int' into an index-sized integer")
        } else {
            error
        }
    })
}

/// The `KeyError` for a key that a Map does not hold. The key is wrapped in a
/// tuple, or Python would take a tuple key for the arguments of the error and
/// a `None` key for no argument at all.
fn missing_key(key: &Bound<PyAny>) -> PyErr {
    PyKeyError::new_err((key.clone().unbind(),))
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use pyo3::IntoPyObjectExt;
    use pyo3::types::PyBytes;
    use tokio_tungstenite::tungstenite::{self, Message};

    use super::*;
    use crate::protocol::ClientHeader;
    use crate::python::pytypes::{EMP, STR, U8, U16, U32, opt, tu};

    /// A missing key is the only argument of its `KeyError`, also when it is
    /// a tuple or `None`, which Python would otherwise unpack.
    #[test]
    fn a_missing_map_key_is_the_argument_of_its_key_error() {
        Python::initialize();
        Python::attach(|py| {
            let core = StateServerCore::new(
                None,
                None,
                None,
                Vec::new(),
                1,
                0,
                0,
                5.0,
                false,
                None,
                None,
            )
            .unwrap();
            let class = |object_type: PyObjectClass| Bound::new(py, object_type).unwrap();
            let pair = class(tu(py, vec![class(U8), class(STR)]).unwrap());
            let optional = class(opt(py, &class(U16)));
            let pairs = core
                .add_map(py, "root.pairs".to_string(), &pair, &class(U32))
                .unwrap();
            let optionals = core
                .add_map(py, "root.optionals".to_string(), &optional, &class(U32))
                .unwrap();
            core.finalize(py).unwrap();

            let tuple_key = (1u8, "a").into_bound_py_any(py).unwrap();
            let none_key = py.None().into_bound(py);
            for (id, key) in [(pairs, tuple_key), (optionals, none_key)] {
                assert!(!core.map_contains(id, &key).unwrap());
                for error in [
                    core.map_get_item(py, id, &key).unwrap_err(),
                    core.map_del_item(py, id, &key).unwrap_err(),
                ] {
                    assert!(error.is_instance_of::<PyKeyError>(py), "{error}");
                    let args = error.value(py).getattr("args").unwrap();
                    assert!(args.eq((key.clone(),)).unwrap(), "{args}");
                }

                // A key the map holds is found and returned as before.
                let value = 7u32.into_bound_py_any(py).unwrap();
                core.map_set_item(id, &key, &value).unwrap();
                assert!(core.map_contains(id, &key).unwrap());
                assert!(core.map_get_item(py, id, &key).unwrap().eq(&value).unwrap());
                assert!(core.map_del_item(py, id, &key).unwrap().eq(&value).unwrap());
            }
        });
    }

    /// A raw client that completes the handshake and never acknowledges.
    fn silent_client(port: u16) -> tungstenite::WebSocket<TcpStream> {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let (mut socket, _) =
            tungstenite::client(format!("ws://127.0.0.1:{port}"), stream).unwrap();
        let bytes = crate::protocol::handshake_frame(
            crate::PROTOCOL_VERSION,
            None,
            None,
            crate::protocol::Role::Active,
            "",
        );
        socket.send(Message::Binary(bytes.into())).unwrap();
        socket
    }

    /// A started server with one `u8` DataMulti and a connected silent client.
    fn silent_session() -> (
        Arc<Py<StateServerCore>>,
        u64,
        tungstenite::WebSocket<TcpStream>,
    ) {
        Python::initialize();
        let core = Python::attach(|py| {
            let core = StateServerCore::new(
                None,
                None,
                None,
                Vec::new(),
                1,
                0,
                0,
                5.0,
                false,
                None,
                None,
            )
            .unwrap();
            Py::new(py, core).unwrap()
        });
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let id = Python::attach(|py| {
            let server = core.borrow(py);
            let id = server
                .add_data_multi(py, "root.data".to_string(), 0, None, false)
                .unwrap();
            server.finalize(py).unwrap();
            server.start(py, port, Some([127, 0, 0, 1]), None).unwrap();
            id
        });
        let client = silent_client(port);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !Python::attach(|py| core.borrow(py).is_connected()) {
            assert!(Instant::now() < deadline, "timed out: client connection");
            thread::sleep(Duration::from_millis(10));
        }
        (Arc::new(core), id, client)
    }

    /// A control that waits behind a producer must release the GIL, or every
    /// other Python thread stalls until the client acknowledges.
    #[test]
    fn data_multi_controls_release_the_gil_while_waiting() {
        if crate::test_support::isolated() {
            return;
        }
        type Control = fn(&StateServerCore, Python, u64) -> PyResult<()>;
        let controls: [(&str, Control); 3] = [
            ("clear", |server, py, id| {
                server.data_multi_clear(py, id, 0, None)
            }),
            ("remove_index", |server, py, id| {
                server.data_multi_remove_index(py, id, 0)
            }),
            ("reset", |server, py, id| server.data_multi_reset(py, id)),
        ];
        for (name, control) in controls {
            let (core, id, client) = silent_session();

            // The second set waits for an acknowledgement that never comes.
            let producer = {
                let core = core.clone();
                thread::spawn(move || {
                    Python::attach(|py| {
                        let server = core.borrow(py);
                        let data = PyBytes::new(py, &[1, 2, 3]);
                        server.data_multi_set(py, id, 0, data.as_any(), None, false)?;
                        server.data_multi_set(py, id, 0, data.as_any(), None, false)
                    })
                })
            };
            thread::sleep(Duration::from_millis(300));
            let waiting = {
                let core = core.clone();
                thread::spawn(move || Python::attach(|py| control(&core.borrow(py), py, id)))
            };
            thread::sleep(Duration::from_millis(300));

            let (tx, rx) = mpsc::channel();
            thread::spawn(move || Python::attach(|_| tx.send(()).unwrap()));
            assert!(
                rx.recv_timeout(Duration::from_secs(2)).is_ok(),
                "a waiting DataMulti {name} holds the GIL"
            );

            // Closing the connection releases both waits.
            drop(client);
            producer.join().unwrap().unwrap();
            waiting.join().unwrap().unwrap();
            Python::attach(|py| core.borrow(py).stop(py));
        }
    }

    /// A request that does not decode for Python is answered with a
    /// protocol failure by `signal_get`, before it raises, or the client
    /// waits for good.
    #[test]
    fn a_request_that_does_not_decode_is_a_protocol_failure() {
        use crate::protocol::ServerHeader;
        use crate::protocol::request::RequestFailure;

        if crate::test_support::isolated() {
            return;
        }
        Python::initialize();
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (core, id, type_id) = Python::attach(|py| {
            let core = StateServerCore::new(
                None,
                None,
                None,
                Vec::new(),
                1,
                0,
                0,
                5.0,
                false,
                None,
                None,
            )
            .unwrap();
            let text = Bound::new(py, STR).unwrap();
            let id = core
                .add_request(py, "root.request".to_string(), &text, &text)
                .unwrap();
            let type_id = text.borrow().object_type.get_hash(py).unwrap();
            core.finalize(py).unwrap();
            core.request_set_handler(id, true).unwrap();
            core.start(py, port, Some([127, 0, 0, 1]), None).unwrap();
            (core, id, type_id)
        });
        let mut client = silent_client(port);
        client
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // A string of five bytes with one.
        let mut bytes = postcard::to_stdvec(&ClientHeader::Request(id, type_id, 4, 2)).unwrap();
        bytes.extend([5, b'a']);
        client.send(Message::Binary(bytes.into())).unwrap();

        let error = Python::attach(|py| core.signal_get(py, None).err().unwrap());
        assert!(
            Python::attach(|py| error.value(py).hasattr("_egui_value_id").unwrap()),
            "{error}"
        );
        let message = loop {
            let Message::Binary(frame) = client.read().unwrap() else {
                continue;
            };
            let (header, payload) = postcard::take_from_bytes::<ServerHeader>(&frame).unwrap();
            if let ServerHeader::RequestFailed(failed, number, failure, _) = header {
                assert_eq!((failed, number, failure), (id, 4, RequestFailure::Protocol));
                break postcard::from_bytes::<String>(payload).unwrap();
            }
        };
        assert!(
            message.starts_with("the request could not be decoded: "),
            "{message}"
        );
        Python::attach(|py| core.stop(py));
    }

    /// An answer of the client that does not decode for Python returns as a
    /// protocol failure from `query_ask`, and a `()` answer as `None`.
    #[test]
    fn an_answer_that_does_not_decode_is_a_protocol_failure() {
        use crate::protocol::ServerHeader;

        if crate::test_support::isolated() {
            return;
        }
        Python::initialize();
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (core, ids, type_ids) = Python::attach(|py| {
            let core = StateServerCore::new(
                None,
                None,
                None,
                Vec::new(),
                1,
                0,
                0,
                5.0,
                false,
                None,
                None,
            )
            .unwrap();
            let text = Bound::new(py, STR).unwrap();
            let empty = Bound::new(py, EMP).unwrap();
            let text_query = core
                .add_query(py, "root.text".to_string(), &text, &text, 1)
                .unwrap();
            let unit_query = core
                .add_query(py, "root.unit".to_string(), &text, &empty, 1)
                .unwrap();
            let type_ids = (
                text.borrow().object_type.get_hash(py).unwrap(),
                empty.borrow().object_type.get_hash(py).unwrap(),
            );
            core.finalize(py).unwrap();
            core.start(py, port, Some([127, 0, 0, 1]), None).unwrap();
            (
                Arc::new(Py::new(py, core).unwrap()),
                (text_query, unit_query),
                type_ids,
            )
        });
        let mut client = silent_client(port);
        client
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let wait_connected = Instant::now() + Duration::from_secs(5);
        while !Python::attach(|py| core.borrow(py).is_connected()) {
            assert!(Instant::now() < wait_connected, "no connection");
            std::thread::sleep(Duration::from_millis(5));
        }

        let ask = |id: u64| {
            let core = core.clone();
            std::thread::spawn(move || {
                Python::attach(|py| {
                    let question = "q".into_bound_py_any(py).unwrap();
                    let (kind, value) = core
                        .borrow(py)
                        .query_ask(py, id, &question, Some(5.0))
                        .unwrap();
                    (kind, value.repr().unwrap().to_string())
                })
            })
        };
        let question = |client: &mut tungstenite::WebSocket<TcpStream>| loop {
            let Message::Binary(frame) = client.read().unwrap() else {
                continue;
            };
            let mut rest = &frame[..];
            while !rest.is_empty() {
                let (header, size) = ServerHeader::deserialize(rest).unwrap();
                let end = size + header.payload_len() as usize;
                rest = &rest[end..];
                if let ServerHeader::Query(_, _, number, _) = header {
                    return number;
                }
            }
        };

        let asked = ask(ids.0);
        let number = question(&mut client);
        // A string of five bytes with one.
        let mut bytes =
            postcard::to_stdvec(&ClientHeader::QueryAnswer(ids.0, type_ids.0, number, 2)).unwrap();
        bytes.extend([5, b'a']);
        client.send(Message::Binary(bytes.into())).unwrap();
        let (kind, message) = asked.join().unwrap();
        assert_eq!(kind, 5, "{message}");
        assert!(
            message.contains("the answer could not be decoded"),
            "{message}"
        );

        let asked = ask(ids.1);
        let number = question(&mut client);
        let bytes =
            postcard::to_stdvec(&ClientHeader::QueryAnswer(ids.1, type_ids.1, number, 0)).unwrap();
        client.send(Message::Binary(bytes.into())).unwrap();
        assert_eq!(asked.join().unwrap(), (0, "None".to_owned()));
        Python::attach(|py| core.borrow(py).stop(py));
    }
}
