//! Server handles for contiguous and one-shot numeric buffers.

use std::marker::PhantomData;
use std::sync::Arc;

use bytes::Bytes;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::protocol::data::{DataType, header_type_id};
use crate::server_core::states::data::{Data as CoreData, DataMulti as CoreDataMulti, DataSlice};
use crate::server_core::states::data_take::{
    DataMultiTake as CoreDataMultiTake, DataTake as CoreDataTake,
};
use crate::typed::Typed;

use super::state_server::{StateServer, deserialize_bytes, serialize_bytes};
use super::{Result, ServerError};

/// The header type of a [`Data`] or image state: any `Typed` value sent with
/// the buffer or image, `()` (the default) for a state without one.
///
/// It must match the client's header type. A state with a header type never
/// holds content without a header: the change that creates it, the first set
/// of a [`Data`], an [`Image`](super::Image) or an index of a [`DataMulti`]
/// or [`ImageMulti`](super::ImageMulti), and every take must carry one. A custom [`Typed`] type whose [`Typed::get_type`] is
/// [`crate::ObjectType::Empty`] also means no header; it must decode from no
/// bytes.
pub trait HeaderValue: Typed + Serialize + DeserializeOwned + Send + Sync + 'static {}

impl<H> HeaderValue for H where H: Typed + Serialize + DeserializeOwned + Send + Sync + 'static {}

pub(super) fn header_type<H: HeaderValue>() -> Option<u32> {
    header_type_id(&H::get_type())
}

/// `data` with its encoded `header`, for the cores.
fn with_header<'a, T: DataElement>(data: &'a [T], header: Option<&'a Bytes>) -> DataSlice<'a> {
    DataSlice {
        header: header.map(|header| header.as_ref()),
        ..data_slice(data)
    }
}

pub(super) fn decode_header<H: HeaderValue>(header: &[u8]) -> Result<H> {
    deserialize_bytes(header)
}

/// A numeric element that can be transported by a [`Data`] state.
///
/// Built-in implementations are provided for `u8` through `u64`, `i8` through
/// `i64`, `f32`, and `f64`. Bytes are transported in native-endian form.
///
/// # Safety
///
/// `TYPE_ID` must identify a protocol data type with exactly the same size as
/// `Self`. Every bit pattern received for that protocol type must also be a
/// valid value of `Self`, and `Self` must not contain padding bytes.
pub unsafe trait DataElement: Copy + Send + Sync + 'static {
    /// Numeric protocol type identifier for `Self`.
    const TYPE_ID: u8;
}

macro_rules! impl_data_element {
    ($(($ty:ty, $variant:ident)),* $(,)?) => {
        $(
            unsafe impl DataElement for $ty {
                const TYPE_ID: u8 = DataType::$variant.id();
            }
        )*
    };
}

impl_data_element! {
    (u8, U8),
    (u16, U16),
    (u32, U32),
    (u64, U64),
    (i8, I8),
    (i16, I16),
    (i32, I32),
    (i64, I64),
    (f32, F32),
    (f64, F64),
}

fn data_type<T: DataElement>() -> DataType {
    DataType::from_id(T::TYPE_ID).expect("DataElement type id must be valid")
}

fn data_slice<T: DataElement>(data: &[T]) -> DataSlice<'_> {
    // SAFETY: `DataElement` types have no padding, so their values are plain bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), std::mem::size_of_val(data))
    };
    DataSlice {
        bytes,
        data_type: data_type::<T>(),
        header: None,
    }
}

fn data_from_bytes<T: DataElement>(data: &[u8]) -> Result<Vec<T>> {
    let size = std::mem::size_of::<T>();
    if size == 0 || !data.len().is_multiple_of(size) {
        return Err(ServerError::new("invalid data byte size"));
    }

    let count = data.len() / size;
    let mut result = Vec::<T>::with_capacity(count);
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), result.as_mut_ptr() as *mut u8, data.len());
        result.set_len(count);
    }
    Ok(result)
}

