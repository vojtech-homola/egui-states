use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use parking_lot::RwLock;

use crate::protocol::ServerHeader;
use crate::protocol::image::{
    ImageHeader, checked_image_bounds, checked_image_bytes, checked_image_shape,
};
use crate::protocol::{FastVec, TRANSFER_CHUNK_SIZE};
use crate::server_core::error::CoreError;
use crate::server_core::net::sender::MessageSender;
use crate::server_core::passive::{
    Cursor, Kind, Mirror, PassiveSync, StateSlot, Turn, Update, active_messages, share,
    share_parts, take_whole,
};
use crate::server_core::server::{Acknowledge, SyncTrait};
use crate::server_core::states::header::{HeaderType, WireHeader};
pub(crate) use crate::server_core::states::image::common::ImageData;
use crate::server_core::states::image::common::{
    ImageFill, StoredImage, checked_max_lines, checked_stored_size, known_header, pack_image_set,
    pack_image_update,
};
use crate::server_core::states::scheduler::Scheduler;
use crate::server_core::transfer::Messages;

/// The single key of an `Image` in its scheduler.
const KEY: u32 = 0;

pub(crate) struct Image {
    #[cfg_attr(not(feature = "python"), allow(dead_code))]
    pub(crate) name: String,
    /// `None` until the first set or fill.
    image: RwLock<Option<StoredImage>>,
    header_type: HeaderType,
    scheduler: Scheduler,
    mirror: Mirror,
}

impl Image {
    #[cfg(test)]
    pub(crate) fn new(
        name: String,
        id: u64,
        header_type: Option<u32>,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Self::mirrored(name, id, header_type, sender, connected, Mirror::default())
    }

    /// An image whose changes `mirror` reports to the passive clients.
    pub(crate) fn mirrored(
        name: String,
        id: u64,
        header_type: Option<u32>,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
        mirror: Mirror,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            image: RwLock::new(None),
            header_type: HeaderType::new("Image", header_type),
            scheduler: Scheduler::new(id, sender, connected),
            mirror,
        })
    }

    /// The `[height, width]` of the image, `[0, 0]` until it is set.
    pub(crate) fn get_size(&self) -> [usize; 2] {
        self.image.read().as_ref().map_or([0, 0], StoredImage::size)
    }

    /// Calls `getter` with the stored image, `None` until it is set.
    pub(crate) fn get_image<T>(&self, getter: impl FnOnce(Option<&StoredImage>) -> T) -> T {
        getter(self.image.read().as_ref())
    }

    /// Whether nothing is in flight and nothing waits.
    pub(crate) fn is_idle(&self) -> bool {
        self.scheduler.is_idle()
    }

    /// Replaces the image, and its header if `header` is given; the set that
    /// creates the image of a state with a header type needs one. Sends it
    /// once the state is idle, dropping waiting parts of a split update;
    /// with `wait`, returns once the client acknowledged it.
    pub(crate) fn set_image(
        &self,
        image: ImageData,
        header: Option<&[u8]>,
        wait: bool,
    ) -> Result<(), CoreError> {
        checked_stored_size(image.size)?;
        let header = self.header_type.check(&self.name, header)?;
        let id = self.scheduler.id;
        // Prepare data to send if connected before locking, and the passive
        // clients' base when they are registered. A set that keeps the stored
        // header is prepared later and does not describe the image alone.
        let wants = self.mirror.wants_encoding();
        let to_send = match known_header(&self.header_type, header, true) {
            Some(wire) if wants || self.scheduler.is_connected() => {
                Some(pack_set_data(id, &image, wire)?)
            }
            _ => None,
        };
        let (shared, to_send) = shared_set(wants, to_send);

        // this is main lock for set and update operation
        let lock = self.scheduler.lock(KEY);
        let mut w = self.image.write();
        if w.is_none() {
            self.header_type
                .require(&self.name, header, "to create its image")?;
        }
        let stored = w.get_or_insert_with(StoredImage::empty);
        stored.set(&image);
        stored.store_header(header);
        self.mirror.base(shared.as_ref());

        // A connection sync sends the latest complete image. Do not enqueue a
        // separate mutation until that initial sync has completed.
        let Some(generation) = self.scheduler.sendable() else {
            return Ok(());
        };

        // Reuse data prepared before locking, or prepare it now if the client
        // connected while the local image was being updated or the stored
        // header goes with it.
        let to_send = match (to_send, &shared) {
            (Some(data), _) => {
                drop(w);
                data
            }
            (None, Some(shared)) => {
                drop(w);
                active_messages(shared)
            }
            (None, None) => {
                let stored_header = stored.header().to_vec();
                drop(w);
                pack_set_data(id, &image, self.header_type.change(Some(&stored_header)))?
            }
        };

        self.scheduler.send_set(lock, to_send, wait, generation);
        Ok(())
    }

    /// Fills the image with `fill`, stored in its format, and replaces its
    /// header if `header` is given; the client gets only the color.
    pub(crate) fn set_all_image(
        &self,
        size: [usize; 2],
        fill: ImageFill,
        header: Option<&[u8]>,
        wait: bool,
    ) -> Result<(), CoreError> {
        let rgba = fill.rgba();
        let wire_size = checked_stored_size(size)?;
        let header = self.header_type.check(&self.name, header)?;
        let id = self.scheduler.id;

        // Prepare the compact message before locking when possible, just like
        // set_image prepares its normal set messages; it is the passive
        // clients' base too.
        let wants = self.mirror.wants_encoding();
        let to_send = match known_header(&self.header_type, header, true) {
            Some(wire) if wants || self.scheduler.is_connected() => {
                Some(pack_fill_data(id, wire_size, rgba, wire)?)
            }
            _ => None,
        };
        let (shared, to_send) = shared_set(wants, to_send);

        // Use the same producer lock and set scheduling as set_image. This
        // keeps fill ordered with ordinary sets and updates.
        let lock = self.scheduler.lock(KEY);
        let mut w = self.image.write();
        if w.is_none() {
            self.header_type
                .require(&self.name, header, "to create its image")?;
        }
        let stored = w.get_or_insert_with(StoredImage::empty);
        stored.fill(size, fill);
        stored.store_header(header);
        self.mirror.base(shared.as_ref());

        // The first sync for a connection always sends the complete stored
        // image. A compact fill is only useful after sync has completed.
        let Some(generation) = self.scheduler.sendable() else {
            return Ok(());
        };

        let to_send = match (to_send, &shared) {
            (Some(data), _) => {
                drop(w);
                data
            }
            (None, Some(shared)) => {
                drop(w);
                active_messages(shared)
            }
            (None, None) => {
                let stored_header = stored.header().to_vec();
                drop(w);
                let wire = self.header_type.change(Some(&stored_header));
                pack_fill_data(id, wire_size, rgba, wire)?
            }
        };

        self.scheduler.send_set(lock, to_send, wait, generation);
        Ok(())
    }

    /// Writes a rectangle and sends it once the state is idle, in parts of at
    /// most `max_lines` rows; a given `header` replaces the image's header and
    /// goes with the first part. With `force`, waiting parts of an earlier
    /// split update are dropped first when the new rectangle covers it, and
    /// the first part carries the stored header. With `wait`, returns once
    /// the client acknowledged the last part.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update_image(
        &self,
        origin: &[usize; 2],
        image: ImageData,
        header: Option<&[u8]>,
        force: bool,
        max_lines: Option<usize>,
        wait: bool,
    ) -> Result<(), CoreError> {
        checked_stored_size(image.size)?;
        checked_image_bounds(*origin, image.size)?;
        checked_max_lines(max_lines)?;
        let header = self.header_type.check(&self.name, header)?;
        let id = self.scheduler.id;
        // Prepare data to send if connected before locking, and the passive
        // clients' update, all parts as one, when they are registered.
        let wants = self.mirror.wants_encoding();
        let to_send = match known_header(&self.header_type, header, force) {
            Some(wire) if wants || self.scheduler.is_connected() => {
                Some(pack_update_data(id, origin, &image, max_lines, wire)?)
            }
            _ => None,
        };
        let (shared, to_send) = shared_update(wants, to_send);

        // this is main lock for set and update operation
        let lock = self.scheduler.lock(KEY);
        let mut w = self.image.write();
        let stored = w
            .as_mut()
            .filter(|stored| stored.contains(origin, image.size))
            .ok_or_else(|| "Image size exceeds bounds".to_string())?;
        // Widens the stored image first when the update has more channels.
        stored.update(&image, origin);
        stored.store_header(header);
        self.mirror.update(shared.as_ref(), stored.encoded_size());

        // A connection sync sends the latest complete image. Do not enqueue a
        // separate mutation until that initial sync has completed.
        let Some(generation) = self.scheduler.sendable() else {
            return Ok(());
        };

        // Reuse data prepared before locking, or prepare it now if the client
        // connected while the local image was being updated.
        let to_send = match to_send {
            Some(data) => {
                drop(w);
                data
            }
            None => {
                let stored_header = stored.header().to_vec();
                drop(w);
                let wire = match force {
                    true => self.header_type.change(Some(&stored_header)),
                    false => self.header_type.change(header),
                };
                pack_update_data(id, origin, &image, max_lines, wire)?
            }
        };

        let rect = [origin[0], origin[1], image.size[0], image.size[1]];
        self.scheduler
            .send_update(lock, rect, to_send, force, wait, generation);
        Ok(())
    }

    /// Replaces the header alone. The client does not acknowledge it; it is
    /// sent once the transfers of the image already queued, including the
    /// waiting parts of a split update, are acknowledged.
    pub(crate) fn set_header(&self, header: &[u8]) -> Result<(), CoreError> {
        // A state without a header type rejects any header here.
        let header = self
            .header_type
            .check(&self.name, Some(header))?
            .unwrap_or_default();
        let pack = || {
            pack_header(&self.header_type, header, |header| {
                crate::protocol::serialize_heap(&ServerHeader::Image(self.scheduler.id, header, 0))
            })
        };
        // Encoded before the locks only for the passive clients: it needs
        // only the caller's header.
        let shared = match self.mirror.wants_encoding() {
            true => Some(share(vec![(pack()?.into(), false)])),
            false => None,
        };
        let lock = self.scheduler.lock(KEY);
        let mut w = self.image.write();
        let stored = w.as_mut().ok_or_else(|| {
            CoreError::from(format!(
                "Image '{}' has no image to set a header for",
                self.name
            ))
        })?;
        stored.store_header(Some(header));
        self.mirror.update(shared.as_ref(), stored.encoded_size());
        let Some(generation) = self.scheduler.sendable() else {
            return Ok(());
        };
        drop(w);
        match &shared {
            Some(shared) => self
                .scheduler
                .send_after(lock, shared[0].0.clone(), generation),
            None => self.scheduler.send_after(lock, pack()?, generation),
        }
        Ok(())
    }
}

