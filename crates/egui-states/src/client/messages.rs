use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, error, unbounded_channel};

use crate::client::client::ClientCore;
use crate::client::role::RoleCell;
use crate::client::states_creator::ValuesList;
use crate::file_transfer::TransferLimits;
use crate::protocol::data::{DataMultiTakeHeader, MultiDataHeader};
use crate::protocol::image::ImageMultiHeader;
use crate::protocol::query::QueryFailure;
use crate::protocol::{
    ClientHeader, FRAME_FLUSH_SIZE, FastVec, MAX_MSG_COUNT, MessageData, Role, ServerHeader,
    cut_failure_message, serialize, serialize_to_data,
};

pub(crate) enum ChannelMessage {
    Value(u64, u32, bool, MessageData),
    Signal(u64, u32, MessageData),
    Message(MessageData),
    Ack(u64),
    /// Acknowledges a transfer of one key of a keyed state.
    AckKey(u64, u32),
    /// Answers a mark of the server's low-priority lane.
    LaneAck,
    /// A request: state id, type id, request number, value.
    Request(u64, u32, u32, MessageData),
    /// Stops waiting for a request: state id, request number.
    RequestCancel(u64, u32),
    /// The answer to a question: state id, type id, question number, value.
    QueryAnswer(u64, u32, u32, MessageData),
    /// A question that gets no answer: state id, question number, why, and
    /// the message for [`QueryFailure::Protocol`], cut when it is sent.
    QueryFailed(u64, u32, QueryFailure, String),
    /// An encoded file transfer message.
    Raw(Vec<u8>),
    /// Panics the send task, to test that its panics are contained.
    #[cfg(test)]
    TestPanic,
}

#[derive(Clone)]
pub(crate) struct MessageSender {
    sender: UnboundedSender<Option<ChannelMessage>>,
    /// The client's role, shared by every handle that holds this sender.
    role: Arc<RoleCell>,
}
impl MessageSender {
    pub(crate) fn new() -> (Self, UnboundedReceiver<Option<ChannelMessage>>) {
        let (sender, receiver) = unbounded_channel();
        let role = Arc::new(RoleCell::new());
        (Self { sender, role }, receiver)
    }

    /// The client's role.
    pub(crate) fn role(&self) -> &Arc<RoleCell> {
        &self.role
    }

    /// Whether the client is passive, so a write must change nothing.
    #[inline]
    pub(crate) fn is_passive(&self) -> bool {
        self.role.is_passive()
    }

    /// Record the acknowledgement duty when a take arrives. A viewer
    /// never owes one, even if the UI finishes taking the item after
    /// reconnecting as the active client.
    #[inline]
    pub(crate) fn ack_on_take(&self, blocking: bool) -> bool {
        blocking && !self.is_passive()
    }

    // Sends fail only once the connection thread has stopped; the UI thread
    // must not panic because of that.
    pub(crate) fn send(&self, msg: ChannelMessage) {
        let _ = self.sender.send(Some(msg));
    }

    pub(crate) fn send_message(&self, msg: &String) {
        let data = serialize(msg).unwrap();
        self.send(ChannelMessage::Message(data));
    }

    pub(crate) fn send_ack(&self, id: u64) {
        if !self.is_passive() {
            self.send(ChannelMessage::Ack(id));
        }
    }

    pub(crate) fn send_ack_key(&self, id: u64, key: u32) {
        if !self.is_passive() {
            self.send(ChannelMessage::AckKey(id, key));
        }
    }

    pub(crate) fn close(&self) {
        let _ = self.sender.send(None);
    }
}

fn parse_to_send(message: ChannelMessage, data: &mut FastVec<64>) {
    match message {
        ChannelMessage::Value(id, type_id, signal, msg_data) => {
            let header = ClientHeader::Value(id, type_id, signal, msg_data.len() as u32);
            serialize_to_data(&header, data).unwrap();
            data.extend_from_data(&msg_data);
        }
        ChannelMessage::Signal(id, type_id, msg_data) => {
            let header = ClientHeader::Signal(id, type_id, msg_data.len() as u32);
            serialize_to_data(&header, data).unwrap();
            data.extend_from_data(&msg_data);
        }
        ChannelMessage::Ack(id) => {
            let header = ClientHeader::Ack(id);
            serialize_to_data(&header, data).unwrap();
        }
        ChannelMessage::AckKey(id, key) => {
            serialize_to_data(&ClientHeader::AckKey(id, key), data).unwrap();
        }
        ChannelMessage::LaneAck => serialize_to_data(&ClientHeader::LaneAck, data).unwrap(),
        ChannelMessage::Message(msg_data) => {
            let header = ClientHeader::Message(msg_data.len() as u32);
            serialize_to_data(&header, data).unwrap();
            data.extend_from_data(&msg_data);
        }
        ChannelMessage::Request(id, type_id, number, msg_data) => {
            let header = ClientHeader::Request(id, type_id, number, msg_data.len() as u32);
            serialize_to_data(&header, data).unwrap();
            data.extend_from_data(&msg_data);
        }
        ChannelMessage::RequestCancel(id, number) => {
            serialize_to_data(&ClientHeader::RequestCancel(id, number), data).unwrap();
        }
        ChannelMessage::QueryAnswer(id, type_id, number, msg_data) => {
            let header = ClientHeader::QueryAnswer(id, type_id, number, msg_data.len() as u32);
            serialize_to_data(&header, data).unwrap();
            data.extend_from_data(&msg_data);
        }
        ChannelMessage::QueryFailed(id, number, failure, message) => {
            let payload = match failure {
                QueryFailure::TooLarge => Vec::new(),
                QueryFailure::Protocol => postcard::to_stdvec(&cut_failure_message(&message))
                    .expect("Failed to serialize the message"),
            };
            let header = ClientHeader::QueryFailed(id, number, failure, payload.len() as u32);
            serialize_to_data(&header, data).unwrap();
            data.extend_from_data(&FastVec::<0>::Heap(payload));
        }
        ChannelMessage::Raw(message) => data.extend_from_data(&FastVec::<0>::Heap(message)),
        #[cfg(test)]
        ChannelMessage::TestPanic => panic!("injected send task panic"),
    }
}

