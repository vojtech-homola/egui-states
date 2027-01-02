//! State-handle factories and stable state-layout hashing.

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::State;
use crate::client::contexts::Contexts;
use crate::client::messages::MessageSender;
use crate::client::states::atomics::Atomic;
use crate::client::states::data::{
    Data, DataMulti, UpdateData, UpdateMultiData, data_type_hash, private::GetDataType,
};
use crate::client::states::data_take::{
    DataMultiTake, DataTake, UpdateDataMultiTake, UpdateDataTake,
};
use crate::client::states::file_transfer::{Download, Upload};
use crate::client::states::header::HeaderValue;
use crate::client::states::image::{Image, ImageMulti, ImageTarget, UpdateImage, UpdateImageMulti};
use crate::client::states::initial_value::InitialValue;
use crate::client::states::map::{MapState, UpdateMap};
use crate::client::states::query::{Query, UpdateQuery};
use crate::client::states::request::{Request, UpdateRequest};
use crate::client::states::values::{
    Signal, Static, StaticAtomic, UpdateValue, UpdateValueTake, Value, ValueAtomic, ValueTake,
};
use crate::client::states::vec::{UpdateList, VecState};
use crate::file_transfer::engine::{Engine, Repaint, Role, Side};
use crate::file_transfer::{TransferMeta, meta_type_id};
use crate::hashing::{NoHashMap, StableHasher, generate_value_id};
use crate::typed::{ObjectType, Typed};

#[inline]
pub(crate) fn hash_id_type(hasher: &mut StableHasher, id: u64, type_id: u32, hash_id: u8) {
    id.hash(hasher);
    type_id.hash(hasher);
    hash_id.hash(hasher);
}

#[inline]
pub(crate) fn hash_id(hasher: &mut StableHasher, id: u64) {
    id.hash(hasher);
}

#[inline]
pub(crate) fn hash_id_kind(hasher: &mut StableHasher, id: u64, hash_id: u8) {
    id.hash(hasher);
    hash_id.hash(hasher);
}

/// Hashes an `Image` with header `H` into the layout hash. An image without a
/// header keeps the layout hash it had before images had headers.
pub(crate) fn hash_image<H: HeaderValue>(hasher: &mut StableHasher, id: u64) {
    match H::get_type() {
        ObjectType::Empty => hash_id(hasher, id),
        header => hash_id_type(hasher, id, header.get_hash(), IMAGE_HASH_ID),
    }
}

/// Hashes an `ImageMulti` with header `H` into the layout hash, as
/// [`hash_image`] does.
pub(crate) fn hash_image_multi<H: HeaderValue>(hasher: &mut StableHasher, id: u64) {
    match H::get_type() {
        ObjectType::Empty => hash_id_kind(hasher, id, IMAGE_MULTI_HASH_ID),
        header => hash_id_type(hasher, id, header.get_hash(), IMAGE_MULTI_HASH_ID),
    }
}

/// Factory used by [`State::new`](crate::State::new) to register client states.
///
/// Applications normally receive an implementation through a derived
/// [`State`](derive@crate::State) implementation instead of implementing this
/// trait themselves. Every `name` becomes one segment below the current state
/// path (for example, `counter` below the root becomes `root.counter`) and must
/// be unique among siblings.
pub trait StatesCreator {
    /// Creates a nested state group under `name`.
    fn substate<S: State>(&mut self, name: &str) -> S;

