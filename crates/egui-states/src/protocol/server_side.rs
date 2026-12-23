//! The server's side of the wire format: encoding its messages and
//! decoding the client's.

use serde::{Deserialize, Serialize};

use crate::protocol::fastvec::{FastVec, serialize_to_data};
use crate::protocol::header::{ClientHeader, ServerHeader};
use crate::protocol::request::RequestFailure;
use crate::protocol::{VALUE_MAX_SIZE, cut_failure_message};

/// Chunk size of bulk transfers: Data, takes, image sets and collection
/// replacements. Kept this small because the WebSocket library moves the
/// unsent rest of a message after every partial socket write, which costs
/// time quadratic in the message size. `FRAME_FLUSH_SIZE` bounds a frame of
/// merged small messages to about the same size.
pub(crate) const TRANSFER_CHUNK_SIZE: usize = 512 * 1024;

/// The longest encoding of a Data message's server header; a test checks the
/// worst case of every variant.
pub(crate) const MAX_SERVER_HEADER_LEN: usize = 64;

// The message that completes a transfer carries a chunk of elements and a
// typed header of up to a value's size; it must fit one WebSocket frame.
const _: () = assert!(
    TRANSFER_CHUNK_SIZE + VALUE_MAX_SIZE + MAX_SERVER_HEADER_LEN
        <= crate::protocol::WEBSOCKET_MAX_SIZE
);

impl ServerHeader {
    pub fn serialize_value<const N: usize>(
        id: u64,
        type_id: u32,
        value_data: &[u8],
    ) -> Result<FastVec<N>, &'static str> {
        let header = ServerHeader::Value(id, type_id, value_data.len() as u32);
        let mut data = FastVec::<N>::new();
        serialize_to_data(&header, &mut data).map_err(|_| "Failed to serialize header")?;
        data.extend_from_slice(value_data);
        Ok(data)
    }

    pub fn serialize_static<const N: usize>(
        id: u64,
        type_id: u32,
        value_data: &[u8],
    ) -> Result<FastVec<N>, &'static str> {
        let header = ServerHeader::Static(id, type_id, value_data.len() as u32);
        let mut data = FastVec::<N>::new();
        serialize_to_data(&header, &mut data).map_err(|_| "Failed to serialize header")?;
        data.extend_from_slice(value_data);
        Ok(data)
    }

    pub fn serialize_value_take<const N: usize>(
        id: u64,
        type_id: u32,
        blocking: bool,
        value_data: &[u8],
    ) -> Result<FastVec<N>, &'static str> {
        let header = ServerHeader::ValueTake(id, type_id, blocking, value_data.len() as u32);
        let mut data = FastVec::<N>::new();
        serialize_to_data(&header, &mut data).map_err(|_| "Failed to serialize header")?;
        data.extend_from_slice(value_data);
        Ok(data)
    }

    /// The answer to request `number` of the request state `id`.
    pub fn serialize_request_done<const N: usize>(
        id: u64,
        type_id: u32,
        number: u32,
        answer: &[u8],
    ) -> Result<FastVec<N>, &'static str> {
        let header = ServerHeader::RequestDone(id, type_id, number, answer.len() as u32);
        let mut data = FastVec::<N>::new();
        serialize_to_data(&header, &mut data).map_err(|_| "Failed to serialize header")?;
        data.extend_from_slice(answer);
        Ok(data)
    }

    /// The failure of request `number` of the request state `id`; `message`
    /// is sent for every kind but [`RequestFailure::NoHandler`], cut to
    /// [`MAX_FAILURE_MESSAGE`](crate::protocol::MAX_FAILURE_MESSAGE) bytes.
    pub fn serialize_request_failed<const N: usize>(
        id: u64,
        number: u32,
        failure: RequestFailure,
        message: &str,
    ) -> Result<FastVec<N>, &'static str> {
        let payload = match failure {
            RequestFailure::NoHandler => Vec::new(),
            _ => postcard::to_stdvec(&cut_failure_message(message))
                .map_err(|_| "Failed to serialize the message")?,
        };
        let header = ServerHeader::RequestFailed(id, number, failure, payload.len() as u32);
        let mut data = FastVec::<N>::new();
        serialize_to_data(&header, &mut data).map_err(|_| "Failed to serialize header")?;
        data.extend_from_slice(&payload);
        Ok(data)
    }

    /// Question `number` of the query state `id`.
    pub fn serialize_query<const N: usize>(
        id: u64,
        type_id: u32,
        number: u32,
        question: &[u8],
    ) -> Result<FastVec<N>, &'static str> {
        let header = ServerHeader::Query(id, type_id, number, question.len() as u32);
        let mut data = FastVec::<N>::new();
        serialize_to_data(&header, &mut data).map_err(|_| "Failed to serialize header")?;
        data.extend_from_slice(question);
        Ok(data)
    }

    /// Takes back question `number` of the query state `id`.
    pub fn serialize_query_withdraw<const N: usize>(
        id: u64,
        number: u32,
    ) -> Result<FastVec<N>, &'static str> {
        let mut data = FastVec::<N>::new();
        serialize_to_data(&ServerHeader::QueryWithdraw(id, number), &mut data)
            .map_err(|_| "Failed to serialize header")?;
        Ok(data)
    }
}