pub(crate) struct MessagesSerializer {
    rx: UnboundedReceiver<Option<ChannelMessage>>,
    stopped: bool,
    /// A passive connection can send error reports and lane acknowledgements.
    passive: bool,
}

impl MessagesSerializer {
    /// Serializes the messages of `rx` for a connection the server granted
    /// `role`.
    pub(crate) fn new(rx: UnboundedReceiver<Option<ChannelMessage>>, role: Role) -> Self {
        Self {
            rx,
            stopped: false,
            passive: role == Role::Passive,
        }
    }

    /// Returns the next frame: the queued messages that go to the server,
    /// merged up to the frame limits. It waits until at least one message
    /// goes, so a frame is never empty; `None` once the queue is closed.
    pub(crate) async fn next(&mut self) -> Option<FastVec<64>> {
        if self.stopped {
            return None;
        }
        // The active connection's loop does not look at what it sends; a
        // check per message there slows every burst of messages measurably.
        if self.passive {
            return self.next_passive().await;
        }

        match self.rx.recv().await {
            Some(Some(msg)) => {
                let mut message = FastVec::<64>::new();
                parse_to_send(msg, &mut message);
                let mut counter = 1;
                loop {
                    match self.rx.try_recv() {
                        Ok(Some(msg)) => {
                            counter += 1;
                            parse_to_send(msg, &mut message);
                            if counter >= MAX_MSG_COUNT || message.len() >= FRAME_FLUSH_SIZE {
                                return Some(message);
                            }
                        }
                        Err(error::TryRecvError::Empty) => {
                            return Some(message);
                        }
                        Ok(None) | Err(error::TryRecvError::Disconnected) => {
                            self.stopped = true;
                            return Some(message);
                        }
                    }
                }
            }
            None | Some(None) => None,
        }
    }

    /// [`Self::next`] on a passive connection, which sends only lane
    /// acknowledgements and error reports.
    async fn next_passive(&mut self) -> Option<FastVec<64>> {
        let sends = |message: &ChannelMessage| {
            matches!(
                message,
                ChannelMessage::Message(_) | ChannelMessage::LaneAck
            )
        };
        let mut message = FastVec::<64>::new();
        loop {
            match self.rx.recv().await {
                Some(Some(msg)) if sends(&msg) => {
                    parse_to_send(msg, &mut message);
                    break;
                }
                Some(Some(_)) => {}
                None | Some(None) => return None,
            }
        }
        let mut counter = 1;
        loop {
            match self.rx.try_recv() {
                Ok(Some(msg)) => {
                    if !sends(&msg) {
                        continue;
                    }
                    counter += 1;
                    parse_to_send(msg, &mut message);
                    if counter >= MAX_MSG_COUNT || message.len() >= FRAME_FLUSH_SIZE {
                        return Some(message);
                    }
                }
                Err(error::TryRecvError::Empty) => {
                    return Some(message);
                }
                Ok(None) | Err(error::TryRecvError::Disconnected) => {
                    self.stopped = true;
                    return Some(message);
                }
            }
        }
    }

    pub(crate) fn close(self) -> UnboundedReceiver<Option<ChannelMessage>> {
        self.rx
    }
}

/// A message from the server: its header and the payload that followed it.
pub(crate) type ServerMessage = (ServerHeader, Bytes);

pub(crate) struct MessagesParser {
    data: Bytes,
    pointer: usize,
    is_empty: bool,
}

/// The end of a `len`-byte payload that starts at `pointer`, if it lies
/// within a frame of `total` bytes. The sizes come from the network, so the
/// sum must not overflow, which a 32-bit `usize` (wasm32) otherwise allows.
fn checked_end(pointer: usize, len: u32, total: usize) -> Option<usize> {
    let end = pointer.checked_add(usize::try_from(len).ok()?)?;
    (end <= total).then_some(end)
}

impl MessagesParser {
    /// Moves past the next `len` payload bytes of the frame, or fails with
    /// `error` when the frame is shorter.
    fn skip(&mut self, len: u32, error: &'static str) -> Result<(), &'static str> {
        self.pointer = checked_end(self.pointer, len, self.data.len()).ok_or(error)?;
        Ok(())
    }

    pub(crate) fn empty() -> Self {
        Self {
            data: Bytes::new(),
            pointer: 0,
            is_empty: true,
        }
    }

    pub(crate) fn from_bytes(data: Bytes) -> Result<(Self, ServerMessage), &'static str> {
        let mut obj = Self {
            data,
            pointer: 0,
            is_empty: false,
        };
        let message = obj.next_inner()?;
        Ok((obj, message))
    }

    /// Whether every message of the current frame has been returned.
    pub(crate) fn is_drained(&self) -> bool {
        self.is_empty || self.pointer >= self.data.len()
    }

    pub(crate) fn next(&mut self) -> Result<Option<ServerMessage>, &'static str> {
        if self.is_empty {
            return Ok(None);
        }

        if self.pointer >= self.data.len() {
            self.is_empty = true;
            return Ok(None);
        }

        let message = self.next_inner()?;
        Ok(Some(message))
    }

    pub fn next_inner(&mut self) -> Result<ServerMessage, &'static str> {
        let (header, size) = ServerHeader::deserialize(&self.data[self.pointer..])
            .map_err(|_| "Failed to deserialize message header")?;
        self.pointer += size;
        // A typed header's bytes come first; each part is checked on its own,
        // so their sizes are never added.
        let start = self.pointer;
        self.skip(header.header_len(), header.incomplete())?;
        self.skip(header.payload_len(), header.incomplete())?;
        Ok((header, self.data.slice(start..self.pointer)))
    }
}

