//! Random changes and random viewers: whatever a viewer missed, its replica
//! equals the storage once it has caught up. Covers the states whose content
//! viewers follow by versions; takes and threads have tests of their own.
//!
//! A failure names its seed. `EGUI_STATES_MODEL_SEEDS=1000` runs more seeds,
//! `EGUI_STATES_MODEL_SEEDS=17..18` only one of them.

use std::collections::BTreeMap;

use super::*;
use crate::protocol::collections::{MapHeader, VecHeader};
use crate::protocol::data::{DataHeader, HeaderUpdate, TransportType};
use crate::protocol::image::{ImageHeader, ImageSetHeader, ImageUpdateHeader};
use crate::server_core::states::data::DataSlice;
use crate::server_core::states::image::common::{ImageFill, StoredImage};

/// Seeds of a normal run, and the steps of each.
const SEEDS: u64 = 64;
const STEPS: usize = 150;

/// The states of a [`World`], in the order of its slots.
const KINDS: usize = 6;

struct Random(u64);

impl Random {
    /// A number below `bound`, 0 for the bound 0.
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) % bound.max(1) as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.below(256) as u8).collect()
    }

    /// An item that starts with its length, mostly a short one.
    fn item(&mut self) -> Bytes {
        let len = match self.one_in(20) {
            true => self.below(250),
            false => self.below(6),
        };
        let mut item = vec![len as u8];
        item.extend(self.bytes(len));
        item.into()
    }

    fn header(&mut self) -> Option<Vec<u8>> {
        self.one_in(5).then(|| self.bytes(3))
    }
}

/// Splits a payload into the items of [`Random::item`].
fn items(mut payload: &[u8]) -> Vec<Bytes> {
    let mut items = Vec::new();
    while let Some(&len) = payload.first() {
        let (item, rest) = payload.split_at(len as usize + 1);
        items.push(Bytes::copy_from_slice(item));
        payload = rest;
    }
    items
}

#[derive(Default, PartialEq, Debug)]
struct Buffer {
    bytes: Vec<u8>,
    header: Vec<u8>,
}

#[derive(Default, PartialEq, Debug)]
struct Picture {
    size: [usize; 2],
    rgba: Vec<u8>,
    header: Vec<u8>,
}

/// What a client would hold.
#[derive(Default)]
struct Replica {
    list: Vec<Bytes>,
    map: BTreeMap<Bytes, Bytes>,
    data: Option<Buffer>,
    multi: BTreeMap<u32, Buffer>,
    image: Option<Picture>,
    images: BTreeMap<u32, Picture>,
}

/// Takes the header off `payload` when the message carries one.
fn split_header(update: HeaderUpdate, payload: &mut &[u8]) -> Option<Vec<u8>> {
    let HeaderUpdate::Set(header) = update else {
        return None;
    };
    let (header, rest) = payload.split_at(header.size as usize);
    *payload = rest;
    Some(header.to_vec())
}

fn apply_data(buffer: &mut Option<Buffer>, header: DataHeader, mut payload: &[u8]) {
    let new_header = match header {
        DataHeader::All(_, transport, _, update) => {
            let new_header = split_header(update, &mut payload);
            match transport {
                TransportType::Set(_) => {
                    buffer.get_or_insert_default().bytes = payload.to_vec();
                }
                TransportType::Add(_) => {
                    let buffer = buffer.as_mut().expect("an add to nothing");
                    buffer.bytes.extend_from_slice(payload);
                }
                TransportType::Replace(start, count) => {
                    let range = start as usize * 2..(start + count) as usize * 2;
                    let buffer = buffer.as_mut().expect("a replacement in nothing");
                    buffer.bytes[range].copy_from_slice(payload);
                }
            }
            new_header
        }
        DataHeader::Drain(start, count, update) => {
            let range = start as usize * 2..(start + count) as usize * 2;
            buffer.as_mut().unwrap().bytes.drain(range);
            split_header(update, &mut payload)
        }
        DataHeader::Clear(update) => {
            buffer.as_mut().unwrap().bytes.clear();
            split_header(update, &mut payload)
        }
        DataHeader::Header(_) => Some(payload.to_vec()),
        DataHeader::Reset => {
            *buffer = None;
            None
        }
        _ => panic!("a split buffer in a test"),
    };
    if let Some(header) = new_header {
        buffer.as_mut().unwrap().header = header;
    }
}

