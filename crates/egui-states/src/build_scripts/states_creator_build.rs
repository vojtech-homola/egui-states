use std::collections::{BTreeMap, btree_map::Entry};
use std::hash::{Hash, Hasher};

use serde::{Deserialize, Serialize};

use crate::State;
use crate::client::states::atomics::Atomic;
use crate::client::states::data::{Data, DataMulti, data_type_hash, private::GetDataType};
use crate::client::states::data_take::{DataMultiTake, DataTake};
use crate::client::states::file_transfer::{Download, Upload};
use crate::client::states::header::HeaderValue;
use crate::client::states::image::{Image, ImageMulti};
use crate::client::states::initial_value::{InitValue, InitialValue};

use crate::client::messages::MessageSender;
use crate::client::states::map::MapState;
use crate::client::states::query::Query;
use crate::client::states::request::Request;
use crate::client::states::values::{Signal, Static, StaticAtomic, Value, ValueAtomic, ValueTake};
use crate::client::states::vec::VecState;
use crate::client::states_creator::{self, StatesCreator, hash_id_type, state_path};
use crate::file_transfer::engine::{Engine, Side};
use crate::file_transfer::{TransferMeta, meta_type_id};
use crate::hashing::StableHasher;
use crate::protocol::data::DataType;
use crate::typed::{ObjectType, RustDerive, Typed};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RustDerives {
    enums: BTreeMap<String, Vec<String>>,
    structs: BTreeMap<String, Vec<String>>,
    conflicts: Vec<String>,
}

impl RustDerives {
    fn insert(&mut self, derive: RustDerive) {
        match derive {
            RustDerive::Enum(name, derives) => {
                Self::insert_type(&mut self.enums, &mut self.conflicts, "enum", name, derives)
            }
            RustDerive::Struct(name, derives) => Self::insert_type(
                &mut self.structs,
                &mut self.conflicts,
                "struct",
                name,
                derives,
            ),
        }
    }

    fn insert_type(
        types: &mut BTreeMap<String, Vec<String>>,
        conflicts: &mut Vec<String>,
        kind: &str,
        name: &str,
        derives: &[&str],
    ) {
        let derives = derives
            .iter()
            .map(|derive| (*derive).to_owned())
            .collect::<Vec<_>>();
        match types.entry(name.to_owned()) {
            Entry::Vacant(entry) => {
                entry.insert(derives);
            }
            Entry::Occupied(entry) if entry.get() != &derives => {
                conflicts.push(format!(
                    "{kind} {name} declared with inconsistent Rust derives: {:?} vs {:?}",
                    entry.get(),
                    derives
                ));
            }
            Entry::Occupied(_) => {}
        }
    }

    fn merge(&mut self, other: Self) {
        let Self {
            enums,
            structs,
            mut conflicts,
        } = other;
        self.conflicts.append(&mut conflicts);
        Self::merge_types(&mut self.enums, &mut self.conflicts, "enum", enums);
        Self::merge_types(&mut self.structs, &mut self.conflicts, "struct", structs);
    }