/// Why reading from the server stopped.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReadError {
    /// The server closed the connection, with the code and reason of its close
    /// frame if it sent one.
    Closed(Option<(u16, String)>),
    /// Reading failed, or the server sent something this client cannot read.
    Failed(&'static str),
}

impl From<&'static str> for ReadError {
    fn from(error: &'static str) -> Self {
        Self::Failed(error)
    }
}

/// The binary frames a server sends, apart from how they travel.
pub(crate) trait ServerFrames {
    /// Waits for the next frame of server messages. Frames without messages,
    /// such as pings, are skipped.
    async fn next_frame(&mut self) -> Result<Bytes, ReadError>;
}

/// Reads the server messages of the frames of `S`, one at a time.
pub(crate) struct ServerReader<S> {
    frames: S,
    parser: MessagesParser,
}

impl<S: ServerFrames> ServerReader<S> {
    pub(crate) fn new(frames: S) -> Self {
        Self {
            frames,
            parser: MessagesParser::empty(),
        }
    }

    /// Whether every message of the last frame read has been returned, so
    /// the next [`Self::read`] waits for a new frame.
    pub(crate) fn frame_done(&self) -> bool {
        self.parser.is_drained()
    }

    /// Returns the next message, reading a frame when the current one is
    /// used up. An error ends the connection.
    pub(crate) async fn read(&mut self) -> Result<ServerMessage, ReadError> {
        if let Some(message) = self.parser.next()? {
            return Ok(message);
        }
        let frame = self.frames.next_frame().await?;
        let (parser, message) = MessagesParser::from_bytes(frame)?;
        self.parser = parser;
        Ok(message)
    }
}