impl Acknowledge for Image {
    fn acknowledge(&self) {
        self.scheduler.acknowledge(KEY);
    }

    fn reset(&self) {
        // Under the storage lock, so a producer either checked whether it may
        // send before this reset, or sees the new state.
        let _w = self.image.write();
        self.scheduler.reset();
    }
}

impl PassiveSync for Image {
    fn kind(&self) -> Kind {
        Kind::Whole
    }

    fn take(&self, slot: &StateSlot, cursor: &mut Cursor, out: &mut Turn) -> Result<bool, ()> {
        take_whole(
            slot,
            cursor,
            || self.image.try_read(),
            |w| self.sync_messages(w.as_ref()),
            out,
        )
    }
}

impl SyncTrait for Image {
    fn sync(&self) -> Result<(), ()> {
        // Serialize reconnect synchronization with producers. A stale producer
        // may hold this lock while waiting for reset() to set the event; taking
        // the lock here prevents sync from clearing that wake-up before the
        // producer consumes it and observes the new generation.
        let lock = self.scheduler.lock_all();
        let w = self.image.write();
        if !self.scheduler.required() {
            return Ok(());
        }

        let messages = self.sync_messages(w.as_ref())?;
        let keys: &[u32] = match w.as_ref() {
            Some(_) => &[KEY],
            None => &[],
        };
        self.scheduler.begin_sync(&lock, messages, keys);
        Ok(())
    }
}

impl Image {
    /// The synchronization of `stored`, the image under the storage lock: its
    /// set in the stored format, which the client expands to RGBA, or a
    /// `Reset` when no image is set. The client may hold the image of an
    /// earlier connection, to another server process for example, so it is
    /// told when there is none. It touches no connection bookkeeping.
    fn sync_messages(&self, stored: Option<&StoredImage>) -> Result<Messages, ()> {
        let Some(stored) = stored else {
            let reset = ServerHeader::Image(self.scheduler.id, ImageHeader::Reset, 0);
            let message = crate::protocol::serialize_heap(&reset)?;
            return Ok(vec![(message.into(), false)]);
        };
        let wire = self.header_type.change(Some(stored.header()));
        pack_set_data(self.scheduler.id, &stored.image_data(), wire).map_err(|_| ())
    }
}

/// Splits a set prepared before the locks into the passive clients' base
/// and the active client's messages: with `wants`, the same bytes for both.
pub(super) fn shared_set(
    wants: bool,
    prepared: Option<Messages>,
) -> (Option<Update>, Option<Messages>) {
    match prepared {
        Some(messages) if wants => (Some(share(messages)), None),
        prepared => (None, prepared),
    }
}

/// [`shared_set`] for the parts of an update: the passive clients get them
/// all as one change, the active client one part per acknowledgement.
pub(super) fn shared_update(
    wants: bool,
    prepared: Option<VecDeque<Messages>>,
) -> (Option<Update>, Option<VecDeque<Messages>>) {
    match prepared {
        Some(parts) if wants => {
            let (shared, parts) = share_parts(parts);
            (Some(shared), Some(parts))
        }
        prepared => (None, prepared),
    }
}

/// Packs a header-alone message of a `header` checked by a state with a
/// header type; `serialize` wraps the image header for the image's state.
pub(super) fn pack_header(
    header_type: &HeaderType,
    header: &[u8],
    serialize: impl FnOnce(ImageHeader) -> Result<FastVec<32>, ()>,
) -> Result<FastVec<32>, String> {
    let bytes = header_type
        .bytes(header)
        .ok_or_else(|| "An image without a header type has no header to set".to_string())?;
    let wire = WireHeader {
        update: crate::protocol::data::HeaderUpdate::Set(bytes),
        bytes: header,
    };
    wire.message(|| serialize(ImageHeader::Header(bytes)))
}

fn pack_fill_data(
    id: u64,
    size: [u32; 2],
    rgba: [u8; 4],
    wire: WireHeader,
) -> Result<Messages, String> {
    checked_image_shape([size[0] as usize, size[1] as usize])?;
    let header = ServerHeader::Image(id, ImageHeader::Fill(size, rgba, wire.update), 0);
    let message = wire.message(|| crate::protocol::serialize_heap(&header))?;
    Ok(vec![(message.into(), false)])
}

pub(crate) fn pack_set_data(
    id: u64,
    image: &ImageData,
    wire: WireHeader,
) -> Result<Messages, String> {
    pack_set_data_chunked(id, image, TRANSFER_CHUNK_SIZE, wire)
}