    /// Creates a synchronized read/write value with an initial client value.
    fn value<T>(&mut self, name: &'static str, value: T) -> Value<T>
    where
        T: for<'a> Deserialize<'a>
            + Serialize
            + Typed
            + InitialValue
            + Send
            + Sync
            + Clone
            + 'static;

    /// Creates a one-shot value received by and consumed on the client.
    fn value_take<T>(&mut self, name: &'static str) -> ValueTake<T>
    where
        T: for<'a> Deserialize<'a> + Serialize + Typed + Send + Sync + 'static;

    /// Creates an atomic synchronized read/write value.
    fn atomic<T>(&mut self, name: &'static str, value: T) -> ValueAtomic<T>
    where
        T: for<'a> Deserialize<'a>
            + Serialize
            + Typed
            + InitialValue
            + Send
            + Sync
            + Clone
            + Atomic
            + 'static;

    /// Creates a server-controlled value that is read-only on the client.
    fn add_static<T>(&mut self, name: &'static str, value: T) -> Static<T>
    where
        T: for<'a> Deserialize<'a>
            + Serialize
            + Typed
            + InitialValue
            + Clone
            + Send
            + Sync
            + 'static;

    /// Creates an atomic server-controlled value that is read-only on the client.
    fn static_atomic<T>(&mut self, name: &'static str, value: T) -> StaticAtomic<T>
    where
        T: for<'a> Deserialize<'a>
            + Serialize
            + Typed
            + InitialValue
            + Clone
            + Send
            + Sync
            + Atomic
            + 'static;

    /// Creates a client-to-server event carrying values of type `T`.
    fn signal<T>(&mut self, name: &'static str) -> Signal<T>
    where
        T: Serialize + Typed + Clone + Send + Sync + 'static;

    /// Creates a client-to-server request with values of type `Req`, answered
    /// by the server's handler with a value of type `Resp`.
    fn request<Req, Resp>(&mut self, name: &'static str) -> Request<Req, Resp>
    where
        Req: Serialize + Typed + Send + Sync + 'static,
        Resp: for<'a> Deserialize<'a> + Typed + Send + Sync + 'static;

    /// Creates a server-to-client question with values of type `Req`,
    /// answered by the UI with a value of type `Resp`.
    fn query<Req, Resp>(&mut self, name: &'static str) -> Query<Req, Resp>
    where
        Req: for<'a> Deserialize<'a> + Typed + Send + Sync + 'static,
        Resp: Serialize + Typed + Send + Sync + 'static;

    /// Creates a server-controlled egui image texture with header type `H`;
    /// `()` means no header.
    fn image<H: HeaderValue>(&mut self, name: &'static str) -> Image<H>;

    /// Creates server-controlled egui image textures indexed by `u32` keys,
    /// each with a header of type `H`; `()` means no header.
    fn image_multi<H: HeaderValue>(&mut self, name: &'static str) -> ImageMulti<H>;

    /// Creates a server-controlled key/value collection.
    fn map<K, V>(&mut self, name: &'static str) -> MapState<K, V>
    where
        K: Hash + Eq + Clone + for<'a> Deserialize<'a> + Send + Sync + Typed + 'static,
        V: Clone + for<'a> Deserialize<'a> + Send + Sync + Typed + 'static;

    /// Creates a server-controlled vector collection.
    fn vec<T>(&mut self, name: &'static str) -> VecState<T>
    where
        T: Clone + for<'a> Deserialize<'a> + Send + Sync + Typed + 'static;

    #[allow(private_bounds)]
    /// Creates a contiguous server-controlled numeric buffer, with the header type `H` (`()` for none).
    fn data<T, H>(&mut self, name: &'static str) -> Data<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue;

    #[allow(private_bounds)]
    /// Creates keyed server-controlled numeric buffers, with the header type `H` (`()` for none).
    fn data_multi<T, H>(&mut self, name: &'static str) -> DataMulti<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue;

    #[allow(private_bounds)]
    /// Creates a one-shot numeric buffer consumed by the client, with the header type `H` (`()` for none).
    fn data_take<T, H>(&mut self, name: &'static str) -> DataTake<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue;

    #[allow(private_bounds)]
    /// Creates keyed one-shot numeric buffers consumed by the client, with the header type `H` (`()` for none).
    fn data_multi_take<T, H>(&mut self, name: &'static str) -> DataMultiTake<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue;

    /// Creates an endpoint that receives files from the server, with the
    /// metadata type `M` (`()` for none).
    fn download<M: TransferMeta>(&mut self, name: &'static str) -> Download<M>;

    /// Creates an endpoint that sends files to the server, with the metadata
    /// type `M` (`()` for none).
    fn upload<M: TransferMeta>(&mut self, name: &'static str) -> Upload<M>;

    /// Creates the states that `f` makes with low send priority.
    ///
    /// The server sends their transfers in a lane of their own, only while no
    /// other state has a message waiting and a window of their data at a
    /// time, so small states do not wait behind them. In exchange, a change
    /// of another state made after a change of one of them can reach the
    /// client first. It applies to images, data and data takes, also inside
    /// substates `f` creates; other states are created as usual. The client
    /// behaves the same either way. The derive spells it
    /// `#[state(low_priority)]`.
    fn low_priority<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R
    where
        Self: Sized,
    {
        f(self)
    }

    /// Creates the values, signals and one-shot values that `f` makes in
    /// queue mode.
    ///
    /// Server callbacks then receive every change a client makes with
    /// `set_signal`, and every event of a signal, in arrival order. By
    /// default they receive only the latest change made while they are busy.
    /// A [`ValueTake`] keeps up to [`VALUE_TAKE_QUEUE`] untaken values in
    /// arrival order instead of only the latest. On a [`Query`] it sets how
    /// many questions of the server's `send()` are stored at once to
    /// [`QUERY_QUEUE`] instead of 1. It applies to the states `f` creates
    /// itself, not to those of substates. The derive spells it
    /// `#[state(queue)]`.
    ///
    /// [`VALUE_TAKE_QUEUE`]: crate::VALUE_TAKE_QUEUE
    /// [`QUERY_QUEUE`]: crate::QUERY_QUEUE
    fn queue<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R
    where
        Self: Sized,
    {
        f(self)
    }

    /// Creates the one-shot values that `f` makes with a queue of up to
    /// `capacity` untaken values, at least one, as
    /// [`queue`](Self::queue) does with its default capacity. On a [`Query`]
    /// it sets how many questions of the server's `send()` are stored at
    /// once to `capacity`. Other states are not affected. The derive spells
    /// it `#[state(queue = N)]`.
    fn queue_capacity<R>(&mut self, capacity: usize, f: impl FnOnce(&mut Self) -> R) -> R
    where
        Self: Sized,
    {
        let _ = capacity;
        f(self)
    }
}

/// A client state the receive task updates.
#[derive(Clone)]
pub(crate) enum ClientState {
    Value(Arc<dyn UpdateValue>),
    ValueTake(Arc<dyn UpdateValueTake>),
    Static(Arc<dyn UpdateValue>),
    Data(Arc<dyn UpdateData>),
    DataTake(Arc<dyn UpdateDataTake>),
    DataMulti(Arc<dyn UpdateMultiData>),
    DataMultiTake(Arc<dyn UpdateDataMultiTake>),
    Image(Arc<dyn UpdateImage>),
    ImageMulti(Arc<dyn UpdateImageMulti>),
    Map(Arc<dyn UpdateMap>),
    Vec(Arc<dyn UpdateList>),
    Request(Arc<dyn UpdateRequest>),
    Query(Arc<dyn UpdateQuery>),
}

/// Typed lookups; a state of another kind is reported like a missing one.
macro_rules! lookups {
    ($($name:ident: $variant:ident => $ty:ty),* $(,)?) => {
        $(
            pub(crate) fn $name(&self, id: u64) -> Option<&$ty> {
                match self.states.get(&id) {
                    Some(ClientState::$variant(state)) => Some(state),
                    _ => None,
                }
            }
        )*
    };
}

/// Every client state, by id.
///
/// A hand-written `State` that registers one path under two kinds keeps only
/// the last; a generated server refuses such a layout anyway.
#[derive(Clone)]
pub(crate) struct ValuesList {
    pub(crate) states: NoHashMap<u64, ClientState>,
    /// The engine of the file transfer endpoints.
    pub(crate) transfers: Engine,
    /// Whether the client has an accepted connection; requests read it when
    /// they are sent.
    connected: Arc<AtomicBool>,
}

impl ValuesList {
    fn new(transfers: Engine, connected: Arc<AtomicBool>) -> Self {
        Self {
            states: NoHashMap::default(),
            transfers,
            connected,
        }
    }

    lookups! {
        value: Value => Arc<dyn UpdateValue>,
        value_take: ValueTake => Arc<dyn UpdateValueTake>,
        static_value: Static => Arc<dyn UpdateValue>,
        data: Data => Arc<dyn UpdateData>,
        data_take: DataTake => Arc<dyn UpdateDataTake>,
        data_multi: DataMulti => Arc<dyn UpdateMultiData>,
        data_multi_take: DataMultiTake => Arc<dyn UpdateDataMultiTake>,
        image: Image => Arc<dyn UpdateImage>,
        image_multi: ImageMulti => Arc<dyn UpdateImageMulti>,
        map: Map => Arc<dyn UpdateMap>,
        vec: Vec => Arc<dyn UpdateList>,
        request: Request => Arc<dyn UpdateRequest>,
        query: Query => Arc<dyn UpdateQuery>,
    }

    /// Drops acknowledgement duties and partial transfers left over from a
    /// closed connection.
    pub(crate) fn disconnected(&self) {
        // Cleared before the requests are failed: a send that sees the
        // connection has locked its request first, so it is failed below.
        self.connected.store(false, Ordering::SeqCst);
        for state in self.states.values() {
            match state {
                ClientState::ValueTake(state) => state.disconnected(),
                ClientState::Data(state) => state.disconnected(),
                ClientState::DataMulti(state) => state.disconnected(),
                ClientState::DataTake(state) => state.disconnected(),
                ClientState::DataMultiTake(state) => state.disconnected(),
                ClientState::Image(state) => state.disconnected(),
                ClientState::ImageMulti(state) => state.disconnected(),
                ClientState::Map(state) => state.disconnected(),
                ClientState::Vec(state) => state.disconnected(),
                ClientState::Request(state) => state.disconnected(),
                ClientState::Query(state) => state.disconnected(),
                ClientState::Value(_) | ClientState::Static(_) => {}
            }
        }
    }

    /// Drops the take values a closed connection left untaken, once a new
    /// connection is accepted and before any of its messages is handled.
    pub(crate) fn connected(&self) {
        for state in self.states.values() {
            match state {
                ClientState::ValueTake(state) => state.connected(),
                ClientState::DataTake(state) => state.connected(),
                ClientState::DataMultiTake(state) => state.connected(),
                _ => {}
            }
        }
        self.connected.store(true, Ordering::SeqCst);
    }
}

/// The full path and id of the state `name` below `parent`.
pub(crate) fn state_path(parent: &str, name: &str) -> (String, u64) {
    let path = format!("{parent}.{name}");
    let id = generate_value_id(&path);
    (path, id)
}

// Stable tags mixed into the layout hash to distinguish state kinds. These
// values are part of the client/server compatibility contract; do not reorder
// or reuse them.
pub(crate) const VALUE_HASH_ID: u8 = 0;
pub(crate) const VALUE_TAKE_HASH_ID: u8 = 1;
pub(crate) const ATOMIC_HASH_ID: u8 = 2;
pub(crate) const STATIC_HASH_ID: u8 = 3;
pub(crate) const STATIC_ATOMIC_HASH_ID: u8 = 4;
pub(crate) const SIGNAL_HASH_ID: u8 = 5;
pub(crate) const MAP_HASH_ID: u8 = 6;
pub(crate) const VEC_HASH_ID: u8 = 7;
pub(crate) const DATA_HASH_ID: u8 = 8;
pub(crate) const DATA_MULTI_HASH_ID: u8 = 9;
pub(crate) const DATA_TAKE_HASH_ID: u8 = 10;
pub(crate) const DATA_MULTI_TAKE_HASH_ID: u8 = 11;
pub(crate) const IMAGE_MULTI_HASH_ID: u8 = 12;
pub(crate) const DOWNLOAD_HASH_ID: u8 = 13;
pub(crate) const UPLOAD_HASH_ID: u8 = 14;
/// Only an `Image` with a header mixes it in; one without keeps hashing its
/// id alone.
pub(crate) const IMAGE_HASH_ID: u8 = 15;
pub(crate) const REQUEST_HASH_ID: u8 = 16;
pub(crate) const QUERY_HASH_ID: u8 = 17;

/// The type hash of a request with the request type `Req` and the answer
/// type `Resp`, for the layout hash.
pub(crate) fn request_hash<Req: Typed, Resp: Typed>() -> u32 {
    Resp::get_type().get_hash_from(Req::get_type().get_hash())
}

/// The type hash of a query with the question type `Req` and the answer type
/// `Resp`, for the layout hash. The capacity is the server's alone and not
/// part of it.
pub(crate) fn query_hash<Req: Typed, Resp: Typed>() -> u32 {
    Resp::get_type().get_hash_from(Req::get_type().get_hash())
}

/// Runtime state factory used internally by [`crate::ClientBuilder`].
pub struct StatesCreatorClient {
    val: ValuesList,
    sender: MessageSender,
    context: Contexts,
    parent: String,
    version_hasher: StableHasher,
    /// The queue capacity of the one-shot values created now, `None` for
    /// none.
    take_queue: Option<usize>,
}

impl StatesCreatorClient {
    pub(crate) fn new(sender: MessageSender, context: impl Into<Contexts>, parent: String) -> Self {
        let context = context.into();
        let repaint_context = context.clone();
        let repaint: Repaint = Arc::new(move |delay| repaint_context.repaint(delay, None));
        let transfers = Engine::new(Side::Client, Some(repaint));
        let values = ValuesList::new(transfers, Arc::new(AtomicBool::new(false)));
        Self::with_values(sender, context, parent, values)
    }

    /// A creator whose states share the transfer engine and the connection
    /// flag of `values`.
    fn with_values(
        sender: MessageSender,
        context: Contexts,
        parent: String,
        values: ValuesList,
    ) -> Self {
        Self {
            val: values,
            sender,
            context,
            parent,
            version_hasher: StableHasher::new(),
            take_queue: None,
        }
    }

    /// Returns the stable layout hash accumulated while constructing states.
    pub fn get_version_hash(&self) -> u64 {
        self.version_hasher.finish()
    }

    pub(crate) fn get_values(self) -> ValuesList {
        let mut val = self.val;
        val.states.shrink_to_fit();
        val
    }
}

impl StatesCreator for StatesCreatorClient {
    fn substate<S: State>(&mut self, name: &str) -> S {
        let parent = format!("{}.{}", self.parent, name);
        let values = ValuesList::new(self.val.transfers.clone(), self.val.connected.clone());
        let mut creator = StatesCreatorClient::with_values(
            self.sender.clone(),
            self.context.clone(),
            parent,
            values,
        );
        let substate = S::new(&mut creator);
        creator
            .version_hasher
            .finish()
            .hash(&mut self.version_hasher);

        self.val.states.extend(creator.val.states);

        substate
    }

    fn value<T>(&mut self, name: &str, value: T) -> Value<T>
    where
        T: for<'a> Deserialize<'a>
            + Serialize
            + Typed
            + InitialValue
            + Send
            + Sync
            + Clone
            + 'static,
    {
        let (name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(&mut self.version_hasher, id, type_id, VALUE_HASH_ID);

        let value = Value::new(name, id, type_id, value, self.sender.clone());

        self.val
            .states
            .insert(id, ClientState::Value(Arc::new(value.clone())));
        value
    }

    fn value_take<T>(&mut self, name: &str) -> ValueTake<T>
    where
        T: for<'a> Deserialize<'a> + Serialize + Typed + Send + Sync + 'static,
    {
        let (name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(&mut self.version_hasher, id, type_id, VALUE_TAKE_HASH_ID);

        let value = ValueTake::new(name, id, type_id, self.take_queue, self.sender.clone());

        self.val
            .states
            .insert(id, ClientState::ValueTake(Arc::new(value.clone())));
        value
    }

    fn atomic<T>(&mut self, name: &str, value: T) -> ValueAtomic<T>
    where
        T: for<'a> Deserialize<'a>
            + Serialize
            + Typed
            + InitialValue
            + Send
            + Sync
            + Clone
            + Atomic
            + 'static,
    {
        let (name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(&mut self.version_hasher, id, type_id, ATOMIC_HASH_ID);

        let value = ValueAtomic::new(name, id, type_id, value, self.sender.clone());

        self.val
            .states
            .insert(id, ClientState::Value(Arc::new(value.clone())));
        value
    }

    fn add_static<T>(&mut self, name: &str, value: T) -> Static<T>
    where
        T: for<'a> Deserialize<'a>
            + Serialize
            + Typed
            + InitialValue
            + Clone
            + Send
            + Sync
            + 'static,
    {
        let (name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(&mut self.version_hasher, id, type_id, STATIC_HASH_ID);

        let value = Static::new(name, type_id, value);

        self.val
            .states
            .insert(id, ClientState::Static(Arc::new(value.clone())));
        value
    }

    fn static_atomic<T>(&mut self, name: &'static str, value: T) -> StaticAtomic<T>
    where
        T: for<'a> Deserialize<'a>
            + Serialize
            + Typed
            + InitialValue
            + Clone
            + Send
            + Sync
            + Atomic
            + 'static,
    {
        let (name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(&mut self.version_hasher, id, type_id, STATIC_ATOMIC_HASH_ID);

        let value = StaticAtomic::new(name, type_id, value);

        self.val
            .states
            .insert(id, ClientState::Static(Arc::new(value.clone())));
        value
    }

    fn image<H: HeaderValue>(&mut self, name: &str) -> Image<H> {
        let (name, id) = state_path(&self.parent, name);
        hash_image::<H>(&mut self.version_hasher, id);

        let value = Image::new(
            name,
            id,
            self.sender.clone(),
            ImageTarget::new(&self.context, self.val.connected.clone()),
        );

        self.val
            .states
            .insert(id, ClientState::Image(Arc::new(value.clone())));
        value
    }

    fn image_multi<H: HeaderValue>(&mut self, name: &str) -> ImageMulti<H> {
        let (name, id) = state_path(&self.parent, name);
        hash_image_multi::<H>(&mut self.version_hasher, id);

        let value = ImageMulti::new(
            name,
            id,
            self.sender.clone(),
            ImageTarget::new(&self.context, self.val.connected.clone()),
        );
        self.val
            .states
            .insert(id, ClientState::ImageMulti(Arc::new(value.clone())));
        value
    }

    fn signal<T>(&mut self, name: &str) -> Signal<T>
    where
        T: Serialize + Typed + Clone + Send + Sync + 'static,
    {
        let (name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(&mut self.version_hasher, id, type_id, SIGNAL_HASH_ID);

        Signal::new(name, id, type_id, self.sender.clone())
    }

    fn request<Req, Resp>(&mut self, name: &str) -> Request<Req, Resp>
    where
        Req: Serialize + Typed + Send + Sync + 'static,
        Resp: for<'a> Deserialize<'a> + Typed + Send + Sync + 'static,
    {
        let (name, id) = state_path(&self.parent, name);
        let type_hash = request_hash::<Req, Resp>();
        hash_id_type(&mut self.version_hasher, id, type_hash, REQUEST_HASH_ID);

        let value = Request::new(
            name,
            id,
            Req::get_type().get_hash(),
            Resp::get_type().get_hash(),
            self.sender.clone(),
            self.val.connected.clone(),
            self.context.clone(),
        );
        self.val
            .states
            .insert(id, ClientState::Request(Arc::new(value.clone())));
        value
    }

    fn query<Req, Resp>(&mut self, name: &str) -> Query<Req, Resp>
    where
        Req: for<'a> Deserialize<'a> + Typed + Send + Sync + 'static,
        Resp: Serialize + Typed + Send + Sync + 'static,
    {
        let (name, id) = state_path(&self.parent, name);
        let type_hash = query_hash::<Req, Resp>();
        hash_id_type(&mut self.version_hasher, id, type_hash, QUERY_HASH_ID);

        let value = Query::new(
            name,
            id,
            Req::get_type().get_hash(),
            Resp::get_type().get_hash(),
            self.sender.clone(),
            self.context.clone(),
        );
        self.val
            .states
            .insert(id, ClientState::Query(Arc::new(value.clone())));
        value
    }

    fn map<K, V>(&mut self, name: &str) -> MapState<K, V>
    where
        K: Hash + Eq + Clone + for<'a> Deserialize<'a> + Send + Sync + Typed + 'static,
        V: Clone + for<'a> Deserialize<'a> + Send + Sync + Typed + 'static,
    {
        let (name, id) = state_path(&self.parent, name);
        let type_id = ObjectType::map_hash(&K::get_type(), &V::get_type());
        hash_id_type(&mut self.version_hasher, id, type_id, MAP_HASH_ID);

        let value = MapState::new(name, type_id);
        self.val
            .states
            .insert(id, ClientState::Map(Arc::new(value.clone())));
        value
    }

    fn vec<T>(&mut self, name: &str) -> VecState<T>
    where
        T: Clone + for<'a> Deserialize<'a> + Send + Sync + Typed + 'static,
    {
        let (name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(&mut self.version_hasher, id, type_id, VEC_HASH_ID);

        let value = VecState::new(name, type_id);

        self.val
            .states
            .insert(id, ClientState::Vec(Arc::new(value.clone())));
        value
    }

    fn data<T, H>(&mut self, name: &str) -> Data<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue,
    {
        let (name, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            data_type_hash::<T, H>(),
            DATA_HASH_ID,
        );

        let data = Data::new(name, id, self.sender.clone());

        self.val
            .states
            .insert(id, ClientState::Data(Arc::new(data.clone())));
        data
    }

    fn data_multi<T, H>(&mut self, name: &'static str) -> DataMulti<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue,
    {
        let (name, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            data_type_hash::<T, H>(),
            DATA_MULTI_HASH_ID,
        );

        let multi_data = DataMulti::new(name, id, self.sender.clone());

        self.val
            .states
            .insert(id, ClientState::DataMulti(Arc::new(multi_data.clone())));
        multi_data
    }

    fn data_take<T, H>(&mut self, name: &'static str) -> DataTake<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue,
    {
        let (name, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            data_type_hash::<T, H>(),
            DATA_TAKE_HASH_ID,
        );

        let data_take = DataTake::new(name, id, self.sender.clone());

        self.val
            .states
            .insert(id, ClientState::DataTake(Arc::new(data_take.clone())));
        data_take
    }

    fn data_multi_take<T, H>(&mut self, name: &'static str) -> DataMultiTake<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue,
    {
        let (name, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            data_type_hash::<T, H>(),
            DATA_MULTI_TAKE_HASH_ID,
        );

        let data_multi_take = DataMultiTake::new(name, id, self.sender.clone());

        self.val.states.insert(
            id,
            ClientState::DataMultiTake(Arc::new(data_multi_take.clone())),
        );
        data_multi_take
    }

    fn download<M: TransferMeta>(&mut self, name: &str) -> Download<M> {
        let (_, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            meta_type_id::<M>(),
            DOWNLOAD_HASH_ID,
        );
        let view = self
            .val
            .transfers
            .register(id, Role::Receive, meta_type_id::<M>())
            .expect("a client endpoint has a view");
        Download::new(id, self.val.transfers.clone(), view)
    }

    fn queue<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.queue_capacity(crate::VALUE_TAKE_QUEUE, f)
    }

    fn queue_capacity<R>(&mut self, capacity: usize, f: impl FnOnce(&mut Self) -> R) -> R {
        let outer = self.take_queue.replace(capacity);
        let result = f(self);
        self.take_queue = outer;
        result
    }

    fn upload<M: TransferMeta>(&mut self, name: &str) -> Upload<M> {
        let (_, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            meta_type_id::<M>(),
            UPLOAD_HASH_ID,
        );
        let view = self
            .val
            .transfers
            .register(id, Role::Send, meta_type_id::<M>())
            .expect("a client endpoint has a view");
        Upload::new(id, self.val.transfers.clone(), view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::states::values::UpdateValueTake;

    /// Fills `value` with `count` values and tells whether the last one
    /// overflowed the queue.
    fn overflows(value: &ValueTake<u8>, count: usize) -> bool {
        let mut overflowed = false;
        for _ in 0..count {
            let data = postcard::to_stdvec(&1_u8).unwrap();
            overflowed = value
                .update_take(<u8 as crate::Typed>::get_type().get_hash(), &data, false)
                .is_err();
        }
        overflowed
    }

    #[test]
    fn queue_scopes_set_the_capacity_of_value_takes() {
        let (sender, _receiver) = MessageSender::new();
        let mut creator = StatesCreatorClient::new(sender, egui::Context::default(), "root".into());
        let plain = creator.value_take::<u8>("plain");
        let queued = creator.queue(|c| c.value_take::<u8>("queued"));
        let few = creator.queue_capacity(2, |c| c.value_take::<u8>("few"));
        let after = creator.value_take::<u8>("after");

        assert!(!overflows(&plain, 3));
        assert_eq!(plain.len(), 1);
        assert!(!overflows(&queued, crate::VALUE_TAKE_QUEUE));
        assert!(overflows(&queued, 1));
        assert!(!overflows(&few, 2));
        assert!(overflows(&few, 1));
        assert!(!overflows(&after, 3), "the scope leaked");
    }
}