    fn merge_types(
        types: &mut BTreeMap<String, Vec<String>>,
        conflicts: &mut Vec<String>,
        kind: &str,
        other: BTreeMap<String, Vec<String>>,
    ) {
        for (name, derives) in other {
            match types.entry(name.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(derives);
                }
                Entry::Occupied(entry) if entry.get() != &derives => {
                    conflicts.push(format!(
                        "{kind} {name} declared with inconsistent Rust derives: {:?} vs {:?}",
                        entry.get(),
                        derives
                    ));
                }
                Entry::Occupied(_) => {}
            }
        }
    }

    pub(crate) fn validate(&self) {
        if let Some(conflict) = self.conflicts.first() {
            panic!("{conflict}");
        }
    }

    pub(crate) fn enum_derives(&self, name: &str) -> Option<&[String]> {
        self.enums.get(name).map(Vec::as_slice)
    }

    pub(crate) fn struct_derives(&self, name: &str) -> Option<&[String]> {
        self.structs.get(name).map(Vec::as_slice)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum StateType {
    Value(String, ObjectType, InitValue, bool),
    ValueTake(String, ObjectType),
    Static(String, ObjectType, InitValue),
    /// Name, header type (`None` for an image without one) and whether the
    /// field is marked for low send priority, as for the bulk states below. A
    /// state also has low priority when a substate it lies in is marked; that
    /// is not recorded here, so one substate type has one definition wherever
    /// it is used.
    Image(String, Option<ObjectType>, bool),
    ImageMulti(String, Option<ObjectType>, bool),
    ValueMap(String, ObjectType, ObjectType),
    ValueVec(String, ObjectType),
    Signal(String, ObjectType, bool),
    /// Name, request type and answer type.
    Request(String, ObjectType, ObjectType),
    /// Name, question type, answer type and how many questions of `send()`
    /// the server stores.
    Query(String, ObjectType, ObjectType, usize),
    /// Name, element type, header type (`None` for a state without one) and
    /// whether the field is marked for low send priority.
    Data(String, DataType, Option<ObjectType>, bool),
    DataTake(String, DataType, Option<ObjectType>, bool),
    DataMulti(String, DataType, Option<ObjectType>, bool),
    DataMultiTake(String, DataType, Option<ObjectType>, bool),
    /// Name and metadata type (`None` for an endpoint without metadata).
    Download(String, Option<ObjectType>),
    Upload(String, Option<ObjectType>),
    /// Name, state class, states and whether the field is marked for low
    /// send priority, which then applies to every bulk state inside.
    SubState(String, &'static str, Vec<StateType>, bool),
}

impl StateType {
    /// Whether this is a bulk state, or a substate with one at any depth:
    /// the states that take a send priority.
    pub(crate) fn takes_priority(&self) -> bool {
        match self {
            Self::Image(..)
            | Self::ImageMulti(..)
            | Self::Data(..)
            | Self::DataTake(..)
            | Self::DataMulti(..)
            | Self::DataMultiTake(..) => true,
            Self::SubState(_, _, states, _) => states.iter().any(Self::takes_priority),
            _ => false,
        }
    }

    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Value(name, ..)
            | Self::ValueTake(name, ..)
            | Self::Static(name, ..)
            | Self::Image(name, ..)
            | Self::ImageMulti(name, ..)
            | Self::ValueMap(name, ..)
            | Self::ValueVec(name, ..)
            | Self::Signal(name, ..)
            | Self::Request(name, ..)
            | Self::Query(name, ..)
            | Self::Data(name, ..)
            | Self::DataTake(name, ..)
            | Self::DataMulti(name, ..)
            | Self::DataMultiTake(name, ..)
            | Self::Download(name, ..)
            | Self::Upload(name, ..)
            | Self::SubState(name, ..) => name,
        }
    }
}

pub(crate) struct StatesCreatorBuild {
    states: Vec<StateType>,
    rust_derives: RustDerives,
    parent: String,
    sender: MessageSender,
    version_hasher: StableHasher,
    /// Set inside [`StatesCreator::low_priority`]. A substate's builder
    /// starts without it: the substate records the mark instead.
    low_priority: bool,
    /// Set inside [`StatesCreator::queue`], not for substates.
    queue: bool,
    /// The capacity of a query, set inside [`StatesCreator::queue`] and
    /// [`StatesCreator::queue_capacity`], not for substates.
    query_capacity: Option<usize>,
}

impl StatesCreatorBuild {
    pub fn new(parent: &str) -> Self {
        let (sender, _) = MessageSender::new();

        Self {
            states: Vec::new(),
            rust_derives: RustDerives::default(),
            parent: parent.to_string(),
            sender,
            version_hasher: StableHasher::new(),
            low_priority: false,
            queue: false,
            query_capacity: None,
        }
    }

    pub fn get_version_hash(&mut self) -> u64 {
        self.version_hasher.finish()
    }

    pub fn into_parts(self) -> (Vec<StateType>, RustDerives) {
        (self.states, self.rust_derives)
    }

    fn collect_rust_derives<T: Typed>(&mut self) {
        for derive in T::rust_derives() {
            self.rust_derives.insert(derive);
        }
    }

    /// The metadata type of a transfer endpoint, collecting its Rust derives.
    fn meta_type<M: TransferMeta>(&mut self) -> Option<ObjectType> {
        match M::get_type() {
            ObjectType::Empty => None,
            object_type => {
                self.collect_rust_derives::<M>();
                Some(object_type)
            }
        }
    }