pub(in crate::server_core) fn pack_set_data_chunked(
    id: u64,
    image: &ImageData,
    chunk_limit: usize,
    wire: WireHeader,
) -> Result<Messages, String> {
    let [height, width] = checked_image_shape(image.size)?;
    checked_image_bytes(image.size, 4)?;
    pack_image_set(
        id,
        image,
        [width, height],
        chunk_limit,
        wire,
        |header, len| header.serialize(id, image.image_type, len),
    )
}

fn pack_update_data(
    id: u64,
    origin: &[usize; 2],
    image: &ImageData,
    max_lines: Option<usize>,
    wire: WireHeader,
) -> Result<VecDeque<Messages>, String> {
    pack_update_data_chunked(id, origin, image, max_lines, TRANSFER_CHUNK_SIZE, wire)
}

pub(in crate::server_core) fn pack_update_data_chunked(
    id: u64,
    origin: &[usize; 2],
    image: &ImageData,
    max_lines: Option<usize>,
    chunk_limit: usize,
    wire: WireHeader,
) -> Result<VecDeque<Messages>, String> {
    checked_image_bounds(*origin, image.size)?;
    checked_image_bytes(image.size, 4)?;
    let [height, width] = checked_image_shape(image.size)?;
    let [y, x] = checked_image_shape(*origin)?;
    pack_image_update(
        id,
        image,
        [x, y, width, height],
        max_lines,
        chunk_limit,
        wire,
        |header, len| crate::protocol::serialize_heap(&ServerHeader::Image(id, header, len)),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use tokio::sync::mpsc::error::TryRecvError;

    use super::*;
    #[cfg(feature = "client")]
    use crate::protocol::data::HeaderUpdate;
    use crate::protocol::image::ImageType;
    use crate::server_core::net::sender::{MessageReceiver, SenderData, plain};

    fn new_image(is_connected: bool) -> (Arc<Image>, Arc<AtomicBool>, MessageReceiver) {
        let connected = Arc::new(AtomicBool::new(is_connected));
        let (sender, receiver) = MessageSender::new();
        let image = Image::new("image".to_string(), 1, None, sender, connected.clone());
        (image, connected, receiver)
    }

    fn image_data(data: &[u8], size: [usize; 2], image_type: ImageType) -> ImageData<'_> {
        ImageData::packed(data, size, image_type)
    }

    fn assert_message(receiver: &mut MessageReceiver) {
        assert!(matches!(receiver.try_recv(), Ok(Some(_))));
    }

    fn assert_no_message(receiver: &mut MessageReceiver) {
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn oversized_images_never_mutate_or_queue_even_when_disconnected() {
        for connected in [false, true] {
            let (image, _, mut receiver) = new_image(connected);
            image
                .set_all_image([1, 1], ImageFill::ColorAlpha([9; 4]), None, false)
                .map_err(String::from)
                .unwrap();
            for size in [[65_537, 1], [1, 65_537]] {
                let data = || image_data(&[], size, ImageType::Gray);
                for result in [
                    image.set_image(data(), None, false).map_err(String::from),
                    image
                        .set_all_image(size, ImageFill::ColorAlpha([0; 4]), None, false)
                        .map_err(String::from),
                    image
                        .update_image(&[0, 0], data(), None, false, None, false)
                        .map_err(String::from),
                    pack_set_data(1, &data(), WireHeader::KEEP).map(|_| ()),
                    pack_fill_data(
                        1,
                        [size[0] as u32, size[1] as u32],
                        [0; 4],
                        WireHeader::KEEP,
                    )
                    .map(|_| ()),
                    pack_update_data(1, &[0, 0], &data(), None, WireHeader::KEEP).map(|_| ()),
                ] {
                    assert!(result.unwrap_err().contains("65536"));
                }
            }
            for origin in [[65_536, 0], [0, 65_536], [usize::MAX, 0]] {
                let data = image_data(&[0], [1, 1], ImageType::Gray);
                assert!(
                    image
                        .update_image(&origin, data, None, false, None, false)
                        .map_err(String::from)
                        .is_err()
                );
                let data = image_data(&[0], [1, 1], ImageType::Gray);
                assert!(pack_update_data(1, &origin, &data, None, WireHeader::KEEP).is_err());
            }
            assert_eq!(
                image.get_image(|image| {
                    let image = image.unwrap();
                    (image.data().to_vec(), image.size())
                }),
                (vec![9; 4], [1, 1])
            );
            assert!(image.is_idle());
            assert_no_message(&mut receiver);
        }
    }

    fn wait_for_image(image: &Image, expected: &[u8]) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while image.get_image(|image| image.unwrap().data().to_vec()) != expected {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for image mutation"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn mutation_before_sync_is_sent_once_by_sync() {
        let (image, _, mut receiver) = new_image(true);
        let pixels = [10, 20, 30, 255];

        image
            .set_image(
                image_data(&pixels, [1, 1], ImageType::ColorAlpha),
                None,
                false,
            )
            .map_err(String::from)
            .unwrap();

        assert_no_message(&mut receiver);
        assert!(image.scheduler.required());

        image.sync().unwrap();

        assert_message(&mut receiver);
        assert_no_message(&mut receiver);
        assert!(!image.scheduler.required());

        image.sync().unwrap();
        assert_no_message(&mut receiver);
    }

    #[test]
    fn mutation_after_sync_waits_for_sync_acknowledgement() {
        if crate::test_support::isolated() {
            return;
        }
        let (image, connected, mut receiver) = new_image(false);
        let initial = [10, 20, 30, 255];

        image
            .set_image(
                image_data(&initial, [1, 1], ImageType::ColorAlpha),
                None,
                false,
            )
            .map_err(String::from)
            .unwrap();
        connected.store(true, Ordering::Release);
        image.sync().unwrap();
        assert_message(&mut receiver);
        assert!(!image.is_idle());

        let done = spawn_blocked(&image, |image| {
            let replacement = [40, 50, 60, 255];
            image
                .set_image(
                    image_data(&replacement, [1, 1], ImageType::ColorAlpha),
                    None,
                    false,
                )
                .map_err(String::from)
        });
        assert_no_message(&mut receiver);

        image.acknowledge();
        finished(&done);
        assert_message(&mut receiver);
        assert_no_message(&mut receiver);

        image.acknowledge();
        assert!(image.is_idle());
    }

    #[test]
    fn update_before_sync_is_folded_into_full_image() {
        let (image, connected, mut receiver) = new_image(false);
        let initial = [10, 20, 30, 255, 40, 50, 60, 255];
        let update = [7, 8];

        image
            .set_image(
                image_data(&initial, [1, 2], ImageType::ColorAlpha),
                None,
                false,
            )
            .map_err(String::from)
            .unwrap();
        connected.store(true, Ordering::Release);
        image
            .update_image(
                &[0, 0],
                image_data(&update, [1, 1], ImageType::GrayAlpha),
                None,
                false,
                None,
                false,
            )
            .map_err(String::from)
            .unwrap();

        assert_no_message(&mut receiver);
        assert_eq!(
            image.get_image(|image| image.unwrap().data().to_vec()),
            vec![7, 7, 7, 8, 40, 50, 60, 255]
        );

        image.sync().unwrap();
        assert_message(&mut receiver);
        assert_no_message(&mut receiver);
    }

    #[test]
    #[cfg(feature = "client")]
    fn fill_is_stored_in_its_format_and_sent_without_pixel_data_after_sync() {
        let (image, connected, mut receiver) = new_image(false);
        assert!(image.get_image(|image| image.is_none()));

        image
            .set_all_image([2, 3], ImageFill::Color([10, 20, 30]), None, false)
            .map_err(String::from)
            .unwrap();
        assert_eq!(image.get_size(), [2, 3]);
        assert_eq!(
            image.get_image(|image| image.unwrap().data().to_vec()),
            [10, 20, 30].repeat(6)
        );
        assert_no_message(&mut receiver);

        connected.store(true, Ordering::Release);
        image.sync().unwrap();
        let (sync_message, _) = receiver.try_recv().unwrap().unwrap();
        let sync_bytes = sync_message.into_bytes();
        let (sync_header, sync_header_size) = ServerHeader::deserialize(&sync_bytes).unwrap();
        match sync_header {
            ServerHeader::Image(
                1,
                ImageHeader::Set(
                    crate::protocol::image::ImageSetHeader::All([3, 2], HeaderUpdate::Keep),
                    ImageType::Color,
                ),
                18,
            ) => {}
            _ => panic!("unexpected connection-sync header"),
        }
        // The sync sends the three stored channels, not RGBA.
        assert_eq!(&sync_bytes[sync_header_size..], [10, 20, 30].repeat(6));
        image.acknowledge();

        image
            .set_all_image([4, 5], ImageFill::GrayAlpha([7, 8]), None, false)
            .map_err(String::from)
            .unwrap();
        let (message, _) = receiver.try_recv().unwrap().unwrap();
        let bytes = message.into_bytes();
        let (header, header_size) = ServerHeader::deserialize(&bytes).unwrap();
        assert_eq!(header_size, bytes.len());
        match header {
            ServerHeader::Image(
                1,
                ImageHeader::Fill([5, 4], [7, 7, 7, 8], HeaderUpdate::Keep),
                0,
            ) => {}
            _ => panic!("unexpected fill header"),
        }
        assert_eq!(
            image.get_image(|image| image.unwrap().data().to_vec()),
            [7, 8].repeat(20)
        );
    }

    #[test]
    fn zero_sized_images_are_rejected_without_mutating_the_image() {
        for connected in [false, true] {
            let (image, _, mut receiver) = new_image(connected);
            image
                .set_all_image([1, 1], ImageFill::ColorAlpha([9; 4]), None, false)
                .map_err(String::from)
                .unwrap();
            for size in [[0, 5], [5, 0], [0, 0]] {
                let data = || image_data(&[], size, ImageType::Gray);
                assert!(
                    image
                        .set_image(data(), None, false)
                        .map_err(String::from)
                        .unwrap_err()
                        .contains("zero")
                );
                let result = image
                    .update_image(&[0, 0], data(), None, false, None, false)
                    .map_err(String::from);
                assert!(result.unwrap_err().contains("zero"));
            }
            assert_eq!(
                image.get_image(|image| {
                    let image = image.unwrap();
                    (image.data().to_vec(), image.size())
                }),
                (vec![9; 4], [1, 1])
            );
            assert_no_message(&mut receiver);
        }
    }

    #[test]
    fn fill_rejects_invalid_dimensions_without_mutating_the_image() {
        let (image, _, mut receiver) = new_image(false);

        image
            .set_all_image([1, 1], ImageFill::ColorAlpha([9, 9, 9, 255]), None, false)
            .map_err(String::from)
            .unwrap();
        assert!(
            image
                .set_all_image([0, 4], ImageFill::ColorAlpha([0, 0, 0, 255]), None, false)
                .map_err(String::from)
                .is_err()
        );
        assert_eq!(image.get_size(), [1, 1]);
        assert_eq!(
            image.get_image(|image| image.unwrap().data().to_vec()),
            [9, 9, 9, 255]
        );
        assert_no_message(&mut receiver);
    }

    #[test]
    fn reset_requires_one_new_connection_sync() {
        let (image, connected, mut receiver) = new_image(false);
        let initial = [10, 20, 30, 255];
        let replacement = [40, 50, 60, 255];

        image
            .set_image(
                image_data(&initial, [1, 1], ImageType::ColorAlpha),
                None,
                false,
            )
            .map_err(String::from)
            .unwrap();
        connected.store(true, Ordering::Release);
        image.sync().unwrap();
        assert_message(&mut receiver);
        image.acknowledge();

        connected.store(false, Ordering::Release);
        image.reset();
        assert!(image.scheduler.required());

        image
            .set_image(
                image_data(&replacement, [1, 1], ImageType::ColorAlpha),
                None,
                false,
            )
            .map_err(String::from)
            .unwrap();
        connected.store(true, Ordering::Release);
        image.sync().unwrap();

        assert_message(&mut receiver);
        assert_no_message(&mut receiver);
        assert!(!image.scheduler.required());
    }

    /// A producer call run on another thread.
    type Producer = Box<dyn FnOnce(&Image) -> Result<(), String> + Send>;

    #[test]
    fn reset_discards_a_waiter_from_the_previous_connection() {
        if crate::test_support::isolated() {
            return;
        }
        let (image, connected, mut receiver) = new_image(false);
        let initial = [10, 20, 30, 255, 40, 50, 60, 255];

        image
            .set_image(
                image_data(&initial, [1, 2], ImageType::ColorAlpha),
                None,
                false,
            )
            .map_err(String::from)
            .unwrap();
        connected.store(true, Ordering::Release);
        image.sync().unwrap();
        assert_message(&mut receiver);

        // The synchronization is not acknowledged, so both producers wait.
        let set: Producer = Box::new(|image| {
            let latest = [70, 80, 90, 255, 70, 80, 90, 255];
            image
                .set_image(
                    image_data(&latest, [1, 2], ImageType::ColorAlpha),
                    None,
                    false,
                )
                .map_err(String::from)
        });
        let update: Producer = Box::new(|image| {
            let latest = [70, 80];
            image
                .update_image(
                    &[0, 0],
                    image_data(&latest, [1, 1], ImageType::GrayAlpha),
                    None,
                    false,
                    None,
                    false,
                )
                .map_err(String::from)
        });
        let expected = [
            [70, 80, 90, 255, 70, 80, 90, 255],
            [70, 70, 70, 80, 70, 80, 90, 255],
        ];
        for (operation, expected) in [set, update].into_iter().zip(expected) {
            let waiting_image = image.clone();
            let (done_sender, done_receiver) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                done_sender.send(operation(&waiting_image)).unwrap();
            });

            wait_for_image(&image, &expected);
            assert!(image.scheduler.is_locked(KEY));

            connected.store(false, Ordering::Release);
            image.reset();
            connected.store(true, Ordering::Release);
            let syncing_image = image.clone();
            let (sync_sender, sync_receiver) = std::sync::mpsc::channel();
            let syncer = std::thread::spawn(move || {
                sync_sender.send(syncing_image.sync()).unwrap();
            });
            done_receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("stale producer did not finish after reconnect reset")
                .unwrap();
            sync_receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("image sync did not finish after stale producer")
                .unwrap();
            waiter.join().unwrap();
            syncer.join().unwrap();

            // Only the synchronization of the latest image is sent.
            assert_message(&mut receiver);
            assert_no_message(&mut receiver);
        }
    }

    fn bytes(message: &SenderData) -> Vec<u8> {
        message.to_vec()
    }

    fn assert_sent(receiver: &mut MessageReceiver, expected: &Messages) {
        for (message, _) in expected {
            let (sent, _) = receiver.try_recv().unwrap().unwrap();
            assert_eq!(bytes(&sent), bytes(message));
        }
    }

    /// An image of four gray rows, synchronized and acknowledged.
    fn synced_image(rows: [u8; 4]) -> (Arc<Image>, MessageReceiver) {
        let (image, connected, mut receiver) = new_image(false);
        image
            .set_image(image_data(&rows, [4, 1], ImageType::Gray), None, false)
            .map_err(String::from)
            .unwrap();
        connected.store(true, Ordering::Release);
        image.sync().unwrap();
        assert_message(&mut receiver);
        image.acknowledge();
        assert!(image.is_idle());
        (image, receiver)
    }

    /// Runs `operation` on another thread and returns a receiver for its
    /// result, after checking that it is still blocked.
    fn spawn_blocked(
        image: &Arc<Image>,
        operation: impl FnOnce(&Image) -> Result<(), String> + Send + 'static,
    ) -> std::sync::mpsc::Receiver<Result<(), String>> {
        let image = image.clone();
        let (done_sender, done_receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || done_sender.send(operation(&image)).unwrap());
        assert!(matches!(
            done_receiver.recv_timeout(std::time::Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        done_receiver
    }

    fn finished(done: &std::sync::mpsc::Receiver<Result<(), String>>) {
        done.recv_timeout(std::time::Duration::from_secs(5))
            .expect("blocked image operation did not finish")
            .unwrap();
    }

    /// A set waits for the transfer in flight and drops the waiting parts of
    /// a split update, which it overwrites.
    #[test]
    fn a_set_drops_the_waiting_parts_of_a_split_update() {
        if crate::test_support::isolated() {
            return;
        }
        let (image, mut receiver) = synced_image([0; 4]);
        let rows = [1, 2, 3, 4];
        let groups = pack_update_data(
            1,
            &[0, 0],
            &image_data(&rows, [4, 1], ImageType::Gray),
            Some(1),
            WireHeader::KEEP,
        )
        .unwrap();
        image
            .update_image(
                &[0, 0],
                image_data(&rows, [4, 1], ImageType::Gray),
                None,
                false,
                Some(1),
                false,
            )
            .map_err(String::from)
            .unwrap();
        assert_sent(&mut receiver, &groups[0]);

        let done = spawn_blocked(&image, |image| {
            image
                .set_image(image_data(&[5; 4], [4, 1], ImageType::Gray), None, false)
                .map_err(String::from)
        });
        assert_no_message(&mut receiver);
        image.acknowledge();
        finished(&done);
        assert_sent(
            &mut receiver,
            &pack_set_data(
                1,
                &image_data(&[5; 4], [4, 1], ImageType::Gray),
                WireHeader::KEEP,
            )
            .unwrap(),
        );
        assert_no_message(&mut receiver);
        image.acknowledge();
        assert!(image.is_idle());
        assert_eq!(
            image.get_image(|image| image.unwrap().data().to_vec()),
            [5; 4]
        );
    }

    /// With `wait`, a set returns only once the client acknowledged it.
    #[test]
    fn a_set_with_wait_returns_once_it_is_acknowledged() {
        if crate::test_support::isolated() {
            return;
        }
        let (image, mut receiver) = synced_image([0; 4]);
        let done = spawn_blocked(&image, |image| {
            image
                .set_image(image_data(&[6; 4], [4, 1], ImageType::Gray), None, true)
                .map_err(String::from)
        });
        assert_message(&mut receiver);
        image.acknowledge();
        finished(&done);
        assert!(image.is_idle());
    }

    #[test]
    fn a_split_update_sends_each_part_after_an_ack() {
        let (image, mut receiver) = synced_image([0; 4]);
        let rows = [1, 2, 3, 4];
        let data = || image_data(&rows, [4, 1], ImageType::Gray);
        let groups = pack_update_data(1, &[0, 0], &data(), Some(2), WireHeader::KEEP).unwrap();
        assert_eq!(groups.len(), 2);
        image
            .update_image(&[0, 0], data(), None, false, Some(2), false)
            .map_err(String::from)
            .unwrap();
        for group in groups {
            assert_sent(&mut receiver, &group);
            assert_no_message(&mut receiver);
            assert!(!image.is_idle());
            image.acknowledge();
        }
        assert_no_message(&mut receiver);
        assert!(image.is_idle());

        assert!(
            image
                .update_image(&[0, 0], data(), None, false, Some(0), false)
                .map_err(String::from)
                .is_err()
        );
        assert_no_message(&mut receiver);
    }

    #[test]
    fn force_update_drops_waiting_parts_it_covers() {
        if crate::test_support::isolated() {
            return;
        }
        let (image, mut receiver) = synced_image([0; 4]);
        let old = [1, 1, 1, 1];
        let new = [2, 2, 2, 2];
        let old_groups = pack_update_data(
            1,
            &[0, 0],
            &image_data(&old, [4, 1], ImageType::Gray),
            Some(1),
            WireHeader::KEEP,
        )
        .unwrap();
        let new_groups = pack_update_data(
            1,
            &[0, 0],
            &image_data(&new, [4, 1], ImageType::Gray),
            Some(1),
            WireHeader::KEEP,
        )
        .unwrap();
        image
            .update_image(
                &[0, 0],
                image_data(&old, [4, 1], ImageType::Gray),
                None,
                false,
                Some(1),
                false,
            )
            .map_err(String::from)
            .unwrap();
        assert_sent(&mut receiver, &old_groups[0]);
        // Covers the old rectangle: its three waiting parts are dropped, and
        // the call waits only for the part in flight.
        let done = spawn_blocked(&image, move |image| {
            image
                .update_image(
                    &[0, 0],
                    image_data(&new, [4, 1], ImageType::Gray),
                    None,
                    true,
                    Some(1),
                    false,
                )
                .map_err(String::from)
        });
        assert_no_message(&mut receiver);
        image.acknowledge();
        finished(&done);
        for group in new_groups {
            assert_sent(&mut receiver, &group);
            assert_no_message(&mut receiver);
            image.acknowledge();
        }
        assert!(image.is_idle());
        assert_eq!(
            image.get_image(|image| image.unwrap().data().to_vec()),
            [2; 4]
        );
    }

    #[test]
    fn force_update_waits_for_work_it_does_not_cover() {
        if crate::test_support::isolated() {
            return;
        }
        let (image, mut receiver) = synced_image([0; 4]);
        let rows = [1, 2, 3, 4];
        let groups = pack_update_data(
            1,
            &[0, 0],
            &image_data(&rows, [4, 1], ImageType::Gray),
            Some(2),
            WireHeader::KEEP,
        )
        .unwrap();
        image
            .update_image(
                &[0, 0],
                image_data(&rows, [4, 1], ImageType::Gray),
                None,
                false,
                Some(2),
                false,
            )
            .map_err(String::from)
            .unwrap();
        assert_sent(&mut receiver, &groups[0]);

        // Rows 0..2 do not cover the waiting update's rows 0..4.
        let done = spawn_blocked(&image, |image| {
            image
                .update_image(
                    &[0, 0],
                    image_data(&[9, 9], [2, 1], ImageType::Gray),
                    None,
                    true,
                    None,
                    false,
                )
                .map_err(String::from)
        });
        image.acknowledge();
        assert_sent(&mut receiver, &groups[1]);
        assert!(done.try_recv().is_err());
        image.acknowledge();
        finished(&done);
        assert_message(&mut receiver);
        image.acknowledge();
        assert!(image.is_idle());
    }

    /// Without an image the synchronization is a `Reset`; with one it is the
    /// stored image's set. `sync` queues exactly the builder's output.
    #[test]
    fn an_image_synchronization_queues_the_builder_output() {
        let (image, connected, mut receiver) = new_image(false);
        connected.store(true, Ordering::Release);
        let reset = crate::protocol::serialize_heap(&ServerHeader::Image(1, ImageHeader::Reset, 0))
            .unwrap();
        let expected = vec![(SenderData::from(reset).to_vec(), false)];
        assert_eq!(plain(&image.sync_messages(None).unwrap()), expected);
        image.sync().unwrap();
        assert_eq!(receiver.drain(), expected);

        let (image, connected, mut receiver) = new_image(false);
        let pixels = [1, 2, 3, 4, 5, 6];
        image
            .set_image(image_data(&pixels, [2, 3], ImageType::Gray), None, false)
            .unwrap();
        connected.store(true, Ordering::Release);
        let expected = pack_set_data(
            1,
            &image_data(&pixels, [2, 3], ImageType::Gray),
            WireHeader::KEEP,
        )
        .unwrap();
        let expected = plain(&expected);
        let built = image.get_image(|stored| plain(&image.sync_messages(stored).unwrap()));
        assert_eq!(built, expected);
        image.sync().unwrap();
        assert_eq!(receiver.drain(), expected);
    }
}

#[cfg(all(test, feature = "client"))]
mod packing_tests {
    use super::*;
    use crate::client::messages::{MessageSender as ClientSender, MessagesParser};
    use crate::client::states::image::Image as ClientImage;
    use crate::protocol::data::HeaderUpdate;
    use crate::protocol::image::ImageType;

    type ClientReceiver =
        tokio::sync::mpsc::UnboundedReceiver<Option<crate::client::messages::ChannelMessage>>;

    /// Feeds one group of update messages to `client`, checks that nothing is
    /// published or acknowledged before its last message, and returns the
    /// single texture change it made as its position and RGBA bytes.
    fn apply_update_group(
        client: &ClientImage,
        receiver: &mut ClientReceiver,
        context: &egui::Context,
        group: Messages,
    ) -> (Option<[usize; 2]>, [usize; 2], Vec<u8>) {
        let total = group.len();
        for (n, (message, _)) in group.into_iter().enumerate() {
            let last = n + 1 == total;
            let (mut parser, (header, payload)) =
                MessagesParser::from_bytes(message.into_bytes()).unwrap();
            assert_eq!(header.changes_state(), last);
            match header {
                ServerHeader::Image(71, ImageHeader::Update(message, kind), _) => {
                    client.update_image(message, kind, &payload).unwrap();
                }
                _ => panic!("unexpected packed image update"),
            }
            assert!(parser.next().unwrap().is_none());
            if !last {
                assert!(receiver.try_recv().is_err());
                assert!(
                    crate::test_support::texture_updates(context).is_empty(),
                    "partial update was published"
                );
            }
        }
        crate::test_support::ack(receiver, 71);
        let delta = crate::test_support::texture_updates(context);
        let changes = &delta[&client.get_id().unwrap()];
        assert_eq!(changes.len(), 1);
        let egui::ImageData::Color(pixels) = &changes[0].image;
        let bytes = pixels.pixels().iter().flat_map(|p| p.to_array()).collect();
        (changes[0].pos, pixels.resolution(), bytes)
    }

    const FORMATS: [ImageType; 4] = [
        ImageType::Gray,
        ImageType::GrayAlpha,
        ImageType::Color,
        ImageType::ColorAlpha,
    ];

    fn pattern(len: usize, seed: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 37 + seed) % 251) as u8).collect()
    }

    /// The stored image expanded to RGBA, as the client shows it.
    fn server_rgba(image: &Image) -> Vec<u8> {
        image.get_image(|image| {
            let image = image.unwrap();
            let image_type = image.image_type();
            let mut rgba = vec![0; image.data().len() / image_type.bytes_per_pixel() * 4];
            crate::protocol::image::widen_into(
                image_type,
                ImageType::ColorAlpha,
                image.data(),
                &mut rgba,
            );
            rgba
        })
    }

    /// Hands every queued server message to `client`, acknowledges what the
    /// client acknowledged, and applies the published texture changes to
    /// `texture` (RGBA, `width` pixels wide).
    fn deliver(
        server: &Image,
        server_receiver: &mut crate::server_core::net::sender::MessageReceiver,
        client: &ClientImage,
        client_receiver: &mut ClientReceiver,
        context: &egui::Context,
        texture: &mut Vec<u8>,
        width: usize,
    ) {
        while let Ok(Some((message, _))) = server_receiver.try_recv() {
            let (mut parser, (header, payload)) =
                MessagesParser::from_bytes(message.into_bytes()).unwrap();
            match header {
                ServerHeader::Image(71, ImageHeader::Set(message, kind), _) => {
                    client.set_image(message, kind, &payload).unwrap();
                }
                ServerHeader::Image(71, ImageHeader::Update(message, kind), _) => {
                    client.update_image(message, kind, &payload).unwrap();
                }
                _ => panic!("unexpected image message"),
            }
            assert!(parser.next().unwrap().is_none());
        }
        while client_receiver.try_recv().is_ok() {
            server.acknowledge();
        }
        let delta = crate::test_support::texture_updates(context);
        for change in &delta[&client.get_id().unwrap()] {
            let egui::ImageData::Color(pixels) = &change.image;
            let bytes: Vec<u8> = pixels.pixels().iter().flat_map(|p| p.to_array()).collect();
            let Some([x, y]) = change.pos else {
                *texture = bytes;
                continue;
            };
            let row = pixels.resolution()[0] * 4;
            for (i, source) in bytes.chunks_exact(row).enumerate() {
                let start = ((y + i) * width + x) * 4;
                texture[start..start + row].copy_from_slice(source);
            }
        }
    }

    /// The client must end with the server's pixels whatever formats the
    /// server stores, widens to and sends, before and after the sync.
    #[test]
    fn every_stored_format_reaches_the_client_as_the_server_holds_it() {
        let shape = [2, 3];
        let (origin, rect) = ([1, 1], [1, 2]);
        for set_type in FORMATS {
            for early_type in FORMATS {
                for late_type in FORMATS {
                    let connected = Arc::new(AtomicBool::new(false));
                    let (sender, mut server_receiver) = MessageSender::new();
                    let server = Image::new("image".into(), 71, None, sender, connected.clone());
                    let context = egui::Context::default();
                    let (client_sender, mut client_receiver) = ClientSender::new();
                    let client =
                        ClientImage::<()>::new("image".into(), 71, client_sender, context.clone());

                    // Before the sync: only stored, widened by the update.
                    let pixels = pattern(shape[0] * shape[1] * set_type.bytes_per_pixel(), 1);
                    server
                        .set_image(ImageData::packed(&pixels, shape, set_type), None, false)
                        .map_err(String::from)
                        .unwrap();
                    let pixels = pattern(rect[0] * rect[1] * early_type.bytes_per_pixel(), 2);
                    server
                        .update_image(
                            &origin,
                            ImageData::packed(&pixels, rect, early_type),
                            None,
                            false,
                            None,
                            false,
                        )
                        .map_err(String::from)
                        .unwrap();
                    let stored = set_type.union(early_type);
                    assert_eq!(server.get_image(|i| i.unwrap().image_type()), stored);

                    // The sync sends the stored format.
                    connected.store(true, std::sync::atomic::Ordering::Release);
                    server.sync().unwrap();
                    let mut texture = Vec::new();
                    deliver(
                        &server,
                        &mut server_receiver,
                        &client,
                        &mut client_receiver,
                        &context,
                        &mut texture,
                        shape[1],
                    );
                    assert_eq!(
                        texture,
                        server_rgba(&server),
                        "{set_type:?} + {early_type:?}"
                    );

                    // After it, an update goes out in its own format.
                    let pixels = pattern(rect[0] * rect[1] * late_type.bytes_per_pixel(), 3);
                    server
                        .update_image(
                            &[0, 0],
                            ImageData::packed(&pixels, rect, late_type),
                            None,
                            false,
                            None,
                            false,
                        )
                        .map_err(String::from)
                        .unwrap();
                    assert_eq!(
                        server.get_image(|i| i.unwrap().image_type()),
                        stored.union(late_type)
                    );
                    deliver(
                        &server,
                        &mut server_receiver,
                        &client,
                        &mut client_receiver,
                        &context,
                        &mut texture,
                        shape[1],
                    );
                    assert_eq!(
                        texture,
                        server_rgba(&server),
                        "{set_type:?} + {early_type:?} + {late_type:?}"
                    );
                    assert!(server.is_idle());
                }
            }
        }
    }

    #[test]
    fn real_image_set_and_update_chunks_preserve_pixels_and_publication_boundaries() {
        let width = 1024;
        let chunk_rows = TRANSFER_CHUNK_SIZE / (width * 4);
        for height in [
            chunk_rows - 1,
            chunk_rows,
            chunk_rows + 1,
            2 * chunk_rows + 3,
        ] {
            let context = egui::Context::default();
            let (sender, mut receiver) = ClientSender::new();
            let client = ClientImage::<()>::new("image".into(), 71, sender, context.clone());
            // A previous image must stay visible until the new set completes.
            client
                .fill_image([1, 1], [0; 4], HeaderUpdate::Keep, &[])
                .unwrap();
            crate::test_support::ack(&mut receiver, 71);
            let _ = crate::test_support::texture_updates(&context);
            let mut expected: Vec<u8> = (0..height * width * 4)
                .map(|i| (i * 31 % 251) as u8)
                .collect();
            let shape = [height, width];
            let image = ImageData::packed(&expected, shape, ImageType::ColorAlpha);
            let packed = pack_set_data(71, &image, WireHeader::KEEP).unwrap();
            let total = packed.len();
            assert_eq!(total, expected.len().div_ceil(TRANSFER_CHUNK_SIZE));
            for (n, (message, _)) in packed.into_iter().enumerate() {
                let (mut parser, (header, payload)) =
                    MessagesParser::from_bytes(message.into_bytes()).unwrap();
                assert_eq!(header.changes_state(), n + 1 == total);
                match header {
                    ServerHeader::Image(71, ImageHeader::Set(message, kind), _) => {
                        client.set_image(message, kind, &payload).unwrap();
                    }
                    _ => panic!("unexpected packed image set"),
                }
                assert!(parser.next().unwrap().is_none());
                if n + 1 < total {
                    assert_eq!(client.get_size(), Some([1, 1]));
                    assert!(receiver.try_recv().is_err());
                    assert!(
                        crate::test_support::texture_updates(&context).is_empty(),
                        "partial set was published"
                    );
                }
            }
            crate::test_support::ack(&mut receiver, 71);
            let delta = crate::test_support::texture_updates(&context);
            let changes = &delta[&client.get_id().unwrap()];
            assert_eq!(changes.len(), 1);
            let egui::ImageData::Color(pixels) = &changes[0].image;
            assert_eq!(pixels.resolution(), [width, height]);
            assert_eq!(
                pixels
                    .pixels()
                    .iter()
                    .flat_map(|p| p.to_array())
                    .collect::<Vec<_>>(),
                expected
            );
            drop(delta);

            // An update is chunked like a set and published once, at its last
            // chunk, with one acknowledgement.
            expected.iter_mut().for_each(|v| *v = 255 - *v);
            let image = ImageData::packed(&expected, shape, ImageType::ColorAlpha);
            let mut groups = pack_update_data(71, &[0, 0], &image, None, WireHeader::KEEP).unwrap();
            assert_eq!(groups.len(), 1);
            let group = groups.pop_front().unwrap();
            assert_eq!(group.len(), expected.len().div_ceil(TRANSFER_CHUNK_SIZE));
            let (pos, size, bytes) = apply_update_group(&client, &mut receiver, &context, group);
            assert_eq!(pos, None, "an update of the whole texture replaces it");
            assert_eq!(size, [width, height]);
            assert_eq!(bytes, expected);

            // With max_lines, every part of at most that many rows is chunked
            // and published on its own, and requests a repaint.
            for max_lines in [50, 200] {
                expected.iter_mut().for_each(|v| *v = 255 - *v);
                let image = ImageData::packed(&expected, shape, ImageType::ColorAlpha);
                let groups =
                    pack_update_data(71, &[0, 0], &image, Some(max_lines), WireHeader::KEEP)
                        .unwrap();
                assert_eq!(groups.len(), height.div_ceil(max_lines));
                let mut reconstructed = vec![0; expected.len()];
                let mut next_row = 0;
                for group in groups {
                    let (pos, size, bytes) =
                        apply_update_group(&client, &mut receiver, &context, group);
                    let pos = pos.unwrap_or([0, 0]);
                    assert_eq!(pos, [0, next_row]);
                    assert_eq!(size[0], width);
                    assert!(size[1] <= max_lines);
                    let offset = next_row * width * 4;
                    reconstructed[offset..offset + bytes.len()].copy_from_slice(&bytes);
                    next_row += size[1];
                }
                assert_eq!(next_row, height);
                assert_eq!(reconstructed, expected);
            }
            assert_eq!(client.get_size(), Some([width, height]));
        }
    }
}