fn rgba(image_type: ImageType, pixels: &[u8]) -> Vec<u8> {
    pixels
        .chunks(image_type.bytes_per_pixel())
        .flat_map(|p| match image_type {
            ImageType::Gray => [p[0], p[0], p[0], 255],
            ImageType::GrayAlpha => [p[0], p[0], p[0], p[1]],
            ImageType::Color => [p[0], p[1], p[2], 255],
            ImageType::ColorAlpha => [p[0], p[1], p[2], p[3]],
        })
        .collect()
}

fn apply_image(picture: &mut Option<Picture>, header: ImageHeader, mut payload: &[u8]) {
    let new_header = match header {
        ImageHeader::Set(ImageSetHeader::All([width, height], update), image_type) => {
            let new_header = split_header(update, &mut payload);
            let picture = picture.get_or_insert_default();
            picture.size = [height as usize, width as usize];
            picture.rgba = rgba(image_type, payload);
            new_header
        }
        ImageHeader::Fill([width, height], color, update) => {
            let picture = picture.get_or_insert_default();
            picture.size = [height as usize, width as usize];
            picture.rgba = color.repeat((width * height) as usize);
            split_header(update, &mut payload)
        }
        ImageHeader::Update(ImageUpdateHeader::All(rect, update), image_type) => {
            let new_header = split_header(update, &mut payload);
            let picture = picture.as_mut().expect("an update of nothing");
            let [x, y, width, height] = rect.map(|v| v as usize);
            assert!(x + width <= picture.size[1] && y + height <= picture.size[0]);
            for (row, pixels) in rgba(image_type, payload).chunks(width * 4).enumerate() {
                let start = ((y + row) * picture.size[1] + x) * 4;
                picture.rgba[start..start + width * 4].copy_from_slice(pixels);
            }
            new_header
        }
        ImageHeader::Header(_) => Some(payload.to_vec()),
        ImageHeader::Reset => {
            *picture = None;
            None
        }
        _ => panic!("a split image in a test"),
    };
    if let Some(header) = new_header {
        picture.as_mut().unwrap().header = header;
    }
}

/// Applies a change to `key` of a keyed replica.
fn apply_key<T>(map: &mut BTreeMap<u32, T>, key: u32, change: impl FnOnce(&mut Option<T>)) {
    let mut value = map.remove(&key);
    change(&mut value);
    if let Some(value) = value {
        map.insert(key, value);
    }
}

impl Replica {
    fn apply(&mut self, message: &[u8]) {
        let (header, payload) = postcard::take_from_bytes::<ServerHeader>(message).unwrap();
        let item = || Bytes::copy_from_slice(payload);
        match header {
            ServerHeader::ValueVec(_, _, header, _) => match header {
                VecHeader::All(_) => self.list = items(payload),
                VecHeader::Set(index) => self.list[index as usize] = item(),
                VecHeader::Add => self.list.push(item()),
                VecHeader::Insert(index) => self.list.insert(index as usize, item()),
                VecHeader::Remove(index) => drop(self.list.remove(index as usize)),
                _ => panic!("a split list in a test"),
            },
            ServerHeader::ValueMap(_, _, header, _) => {
                let pairs = items(payload);
                let pairs = pairs
                    .chunks(2)
                    .map(|p| (p[0].clone(), p[p.len() - 1].clone()));
                match header {
                    MapHeader::All(_) => self.map = pairs.collect(),
                    MapHeader::Set => self.map.extend(pairs),
                    MapHeader::Remove => drop(self.map.remove(payload)),
                    _ => panic!("a split map in a test"),
                }
            }
            ServerHeader::Data(_, header) => apply_data(&mut self.data, header, payload),
            ServerHeader::MultiData(_, header) => match header {
                MultiDataHeader::Reset => self.multi.clear(),
                MultiDataHeader::Remove(key) => drop(self.multi.remove(&key)),
                MultiDataHeader::Modify(key, header) => apply_key(&mut self.multi, key, |buffer| {
                    apply_data(buffer, header, payload);
                }),
            },
            ServerHeader::Image(_, header, _) => apply_image(&mut self.image, header, payload),
            ServerHeader::ImageMulti(_, header) => match header {
                ImageMultiHeader::Reset => self.images.clear(),
                ImageMultiHeader::Remove(key) => drop(self.images.remove(&key)),
                ImageMultiHeader::Modify(key, header, _) => {
                    apply_key(&mut self.images, key, |picture| {
                        apply_image(picture, header, payload);
                    });
                }
            },
            _ => panic!("a message of another state"),
        }
    }
}