/// Server-side contiguous numeric buffer mirrored on the client, with an
/// optional typed header `H`.
///
/// The data starts "not set": the getters return `None`, here and on the
/// client, until [`Self::set`] or [`Self::set_with_header`] creates it, so an
/// empty buffer differs from no data. With a header type, the set that
/// creates the data must carry a header. Every other change needs data that
/// is set, and [`Self::reset`] returns the data and its header to "not set".
///
/// The methods without a header keep the current one. A header sent with a
/// change reaches the client together with the buffer.
///
/// The client acknowledges [`Self::set`], [`Self::add`], [`Self::replace`]
/// and [`Self::remove`], with their `_with_header` forms, and one of these
/// changes is sent at a time: a call blocks until the client has acknowledged
/// the previous one, then queues its change and returns. With `wait`, the
/// call returns only once the client has acknowledged its own change, or the
/// connection has ended; it does not tell the two apart, and without a client
/// it does not wait.
/// [`Self::clear`], [`Self::set_header`] and [`Self::reset`] are not
/// acknowledged and do not wait for the client.
pub struct Data<T, H = ()> {
    pub(crate) inner: Arc<CoreData>,
    _type: PhantomData<fn() -> (T, H)>,
}

impl<T, H> Clone for Data<T, H> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            _type: PhantomData,
        }
    }
}

impl<T, H> Data<T, H>
where
    T: DataElement,
    H: HeaderValue,
{
    /// Registers a numeric buffer under `name`, not set yet. With
    /// `low_priority`, its transfers use the low-priority lane, as described
    /// at [`Image::new`](crate::server::Image::new).
    pub fn new(server: &StateServer, name: impl Into<String>, low_priority: bool) -> Result<Self> {
        let (_, inner) = server.add_data::<T>(name.into(), header_type::<H>(), low_priority)?;
        Ok(Self {
            inner,
            _type: PhantomData,
        })
    }

    /// Returns a copy of the complete buffer, or `None` while the data is not
    /// set.
    pub fn get(&self) -> Result<Option<Vec<T>>> {
        self.inner.get(|data| data.map(data_from_bytes).transpose())
    }

    /// Passes the typed buffer to `f`, `None` while the data is not set.
    pub fn read<R>(&self, f: impl FnOnce(Option<&[T]>) -> R) -> Result<R> {
        let data = self.get()?;
        Ok(f(data.as_deref()))
    }

    /// Borrows the buffer's native-endian byte representation for `f`,
    /// `None` while the data is not set.
    pub fn read_bytes<R>(&self, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        self.inner.get(f)
    }

    /// Returns whether no change waits for the client's acknowledgement, so
    /// the next acknowledged change is sent without waiting.
    ///
    /// Also true while no client is connected, because a change is then only
    /// stored. Producers that want the freshest data on a slow link can skip
    /// a change while this is false.
    pub fn is_idle(&self) -> bool {
        self.inner.is_idle()
    }

    /// Returns the header, or `None` while the data is not set.
    pub fn header(&self) -> Result<Option<H>> {
        self.inner
            .header(|header| header.map(decode_header).transpose())
    }

    /// Returns a copy of the buffer and the header that belongs to it, read
    /// together, or `None` while the data is not set.
    ///
    /// Separate [`Self::get`] and [`Self::header`] calls can each see a
    /// different change made in between.
    pub fn get_with_header(&self) -> Result<Option<(Vec<T>, H)>> {
        self.inner.get_with_header(|entry| {
            entry
                .map(|(data, header)| Ok((data_from_bytes(data)?, decode_header(header)?)))
                .transpose()
        })
    }

    /// Replaces the complete buffer. It creates the data when it is not set,
    /// keeping the current header otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error when the data is not set and the state has a header
    /// type: use [`Self::set_with_header`] to create it.
    pub fn set(&self, data: &[T], wait: bool) -> Result<()> {
        self.set_inner(data, None, wait)
    }

    /// Like [`Self::set`], replacing the header as well.
    ///
    /// # Errors
    ///
    /// Returns an error when the state has no header type or the header is
    /// larger than a value may be.
    pub fn set_with_header(&self, data: &[T], header: &H, wait: bool) -> Result<()> {
        self.set_inner(data, Some(&serialize_bytes(header)?), wait)
    }

    fn set_inner(&self, data: &[T], header: Option<&Bytes>, wait: bool) -> Result<()> {
        self.inner
            .set(with_header(data, header), wait)
            .map_err(ServerError::new)
    }

    /// Appends elements.
    ///
    /// # Errors
    ///
    /// Returns an error when the data is not set.
    pub fn add(&self, data: &[T], wait: bool) -> Result<()> {
        self.add_inner(data, None, wait)
    }

    /// Like [`Self::add`], replacing the header as well.
    pub fn add_with_header(&self, data: &[T], header: &H, wait: bool) -> Result<()> {
        self.add_inner(data, Some(&serialize_bytes(header)?), wait)
    }

    fn add_inner(&self, data: &[T], header: Option<&Bytes>, wait: bool) -> Result<()> {
        self.inner
            .add(with_header(data, header), wait)
            .map_err(ServerError::new)
    }

    /// Replaces elements starting at `index`.
    ///
    /// # Errors
    ///
    /// Returns an error when the data is not set, the replaced range exceeds
    /// the current buffer or the update cannot be serialized or queued.
    pub fn replace(&self, data: &[T], index: usize, wait: bool) -> Result<()> {
        self.replace_inner(data, index, None, wait)
    }

    /// Like [`Self::replace`], replacing the header as well.
    pub fn replace_with_header(
        &self,
        data: &[T],
        index: usize,
        header: &H,
        wait: bool,
    ) -> Result<()> {
        self.replace_inner(data, index, Some(&serialize_bytes(header)?), wait)
    }

    fn replace_inner(
        &self,
        data: &[T],
        index: usize,
        header: Option<&Bytes>,
        wait: bool,
    ) -> Result<()> {
        self.inner
            .replace(with_header(data, header), index, wait)
            .map_err(ServerError::new)
    }

    /// Removes `count` elements starting at `index`.
    ///
    /// # Errors
    ///
    /// Returns an error when the data is not set, the removed range exceeds
    /// the current buffer or the update cannot be queued.
    pub fn remove(&self, index: usize, count: usize, wait: bool) -> Result<()> {
        self.inner
            .remove(index, count, None, wait)
            .map_err(ServerError::new)
    }

    /// Like [`Self::remove`], replacing the header as well.
    pub fn remove_with_header(
        &self,
        index: usize,
        count: usize,
        header: &H,
        wait: bool,
    ) -> Result<()> {
        let header = serialize_bytes(header)?;
        self.inner
            .remove(index, count, Some(&header), wait)
            .map_err(ServerError::new)
    }

    /// Removes all elements. The header stays, and the data stays set: the
    /// client sees an empty buffer.
    ///
    /// # Errors
    ///
    /// Returns an error when the data is not set.
    pub fn clear(&self) -> Result<()> {
        self.inner.clear(None).map_err(ServerError::new)
    }

    /// Like [`Self::clear`], replacing the header as well.
    pub fn clear_with_header(&self, header: &H) -> Result<()> {
        let header = serialize_bytes(header)?;
        self.inner.clear(Some(&header)).map_err(ServerError::new)
    }

    /// Replaces the header alone.
    ///
    /// Unlike buffer changes, the client does not acknowledge a header, so
    /// this does not wait for the client itself: headers set faster than the
    /// client reads them queue up, as values do. It is queued after a buffer
    /// change that another thread is still sending, though, and waits as long
    /// as that change waits for the client.
    ///
    /// # Errors
    ///
    /// Returns an error when the data is not set: a header comes with data.
    pub fn set_header(&self, header: &H) -> Result<()> {
        let header = serialize_bytes(header)?;
        self.inner.set_header(&header).map_err(ServerError::new)
    }

    /// Returns the data and its header to "not set", here and on the client;
    /// data that is not set stays so. Like [`Self::clear`], it is queued
    /// without waiting for the client.
    pub fn reset(&self) -> Result<()> {
        self.inner.reset().map_err(ServerError::new)
    }
}