pub(crate) async fn handle_message(
    message: ServerMessage,
    vals: &ValuesList,
    client: &ClientCore,
) -> Result<(), String> {
    let (header, payload) = message;
    match header {
        ServerHeader::Update(t) => {
            client.update(t);
            return Ok(());
        }
        // Everything before the mark has been handled, so the server may
        // send that much more of its low-priority lane.
        ServerHeader::LaneMark => {
            client.lane_ack();
            return Ok(());
        }
        // The connection task reads them before the server accepts the
        // client.
        ServerHeader::ConnectPending(_) | ServerHeader::Role(_) => return Ok(()),
        // The receive loop takes the timeout; a keep-alive only has to arrive.
        ServerHeader::Heartbeat(_) | ServerHeader::KeepAlive => return Ok(()),
        // Every transfer frame of the connection comes after it.
        ServerHeader::TransferLimits(window, chunk) => {
            let limits = TransferLimits::new(u64::from(window), chunk as usize)?;
            vals.transfers.set_limits(limits);
            return Ok(());
        }
        // The engine never waits here: sinks that block have a worker.
        ServerHeader::Transfer(endpoint, frame, _) => {
            vals.transfers.handle_frame(endpoint, frame, payload);
            return Ok(());
        }
        ServerHeader::Value(id, type_id, ..) => match vals.value(id) {
            Some(value) => value.update_value(type_id, &payload)?,
            None => {
                client.send_ack(id);
                return Err(format!("Value with id {} not found", id));
            }
        },
        ServerHeader::RequestDone(id, type_id, number, _) => match vals.request(id) {
            Some(request) => request.answer(type_id, number, &payload)?,
            None => return Err(format!("Request with id {} not found", id)),
        },
        ServerHeader::RequestFailed(id, number, failure, _) => match vals.request(id) {
            Some(request) => request.fail(number, failure, &payload)?,
            None => return Err(format!("Request with id {} not found", id)),
        },
        ServerHeader::Query(id, type_id, number, _) => match vals.query(id) {
            Some(query) => query.question(type_id, number, &payload)?,
            None => {
                // Possible when the layouts differ, as the handshake checks
                // them only for a server given a version. The server is
                // told, or its question waits for good.
                let message = format!("Query with id {id} not found");
                client.send_query_failed(id, number, QueryFailure::Protocol, message.clone());
                return Err(message);
            }
        },
        ServerHeader::QueryWithdraw(id, number) => match vals.query(id) {
            Some(query) => query.withdraw(number),
            None => return Err(format!("Query with id {id} not found")),
        },
        ServerHeader::Static(id, type_id, ..) => match vals.static_value(id) {
            Some(value) => value.update_value(type_id, &payload)?,
            None => return Err(format!("Static with id {} not found", id)),
        },
        ServerHeader::ValueTake(id, type_id, blocking, ..) => match vals.value_take(id) {
            Some(value) => value.update_take(type_id, &payload, blocking)?,
            None => {
                if blocking {
                    client.send_ack(id);
                }
                return Err(format!("ValueTake with id {} not found", id));
            }
        },
        ServerHeader::Image(id, header, _) => match vals.image(id) {
            Some(image) => image.apply(header, &payload)?,
            None => {
                if header.requires_ack() {
                    client.send_ack(id);
                }
                return Err(format!("Image with id {} not found", id));
            }
        },
        ServerHeader::ValueVec(id, type_id, list_header, _) => match vals.vec(id) {
            Some(value) => value.update_list(type_id, list_header, &payload)?,
            None => return Err(format!("List with id {} not found", id)),
        },
        ServerHeader::ValueMap(id, type_id, map_header, _) => match vals.map(id) {
            Some(value) => value.update_map(type_id, map_header, &payload)?,
            None => return Err(format!("Map with id {} not found", id)),
        },
        ServerHeader::Data(id, header) => match vals.data(id) {
            Some(data) => data.update_data((header, payload))?,
            None => {
                if header.requires_ack() {
                    client.send_ack(id);
                }
                return Err(format!("Data with id {} not found", id));
            }
        },
        ServerHeader::DataTake(id, header, blocking) => match vals.data_take(id) {
            Some(data_take) => data_take.update((header, payload), blocking)?,
            None => {
                if header.is_terminal() {
                    client.send_ack(id);
                }
                return Err(format!("DataTake with id {} not found", id));
            }
        },
        ServerHeader::MultiData(id, header) => match vals.data_multi(id) {
            Some(multi_data) => match header {
                MultiDataHeader::Remove(key) => multi_data.remove(key),
                MultiDataHeader::Reset => multi_data.reset(),
                MultiDataHeader::Modify(key, header) => {
                    multi_data.update(key, (header, payload))?
                }
            },
            None => {
                if let Some(key) = header.ack_key() {
                    client.send_ack_key(id, key);
                }
                return Err(format!("MultiData with id {} not found", id));
            }
        },
        ServerHeader::DataMultiTake(id, header) => match vals.data_multi_take(id) {
            Some(data_multi_take) => match header {
                DataMultiTakeHeader::Remove(key) => data_multi_take.remove(key),
                DataMultiTakeHeader::Reset => data_multi_take.reset(),
                DataMultiTakeHeader::Modify(key, header, blocking) => {
                    data_multi_take.update(key, (header, payload), blocking)?
                }
            },
            None => {
                if let Some(key) = header.ack_key_on_failure() {
                    client.send_ack_key(id, key);
                }
                return Err(format!("DataMultiTake with id {} not found", id));
            }
        },
        ServerHeader::ImageMulti(id, header) => match vals.image_multi(id) {
            Some(images) => match header {
                ImageMultiHeader::Remove(index) => images.remove(index),
                ImageMultiHeader::Reset => images.reset(),
                ImageMultiHeader::Modify(index, header, _) => {
                    images.apply(index, header, &payload)?
                }
            },
            None => {
                if let Some(index) = header.ack_key() {
                    client.send_ack_key(id, index);
                }
                return Err(format!("ImageMulti with id {} not found", id));
            }
        },
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::client::ClientCore;
    use crate::client::states_creator::StatesCreatorClient;
    use crate::protocol::collections::VecHeader;
    use crate::protocol::data::HeaderUpdate;
    use crate::protocol::data::{DataHeader, DataTakeHeader};
    use crate::protocol::data::{DataType, TransportType};
    use crate::protocol::image::ImageType;
    use crate::protocol::image::{ImageHeader, ImageSetHeader, ImageUpdateHeader};
    use tokio::sync::mpsc::{UnboundedReceiver, error::TryRecvError};

    /// Frames that were queued in advance.
    struct QueuedFrames(std::collections::VecDeque<Bytes>);

    impl ServerFrames for QueuedFrames {
        async fn next_frame(&mut self) -> Result<Bytes, ReadError> {
            self.0.pop_front().ok_or(ReadError::Closed(None))
        }
    }

    #[test]
    fn server_reader_reads_every_message_of_every_frame() {
        let update = |dt| {
            crate::protocol::serialize::<_, 32>(&ServerHeader::Update(dt))
                .unwrap()
                .into_bytes()
        };
        let both: Vec<u8> = [update(1.0), update(2.0)].concat();
        let frames = QueuedFrames([Bytes::from(both), update(3.0)].into());
        let mut reader = ServerReader::new(frames);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            for expected in [1.0, 2.0, 3.0] {
                let (header, payload) = reader.read().await.unwrap();
                assert!(matches!(header, ServerHeader::Update(dt) if dt == expected));
                assert!(payload.is_empty());
            }
            assert!(matches!(reader.read().await, Err(ReadError::Closed(None))));
        });
    }

    /// The client repaints once a frame's messages are all handled, so the
    /// reader reports the end of each frame, for one and for two messages.
    #[test]
    fn server_reader_reports_when_a_frame_is_done() {
        let update = |dt| {
            crate::protocol::serialize::<_, 32>(&ServerHeader::Update(dt))
                .unwrap()
                .into_bytes()
        };
        let both: Vec<u8> = [update(1.0), update(2.0)].concat();
        let frames = QueuedFrames([update(0.0), Bytes::from(both)].into());
        let mut reader = ServerReader::new(frames);
        assert!(reader.frame_done());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            // A frame with a single message is done after reading it.
            reader.read().await.unwrap();
            assert!(reader.frame_done());
            // A frame with two messages is done only after the second.
            reader.read().await.unwrap();
            assert!(!reader.frame_done());
            reader.read().await.unwrap();
            assert!(reader.frame_done());
        });
    }

    /// Payload sizes come from the network, so their end is computed without
    /// overflow, also for a pointer near the top of the address space (D7).
    #[test]
    fn payload_bounds_do_not_overflow() {
        assert_eq!(checked_end(2, 3, 5), Some(5));
        assert_eq!(checked_end(2, 4, 5), None);
        assert_eq!(checked_end(0, u32::MAX, 10), None);
        assert_eq!(checked_end(usize::MAX - 1, 2, usize::MAX), None);
        assert_eq!(checked_end(usize::MAX, u32::MAX, usize::MAX), None);
    }

    /// A frame that declares a payload far beyond its own length is a parse
    /// error, not a panic.
    #[test]
    fn oversized_payload_sizes_are_parse_errors() {
        let headers = [
            ServerHeader::Value(1, 0, u32::MAX),
            ServerHeader::ValueVec(1, 0, VecHeader::Add, u32::MAX),
            ServerHeader::Image(
                1,
                ImageHeader::Fill([1, 1], [0; 4], HeaderUpdate::Keep),
                u32::MAX,
            ),
            ServerHeader::Data(
                1,
                DataHeader::All(
                    DataType::U8,
                    TransportType::Set(1),
                    u32::MAX,
                    crate::protocol::data::HeaderUpdate::Keep,
                ),
            ),
            ServerHeader::MultiData(1, MultiDataHeader::Modify(2, DataHeader::Batch(u32::MAX))),
            ServerHeader::DataTake(1, DataTakeHeader::Batch(u32::MAX), false),
        ];
        for header in headers {
            let bytes = postcard::to_stdvec(&header).unwrap();
            assert!(MessagesParser::from_bytes(Bytes::from(bytes)).is_err());
        }
    }

    /// The client answers a mark of the low-priority lane at once, after
    /// everything before it.
    #[test]
    fn a_lane_mark_is_answered() {
        let (sender, mut receiver) = MessageSender::new();
        let context = egui::Context::default();
        let creator = StatesCreatorClient::new(sender.clone(), context.clone(), "root".to_string());
        let values = creator.get_values();
        let client = ClientCore::new(context, sender);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime
            .block_on(handle_message(
                (ServerHeader::LaneMark, Bytes::new()),
                &values,
                &client,
            ))
            .unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(Some(ChannelMessage::LaneAck))
        ));
    }

    #[test]
    fn transfer_limits_from_the_server_apply_to_new_transfers() {
        let (sender, _receiver) = MessageSender::new();
        let context = egui::Context::default();
        let creator = StatesCreatorClient::new(sender.clone(), context.clone(), "root".to_string());
        let values = creator.get_values();
        let client = ClientCore::new(context, sender);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = |window, chunk| {
            let header = ServerHeader::TransferLimits(window, chunk);
            runtime.block_on(handle_message((header, Bytes::new()), &values, &client))
        };

        assert!(handle(64 * 1024, 16 * 1024).is_ok());
        let limits = TransferLimits {
            window: 64 * 1024,
            chunk: 16 * 1024,
        };
        assert_eq!(values.transfers.limits(), limits);

        // Invalid limits are refused and change nothing.
        for (window, chunk) in [(1024, 0), (1024, 2048), (u32::MAX, 2 * 1024 * 1024)] {
            assert!(handle(window, chunk).is_err(), "{window} / {chunk}");
            assert_eq!(values.transfers.limits(), limits);
        }
    }

    fn dispatch_missing(message: ServerMessage) -> UnboundedReceiver<Option<ChannelMessage>> {
        let (sender, receiver) = MessageSender::new();
        let context = egui::Context::default();
        let creator = StatesCreatorClient::new(sender.clone(), context.clone(), "root".to_string());
        let values = creator.get_values();
        let client = ClientCore::new(context, sender);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        assert!(
            runtime
                .block_on(handle_message(message, &values, &client))
                .is_err()
        );
        receiver
    }

    fn assert_ack(mut receiver: UnboundedReceiver<Option<ChannelMessage>>, expected_id: u64) {
        match receiver.try_recv() {
            Ok(Some(ChannelMessage::Ack(id) | ChannelMessage::AckKey(id, _))) => {
                assert_eq!(id, expected_id)
            }
            _ => panic!("expected an ACK for {expected_id}"),
        }
        assert!(matches!(
            receiver.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Disconnected)
        ));
    }

    fn assert_no_ack(mut receiver: UnboundedReceiver<Option<ChannelMessage>>) {
        assert!(matches!(
            receiver.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Disconnected)
        ));
    }

    /// UI handles keep sending after the connection thread is gone.
    #[test]
    fn sending_after_the_receiver_is_dropped_does_not_panic() {
        let (sender, receiver) = MessageSender::new();
        drop(receiver);
        sender.send_ack(1);
        sender.send_message(&"late".to_string());
        sender.close();
    }

    #[test]
    fn missing_value_and_blocking_value_take_ack() {
        assert_ack(
            dispatch_missing((ServerHeader::Value(71, 0, 0), Bytes::new())),
            71,
        );
        assert_ack(
            dispatch_missing((ServerHeader::ValueTake(72, 0, true, 0), Bytes::new())),
            72,
        );
        assert_no_ack(dispatch_missing((
            ServerHeader::ValueTake(73, 0, false, 0),
            Bytes::new(),
        )));
    }

    #[test]
    fn missing_image_acks_only_ack_boundaries() {
        assert_ack(
            dispatch_missing((
                ServerHeader::Image(74, ImageHeader::Fill([1, 1], [0; 4], HeaderUpdate::Keep), 0),
                Bytes::new(),
            )),
            74,
        );
        assert_no_ack(dispatch_missing((
            ServerHeader::Image(
                75,
                ImageHeader::Set(ImageSetHeader::Start([1, 1], 1), ImageType::ColorAlpha),
                0,
            ),
            Bytes::new(),
        )));
    }

    #[test]
    fn missing_image_multi_acks_only_terminal_modifications() {
        assert_ack(
            dispatch_missing((
                ServerHeader::ImageMulti(
                    83,
                    ImageMultiHeader::Modify(
                        7,
                        ImageHeader::Fill([1, 1], [0; 4], HeaderUpdate::Keep),
                        0,
                    ),
                ),
                Bytes::new(),
            )),
            83,
        );
        assert_no_ack(dispatch_missing((
            ServerHeader::ImageMulti(
                84,
                ImageMultiHeader::Modify(
                    7,
                    ImageHeader::Set(ImageSetHeader::Start([1, 1], 1), ImageType::ColorAlpha),
                    0,
                ),
            ),
            Bytes::new(),
        )));
        assert_no_ack(dispatch_missing((
            ServerHeader::ImageMulti(85, ImageMultiHeader::Remove(7)),
            Bytes::new(),
        )));
    }

    fn append_server_message(bytes: &mut Vec<u8>, header: &ServerHeader, payload: &[u8]) {
        bytes.extend(postcard::to_stdvec(header).unwrap());
        bytes.extend(payload);
    }

    #[test]
    fn image_multi_parser_preserves_keys_payloads_and_state_changes() {
        let mut bytes = Vec::new();
        append_server_message(
            &mut bytes,
            &ServerHeader::ImageMulti(
                90,
                ImageMultiHeader::Modify(
                    7,
                    ImageHeader::Set(
                        ImageSetHeader::All([2, 1], HeaderUpdate::Keep),
                        ImageType::ColorAlpha,
                    ),
                    8,
                ),
            ),
            &[1, 2, 3, 4, 5, 6, 7, 8],
        );
        append_server_message(
            &mut bytes,
            &ServerHeader::ImageMulti(90, ImageMultiHeader::Remove(2)),
            &[],
        );
        append_server_message(
            &mut bytes,
            &ServerHeader::ImageMulti(90, ImageMultiHeader::Reset),
            &[],
        );
        // The first chunk of a split set only buffers pixels.
        append_server_message(
            &mut bytes,
            &ServerHeader::ImageMulti(
                90,
                ImageMultiHeader::Modify(
                    4,
                    ImageHeader::Set(ImageSetHeader::Start([2, 1], 1), ImageType::ColorAlpha),
                    4,
                ),
            ),
            &[9, 10, 11, 12],
        );

        let (mut parser, (header, data)) = MessagesParser::from_bytes(Bytes::from(bytes)).unwrap();
        assert!(header.changes_state());
        match header {
            ServerHeader::ImageMulti(
                90,
                ImageMultiHeader::Modify(
                    7,
                    ImageHeader::Set(
                        ImageSetHeader::All([2, 1], HeaderUpdate::Keep),
                        ImageType::ColorAlpha,
                    ),
                    8,
                ),
            ) => assert_eq!(data.as_ref(), &[1, 2, 3, 4, 5, 6, 7, 8]),
            _ => panic!("unexpected ImageMulti set message"),
        }
        let (header, data) = parser.next().unwrap().unwrap();
        assert!(header.changes_state() && data.is_empty());
        assert!(matches!(
            header,
            ServerHeader::ImageMulti(90, ImageMultiHeader::Remove(2))
        ));
        let (header, _) = parser.next().unwrap().unwrap();
        assert!(header.changes_state());
        assert!(matches!(
            header,
            ServerHeader::ImageMulti(90, ImageMultiHeader::Reset)
        ));
        let (header, data) = parser.next().unwrap().unwrap();
        assert!(!header.changes_state());
        assert!(matches!(
            header,
            ServerHeader::ImageMulti(
                90,
                ImageMultiHeader::Modify(
                    4,
                    ImageHeader::Set(ImageSetHeader::Start([2, 1], 1), ImageType::ColorAlpha),
                    4,
                ),
            )
        ));
        assert_eq!(data.as_ref(), &[9, 10, 11, 12]);
        assert!(parser.next().unwrap().is_none());
    }

    #[test]
    fn a_question_for_an_unknown_id_gets_a_protocol_failure() {
        let mut receiver = dispatch_missing((ServerHeader::Query(17, 1, 3, 0), Bytes::new()));
        match receiver.try_recv() {
            Ok(Some(ChannelMessage::QueryFailed(17, 3, QueryFailure::Protocol, message))) => {
                assert_eq!(message, "Query with id 17 not found")
            }
            _ => panic!("expected a failure for the question"),
        }
        assert_no_ack(receiver);
        assert_no_ack(dispatch_missing((
            ServerHeader::QueryWithdraw(17, 3),
            Bytes::new(),
        )));
    }

    #[test]
    fn query_messages_carry_their_payload_and_change_state() {
        let mut bytes = Vec::new();
        append_server_message(&mut bytes, &ServerHeader::Query(5, 7, 2, 3), &[1, 2, 3]);
        append_server_message(&mut bytes, &ServerHeader::QueryWithdraw(5, 2), &[]);
        let (mut parser, (header, data)) = MessagesParser::from_bytes(Bytes::from(bytes)).unwrap();
        assert!(header.changes_state());
        assert!(matches!(header, ServerHeader::Query(5, 7, 2, 3)));
        assert_eq!(data.as_ref(), &[1, 2, 3]);
        let (header, data) = parser.next().unwrap().unwrap();
        assert!(header.changes_state() && data.is_empty());
        assert!(matches!(header, ServerHeader::QueryWithdraw(5, 2)));
        assert!(parser.next().unwrap().is_none());
    }

    #[test]
    fn image_multi_parser_rejects_truncated_payloads() {
        let header = ServerHeader::ImageMulti(
            91,
            ImageMultiHeader::Modify(
                3,
                ImageHeader::Update(
                    ImageUpdateHeader::All([0, 0, 1, 1], HeaderUpdate::Keep),
                    ImageType::GrayAlpha,
                ),
                2,
            ),
        );
        let mut bytes = postcard::to_stdvec(&header).unwrap();
        bytes.push(7);
        assert!(matches!(
            MessagesParser::from_bytes(Bytes::from(bytes)),
            Err("Incomplete data for Image message")
        ));
    }

    #[test]
    fn missing_data_acks_only_terminal_operations() {
        assert_ack(
            dispatch_missing((
                ServerHeader::Data(
                    76,
                    DataHeader::All(
                        DataType::U8,
                        TransportType::Set(1),
                        0,
                        crate::protocol::data::HeaderUpdate::Keep,
                    ),
                ),
                Bytes::from_static(&[1]),
            )),
            76,
        );
        assert_no_ack(dispatch_missing((
            ServerHeader::Data(77, DataHeader::StartBatch(1, 0)),
            Bytes::from_static(&[1]),
        )));
        assert_ack(
            dispatch_missing((
                ServerHeader::MultiData(
                    78,
                    MultiDataHeader::Modify(
                        3,
                        DataHeader::All(
                            DataType::U8,
                            TransportType::Set(1),
                            0,
                            crate::protocol::data::HeaderUpdate::Keep,
                        ),
                    ),
                ),
                Bytes::from_static(&[1]),
            )),
            78,
        );
    }

    #[test]
    fn missing_take_data_acks_only_terminal_operations() {
        assert_ack(
            dispatch_missing((
                ServerHeader::DataTake(79, DataTakeHeader::All(DataType::U8, 1, 0, None), true),
                Bytes::from_static(&[1]),
            )),
            79,
        );
        assert_no_ack(dispatch_missing((
            ServerHeader::DataTake(80, DataTakeHeader::StartBatch(1, 0), true),
            Bytes::from_static(&[1]),
        )));
        assert_ack(
            dispatch_missing((
                ServerHeader::DataMultiTake(
                    81,
                    DataMultiTakeHeader::Modify(
                        3,
                        DataTakeHeader::All(DataType::U8, 1, 0, None),
                        true,
                    ),
                ),
                Bytes::from_static(&[1]),
            )),
            81,
        );
        // A non-blocking transfer is acknowledged as well.
        assert_ack(
            dispatch_missing((
                ServerHeader::DataMultiTake(
                    82,
                    DataMultiTakeHeader::Modify(
                        3,
                        DataTakeHeader::All(DataType::U8, 1, 0, None),
                        false,
                    ),
                ),
                Bytes::from_static(&[1]),
            )),
            82,
        );
        assert_no_ack(dispatch_missing((
            ServerHeader::DataMultiTake(82, DataMultiTakeHeader::Remove(3)),
            Bytes::new(),
        )));
    }
}