impl ClientHeader {
    /// Bytes of payload that follow this header in the frame.
    pub(crate) fn payload_len(&self) -> u32 {
        match self {
            Self::Value(.., size)
            | Self::Signal(.., size)
            | Self::Message(size)
            | Self::Transfer(.., size)
            | Self::Request(.., size)
            | Self::QueryAnswer(.., size)
            | Self::QueryFailed(.., size)
            | Self::Join(_, size) => *size,
            Self::Ack(_)
            | Self::AckKey(..)
            | Self::Handshake(..)
            | Self::LaneAck
            | Self::RequestCancel(..) => 0,
        }
    }

    #[inline]
    pub fn deserialize(msg: &[u8]) -> Result<(Self, usize), ()> {
        let (header, rest) = postcard::take_from_bytes::<Self>(msg).map_err(|_| ())?;
        Ok((header, msg.len() - rest.len()))
    }
}

impl<const N: usize> FastVec<N> {
    #[inline]
    pub(crate) fn new_heap() -> Self {
        Self::Heap(Vec::new())
    }

    pub(crate) fn reserve_exact(&mut self, additional: usize) {
        match self {
            Self::Heap(vec) => vec.reserve_exact(additional),
            Self::Stack(stack_vec) => {
                let len = stack_vec.len();
                if len + additional > N {
                    let mut new_vec = Vec::with_capacity(len + additional);
                    new_vec.extend_from_slice(&stack_vec.0[..len]);
                    *self = Self::Heap(new_vec);
                }
            }
        }
    }

    pub fn extend_from_slice(&mut self, data: &[u8]) {
        match self {
            Self::Heap(vec) => {
                vec.extend_from_slice(data);
            }
            Self::Stack(stack_vec) => {
                let len = stack_vec.len();
                if len + data.len() <= N {
                    stack_vec.0[len..len + data.len()].copy_from_slice(data);
                    stack_vec.1 = (len + data.len()) as u8;
                } else {
                    let mut new_vec = Vec::with_capacity(len + data.len());
                    new_vec.extend_from_slice(&stack_vec.0[..len]);
                    new_vec.extend_from_slice(data);
                    *self = Self::Heap(new_vec);
                }
            }
        }
    }
}

#[inline]
pub(crate) fn deserialize_value<T>(data: &[u8]) -> Result<(T, usize), ()>
where
    T: for<'a> Deserialize<'a>,
{
    let (value, new_data) = postcard::take_from_bytes::<T>(data).map_err(|_| ())?;
    Ok((value, data.len() - new_data.len()))
}