/// One-shot numeric buffer sent by the server and consumed by the client,
/// with an optional typed header `H`.
pub struct DataTake<T, H = ()> {
    inner: Arc<CoreDataTake>,
    _type: PhantomData<fn() -> (T, H)>,
}

impl<T, H> Clone for DataTake<T, H> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            _type: PhantomData,
        }
    }
}

impl<T, H> DataTake<T, H>
where
    T: DataElement,
    H: HeaderValue,
{
    /// Registers a one-shot numeric buffer under `name`. With
    /// `low_priority`, its transfers use the low-priority lane, as described
    /// at [`Image::new`](crate::server::Image::new).
    pub fn new(server: &StateServer, name: impl Into<String>, low_priority: bool) -> Result<Self> {
        let (_, inner) =
            server.add_data_take::<T>(name.into(), header_type::<H>(), low_priority)?;
        Ok(Self {
            inner,
            _type: PhantomData,
        })
    }

    /// Sends `data` to the client.
    ///
    /// Transfers are sent one at a time: the call first waits until the
    /// client has received the previous transfer, or taken it if it was
    /// blocking. With no client connected it does not wait, and the data is
    /// dropped unless `cache` keeps it.
    ///
    /// - `blocking`: the client acknowledges this transfer only once the UI
    ///   takes it, so the next send waits until then.
    /// - `cache`: retains this transfer for a newly connecting client.
    /// - `wait`: returns only once the client has acknowledged this transfer
    ///   (received it, or with `blocking` taken it), or the connection has
    ///   ended.
    ///
    /// # Errors
    ///
    /// Returns an error when the state has a header type: every take carries
    /// a header, so use [`Self::set_with_header`].
    pub fn set(&self, data: &[T], blocking: bool, cache: bool, wait: bool) -> Result<()> {
        self.inner
            .set(data_slice(data), blocking, cache, wait)
            .map_err(ServerError::new)
    }

    /// Like [`Self::set`], sending `header` with the buffer.
    pub fn set_with_header(
        &self,
        data: &[T],
        header: &H,
        blocking: bool,
        cache: bool,
        wait: bool,
    ) -> Result<()> {
        let header = serialize_bytes(header)?;
        self.inner
            .set(with_header(data, Some(&header)), blocking, cache, wait)
            .map_err(ServerError::new)
    }

    /// Returns whether no transfer waits for the client's acknowledgement,
    /// so the next one is sent at once. Also true while no client is
    /// connected.
    pub fn is_idle(&self) -> bool {
        self.inner.is_idle()
    }
}