#[cfg(test)]
mod malformed_tests {
    use super::*;
    use crate::client::states_creator::StatesCreatorClient;
    use crate::{StatesCreator, Typed};

    #[test]
    fn truncated_headers_payloads_and_later_messages_do_not_hide_valid_updates() {
        let header = ServerHeader::Value(17, 2, 2);
        let mut full = postcard::to_stdvec(&header).unwrap();
        full.extend([1, 2]);
        for length in 0..full.len() {
            assert!(
                MessagesParser::from_bytes(Bytes::copy_from_slice(&full[..length])).is_err(),
                "accepted truncated frame length {length}"
            );
        }
        let mut mixed = full.clone();
        mixed.push(255);
        let (mut parser, first) = MessagesParser::from_bytes(mixed.into()).unwrap();
        assert!(
            matches!(first, (ServerHeader::Value(17, 2, 2), ref data) if data.as_ref() == [1, 2])
        );
        assert!(parser.next().is_err());
        assert!(
            MessagesParser::from_bytes(full.into()).is_ok(),
            "next frame remains parseable"
        );
    }

    #[test]
    fn invalid_value_type_and_payload_ack_preserve_state_and_allow_recovery() {
        let (sender, mut receiver) = MessageSender::new();
        let context = egui::Context::default();
        let mut creator = StatesCreatorClient::new(sender.clone(), context.clone(), "root".into());
        let value: crate::Value<i32> = creator.value("number", 37);
        let values = creator.get_values();
        let id = *values.states.keys().next().unwrap();
        let type_id = <i32 as Typed>::get_type().get_hash();
        let client = ClientCore::new(context, sender);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for (kind, payload) in [
            (type_id.wrapping_add(1), Bytes::from_static(&[0])),
            (type_id, Bytes::from_static(&[255])),
        ] {
            assert!(
                runtime
                    .block_on(handle_message(
                        (ServerHeader::Value(id, kind, 0), payload),
                        &values,
                        &client
                    ))
                    .is_err()
            );
            assert_eq!(value.get(), 37);
            crate::test_support::ack(&mut receiver, id);
        }
        runtime
            .block_on(handle_message(
                (
                    ServerHeader::Value(id, type_id, 0),
                    postcard::to_stdvec(&-91i32).unwrap().into(),
                ),
                &values,
                &client,
            ))
            .unwrap();
        assert_eq!(value.get(), -91);
        crate::test_support::ack(&mut receiver, id);
    }
}