struct World {
    hub: Arc<Hub>,
    /// The keys in use are below it. With many, their log can overflow.
    keys: usize,
    list: Arc<ValueList>,
    map: Arc<ValueMap>,
    data: Arc<Data>,
    multi: Arc<DataMulti>,
    image: Arc<Image>,
    images: Arc<ImageMulti>,
}

fn slice<'a>(bytes: &'a [u8], header: Option<&'a [u8]>) -> DataSlice<'a> {
    DataSlice {
        bytes,
        header,
        data_type: DataType::U16,
    }
}

impl World {
    fn new(keys: usize) -> Self {
        let hub = Hub::new();
        let (sender, _receiver) = MessageSender::new();
        let connected = Arc::new(AtomicBool::new(false));
        let s = || sender.clone();
        let c = || connected.clone();
        let mirror = |index| Mirror::new(index, Some(hub.clone()));
        let header = Some(7);
        let world = Self {
            list: ValueList::mirrored("list".into(), 1, 1, s(), c(), mirror(0)),
            map: ValueMap::mirrored("map".into(), 2, 1, s(), c(), mirror(1)),
            data: Data::mirrored("data".into(), 3, DataType::U16, header, s(), c(), mirror(2)),
            multi: DataMulti::mirrored(
                "multi".into(),
                4,
                DataType::U16,
                header,
                s(),
                c(),
                mirror(3),
            ),
            image: Image::mirrored("image".into(), 5, header, s(), c(), mirror(4)),
            images: ImageMulti::mirrored("images".into(), 6, header, s(), c(), mirror(5)),
            hub: hub.clone(),
            keys,
        };
        hub.install(&[
            (world.list.clone() as Arc<dyn PassiveSync>, Class::Small),
            (world.map.clone(), Class::Small),
            (world.data.clone(), Class::Bulk),
            (world.multi.clone(), Class::Bulk),
            (world.image.clone(), Class::Bulk),
            (world.images.clone(), Class::Bulk),
        ]);
        world
    }

    fn join(&self) -> Viewer {
        let states = self.hub.states();
        Viewer {
            conn: self.hub.join(viewer()),
            cursors: states.iter().map(|state| Cursor::new(state.kind)).collect(),
            replica: Replica::default(),
        }
    }

    /// Makes one random change to the state at the index `kind`.
    fn change(&self, kind: usize, random: &mut Random) {
        match kind {
            0 => self.change_list(random),
            1 => self.change_map(random),
            2 => self.change_data(random),
            3 => self.change_multi(random),
            4 => self.change_image(random),
            _ => self.change_images(random),
        }
    }

    fn change_list(&self, random: &mut Random) {
        let len = self.list.len();
        // Often the same few items, so that changes of one item meet.
        let within = |random: &mut Random, len: usize| match random.one_in(2) {
            true => random.below(len.min(3)),
            false => random.below(len),
        };
        let index = within(random, len);
        let result = match random.below(40) {
            0 => {
                let count = random.below(600);
                self.list.set((0..count).map(|_| random.item()).collect())
            }
            1..=4 => self
                .list
                .insert_item(within(random, len + 1), random.item()),
            5..=8 if len > 0 => self.list.remove_item(index).map(drop).map_err(Into::into),
            9..=14 if len > 0 => self.list.remove_item(0usize).map(drop).map_err(Into::into),
            15..=22 => self.list.append_item(random.item()),
            // Far more changes than a log of the list holds.
            23 if random.one_in(4) => (0..3000).try_for_each(|_| {
                self.list.append_item(random.item())?;
                self.list.remove_item(0usize).map(drop).map_err(Into::into)
            }),
            _ if len > 0 => self.list.set_item_py(index, random.item()),
            _ => Ok(()),
        };
        result.unwrap();
    }