/// Server-side numeric buffers indexed by `u32` keys, each with an optional
/// typed header `H`.
///
/// Changes wait for the client as in [`Data`], each key on its own: a change
/// waits for the previous acknowledged change of its key only, so changes of
/// different keys can reach the client in another order than they were made.
pub struct DataMulti<T, H = ()> {
    inner: Arc<CoreDataMulti>,
    _type: PhantomData<fn() -> (T, H)>,
}

impl<T, H> Clone for DataMulti<T, H> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            _type: PhantomData,
        }
    }
}

impl<T, H> DataMulti<T, H>
where
    T: DataElement,
    H: HeaderValue,
{
    /// Registers an empty keyed buffer collection under `name`. With
    /// `low_priority`, its transfers use the low-priority lane, as described
    /// at [`Image::new`](crate::server::Image::new).
    pub fn new(server: &StateServer, name: impl Into<String>, low_priority: bool) -> Result<Self> {
        let (_, inner) =
            server.add_data_multi::<T>(name.into(), header_type::<H>(), low_priority)?;
        Ok(Self {
            inner,
            _type: PhantomData,
        })
    }

    /// Returns the buffer at `index`, or `None` if it is absent.
    pub fn get(&self, index: u32) -> Result<Option<Vec<T>>> {
        self.inner.get(index, |data| match data {
            Some(data) => data_from_bytes(data).map(Some),
            None => Ok(None),
        })
    }

    /// Returns the number of indices that hold data, not the highest index
    /// plus one.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns whether no index holds data.
    pub fn is_empty(&self) -> bool {
        self.inner.len() == 0
    }

    /// Returns whether `index` holds data.
    pub fn contains(&self, index: u32) -> bool {
        self.inner.contains(index)
    }

    /// Returns the indices that hold data, in ascending order.
    pub fn indices(&self) -> Vec<u32> {
        self.inner.indices()
    }

    /// Returns whether no change of any key waits for the client's
    /// acknowledgement, as [`Data::is_idle`].
    pub fn is_idle(&self) -> bool {
        self.inner.is_idle()
    }

    /// Returns whether no change of `index` waits for the client's
    /// acknowledgement, so its next change is sent at once.
    pub fn is_index_idle(&self, index: u32) -> bool {
        self.inner.is_index_idle(index)
    }

    /// Returns the header at `index`, or `None` if the index is absent.
    pub fn header(&self, index: u32) -> Result<Option<H>> {
        self.inner
            .header(index, |header| header.map(decode_header).transpose())
    }

    /// Returns a copy of the buffer at `index` and the header that belongs to
    /// it, read together, or `None` if the index is absent.
    ///
    /// Separate [`Self::get`] and [`Self::header`] calls can each see a
    /// different change made in between.
    pub fn get_with_header(&self, index: u32) -> Result<Option<(Vec<T>, H)>> {
        self.inner.get_with_header(index, |entry| {
            entry
                .map(|(data, header)| Ok((data_from_bytes(data)?, decode_header(header)?)))
                .transpose()
        })
    }

    /// Replaces the buffer at `index`, creating the index when it is absent
    /// and keeping the current header otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error when the index is absent and the state has a header
    /// type: use [`Self::set_with_header`] to create it.
    pub fn set(&self, index: u32, data: &[T], wait: bool) -> Result<()> {
        self.set_inner(index, data, None, wait)
    }

    /// Like [`Self::set`], replacing the header as well.
    pub fn set_with_header(&self, index: u32, data: &[T], header: &H, wait: bool) -> Result<()> {
        self.set_inner(index, data, Some(&serialize_bytes(header)?), wait)
    }

    fn set_inner(&self, index: u32, data: &[T], header: Option<&Bytes>, wait: bool) -> Result<()> {
        self.inner
            .set(index, with_header(data, header), wait)
            .map_err(ServerError::new)
    }

    /// Appends elements to the buffer at `index`.
    pub fn add(&self, index: u32, data: &[T], wait: bool) -> Result<()> {
        self.add_inner(index, data, None, wait)
    }

    /// Like [`Self::add`], replacing the header as well.
    pub fn add_with_header(&self, index: u32, data: &[T], header: &H, wait: bool) -> Result<()> {
        self.add_inner(index, data, Some(&serialize_bytes(header)?), wait)
    }

    fn add_inner(&self, index: u32, data: &[T], header: Option<&Bytes>, wait: bool) -> Result<()> {
        self.inner
            .add(index, with_header(data, header), wait)
            .map_err(ServerError::new)
    }

    /// Replaces elements starting at `data_index` in the buffer at `index`.
    pub fn replace(&self, index: u32, data_index: usize, data: &[T], wait: bool) -> Result<()> {
        self.replace_inner(index, data_index, data, None, wait)
    }

    /// Like [`Self::replace`], replacing the header as well.
    pub fn replace_with_header(
        &self,
        index: u32,
        data_index: usize,
        data: &[T],
        header: &H,
        wait: bool,
    ) -> Result<()> {
        let header = serialize_bytes(header)?;
        self.replace_inner(index, data_index, data, Some(&header), wait)
    }

    fn replace_inner(
        &self,
        index: u32,
        data_index: usize,
        data: &[T],
        header: Option<&Bytes>,
        wait: bool,
    ) -> Result<()> {
        self.inner
            .replace(index, data_index, with_header(data, header), wait)
            .map_err(ServerError::new)
    }

    /// Removes `count` elements from `data_index` in the selected buffer.
    pub fn remove(&self, index: u32, data_index: usize, count: usize, wait: bool) -> Result<()> {
        self.inner
            .remove(index, data_index, count, None, wait)
            .map_err(ServerError::new)
    }

    /// Like [`Self::remove`], replacing the header as well.
    pub fn remove_with_header(
        &self,
        index: u32,
        data_index: usize,
        count: usize,
        header: &H,
        wait: bool,
    ) -> Result<()> {
        let header = serialize_bytes(header)?;
        self.inner
            .remove(index, data_index, count, Some(&header), wait)
            .map_err(ServerError::new)
    }

    /// Clears the buffer at `index` without removing its key or its header.
    pub fn clear(&self, index: u32) -> Result<()> {
        self.inner.clear(index, None).map_err(ServerError::new)
    }

    /// Like [`Self::clear`], replacing the header as well.
    pub fn clear_with_header(&self, index: u32, header: &H) -> Result<()> {
        let header = serialize_bytes(header)?;
        self.inner
            .clear(index, Some(&header))
            .map_err(ServerError::new)
    }

    /// Replaces the header at `index` alone. Like [`Data::set_header`], it
    /// does not wait for the client itself, but it is queued after a buffer
    /// change to `index` that another thread is still sending.
    ///
    /// # Errors
    ///
    /// Returns an error when `index` does not exist, the state has no header
    /// type or the header is too large.
    pub fn set_header(&self, index: u32, header: &H) -> Result<()> {
        let header = serialize_bytes(header)?;
        self.inner
            .set_header(index, &header)
            .map_err(ServerError::new)
    }

    /// Removes the buffer, key and header at `index`.
    pub fn remove_index(&self, index: u32) -> Result<()> {
        self.inner.remove_index(index).map_err(ServerError::new)
    }

    /// Removes every keyed buffer and header.
    pub fn reset(&self) -> Result<()> {
        self.inner.reset().map_err(ServerError::new)
    }
}