#[cfg(test)]
mod serializer_tests {
    use super::*;
    use crate::protocol::{VALUE_MAX_SIZE, WEBSOCKET_MAX_SIZE};

    /// Splits one outgoing frame into its client messages.
    fn headers(frame: &FastVec<64>) -> Vec<ClientHeader> {
        let bytes = match frame {
            FastVec::Heap(data) => data.clone(),
            FastVec::Stack(data) => data.as_ref().to_vec(),
        };
        let mut rest = &bytes[..];
        let mut headers = Vec::new();
        while !rest.is_empty() {
            let (header, after) = postcard::take_from_bytes::<ClientHeader>(rest).unwrap();
            let payload = match header {
                ClientHeader::Value(_, _, _, size)
                | ClientHeader::Signal(_, _, size)
                | ClientHeader::Message(size)
                | ClientHeader::Transfer(_, _, size)
                | ClientHeader::Request(_, _, _, size)
                | ClientHeader::QueryAnswer(_, _, _, size)
                | ClientHeader::QueryFailed(_, _, _, size)
                | ClientHeader::Join(_, size) => size as usize,
                ClientHeader::Ack(_)
                | ClientHeader::AckKey(..)
                | ClientHeader::Handshake(..)
                | ClientHeader::LaneAck
                | ClientHeader::RequestCancel(..) => 0,
            };
            rest = &after[payload..];
            headers.push(header);
        }
        headers
    }