    fn change_map(&self, random: &mut Random) {
        let key = |random: &mut Random| {
            let key = random.below(700);
            Bytes::from(vec![2, (key >> 8) as u8, key as u8])
        };
        match random.below(30) {
            0 => {
                let count = random.below(600);
                let map = (0..count).map(|_| (key(random), random.item()));
                self.map.set(map.collect()).unwrap();
            }
            1..=8 => drop(self.map.remove_item(&key(random)).unwrap()),
            9 => {
                for _ in 0..200 {
                    self.map.set_item(key(random), random.item()).unwrap();
                }
            }
            10 if random.one_in(4) => {
                for _ in 0..3000 {
                    let key = key(random);
                    self.map.set_item(key.clone(), random.item()).unwrap();
                    self.map.remove_item(&key).unwrap();
                }
            }
            _ => self.map.set_item(key(random), random.item()).unwrap(),
        }
    }

    fn change_data(&self, random: &mut Random) {
        let header = random.header();
        let header = header.as_deref();
        let len = self.data.get(|bytes| bytes.map(|bytes| bytes.len() / 2));
        let Some(len) = len else {
            let count = random.below(3000);
            let bytes = random.bytes(count * 2);
            self.data.set(slice(&bytes, Some(&[1, 2])), false).unwrap();
            return;
        };
        let start = random.below(len);
        match random.below(30) {
            0 | 1 => {
                let count = random.below(3000);
                let bytes = random.bytes(count * 2);
                self.data.set(slice(&bytes, header), false).unwrap();
            }
            2 => self.data.reset().unwrap(),
            3 => self.data.clear(header).unwrap(),
            4 => self.data.set_header(&random.bytes(2)).unwrap(),
            5..=11 => {
                let count = random.below(300);
                let bytes = random.bytes(count * 2);
                self.data.add(slice(&bytes, header), false).unwrap();
            }
            12..=17 if len > 0 => {
                let count = random.below(len.min(300)) + 1;
                self.data.remove(0, count, header, false).unwrap();
            }
            18 if len > 0 => {
                let count = random.below(len - start) + 1;
                self.data.remove(start, count, header, false).unwrap();
            }
            _ if len > 0 => {
                let most = if random.one_in(4) { 900 } else { 5 };
                let count = random.below((len - start).min(most)) + 1;
                let bytes = random.bytes(count * 2);
                self.data
                    .replace(slice(&bytes, header), start, false)
                    .unwrap();
            }
            _ => {}
        }
    }

    /// Whether to change many keys at once, more than a log has room for.
    fn changes_many(&self, random: &mut Random) -> bool {
        self.keys > 100 && random.one_in(20)
    }

    fn change_multi(&self, random: &mut Random) {
        if self.changes_many(random) {
            for _ in 0..random.below(400) {
                let key = random.below(self.keys) as u32;
                if random.one_in(3) {
                    self.multi.remove_index(key).unwrap();
                } else {
                    let bytes = random.bytes(2);
                    self.multi
                        .set(key, slice(&bytes, Some(&[3])), false)
                        .unwrap();
                }
            }
            return;
        }
        let key = random.below(self.keys) as u32;
        let header = random.header();
        let header = header.as_deref();
        let len = self
            .multi
            .get(key, |bytes| bytes.map(|bytes| bytes.len() / 2));
        let Some(len) = len else {
            let count = random.below(1000);
            let bytes = random.bytes(count * 2);
            self.multi
                .set(key, slice(&bytes, Some(&[1, 2])), false)
                .unwrap();
            return;
        };
        let start = random.below(len);
        match random.below(30) {
            0 => self.multi.reset().unwrap(),
            1 => self.multi.remove_index(key).unwrap(),
            2 => {
                let count = random.below(1000);
                let bytes = random.bytes(count * 2);
                self.multi.set(key, slice(&bytes, header), false).unwrap();
            }
            3 => self.multi.clear(key, header).unwrap(),
            4 => self.multi.set_header(key, &random.bytes(2)).unwrap(),
            5..=11 => {
                let count = random.below(300);
                let bytes = random.bytes(count * 2);
                self.multi.add(key, slice(&bytes, header), false).unwrap();
            }
            12..=17 if len > 0 => {
                let count = random.below(len.min(300)) + 1;
                self.multi.remove(key, 0, count, header, false).unwrap();
            }
            18 if len > 0 => {
                let count = random.below(len - start) + 1;
                self.multi.remove(key, start, count, header, false).unwrap();
            }
            _ if len > 0 => {
                let count = random.below((len - start).min(40)) + 1;
                let bytes = random.bytes(count * 2);
                self.multi
                    .replace(key, start, slice(&bytes, header), false)
                    .unwrap();
            }
            _ => {}
        }
    }