#[cfg(all(test, feature = "client"))]
mod header_tests {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::*;
    use crate::client::messages::{MessageSender as ClientSender, MessagesParser};
    use crate::client::states::image::{Image as ClientImage, UpdateImage};
    use crate::protocol::data::HeaderUpdate;
    use crate::protocol::image::{ImageSetHeader, ImageType, ImageUpdateHeader};
    use crate::server_core::net::sender::MessageReceiver;
    use crate::typed::Typed;

    type Meta = (u32, String);

    fn meta(n: u32) -> Vec<u8> {
        postcard::to_stdvec(&(n, format!("m{n}"))).unwrap()
    }

    fn decoded(n: u32) -> Meta {
        (n, format!("m{n}"))
    }

    /// A server image with a `Meta` header that a client has synchronized
    /// with the image `[1, 2]` and header 1, and that client.
    fn synced() -> (Arc<Image>, MessageReceiver, ClientImage<Meta>) {
        let connected = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = MessageSender::new();
        let type_id = <Meta as Typed>::get_type().get_hash();
        let image = Image::new("image".into(), 1, Some(type_id), sender, connected.clone());
        let (client_sender, _client_receiver) = ClientSender::new();
        let client = ClientImage::new("image".into(), 1, client_sender, egui::Context::default());

        let pixels = [1, 2];
        let data = || ImageData::packed(&pixels, [1, 2], ImageType::Gray);
        let error = image.set_image(data(), None, false).unwrap_err();
        assert!(error.message.contains("needs a header"), "{error}");
        assert!(image.get_image(|image| image.is_none()));
        image.set_image(data(), Some(&meta(1)), false).unwrap();

        connected.store(true, Ordering::Release);
        image.sync().unwrap();
        let header = deliver(&mut receiver, &client);
        assert!(matches!(
            header,
            ImageHeader::Set(ImageSetHeader::All(_, HeaderUpdate::Set(_)), _)
        ));
        image.acknowledge();
        assert_eq!(client.header(), Some(decoded(1)));
        (image, receiver, client)
    }

