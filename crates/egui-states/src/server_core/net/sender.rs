#[cfg(test)]
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use bytes::Bytes;

use crate::protocol::{FastVec, StackVec};
use crate::server_core::transfer::Messages;

/// One queued message.
///
/// Flattened directly across inline stack storage, owned heap storage, and
/// shared [`Bytes`] so the active client's channel stays compact (40 bytes,
/// one discriminant check) with no nested enum overhead.
pub(crate) enum SenderData {
    /// A small owned message kept inline on the stack.
    Stack(StackVec<32>),
    /// An owned heap-allocated message.
    Heap(Vec<u8>),
    /// A message whose bytes are shared with passive viewers.
    Shared(Bytes),
}

impl SenderData {
    /// The bytes of this message as a slice.
    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Stack(data) => data.as_slice(),
            Self::Heap(data) => data.as_slice(),
            Self::Shared(data) => data.as_ref(),
        }
    }

    /// The length of the message in bytes.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Stack(data) => data.len(),
            Self::Heap(data) => data.len(),
            Self::Shared(data) => data.len(),
        }
    }

    /// The message as bytes for the socket, without a copy.
    #[inline]
    pub(crate) fn into_bytes(self) -> Bytes {
        match self {
            Self::Stack(data) => Bytes::from_owner(data),
            Self::Heap(data) => Bytes::from_owner(data),
            Self::Shared(data) => data,
        }
    }

    /// A copy of the message's bytes.
    #[cfg(test)]
    pub(crate) fn to_vec(&self) -> Vec<u8> {
        self.as_slice().to_vec()
    }

    /// Appends `other` to this message, for merging small messages into one
    /// frame.
    ///
    /// A shared message is never written to: it is first copied into a new
    /// owned heap buffer that also holds `other`.
    pub(crate) fn extend_from(&mut self, other: &SenderData) {
        let other = other.as_slice();
        match self {
            Self::Heap(vec) => vec.extend_from_slice(other),
            Self::Stack(stack) => {
                let mut owned = FastVec::Stack(std::mem::replace(
                    stack,
                    match FastVec::<32>::new() {
                        FastVec::Stack(empty) => empty,
                        FastVec::Heap(_) => unreachable!(),
                    },
                ));
                owned.extend_from_slice(other);
                *self = Self::from(owned);
            }
            Self::Shared(shared) => {
                let mut data = Vec::with_capacity(shared.len() + other.len());
                data.extend_from_slice(shared);
                data.extend_from_slice(other);
                *self = Self::Heap(data);
            }
        }
    }
}

/// `messages` as their bytes and whether each goes in a frame of its own.
#[cfg(test)]
pub(crate) fn plain(messages: &Messages) -> Vec<(Vec<u8>, bool)> {
    messages
        .iter()
        .map(|(message, single)| (message.to_vec(), *single))
        .collect()
}

impl From<FastVec<32>> for SenderData {
    #[inline]
    fn from(data: FastVec<32>) -> Self {
        match data {
            FastVec::Stack(stack) => Self::Stack(stack),
            FastVec::Heap(vec) => Self::Heap(vec),
        }
    }
}

impl From<Bytes> for SenderData {
    #[inline]
    fn from(data: Bytes) -> Self {
        Self::Shared(data)
    }
}

/// A queued message and whether it must go in a frame of its own; `None`
/// closes the connection.
pub(crate) type QueuedMessage = Option<(SenderData, bool)>;
/// The receiving end of one lane.
pub(crate) type LaneReceiver = UnboundedReceiver<QueuedMessage>;

/// The receiving ends of a connection's two lanes.
///
/// The writer sends the normal lane first. The low-priority lane carries the
/// bulk states created with low priority; it is sent only while the normal
/// lane is empty, within a window of unconfirmed bytes.
pub(crate) struct MessageReceiver {
    pub(crate) normal: LaneReceiver,
    pub(crate) low: LaneReceiver,
}

impl MessageReceiver {
    /// Takes the next message of the normal lane without waiting.
    #[cfg(test)]
    pub(crate) fn try_recv(&mut self) -> Result<QueuedMessage, TryRecvError> {
        self.normal.try_recv()
    }

    /// Takes every message the normal lane holds, as its bytes and whether
    /// it goes in a frame of its own.
    #[cfg(test)]
    pub(crate) fn drain(&mut self) -> Vec<(Vec<u8>, bool)> {
        let mut messages = Vec::new();
        while let Ok(Some((message, single))) = self.normal.try_recv() {
            messages.push((message.to_vec(), single));
        }
        messages
    }