    fn change_image(&self, random: &mut Random) {
        let header = random.header();
        let header = header.as_deref();
        let [height, width] = self.image.get_size();
        let image_type = random_type(random);
        match random.below(30) {
            0 => self
                .image
                .set_all_image(
                    random_size(random),
                    ImageFill::Gray([random.below(256) as u8]),
                    header.or(Some(&[4])),
                    false,
                )
                .unwrap(),
            1 if height > 0 => self.image.set_header(&random.bytes(2)).unwrap(),
            2.. if height > 0 => {
                let (origin, size) = random_rect(random, [height, width]);
                let pixels = random_pixels(random, size, image_type);
                let image = ImageData::packed(&pixels, size, image_type);
                let force = random.one_in(2);
                let lines = random.one_in(3).then_some(7);
                self.image
                    .update_image(&origin, image, header, force, lines, false)
                    .unwrap();
            }
            _ => {
                let size = random_size(random);
                let pixels = random_pixels(random, size, image_type);
                let image = ImageData::packed(&pixels, size, image_type);
                self.image.set_image(image, Some(&[9]), false).unwrap();
            }
        }
    }

    fn change_images(&self, random: &mut Random) {
        if self.changes_many(random) {
            for _ in 0..random.below(400) {
                let key = random.below(self.keys) as u32;
                if random.one_in(3) {
                    self.images.remove_index(key).unwrap();
                } else {
                    let pixels = random.bytes(1);
                    let image = ImageData::packed(&pixels, [1, 1], ImageType::Gray);
                    self.images
                        .set_image(key, image, Some(&[3]), false)
                        .unwrap();
                }
            }
            return;
        }
        let key = random.below(self.keys) as u32;
        let header = random.header();
        let header = header.as_deref();
        let image_type = random_type(random);
        match (random.below(30), self.images.get_size(key)) {
            (0, _) => self
                .images
                .set_all_image(
                    key,
                    random_size(random),
                    ImageFill::Gray([random.below(256) as u8]),
                    header.or(Some(&[4])),
                    false,
                )
                .unwrap(),
            (1, _) => self.images.remove_index(key).unwrap(),
            (2, _) if random.one_in(4) => self.images.reset_images().unwrap(),
            (3, Some(_)) => self.images.set_header(key, &random.bytes(2)).unwrap(),
            (4.., Some(bounds)) => {
                let (origin, size) = random_rect(random, bounds);
                let pixels = random_pixels(random, size, image_type);
                let image = ImageData::packed(&pixels, size, image_type);
                let force = random.one_in(2);
                let lines = random.one_in(3).then_some(7);
                self.images
                    .update_image(key, &origin, image, header, force, lines, false)
                    .unwrap();
            }
            _ => {
                let size = random_size(random);
                let pixels = random_pixels(random, size, image_type);
                let image = ImageData::packed(&pixels, size, image_type);
                self.images
                    .set_image(key, image, Some(&[9]), false)
                    .unwrap();
            }
        }
    }

    fn assert_equals(&self, replica: &Replica, at: &str) {
        assert!(self.list.get() == replica.list, "the list, {at}");
        let map = self.map.get().into_iter().collect::<BTreeMap<_, _>>();
        assert!(map == replica.map, "the map, {at}");
        let buffer = |stored: Option<(&[u8], &[u8])>| {
            stored.map(|(bytes, header)| Buffer {
                bytes: bytes.to_vec(),
                header: header.to_vec(),
            })
        };
        let data = self.data.get_with_header(buffer);
        assert!(data == replica.data, "the data, {at}");
        let keys = self.multi.indices().into_iter();
        let multi = keys.map(|key| (key, self.multi.get_with_header(key, buffer).unwrap()));
        assert!(
            multi.collect::<BTreeMap<_, _>>() == replica.multi,
            "the buffers, {at}"
        );
        let picture = |stored: Option<&StoredImage>| {
            stored.map(|stored| Picture {
                size: stored.size(),
                rgba: rgba(stored.image_type(), stored.data()),
                header: stored.header().to_vec(),
            })
        };
        let image = self.image.get_image(picture);
        assert!(image == replica.image, "the image, {at}");
        let keys = self.images.indices().into_iter();
        let images = keys.map(|key| (key, self.images.get_image(key, picture).unwrap()));
        assert!(
            images.collect::<BTreeMap<_, _>>() == replica.images,
            "the images, {at}"
        );
    }
}