    /// Hands the next sent message to `client` and returns its image header.
    fn deliver(receiver: &mut MessageReceiver, client: &ClientImage<Meta>) -> ImageHeader {
        let (message, _) = receiver.try_recv().unwrap().unwrap();
        let (_, (header, payload)) = MessagesParser::from_bytes(message.into_bytes()).unwrap();
        let ServerHeader::Image(1, header, _) = header else {
            panic!("not an image message");
        };
        client.apply(header, &payload).unwrap();
        header
    }

    fn update_keeps(header: &ImageHeader) -> bool {
        matches!(
            header,
            ImageHeader::Update(
                ImageUpdateHeader::All(_, HeaderUpdate::Keep)
                    | ImageUpdateHeader::End(_, HeaderUpdate::Keep),
                _
            )
        )
    }

    /// A client keeps its image across a disconnect. A server without an
    /// image, as after a restart, unsets it with the synchronization: the
    /// client is back at no texture, or at the placeholder it showed, in the
    /// same texture.
    #[test]
    fn a_server_without_an_image_unsets_the_image_of_the_client() {
        const PIXELS: [u8; 2] = [1, 2];
        let type_id = <Meta as Typed>::get_type().get_hash();

        for placeholder in [false, true] {
            let (client_sender, _client_receiver) = ClientSender::new();
            let client: ClientImage<Meta> =
                ClientImage::new("image".into(), 1, client_sender, egui::Context::default());
            if placeholder {
                let image = egui::ColorImage::filled([3, 1], egui::Color32::WHITE);
                client.initialize_with_header(image, decoded(9)).unwrap();
            }
            let before = client.get();
            assert_eq!(before.is_some(), placeholder);

            // A new server process, which the client synchronizes with.
            let serve = |stored: bool| {
                let connected = Arc::new(AtomicBool::new(false));
                let (sender, mut receiver) = MessageSender::new();
                let image = Image::new("image".into(), 1, Some(type_id), sender, connected.clone());
                if stored {
                    let data = ImageData::packed(&PIXELS, [1, 2], ImageType::Gray);
                    image.set_image(data, Some(&meta(1)), false).unwrap();
                }
                connected.store(true, Ordering::Release);
                image.sync().unwrap();
                let header = deliver(&mut receiver, &client);
                assert!(receiver.try_recv().is_err(), "one message per sync");
                header
            };

            assert!(matches!(serve(true), ImageHeader::Set(..)));
            assert_eq!(client.header(), Some(decoded(1)));
            assert_ne!(client.get_size(), before.map(|(_, size)| size));

            assert!(matches!(serve(false), ImageHeader::Reset));
            assert_eq!(client.get(), before);
            assert_eq!(client.header(), placeholder.then(|| decoded(9)));

            // The next image replaces the placeholder again.
            assert!(matches!(serve(true), ImageHeader::Set(..)));
            assert_eq!(client.header(), Some(decoded(1)));
        }
    }