    fn frames(sender: &MessageSender, serializer: &mut MessagesSerializer) -> Vec<FastVec<64>> {
        sender.close();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut frames = Vec::new();
        while let Some(frame) = runtime.block_on(serializer.next()) {
            frames.push(frame);
        }
        frames
    }

    /// Same batching contract as the server: at most `MAX_MSG_COUNT` messages.
    #[test]
    fn batches_hold_at_most_max_msg_count_messages_in_order() {
        let (sender, receiver) = MessageSender::new();
        let mut serializer = MessagesSerializer::new(receiver, Role::Active);
        let total = MAX_MSG_COUNT as u64 + 5;
        for id in 0..total {
            sender.send_ack(id);
        }
        let frames = frames(&sender, &mut serializer);
        let mut acked = Vec::new();
        for frame in &frames {
            let headers = headers(frame);
            assert!(
                headers.len() <= MAX_MSG_COUNT,
                "a frame held {} messages",
                headers.len()
            );
            acked.extend(headers.into_iter().map(|header| match header {
                ClientHeader::Ack(id) => id,
                _ => panic!("unexpected message"),
            }));
        }
        assert_eq!(acked, (0..total).collect::<Vec<_>>());
    }

    /// Values may each be as large as `VALUE_MAX_SIZE`; batching them must not
    /// produce a frame the server rejects.
    #[test]
    fn batches_of_maximum_values_stay_within_the_frame_limit() {
        let (sender, receiver) = MessageSender::new();
        let mut serializer = MessagesSerializer::new(receiver, Role::Active);
        let payload = vec![7u8; VALUE_MAX_SIZE];
        for id in 0..15 {
            sender.send(ChannelMessage::Value(
                id,
                1,
                false,
                FastVec::Heap(payload.clone()),
            ));
        }
        let frames = frames(&sender, &mut serializer);
        let mut ids = Vec::new();
        for frame in &frames {
            assert!(
                frame.len() <= WEBSOCKET_MAX_SIZE,
                "frame of {} bytes exceeds the {WEBSOCKET_MAX_SIZE} byte limit",
                frame.len()
            );
            ids.extend(headers(frame).into_iter().map(|header| match header {
                ClientHeader::Value(id, ..) => id,
                _ => panic!("unexpected message"),
            }));
        }
        assert_eq!(ids, (0..15).collect::<Vec<_>>());
    }