fn random_type(random: &mut Random) -> ImageType {
    match random.below(12) {
        0 => ImageType::GrayAlpha,
        1 => ImageType::Color,
        2 => ImageType::ColorAlpha,
        _ => ImageType::Gray,
    }
}

fn random_size(random: &mut Random) -> [usize; 2] {
    [random.below(100) + 1, random.below(20) + 1]
}

/// The origin and the size of a rectangle within an image of `[height, width]`.
fn random_rect(random: &mut Random, [height, width]: [usize; 2]) -> ([usize; 2], [usize; 2]) {
    let (y, x) = (random.below(height), random.below(width));
    let most = if random.one_in(4) { 99 } else { 6 };
    let rows = random.below((height - y).min(most)) + 1;
    ([y, x], [rows, random.below(width - x) + 1])
}

fn random_pixels(random: &mut Random, size: [usize; 2], image_type: ImageType) -> Vec<u8> {
    random.bytes(size[0] * size[1] * image_type.bytes_per_pixel())
}

struct Viewer {
    conn: Arc<PassiveConn>,
    cursors: Vec<Cursor>,
    replica: Replica,
}

impl Viewer {
    /// Takes everything the viewer is owed, or only one unit of each state.
    fn take(&mut self, world: &World, all: bool) {
        for (installed, cursor) in world.hub.states().iter().zip(&mut self.cursors) {
            let state = installed.state().unwrap();
            while cursor.is_dirty(&installed.slot) {
                let mut turn = Turn::default();
                state.take(&installed.slot, cursor, &mut turn).unwrap();
                assert!(!turn.blocked);
                for (message, _) in &turn.messages {
                    self.replica.apply(message);
                }
                if !all {
                    break;
                }
            }
        }
    }
}

/// Every seed changes either all states or one of them more thoroughly.
fn run(seed: u64) {
    let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let only = (seed % 8) as usize;
    let world = World::new([6, 200][(seed / 8 % 2) as usize]);
    let mut viewers = [(); 3].map(|()| world.join());
    for step in 0..STEPS {
        for _ in 0..=random.below(6) {
            let kind = if only < KINDS {
                only
            } else {
                random.below(KINDS)
            };
            world.change(kind, &mut random);
        }
        // One viewer keeps up, the others miss more and more.
        for (viewer, pace) in viewers.iter_mut().zip([1, 4, 25]) {
            if random.one_in(pace) {
                let all = !random.one_in(3);
                viewer.take(&world, all);
                if all {
                    world.assert_equals(&viewer.replica, &format!("seed {seed}, step {step}"));
                }
            }
        }
        if random.one_in(100) {
            let index = random.below(3);
            world.hub.leave(&viewers[index].conn);
            viewers[index] = world.join();
        }
        if random.one_in(150) {
            viewers.iter().for_each(|v| world.hub.leave(&v.conn));
            for _ in 0..random.below(20) {
                let kind = random.below(KINDS);
                world.change(kind, &mut random);
            }
            viewers = [(); 3].map(|()| world.join());
        }
    }
    for viewer in &mut viewers {
        viewer.take(&world, true);
        world.assert_equals(&viewer.replica, &format!("seed {seed}, the end"));
    }
}

#[test]
fn every_viewer_ends_equal_to_the_storage() {
    let seeds = match std::env::var("EGUI_STATES_MODEL_SEEDS") {
        Ok(seeds) => match seeds.split_once("..") {
            Some((from, to)) => from.parse().unwrap()..to.parse().unwrap(),
            None => 0..seeds.parse().unwrap(),
        },
        Err(_) => 0..SEEDS,
    };
    // A few seeds at once: they share nothing.
    let next = std::sync::atomic::AtomicU64::new(seeds.start);
    std::thread::scope(|scope| {
        for _ in 0..std::thread::available_parallelism().map_or(1, |n| n.get().min(8)) {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, Ordering::Relaxed);
                    if seed >= seeds.end {
                        break;
                    }
                    run(seed);
                }
            });
        }
    });
}