    #[test]
    fn changes_keep_or_replace_the_header_the_client_shows() {
        let (image, mut receiver, client) = synced();
        let gray = |pixels: &'static [u8], size| ImageData::packed(pixels, size, ImageType::Gray);

        // A set without a header resends the stored one.
        image.set_image(gray(&[3, 4], [1, 2]), None, false).unwrap();
        let header = deliver(&mut receiver, &client);
        assert!(matches!(
            header,
            ImageHeader::Set(ImageSetHeader::All(_, HeaderUpdate::Set(_)), _)
        ));
        image.acknowledge();

        // An update without a header keeps it.
        let update = |header: Option<&[u8]>, force| {
            image.update_image(&[0, 0], gray(&[5], [1, 1]), header, force, None, false)
        };
        update(None, false).unwrap();
        assert!(update_keeps(&deliver(&mut receiver, &client)));
        image.acknowledge();
        assert_eq!(client.header(), Some(decoded(1)));

        // One with a header replaces it here and on the client.
        update(Some(&meta(2)), false).unwrap();
        assert!(!update_keeps(&deliver(&mut receiver, &client)));
        image.acknowledge();
        assert_eq!(client.header(), Some(decoded(2)));
        assert_eq!(
            image.get_image(|image| image.unwrap().header().to_vec()),
            meta(2)
        );

        // A forced update resends the stored header, as a fill does.
        update(None, true).unwrap();
        assert!(!update_keeps(&deliver(&mut receiver, &client)));
        image.acknowledge();
        image
            .set_all_image([1, 1], ImageFill::Gray([9]), None, false)
            .unwrap();
        let header = deliver(&mut receiver, &client);
        assert!(matches!(
            header,
            ImageHeader::Fill(_, _, HeaderUpdate::Set(_))
        ));
        image.acknowledge();
        assert_eq!(client.header(), Some(decoded(2)));

        // A header alone is not acknowledged.
        image.set_header(&meta(3)).unwrap();
        let header = deliver(&mut receiver, &client);
        assert!(matches!(header, ImageHeader::Header(_)));
        assert!(image.is_idle());
        assert_eq!(client.header(), Some(decoded(3)));
    }