    /// The client cuts the message of a question it cannot answer, as the
    /// server does for requests.
    #[test]
    fn a_query_failure_message_is_cut() {
        use crate::protocol::MAX_FAILURE_MESSAGE;

        let (sender, receiver) = MessageSender::new();
        let mut serializer = MessagesSerializer::new(receiver, Role::Active);
        let long = "é".repeat(VALUE_MAX_SIZE);
        sender.send(ChannelMessage::QueryFailed(
            3,
            4,
            QueryFailure::Protocol,
            long,
        ));
        sender.send(ChannelMessage::QueryFailed(
            3,
            5,
            QueryFailure::TooLarge,
            "ignored".into(),
        ));
        sender.send(ChannelMessage::QueryAnswer(3, 9, 6, FastVec::Heap(vec![1])));
        let frames = frames(&sender, &mut serializer);
        let bytes = frames[0].as_slice().to_vec();
        let (header, rest) = postcard::take_from_bytes::<ClientHeader>(&bytes).unwrap();
        let ClientHeader::QueryFailed(3, 4, QueryFailure::Protocol, len) = header else {
            panic!("expected the failure first");
        };
        let message: String = postcard::from_bytes(&rest[..len as usize]).unwrap();
        assert!(message.len() <= MAX_FAILURE_MESSAGE && message.ends_with("é…"));
        assert!(matches!(
            headers(&frames[0])[1..],
            [
                ClientHeader::QueryFailed(3, 5, QueryFailure::TooLarge, 0),
                ClientHeader::QueryAnswer(3, 9, 6, 1)
            ]
        ));
    }

    #[test]
    fn close_flushes_queued_messages_and_then_stops() {
        let (sender, receiver) = MessageSender::new();
        let mut serializer = MessagesSerializer::new(receiver, Role::Active);
        sender.send_ack(1);
        sender.send_message(&"diagnostic".to_string());
        let frames = frames(&sender, &mut serializer);
        assert_eq!(frames.len(), 1);
        assert!(matches!(
            headers(&frames[0])[..],
            [ClientHeader::Ack(1), ClientHeader::Message(_)]
        ));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert!(runtime.block_on(serializer.next()).is_none());
    }

    /// On a passive connection only error reports and lane acks go to the server. Every
    /// other message is dropped where it is serialized.
    #[test]
    fn a_passive_connection_sends_only_error_reports_and_lane_acks() {
        let (sender, receiver) = MessageSender::new();
        let mut serializer = MessagesSerializer::new(receiver, Role::Passive);
        let data = || FastVec::Heap(vec![1]);
        sender.send_ack(1);
        sender.send_ack_key(2, 3);
        sender.send(ChannelMessage::LaneAck);
        sender.send(ChannelMessage::Raw(vec![0]));
        sender.send(ChannelMessage::Value(4, 1, false, data()));
        sender.send(ChannelMessage::Signal(5, 1, data()));
        sender.send(ChannelMessage::Request(6, 1, 1, data()));
        sender.send(ChannelMessage::RequestCancel(6, 1));
        sender.send(ChannelMessage::QueryAnswer(7, 1, 1, data()));
        sender.send(ChannelMessage::QueryFailed(
            7,
            1,
            QueryFailure::TooLarge,
            String::new(),
        ));
        sender.send_message(&"report".to_string());
        sender.send_ack(8);
        let frames = frames(&sender, &mut serializer);
        assert_eq!(frames.len(), 1);
        assert!(matches!(
            headers(&frames[0])[..],
            [ClientHeader::LaneAck, ClientHeader::Message(_)]
        ));
    }

    /// A queue of dropped messages yields no frame: the serializer waits for
    /// a message that goes, and a closed queue still ends it.
    #[test]
    fn a_passive_connection_never_sends_an_empty_frame() {
        let (sender, receiver) = MessageSender::new();
        let mut serializer = MessagesSerializer::new(receiver, Role::Passive);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        sender.send_ack(1);
        sender.send_ack(2);
        let waited = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_millis(50), serializer.next()).await
        });
        assert!(waited.is_err(), "a frame of dropped messages was returned");
        sender.send_ack(3);
        sender.send_message(&"report".to_string());
        let frame = runtime.block_on(serializer.next()).unwrap();
        assert!(matches!(headers(&frame)[..], [ClientHeader::Message(_)]));
        sender.send_ack(4);
        sender.close();
        assert!(runtime.block_on(serializer.next()).is_none());
    }
}