    /// Drops every message both lanes hold.
    pub(crate) fn clear(&mut self) {
        while self.normal.try_recv().is_ok() {}
        while self.low.try_recv().is_ok() {}
    }
}

#[derive(Clone)]
pub(crate) struct MessageSender {
    internal_sender: UnboundedSender<QueuedMessage>,
    /// The low-priority lane, for [`MessageSender::lane`].
    low: UnboundedSender<QueuedMessage>,
}
impl MessageSender {
    pub(crate) fn new() -> (Self, MessageReceiver) {
        let (sender, normal) = unbounded_channel();
        let (low_sender, low) = unbounded_channel();
        (
            Self {
                internal_sender: sender,
                low: low_sender,
            },
            MessageReceiver { normal, low },
        )
    }

    /// A sender into the low-priority lane with `low_priority`, otherwise
    /// into this sender's lane.
    pub(crate) fn lane(&self, low_priority: bool) -> Self {
        match low_priority {
            true => Self {
                internal_sender: self.low.clone(),
                low: self.low.clone(),
            },
            false => self.clone(),
        }
    }

    /// Queues `msg`, which may be merged with the messages queued after it.
    #[inline]
    pub(crate) fn send(&self, msg: impl Into<SenderData>) {
        let _ = self.internal_sender.send(Some((msg.into(), false)));
    }

    /// Queues `msg`; with `single` it goes out in a frame of its own.
    #[inline]
    pub(crate) fn send_set(&self, msg: impl Into<SenderData>, single: bool) {
        let _ = self.internal_sender.send(Some((msg.into(), single)));
    }

    /// Queues `messages` in their order, each with its own framing flag.
    pub(crate) fn send_all(&self, messages: Messages) {
        for (message, single) in messages {
            self.send_set(message, single);
        }
    }

    #[inline]
    pub(crate) fn close(&self) {
        let _ = self.internal_sender.send(None);
    }
}

#[cfg(test)]
mod tests {
    use postcard::ser_flavors::Flavor;

    use super::*;

    /// A deterministic xorshift generator, so the model test needs no dependency.
    struct Random(u64);

    impl Random {
        fn next(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % bound as u64) as usize
        }

        fn bytes(&mut self, len: usize) -> Vec<u8> {
            (0..len).map(|_| self.next(256) as u8).collect()
        }

        /// A message holding `bytes`: on the stack, on the heap or shared.
        fn message(&mut self, bytes: &[u8]) -> SenderData {
            match self.next(3) {
                0 if bytes.len() <= 32 => {
                    let mut data = FastVec::<32>::new();
                    data.try_extend(bytes).unwrap();
                    SenderData::from(data)
                }
                1 => SenderData::Heap(bytes.to_vec()),
                _ => SenderData::Shared(Bytes::copy_from_slice(bytes)),
            }
        }
    }

    /// Merging any mix of owned and shared messages must behave like
    /// `Vec::extend`, and must never change the bytes of a shared message.
    #[test]
    fn sender_data_appends_match_a_vec_model_for_owned_and_shared_messages() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        for _ in 0..500 {
            let len = random.next(48);
            let first = random.bytes(len);
            let mut data = random.message(&first);
            let first_shared = match &data {
                SenderData::Shared(bytes) => Some(bytes.clone()),
                SenderData::Stack(_) | SenderData::Heap(_) => None,
            };
            let mut model = first.clone();
            let mut others = Vec::new();
            for _ in 0..6 {
                let len = random.next(48);
                let bytes = random.bytes(len);
                let other = random.message(&bytes);
                data.extend_from(&other);
                model.extend(&bytes);
                assert_eq!(data.to_vec(), model);
                assert_eq!(data.len(), model.len());
                others.push((other, bytes));
            }
            if let Some(shared) = first_shared {
                assert_eq!(shared.as_ref(), first.as_slice());
            }
            for (other, bytes) in others {
                assert_eq!(other.to_vec(), bytes);
            }
            assert_eq!(data.into_bytes().as_ref(), model.as_slice());
        }
    }

    #[test]
    fn a_shared_message_is_sent_without_a_copy() {
        let bytes = Bytes::from(vec![1, 2, 3]);
        let data = SenderData::from(bytes.clone());
        assert_eq!(data.len(), 3);
        let sent = data.into_bytes();
        assert_eq!(sent.as_ptr(), bytes.as_ptr());
    }
}