    #[test]
    fn a_split_update_carries_its_header_on_the_first_part() {
        let (image, mut receiver, client) = synced();
        let rows = [7, 8];
        let data = ImageData::packed(&rows, [2, 1], ImageType::Gray);
        // The image is one row, so make it two first.
        let two_rows = [1, 2];
        image
            .set_image(
                ImageData::packed(&two_rows, [2, 1], ImageType::Gray),
                None,
                false,
            )
            .unwrap();
        deliver(&mut receiver, &client);
        image.acknowledge();

        image
            .update_image(&[0, 0], data, Some(&meta(4)), false, Some(1), false)
            .unwrap();
        assert!(!update_keeps(&deliver(&mut receiver, &client)));
        assert_eq!(client.header(), Some(decoded(4)));
        image.acknowledge();
        assert!(update_keeps(&deliver(&mut receiver, &client)));
        image.acknowledge();
        assert!(image.is_idle());
    }

    #[test]
    fn a_header_alone_follows_the_waiting_parts_of_an_update() {
        if crate::test_support::isolated() {
            return;
        }
        let (image, mut receiver, client) = synced();
        let two_rows = [1, 2];
        image
            .set_image(
                ImageData::packed(&two_rows, [2, 1], ImageType::Gray),
                None,
                false,
            )
            .unwrap();
        deliver(&mut receiver, &client);
        image.acknowledge();
        let rows = [7, 8];
        image
            .update_image(
                &[0, 0],
                ImageData::packed(&rows, [2, 1], ImageType::Gray),
                None,
                false,
                Some(1),
                false,
            )
            .unwrap();
        deliver(&mut receiver, &client);

        let setter = image.clone();
        let thread = std::thread::spawn(move || setter.set_header(&meta(5)).unwrap());
        std::thread::sleep(Duration::from_millis(50));
        assert!(receiver.try_recv().is_err(), "the header overtook a part");
        image.acknowledge();
        assert!(update_keeps(&deliver(&mut receiver, &client)));
        image.acknowledge();
        thread.join().unwrap();
        assert!(matches!(
            deliver(&mut receiver, &client),
            ImageHeader::Header(_)
        ));
        assert_eq!(client.header(), Some(decoded(5)));
    }

    #[test]
    fn an_image_without_a_header_type_takes_no_header() {
        let connected = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = MessageSender::new();
        let image = Image::new("image".into(), 1, None, sender, connected);
        let pixels = [1];
        let data = || ImageData::packed(&pixels, [1, 1], ImageType::Gray);
        let error = image.set_image(data(), Some(&meta(1)), false).unwrap_err();
        assert!(error.message.contains("without a header"), "{error}");
        image.set_image(data(), None, false).unwrap();
        let error = image.set_header(&meta(1)).unwrap_err();
        assert!(error.message.contains("without a header"), "{error}");
        // A set_header before the image exists fails too, for a state with
        // a header type.
        let (sender, _receiver) = MessageSender::new();
        let typed = Image::new("typed".into(), 2, Some(1), sender, Arc::default());
        assert!(typed.set_header(&meta(1)).is_err());
    }
}