/// Keyed one-shot numeric buffers sent from the server to the client, with
/// an optional typed header `H`.
pub struct DataMultiTake<T, H = ()> {
    inner: Arc<CoreDataMultiTake>,
    _type: PhantomData<fn() -> (T, H)>,
}

impl<T, H> Clone for DataMultiTake<T, H> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            _type: PhantomData,
        }
    }
}

impl<T, H> DataMultiTake<T, H>
where
    T: DataElement,
    H: HeaderValue,
{
    /// Registers an empty keyed one-shot collection under `name`. With
    /// `low_priority`, its transfers use the low-priority lane, as described
    /// at [`Image::new`](crate::server::Image::new).
    pub fn new(server: &StateServer, name: impl Into<String>, low_priority: bool) -> Result<Self> {
        let (_, inner) =
            server.add_data_multi_take::<T>(name.into(), header_type::<H>(), low_priority)?;
        Ok(Self {
            inner,
            _type: PhantomData,
        })
    }

    /// Sends a buffer at `index`, as [`DataTake::set`] does for `index` on
    /// its own: the call waits only for the previous transfer of `index`.
    ///
    /// A reconnected client holds only the cached keys; values it had not
    /// taken before the disconnect are dropped.
    ///
    /// # Errors
    ///
    /// Returns an error when the state has a header type: every take carries
    /// a header, so use [`Self::set_with_header`].
    pub fn set(
        &self,
        index: u32,
        data: &[T],
        blocking: bool,
        cache: bool,
        wait: bool,
    ) -> Result<()> {
        self.inner
            .set(index, data_slice(data), blocking, cache, wait)
            .map_err(ServerError::new)
    }

    /// Like [`Self::set`], sending `header` with the buffer.
    #[allow(clippy::too_many_arguments)]
    pub fn set_with_header(
        &self,
        index: u32,
        data: &[T],
        header: &H,
        blocking: bool,
        cache: bool,
        wait: bool,
    ) -> Result<()> {
        let header = serialize_bytes(header)?;
        self.inner
            .set(
                index,
                with_header(data, Some(&header)),
                blocking,
                cache,
                wait,
            )
            .map_err(ServerError::new)
    }

    /// Returns whether no transfer of any index waits for the client's
    /// acknowledgement, as [`DataTake::is_idle`].
    pub fn is_idle(&self) -> bool {
        self.inner.is_idle()
    }

    /// Returns whether no transfer of `index` waits for the client's
    /// acknowledgement.
    pub fn is_index_idle(&self, index: u32) -> bool {
        self.inner.is_index_idle(index)
    }

    /// Removes the cached or pending transfer at `index`. It does not wait
    /// for transfers of `index` the client has not taken.
    pub fn remove_index(&self, index: u32) -> Result<()> {
        self.inner.remove_index(index).map_err(ServerError::new)
    }

    /// Removes every cached or pending keyed transfer.
    pub fn reset(&self) -> Result<()> {
        self.inner.reset().map_err(ServerError::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_round_trips_without_a_client() {
        let server = StateServer::new().unwrap();
        let data = Data::<u16>::new(&server, "root.data", false).unwrap();

        data.set(&[1, 2, 3], false).unwrap();
        data.add(&[4, 5], false).unwrap();
        data.replace(&[8, 9], 1, false).unwrap();
        assert_eq!(data.get().unwrap(), Some(vec![1, 8, 9, 4, 5]));
        let sum = data.read(|values| values.unwrap().iter().sum::<u16>());
        assert_eq!(sum.unwrap(), 27);
        assert_eq!(data.read_bytes(|bytes| bytes.map(<[u8]>::len)), Some(10));
        data.remove(2, 2, false).unwrap();
        assert_eq!(data.get().unwrap(), Some(vec![1, 8, 5]));
        data.clear().unwrap();
        assert_eq!(data.get().unwrap(), Some(vec![]));
        assert_eq!(data.get_with_header().unwrap(), Some((vec![], ())));
        data.reset().unwrap();
        assert_eq!(data.get().unwrap(), None);
        assert_eq!(data.header().unwrap(), None);
    }

    #[test]
    fn data_that_is_not_set_takes_only_a_set() {
        let server = StateServer::new().unwrap();
        let data = Data::<u16>::new(&server, "root.data", false).unwrap();
        assert_eq!(data.get().unwrap(), None);
        assert!(data.read_bytes(|bytes| bytes.is_none()));

        for (name, error) in [
            ("add", data.add(&[1], false).unwrap_err()),
            ("replace", data.replace(&[], 0, false).unwrap_err()),
            ("remove", data.remove(0, 1, false).unwrap_err()),
            ("clear", data.clear().unwrap_err()),
        ] {
            assert!(error.to_string().contains("is not set"), "{name}: {error}");
        }
        // Resetting data that is not set is harmless.
        data.reset().unwrap();
        assert_eq!(data.get().unwrap(), None);

        data.set(&[], false).unwrap();
        assert_eq!(data.get().unwrap(), Some(vec![]));
        data.add(&[7], false).unwrap();
        assert_eq!(data.get().unwrap(), Some(vec![7]));
    }

    #[test]
    fn multi_data_round_trips_without_a_client() {
        let server = StateServer::new().unwrap();
        let data = DataMulti::<f32>::new(&server, "root.data", false).unwrap();

        data.set(3, &[1.0, 2.0], false).unwrap();
        data.add(3, &[3.0], false).unwrap();
        data.replace(3, 1, &[4.0], false).unwrap();
        assert_eq!(data.get(3).unwrap(), Some(vec![1.0, 4.0, 3.0]));
        data.remove(3, 0, 1, false).unwrap();
        assert_eq!(data.get(3).unwrap(), Some(vec![4.0, 3.0]));
        data.remove_index(3).unwrap();
        assert_eq!(data.get(3).unwrap(), None);
    }

    #[test]
    fn multi_data_lists_its_indices() {
        let server = StateServer::new().unwrap();
        let data = DataMulti::<u8>::new(&server, "root.data", false).unwrap();
        assert!(data.is_empty());
        assert_eq!(data.indices(), Vec::<u32>::new());

        data.set(9, &[1], false).unwrap();
        data.set(1, &[], false).unwrap();
        assert_eq!(data.len(), 2);
        assert_eq!(data.indices(), vec![1, 9]);
        assert!(data.contains(1));
        assert!(!data.contains(2));

        data.remove_index(9).unwrap();
        assert_eq!(data.indices(), vec![1]);
        data.reset().unwrap();
        assert!(data.is_empty());
        assert!(!data.contains(1));
    }

    #[test]
    fn invalid_data_ranges_are_rejected_without_changes() {
        let server = StateServer::new().unwrap();
        let data = Data::<u16>::new(&server, "root.data", false).unwrap();
        data.set(&[1, 2, 3], false).unwrap();

        assert!(data.replace(&[9, 9], 2, false).is_err());
        assert!(data.remove(2, 2, false).is_err());
        assert!(data.remove(0, 0, false).is_err());
        assert_eq!(data.get().unwrap(), Some(vec![1, 2, 3]));

        // Empty edits at the end are valid no-ops.
        data.replace(&[], 3, false).unwrap();
        data.add(&[], false).unwrap();
        assert_eq!(data.get().unwrap(), Some(vec![1, 2, 3]));
    }

    /// Range checks must not overflow: a huge index is an ordinary error.
    #[test]
    fn overflowing_data_ranges_are_rejected_without_changes() {
        let server = StateServer::new().unwrap();
        let data = Data::<u16>::new(&server, "root.data", false).unwrap();
        let multi = DataMulti::<u16>::new(&server, "root.multi", false).unwrap();
        data.set(&[1, 2, 3], false).unwrap();
        multi.set(4, &[1, 2, 3], false).unwrap();

        type Attempt<'a> = (&'a str, Box<dyn Fn() -> Result<()> + 'a>);
        let attempts: [Attempt<'_>; 4] = [
            (
                "replace",
                Box::new(|| data.replace(&[9], usize::MAX, false)),
            ),
            ("remove", Box::new(|| data.remove(usize::MAX, 1, false))),
            (
                "multi replace",
                Box::new(|| multi.replace(4, usize::MAX, &[9], false)),
            ),
            (
                "multi remove",
                Box::new(|| multi.remove(4, usize::MAX, 1, false)),
            ),
        ];
        for (name, attempt) in attempts {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(attempt));
            assert!(
                matches!(result, Ok(Err(_))),
                "{name} with a huge index did not return an error"
            );
        }
        assert_eq!(data.get().unwrap(), Some(vec![1, 2, 3]));
        assert_eq!(multi.get(4).unwrap(), Some(vec![1, 2, 3]));
    }

    #[test]
    fn multi_data_edits_require_an_existing_key_and_range() {
        let server = StateServer::new().unwrap();
        let data = DataMulti::<u8>::new(&server, "root.data", false).unwrap();
        data.set(1, &[1, 2, 3], false).unwrap();

        assert!(data.add(2, &[4], false).is_err());
        assert!(data.replace(2, 0, &[4], false).is_err());
        assert!(data.remove(2, 0, 1, false).is_err());
        assert!(data.clear(2).is_err());
        assert_eq!(data.get(2).unwrap(), None);

        assert!(data.replace(1, 2, &[8, 9], false).is_err());
        assert!(data.remove(1, 1, 3, false).is_err());
        assert!(data.remove(1, 0, 0, false).is_err());
        assert_eq!(data.get(1).unwrap(), Some(vec![1, 2, 3]));

        data.clear(1).unwrap();
        assert_eq!(data.get(1).unwrap(), Some(vec![]));
        // Removing or resetting missing keys is harmless.
        data.remove_index(7).unwrap();
        data.reset().unwrap();
        data.reset().unwrap();
        assert_eq!(data.get(1).unwrap(), None);
    }

    #[test]
    fn headers_are_stored_with_the_data() {
        type Meta = (u32, String);
        let server = StateServer::new().unwrap();
        let data = Data::<u16, Meta>::new(&server, "root.data", false).unwrap();
        let multi = DataMulti::<u16, Meta>::new(&server, "root.multi", false).unwrap();
        let take = DataTake::<u16, Meta>::new(&server, "root.take", false).unwrap();
        let plain = Data::<u16>::new(&server, "root.plain", false).unwrap();

        assert_eq!(data.header().unwrap(), None);
        assert_eq!(data.get_with_header().unwrap(), None);
        // The set that creates the data needs a header.
        let error = data.set(&[1], false).unwrap_err();
        assert!(error.to_string().contains("needs a header"), "{error}");
        assert!(data.set_header(&(0, "z".into())).is_err());
        data.set_with_header(&[1, 2], &(1, "a".into()), false)
            .unwrap();
        data.add(&[3], false).unwrap();
        assert_eq!(data.header().unwrap(), Some((1, "a".into())));
        assert_eq!(
            data.get_with_header().unwrap(),
            Some((vec![1, 2, 3], (1, "a".into())))
        );
        data.clear_with_header(&(2, "b".into())).unwrap();
        data.set_header(&(3, "c".into())).unwrap();
        assert_eq!(data.get().unwrap(), Some(vec![]));
        assert_eq!(data.header().unwrap(), Some((3, "c".into())));
        data.reset().unwrap();
        assert_eq!(data.get_with_header().unwrap(), None);

        assert!(multi.set(1, &[1], false).is_err());
        assert_eq!(multi.get(1).unwrap(), None);
        multi
            .set_with_header(1, &[1], &(0, "y".into()), false)
            .unwrap();
        multi.set(1, &[2], false).unwrap();
        assert_eq!(
            multi.get_with_header(1).unwrap(),
            Some((vec![2], (0, "y".into())))
        );
        multi
            .replace_with_header(1, 0, &[5], &(4, "d".into()), false)
            .unwrap();
        assert_eq!(multi.header(1).unwrap(), Some((4, "d".into())));
        assert_eq!(
            multi.get_with_header(1).unwrap(),
            Some((vec![5], (4, "d".into())))
        );
        assert!(multi.set_header(2, &(5, "e".into())).is_err());
        assert_eq!(multi.header(2).unwrap(), None);
        assert_eq!(multi.get_with_header(2).unwrap(), None);

        // Every take carries a header.
        let error = take.set(&[1], false, true, false).unwrap_err();
        assert!(error.to_string().contains("needs a header"), "{error}");
        take.set_with_header(&[1], &(6, "f".into()), false, true, false)
            .unwrap();

        let error = plain.set_with_header(&[1], &(), false).unwrap_err();
        assert!(error.to_string().contains("without a header"), "{error}");
        assert_eq!(plain.header().unwrap(), None);
        plain.set(&[1], false).unwrap();
        assert_eq!(plain.header().unwrap(), Some(()));
    }
}