    /// The header type of a Data state, collecting its Rust derives.
    fn header_type<H: HeaderValue>(&mut self) -> Option<ObjectType> {
        match H::get_type() {
            ObjectType::Empty => None,
            object_type => {
                self.collect_rust_derives::<H>();
                Some(object_type)
            }
        }
    }
}

impl StatesCreator for StatesCreatorBuild {
    fn substate<S: State>(&mut self, name: &str) -> S {
        let parent = format!("{}.{}", self.parent, name);

        let mut builder = Self::new(&parent);
        let substate = S::new(&mut builder);
        builder
            .version_hasher
            .finish()
            .hash(&mut self.version_hasher);

        let (states, rust_derives) = builder.into_parts();
        self.rust_derives.merge(rust_derives);
        self.states.push(StateType::SubState(
            name.to_owned(),
            S::NAME,
            states,
            self.low_priority,
        ));

        substate
    }

    fn value<T>(&mut self, name: &str, value: T) -> Value<T>
    where
        T: for<'a> Deserialize<'a> + Serialize + Clone + Typed + InitialValue,
    {
        self.collect_rust_derives::<T>();
        let (full_name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(
            &mut self.version_hasher,
            id,
            type_id,
            states_creator::VALUE_HASH_ID,
        );

        let init = value.init_value();
        let value = Value::new(full_name, id, type_id, value, self.sender.clone());

        self.states.push(StateType::Value(
            name.to_owned(),
            T::get_type(),
            init,
            self.queue,
        ));

        value
    }

    fn value_take<T>(&mut self, name: &str) -> ValueTake<T>
    where
        T: for<'a> Deserialize<'a> + Serialize + Typed + Send + Sync + 'static,
    {
        self.collect_rust_derives::<T>();
        let (full_name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(
            &mut self.version_hasher,
            id,
            type_id,
            states_creator::VALUE_TAKE_HASH_ID,
        );

        let value = ValueTake::new(full_name, id, type_id, None, self.sender.clone());

        self.states
            .push(StateType::ValueTake(name.to_owned(), T::get_type()));

        value
    }

    fn atomic<T>(&mut self, name: &str, value: T) -> ValueAtomic<T>
    where
        T: for<'a> Deserialize<'a> + Serialize + Clone + Typed + InitialValue + Atomic,
    {
        self.collect_rust_derives::<T>();
        let (full_name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(
            &mut self.version_hasher,
            id,
            type_id,
            states_creator::ATOMIC_HASH_ID,
        );

        let init = value.init_value();
        let value = ValueAtomic::new(full_name, id, type_id, value, self.sender.clone());

        self.states.push(StateType::Value(
            name.to_owned(),
            T::get_type(),
            init,
            self.queue,
        ));

        value
    }

    fn add_static<T>(&mut self, name: &str, value: T) -> Static<T>
    where
        T: for<'a> Deserialize<'a> + Serialize + Clone + Typed + InitialValue,
    {
        self.collect_rust_derives::<T>();
        let (full_name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(
            &mut self.version_hasher,
            id,
            type_id,
            states_creator::STATIC_HASH_ID,
        );

        let init = value.init_value();
        let value = Static::new(full_name, type_id, value);

        self.states
            .push(StateType::Static(name.to_owned(), T::get_type(), init));
        value
    }

    fn static_atomic<T>(&mut self, name: &str, value: T) -> StaticAtomic<T>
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
        self.collect_rust_derives::<T>();
        let (full_name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(
            &mut self.version_hasher,
            id,
            type_id,
            states_creator::STATIC_ATOMIC_HASH_ID,
        );

        let init = value.init_value();
        let value = StaticAtomic::new(full_name, type_id, value);

        self.states
            .push(StateType::Static(name.to_owned(), T::get_type(), init));
        value
    }

    fn request<Req, Resp>(&mut self, name: &str) -> Request<Req, Resp>
    where
        Req: Serialize + Typed + Send + Sync + 'static,
        Resp: for<'a> Deserialize<'a> + Typed + Send + Sync + 'static,
    {
        self.collect_rust_derives::<Req>();
        self.collect_rust_derives::<Resp>();
        let (full_name, id) = state_path(&self.parent, name);
        let type_hash = states_creator::request_hash::<Req, Resp>();
        hash_id_type(
            &mut self.version_hasher,
            id,
            type_hash,
            states_creator::REQUEST_HASH_ID,
        );

        self.states.push(StateType::Request(
            name.to_owned(),
            Req::get_type(),
            Resp::get_type(),
        ));
        // Codegen only walks the layout, so the handle needs no connection.
        Request::new(
            full_name,
            id,
            Req::get_type().get_hash(),
            Resp::get_type().get_hash(),
            self.sender.clone(),
            Default::default(),
            egui::Context::default(),
        )
    }

    fn query<Req, Resp>(&mut self, name: &str) -> Query<Req, Resp>
    where
        Req: for<'a> Deserialize<'a> + Typed + Send + Sync + 'static,
        Resp: Serialize + Typed + Send + Sync + 'static,
    {
        self.collect_rust_derives::<Req>();
        self.collect_rust_derives::<Resp>();
        let (full_name, id) = state_path(&self.parent, name);
        let type_hash = states_creator::query_hash::<Req, Resp>();
        hash_id_type(
            &mut self.version_hasher,
            id,
            type_hash,
            states_creator::QUERY_HASH_ID,
        );

        self.states.push(StateType::Query(
            name.to_owned(),
            Req::get_type(),
            Resp::get_type(),
            // A hand-written state may pass 0, which the server rejects.
            self.query_capacity.unwrap_or(1).max(1),
        ));
        // Codegen only walks the layout, so the handle needs no connection.
        Query::new(
            full_name,
            id,
            Req::get_type().get_hash(),
            Resp::get_type().get_hash(),
            self.sender.clone(),
            egui::Context::default(),
        )
    }

    fn image<H: HeaderValue>(&mut self, name: &str) -> Image<H> {
        let (full_name, id) = state_path(&self.parent, name);
        states_creator::hash_image::<H>(&mut self.version_hasher, id);

        // Codegen only walks the layout, so the handle needs no real context.
        let value = Image::new(full_name, id, self.sender.clone(), egui::Context::default());

        let header = self.header_type::<H>();
        self.states
            .push(StateType::Image(name.to_owned(), header, self.low_priority));

        value
    }

    fn image_multi<H: HeaderValue>(&mut self, name: &str) -> ImageMulti<H> {
        let (full_name, id) = state_path(&self.parent, name);
        states_creator::hash_image_multi::<H>(&mut self.version_hasher, id);

        let value = ImageMulti::new(full_name, id, self.sender.clone(), egui::Context::default());
        let header = self.header_type::<H>();
        self.states.push(StateType::ImageMulti(
            name.to_owned(),
            header,
            self.low_priority,
        ));
        value
    }

    fn signal<T>(&mut self, name: &str) -> Signal<T>
    where
        T: Serialize + Clone + Typed,
    {
        self.collect_rust_derives::<T>();
        let (_, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(
            &mut self.version_hasher,
            id,
            type_id,
            states_creator::SIGNAL_HASH_ID,
        );

        let signal = Signal::new(name.to_owned(), id, type_id, self.sender.clone());

        self.states.push(StateType::Signal(
            name.to_owned(),
            T::get_type(),
            self.queue,
        ));

        signal
    }

    fn map<K, V>(&mut self, name: &str) -> MapState<K, V>
    where
        K: Hash + Eq + Clone + for<'a> Deserialize<'a> + Typed,
        V: Clone + for<'a> Deserialize<'a> + Typed,
    {
        self.collect_rust_derives::<K>();
        self.collect_rust_derives::<V>();
        let (full_name, id) = state_path(&self.parent, name);
        let type_id = ObjectType::map_hash(&K::get_type(), &V::get_type());
        hash_id_type(
            &mut self.version_hasher,
            id,
            type_id,
            states_creator::MAP_HASH_ID,
        );

        let value = MapState::new(full_name, type_id);

        self.states.push(StateType::ValueMap(
            name.to_owned(),
            K::get_type(),
            V::get_type(),
        ));
        value
    }

    fn vec<T>(&mut self, name: &str) -> VecState<T>
    where
        T: Clone + for<'a> Deserialize<'a> + Typed,
    {
        self.collect_rust_derives::<T>();
        let (full_name, id) = state_path(&self.parent, name);
        let type_id = T::get_type().get_hash();
        hash_id_type(
            &mut self.version_hasher,
            id,
            type_id,
            states_creator::VEC_HASH_ID,
        );

        let value = VecState::new(full_name, type_id);

        self.states
            .push(StateType::ValueVec(name.to_owned(), T::get_type()));

        value
    }

    fn data<T, H>(&mut self, name: &str) -> Data<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue,
    {
        let (full_name, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            data_type_hash::<T, H>(),
            states_creator::DATA_HASH_ID,
        );

        let value = Data::new(full_name, id, self.sender.clone());

        let header = self.header_type::<H>();
        self.states.push(StateType::Data(
            name.to_owned(),
            T::get_type(),
            header,
            self.low_priority,
        ));
        value
    }

    fn data_multi<T, H>(&mut self, name: &str) -> DataMulti<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue,
    {
        let (full_name, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            data_type_hash::<T, H>(),
            states_creator::DATA_MULTI_HASH_ID,
        );

        let value = DataMulti::new(full_name, id, self.sender.clone());

        let header = self.header_type::<H>();
        self.states.push(StateType::DataMulti(
            name.to_owned(),
            T::get_type(),
            header,
            self.low_priority,
        ));
        value
    }

    fn data_take<T, H>(&mut self, name: &str) -> DataTake<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue,
    {
        let (full_name, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            data_type_hash::<T, H>(),
            states_creator::DATA_TAKE_HASH_ID,
        );

        let value = DataTake::new(full_name, id, self.sender.clone());

        let header = self.header_type::<H>();
        self.states.push(StateType::DataTake(
            name.to_owned(),
            T::get_type(),
            header,
            self.low_priority,
        ));
        value
    }

    fn data_multi_take<T, H>(&mut self, name: &str) -> DataMultiTake<T, H>
    where
        T: GetDataType + Send + Sync + 'static,
        H: HeaderValue,
    {
        let (full_name, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            data_type_hash::<T, H>(),
            states_creator::DATA_MULTI_TAKE_HASH_ID,
        );

        let value = DataMultiTake::new(full_name, id, self.sender.clone());

        let header = self.header_type::<H>();
        self.states.push(StateType::DataMultiTake(
            name.to_owned(),
            T::get_type(),
            header,
            self.low_priority,
        ));
        value
    }

    fn download<M: TransferMeta>(&mut self, name: &str) -> Download<M> {
        let (_, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            meta_type_id::<M>(),
            states_creator::DOWNLOAD_HASH_ID,
        );
        let meta = self.meta_type::<M>();
        self.states.push(StateType::Download(name.to_owned(), meta));
        // The handle is discarded; no connection ever runs.
        let view = crate::file_transfer::view::EndpointView::new(None);
        Download::new(id, Engine::new(Side::Client, None), view)
    }

    fn low_priority<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let outer = std::mem::replace(&mut self.low_priority, true);
        let result = f(self);
        self.low_priority = outer;
        result
    }

    fn queue<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let outer = std::mem::replace(&mut self.queue, true);
        let outer_capacity = self.query_capacity.replace(crate::QUERY_QUEUE);
        let result = f(self);
        self.queue = outer;
        self.query_capacity = outer_capacity;
        result
    }

    fn queue_capacity<R>(&mut self, capacity: usize, f: impl FnOnce(&mut Self) -> R) -> R {
        let outer = self.query_capacity.replace(capacity);
        let result = f(self);
        self.query_capacity = outer;
        result
    }

    fn upload<M: TransferMeta>(&mut self, name: &str) -> Upload<M> {
        let (_, id) = state_path(&self.parent, name);
        hash_id_type(
            &mut self.version_hasher,
            id,
            meta_type_id::<M>(),
            states_creator::UPLOAD_HASH_ID,
        );
        let meta = self.meta_type::<M>();
        self.states.push(StateType::Upload(name.to_owned(), meta));
        let view = crate::file_transfer::view::EndpointView::new(None);
        let role = std::sync::Arc::new(crate::client::role::RoleCell::new());
        Upload::new(id, Engine::new(Side::Client, None), view, role)
    }
}