#[inline]
pub(crate) fn serialize_heap<T, const N: usize>(value: &T) -> Result<FastVec<N>, ()>
where
    T: Serialize,
{
    postcard::serialize_with_flavor::<T, FastVec<N>, FastVec<N>>(value, FastVec::new_heap())
        .map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::MAX_FAILURE_MESSAGE;
    use crate::protocol::data::{
        DataHeader, DataMultiTakeHeader, DataTakeHeader, DataType, HeaderBytes, HeaderUpdate,
        MultiDataHeader, TransportType,
    };
    use crate::protocol::fastvec::serialize;
    use crate::protocol::image::ImageUpdateHeader;
    use crate::protocol::image::{ImageHeader, ImageMultiHeader, ImageSetHeader, ImageType};

    #[test]
    fn every_kind_of_failure_message_is_cut() {
        let long = "y".repeat(VALUE_MAX_SIZE);
        for failure in [
            RequestFailure::Rejected,
            RequestFailure::Handler,
            RequestFailure::Protocol,
        ] {
            let data = ServerHeader::serialize_request_failed::<64>(1, 2, failure, &long).unwrap();
            let bytes = data.into_bytes();
            let (header, payload) = postcard::take_from_bytes::<ServerHeader>(&bytes).unwrap();
            let message: String = postcard::from_bytes(payload).unwrap();
            assert_eq!(message.len(), MAX_FAILURE_MESSAGE);
            assert!(matches!(
                header,
                ServerHeader::RequestFailed(1, 2, kind, length)
                    if kind == failure && length as usize == payload.len()
            ));
        }
    }

    #[test]
    fn a_question_and_its_withdrawal_carry_their_numbers() {
        let data = ServerHeader::serialize_query::<64>(300, 7, 2, &[1, 2, 3]).unwrap();
        let bytes = data.into_bytes();
        let (header, payload) = postcard::take_from_bytes::<ServerHeader>(&bytes).unwrap();
        assert!(matches!(header, ServerHeader::Query(300, 7, 2, 3)));
        assert_eq!(payload, [1, 2, 3]);

        let data = ServerHeader::serialize_query_withdraw::<64>(300, 2).unwrap();
        let bytes = data.into_bytes();
        let (header, payload) = postcard::take_from_bytes::<ServerHeader>(&bytes).unwrap();
        assert!(matches!(header, ServerHeader::QueryWithdraw(300, 2)));
        assert!(payload.is_empty());
    }

    #[test]
    fn query_messages_of_the_client_declare_their_payload() {
        use crate::protocol::query::QueryFailure;

        assert_eq!(ClientHeader::QueryAnswer(1, 2, 3, 9).payload_len(), 9);
        assert_eq!(
            ClientHeader::QueryFailed(1, 3, QueryFailure::Protocol, 4).payload_len(),
            4
        );
    }

    #[test]
    fn every_data_and_image_header_fits_the_reserved_length() {
        let header = HeaderBytes {
            type_id: u32::MAX,
            size: u32::MAX,
        };
        let set = HeaderUpdate::Set(header);
        let transport = TransportType::Replace(u64::MAX, u64::MAX);
        let data = || {
            [
                DataHeader::All(DataType::F64, transport, u32::MAX, set),
                DataHeader::StartBatch(u64::MAX, u32::MAX),
                DataHeader::Batch(u32::MAX),
                DataHeader::End(DataType::F64, transport, u32::MAX, set),
                DataHeader::Drain(u64::MAX, u64::MAX, set),
                DataHeader::Clear(set),
                DataHeader::Header(header),
            ]
        };
        let take = || {
            [
                DataTakeHeader::All(DataType::F64, u64::MAX, u32::MAX, Some(header)),
                DataTakeHeader::StartBatch(u64::MAX, u32::MAX),
                DataTakeHeader::Batch(u32::MAX),
                DataTakeHeader::End(DataType::F64, u64::MAX, u32::MAX, Some(header)),
            ]
        };
        let mut messages = Vec::new();
        messages.extend(data().map(|header| ServerHeader::Data(u64::MAX, header)));
        messages.extend(data().map(|header| {
            ServerHeader::MultiData(u64::MAX, MultiDataHeader::Modify(u32::MAX, header))
        }));
        messages.extend(take().map(|header| ServerHeader::DataTake(u64::MAX, header, true)));
        messages.extend(take().map(|header| {
            ServerHeader::DataMultiTake(
                u64::MAX,
                DataMultiTakeHeader::Modify(u32::MAX, header, true),
            )
        }));
        let max = [u32::MAX; 2];
        let rect = [u32::MAX; 4];
        let image = || {
            [
                ImageHeader::Set(ImageSetHeader::All(max, set), ImageType::GrayAlpha),
                ImageHeader::Set(ImageSetHeader::Start(max, u32::MAX), ImageType::GrayAlpha),
                ImageHeader::Set(ImageSetHeader::End(u32::MAX, set), ImageType::GrayAlpha),
                ImageHeader::Update(ImageUpdateHeader::All(rect, set), ImageType::GrayAlpha),
                ImageHeader::Update(
                    ImageUpdateHeader::Start(rect, u32::MAX),
                    ImageType::GrayAlpha,
                ),
                ImageHeader::Update(ImageUpdateHeader::End(u32::MAX, set), ImageType::GrayAlpha),
                ImageHeader::Fill(max, [u8::MAX; 4], set),
                ImageHeader::Header(header),
            ]
        };
        messages.extend(image().map(|header| ServerHeader::Image(u64::MAX, header, u32::MAX)));
        messages.extend(image().map(|header| {
            ServerHeader::ImageMulti(
                u64::MAX,
                ImageMultiHeader::Modify(u32::MAX, header, u32::MAX),
            )
        }));
        assert_eq!(messages.len(), 38);
        for message in &messages {
            let len = serialize::<_, 128>(message).unwrap().len();
            assert!(len <= MAX_SERVER_HEADER_LEN, "{len} bytes");
        }
    }
}
