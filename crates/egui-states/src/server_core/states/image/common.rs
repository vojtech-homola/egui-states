use std::collections::VecDeque;

use std::mem::MaybeUninit;

use crate::protocol::FastVec;
use crate::protocol::image::{
    ImageHeader, ImageSetHeader, ImageType, ImageUpdateHeader, checked_image_bounds,
    checked_image_bytes, checked_image_shape, to_rgba, widen, widen_into,
};
use crate::server_core::passive::{Capture, Position};
use crate::server_core::states::header::{HeaderType, WireHeader};
use crate::server_core::transfer::{Chunk, Messages, chunk_transfer};

/// A borrowed source image in one of the accepted pixel formats.
///
/// `size` is `[height, width]`. Row `i` starts `i * stride` bytes into
/// `data`, which reaches at least to the end of the last row.
#[derive(Clone, Copy)]
pub(crate) struct ImageData<'a> {
    pub size: [usize; 2],
    pub stride: usize,
    pub image_type: ImageType,
    pub data: &'a [u8],
}

impl<'a> ImageData<'a> {
    /// An image whose rows follow each other without gaps.
    pub(crate) fn packed(data: &'a [u8], size: [usize; 2], image_type: ImageType) -> Self {
        Self {
            size,
            stride: size[1] * image_type.bytes_per_pixel(),
            image_type,
            data,
        }
    }

    fn row_bytes(&self) -> usize {
        self.size[1] * self.image_type.bytes_per_pixel()
    }

    pub(crate) fn contiguous(&self) -> bool {
        self.stride == self.row_bytes()
    }

    fn row(&self, row: usize) -> &'a [u8] {
        let start = row * self.stride;
        &self.data[start..start + self.row_bytes()]
    }

    /// Appends `len` pixel bytes starting `start` bytes into the image, as if
    /// its rows were contiguous.
    fn append(&self, message: &mut FastVec<32>, start: usize, len: usize) {
        if self.contiguous() {
            message.extend_from_slice(&self.data[start..start + len]);
            return;
        }

        let row_bytes = self.row_bytes();
        let mut processed = 0;
        while processed < len {
            let offset = start + processed;
            let row_offset = offset % row_bytes;
            let copy = (row_bytes - row_offset).min(len - processed);
            let row = self.row(offset / row_bytes);
            message.extend_from_slice(&row[row_offset..row_offset + copy]);
            processed += copy;
        }
    }
}

/// Packs a whole-image set of the validated `image`, whose wire size is
/// `size` (`[width, height]`), with the header change `wire` on the message
/// that completes it. `header` serializes a set header with its pixel byte
/// count for the image's state.
pub(crate) fn pack_image_set(
    id: u64,
    image: &ImageData,
    size: [u32; 2],
    chunk_limit: usize,
    wire: WireHeader,
    header: impl Fn(ImageSetHeader, u32) -> Result<FastVec<32>, ()>,
) -> Result<Messages, String> {
    let pixel_size = image.image_type.bytes_per_pixel();
    let total = image.size[0] * image.row_bytes();
    chunk_transfer(total, pixel_size, chunk_limit, |chunk, range| {
        let len = range.len();
        let pixels = (len / pixel_size) as u32;
        let (set, header_bytes) = match chunk {
            Chunk::All => (ImageSetHeader::All(size, wire.update), wire.bytes),
            Chunk::Start => (ImageSetHeader::Start(size, pixels), &[][..]),
            Chunk::Batch => (ImageSetHeader::Batch(pixels), &[][..]),
            Chunk::End => (ImageSetHeader::End(pixels, wire.update), wire.bytes),
        };
        let mut message = header(set, len as u32)
            .map_err(|_| format!("Failed to serialize header for image {}", id))?;
        message.reserve_exact(header_bytes.len() + len);
        message.extend_from_slice(header_bytes);
        image.append(&mut message, range.start, len);
        Ok(message)
    })
}

/// Checks the `max_lines` option of an image update.
pub(crate) fn checked_max_lines(max_lines: Option<usize>) -> Result<(), String> {
    match max_lines {
        Some(0) => Err("max_lines must be at least 1".to_string()),
        _ => Ok(()),
    }
}

/// Packs an update of the validated `image` into the wire rectangle `rect`
/// (`[x, y, width, height]`). `header` serializes an image header with its
/// pixel byte count for the image's state.
///
/// The rectangle is cut into sub-rectangles of at most `max_lines` rows, or
/// kept whole without a limit. Each sub-rectangle is one group of messages,
/// chunked like an image set, which the client applies once. The first
/// group carries the header change `wire`; the others keep the header.
pub(crate) fn pack_image_update(
    id: u64,
    image: &ImageData,
    rect: [u32; 4],
    max_lines: Option<usize>,
    chunk_limit: usize,
    wire: WireHeader,
    header: impl Fn(ImageHeader, u32) -> Result<FastVec<32>, ()>,
) -> Result<VecDeque<Messages>, String> {
    checked_max_lines(max_lines)?;
    let rows = image.size[0];
    let row_bytes = image.row_bytes();
    let pixel_size = image.image_type.bytes_per_pixel();
    let step = max_lines.unwrap_or(rows).clamp(1, rows.max(1));

    let mut groups = VecDeque::with_capacity(rows.div_ceil(step));
    let mut first = 0;
    while first < rows {
        let count = (rows - first).min(step);
        let part = [rect[0], rect[1] + first as u32, rect[2], count as u32];
        let offset = first * row_bytes;
        let wire = if first == 0 { wire } else { WireHeader::KEEP };
        let group = chunk_transfer(
            count * row_bytes,
            pixel_size,
            chunk_limit,
            |chunk, range| {
                let len = range.len();
                let pixels = (len / pixel_size) as u32;
                let (part_header, header_bytes) = match chunk {
                    Chunk::All => (ImageUpdateHeader::All(part, wire.update), wire.bytes),
                    Chunk::Start => (ImageUpdateHeader::Start(part, pixels), &[][..]),
                    Chunk::Batch => (ImageUpdateHeader::Batch(pixels), &[][..]),
                    Chunk::End => (ImageUpdateHeader::End(pixels, wire.update), wire.bytes),
                };
                let mut message = header(
                    ImageHeader::Update(part_header, image.image_type),
                    len as u32,
                )
                .map_err(|_| format!("Failed to serialize update header for image {}", id))?;
                message.reserve_exact(header_bytes.len() + len);
                message.extend_from_slice(header_bytes);
                image.append(&mut message, offset + range.start, len);
                Ok(message)
            },
        )?;
        groups.push_back(group);
        first += count;
    }
    Ok(groups)
}

pub(crate) fn checked_image_size(size: [usize; 2]) -> Result<[u32; 2], String> {
    let [height, width] = checked_image_shape(size)?;
    if size[0] == 0 || size[1] == 0 {
        return Err("Image dimensions cannot be zero".to_string());
    }

    Ok([width, height])
}

pub(crate) fn checked_image_rect(
    origin: &[usize; 2],
    size: [usize; 2],
) -> Result<[u32; 4], String> {
    let [width, height] = checked_image_size(size)?;
    checked_image_bounds(*origin, size)?;
    let [y, x] = checked_image_shape(*origin)?;

    Ok([x, y, width, height])
}

/// Checks that an image of `size` (`[height, width]`) can be stored and
/// returns its wire size (`[width, height]`). The size is checked at four
/// bytes per pixel whatever the format, because an update can widen the
/// stored image up to RGBA and the client always stores RGBA.
pub(crate) fn checked_stored_size(size: [usize; 2]) -> Result<[u32; 2], String> {
    let wire_size = checked_image_size(size)?;
    checked_image_bytes(size, 4)?;

    Ok(wire_size)
}

/// Converts `image` to `to`, which holds its format, into `target`, as if
/// its rows were contiguous.
fn write_pixels(image: &ImageData, to: ImageType, target: &mut [MaybeUninit<u8>]) {
    if image.contiguous() {
        let len = image.size[0] * image.row_bytes();
        widen(image.image_type, to, &image.data[..len], target);
        return;
    }

    let row = image.size[1] * to.bytes_per_pixel();
    for (i, target) in target.chunks_exact_mut(row).enumerate() {
        widen(image.image_type, to, image.row(i), target);
    }
}

/// Replaces `target` with `len` bytes written by `write`. The allocation is
/// reused for the same length, so a smaller image frees memory.
fn replace_bytes(target: &mut Vec<u8>, len: usize, write: impl FnOnce(&mut [MaybeUninit<u8>])) {
    if target.len() == len {
        target.clear();
    } else {
        *target = Vec::with_capacity(len);
    }
    write(&mut target.spare_capacity_mut()[..len]);
    // SAFETY: `write` initialized the first `len` bytes.
    unsafe { target.set_len(len) };
}

/// The color of a fill, as the pixel of the format the image is then stored
/// in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImageFill {
    Gray([u8; 1]),
    GrayAlpha([u8; 2]),
    Color([u8; 3]),
    ColorAlpha([u8; 4]),
}

impl ImageFill {
    pub(crate) fn image_type(self) -> ImageType {
        match self {
            Self::Gray(_) => ImageType::Gray,
            Self::GrayAlpha(_) => ImageType::GrayAlpha,
            Self::Color(_) => ImageType::Color,
            Self::ColorAlpha(_) => ImageType::ColorAlpha,
        }
    }

    /// The color the client fills its texture with: the stored pixel
    /// expanded to RGBA, so the two cannot differ.
    pub(crate) fn rgba(self) -> [u8; 4] {
        let pixel: &[u8] = match &self {
            Self::Gray(pixel) => pixel,
            Self::GrayAlpha(pixel) => pixel,
            Self::Color(pixel) => pixel,
            Self::ColorAlpha(pixel) => pixel,
        };
        let mut rgba = [MaybeUninit::uninit(); 4];
        to_rgba(self.image_type(), pixel, &mut rgba);
        // SAFETY: `to_rgba` wrote all four bytes.
        rgba.map(|byte| unsafe { byte.assume_init() })
    }
}

/// The header change a producer sends, if it is known before the stored
/// header is read: the given header, `Keep` for a state without a header
/// type, and otherwise, with `resend`, the stored header, read later.
///
/// A set, a fill and a forced update `resend`: they can drop waiting parts of
/// an earlier update, one of which may carry a new header, so they always
/// leave the client with the stored one.
pub(crate) fn known_header<'a>(
    header_type: &HeaderType,
    header: Option<&'a [u8]>,
    resend: bool,
) -> Option<WireHeader<'a>> {
    match resend && header.is_none() && header_type.has_type() {
        true => None,
        false => Some(header_type.change(header)),
    }
}

/// A server image: its pixels in the format of the last set or fill,
/// widened by updates with more channels, and its encoded header, which
/// stays empty for a state without a header type.
pub(crate) struct StoredImage {
    data: Vec<u8>,
    /// `[height, width]`.
    size: [usize; 2],
    image_type: ImageType,
    header: Vec<u8>,
    revision: Option<Box<ImageRevision>>,
}

/// One stamp per touched horizontal band. A viewer that missed the
/// preceding change to a band receives the complete band.
const ROWS: usize = 32;

#[derive(Default)]
struct Band {
    seq: u64,
    previous: u64,
    top: usize,
    bottom: usize,
    left: usize,
    right: usize,
}

#[derive(Default)]
struct ImageRevision {
    seq: u64,
    base: u64,
    header: u64,
    bands: std::collections::BTreeMap<usize, Band>,
}

impl StoredImage {
    pub(super) fn version(&self) -> u64 {
        self.revision.as_ref().map_or(1, |r| r.seq)
    }

    pub(super) fn replace_base(&mut self, seq: u64) {
        if seq != 0 {
            self.revision = Some(Box::new(ImageRevision {
                seq,
                base: seq,
                ..Default::default()
            }));
        }
    }

    pub(super) fn changed_header(&mut self, seq: u64) {
        if seq != 0 {
            let rev = self.revision.get_or_insert_with(Default::default);
            rev.seq = seq;
            rev.header = seq;
        }
    }

    pub(super) fn changed_pixels(
        &mut self,
        seq: u64,
        origin: [usize; 2],
        size: [usize; 2],
        header: bool,
    ) {
        if seq == 0 {
            return;
        }
        let rev = self.revision.get_or_insert_with(Default::default);
        rev.seq = seq;
        if header {
            rev.header = seq;
        }
        let [y, x] = origin;
        let [height, width] = size;
        for i in y / ROWS..=(y + height - 1) / ROWS {
            let band = rev.bands.entry(i).or_default();
            if band.seq != seq {
                *band = Band {
                    previous: band.seq,
                    seq,
                    top: y,
                    bottom: y + height,
                    left: x,
                    right: x + width,
                };
            }
            band.top = y.min(band.top).max(i * ROWS);
            band.bottom = (y + height).max(band.bottom).min((i + 1) * ROWS);
            band.left = x.min(band.left);
            band.right = (x + width).max(band.right);
        }
    }

    pub(super) fn capture(
        &self,
        pos: Position,
        headers: HeaderType,
        snapshot: impl FnOnce() -> Result<Messages, ()>,
        update: impl Fn(&[usize; 2], &ImageData, WireHeader) -> Result<VecDeque<Messages>, String>,
        header: impl FnOnce() -> Result<FastVec<32>, String>,
    ) -> Result<Capture<Messages>, ()> {
        let Some(rev) = self
            .revision
            .as_deref()
            .filter(|r| pos.seq > 0 && pos.seq >= r.base)
        else {
            return snapshot().map(Capture::snapshot);
        };
        let [height, width] = self.size;
        let stride = width * self.image_type.bytes_per_pixel();
        let header_changed = rev.header > pos.seq;
        let mut rects: Vec<[usize; 4]> = Vec::new();
        for (&i, b) in &rev.bands {
            if b.seq <= pos.seq {
                continue;
            }
            let [y, x, bottom, right] = if b.previous > pos.seq {
                [i * ROWS, 0, ((i + 1) * ROWS).min(height), width]
            } else {
                [b.top, b.left, b.bottom, b.right]
            };
            // Bands are in row order. With a new header, cover all changes
            // in one rectangle so the client publishes the pixels together.
            if let Some(last) = rects.last_mut()
                && (header_changed || (last[2] == y && last[1] == x && last[3] == right))
            {
                last[1] = last[1].min(x);
                last[2] = bottom;
                last[3] = last[3].max(right);
            } else {
                rects.push([y, x, bottom, right]);
                if rects.len() > 256 {
                    return snapshot().map(Capture::snapshot);
                }
            }
        }
        if rects.len() > 1 {
            let pixels = rects
                .iter()
                .map(|[y, x, bottom, right]| (bottom - y) * (right - x))
                .sum::<usize>();
            if self.data.len() - pixels * self.image_type.bytes_per_pixel()
                <= (rects.len() - 1) * 16
            {
                return snapshot().map(Capture::snapshot);
            }
        }
        let mut content = Vec::new();
        if rects.is_empty() && header_changed {
            content.push((header().map_err(|_| ())?.into(), false));
        }
        let wire = if header_changed {
            headers.change(Some(&self.header))
        } else {
            WireHeader::KEEP
        };
        for [y, x, bottom, right] in rects {
            let offset = y * stride + x * self.image_type.bytes_per_pixel();
            let image = ImageData {
                size: [bottom - y, right - x],
                stride,
                image_type: self.image_type,
                data: &self.data[offset..],
            };
            let parts = update(&[y, x], &image, wire).map_err(|_| ())?;
            content.extend(parts.into_iter().flatten());
        }
        Ok(Capture {
            content,
            full: false,
            front: 0,
            end: 0,
        })
    }

    /// An image without pixels, for a [`set`](Self::set) or
    /// [`fill`](Self::fill) that follows at once and gives it its format.
    pub(crate) fn empty() -> Self {
        Self {
            data: Vec::new(),
            size: [0, 0],
            image_type: ImageType::Gray,
            header: Vec::new(),
            revision: None,
        }
    }

    #[cfg(test)]
    fn new(image: &ImageData) -> Self {
        let mut stored = Self::empty();
        stored.set(image);
        stored
    }

    #[cfg(test)]
    fn filled(size: [usize; 2], fill: ImageFill) -> Self {
        let mut stored = Self::empty();
        stored.fill(size, fill);
        stored
    }

    pub(crate) fn data(&self) -> &[u8] {
        &self.data
    }

    pub(crate) fn size(&self) -> [usize; 2] {
        self.size
    }

    pub(crate) fn image_type(&self) -> ImageType {
        self.image_type
    }

    /// The encoded header, empty for a state without a header type.
    pub(crate) fn header(&self) -> &[u8] {
        &self.header
    }

    /// Replaces the header with a checked one; `None` keeps it.
    pub(crate) fn store_header(&mut self, header: Option<&[u8]>) {
        if let Some(header) = header {
            self.header.clear();
            self.header.extend_from_slice(header);
        }
    }

    /// The stored pixels, for packing a whole-image set.
    pub(crate) fn image_data(&self) -> ImageData<'_> {
        ImageData::packed(&self.data, self.size, self.image_type)
    }

    /// Replaces the image with the validated `image`, in its format.
    pub(crate) fn set(&mut self, image: &ImageData) {
        let len = image.size[0] * image.row_bytes();
        replace_bytes(&mut self.data, len, |target| {
            write_pixels(image, image.image_type, target)
        });
        self.size = image.size;
        self.image_type = image.image_type;
    }

    /// Fills the image with `fill`, in its format.
    pub(crate) fn fill(&mut self, size: [usize; 2], fill: ImageFill) {
        fn repeat<const N: usize>(target: &mut [MaybeUninit<u8>], pixel: [u8; N]) {
            for target in target.as_chunks_mut::<N>().0 {
                *target = pixel.map(MaybeUninit::new);
            }
        }

        let image_type = fill.image_type();
        let len = size[0] * size[1] * image_type.bytes_per_pixel();
        replace_bytes(&mut self.data, len, |target| match fill {
            ImageFill::Gray(pixel) => repeat(target, pixel),
            ImageFill::GrayAlpha(pixel) => repeat(target, pixel),
            ImageFill::Color(pixel) => repeat(target, pixel),
            ImageFill::ColorAlpha(pixel) => repeat(target, pixel),
        });
        self.size = size;
        self.image_type = image_type;
    }

    /// Whether the rectangle of `size` at `origin` (`[y, x]`) lies inside.
    pub(crate) fn contains(&self, origin: &[usize; 2], size: [usize; 2]) -> bool {
        let inside = |axis: usize| {
            origin[axis]
                .checked_add(size[axis])
                .is_some_and(|end| end <= self.size[axis])
        };
        inside(0) && inside(1)
    }

    /// Writes the validated `image` at `origin` (`[y, x]`), which
    /// [`contains`](Self::contains) it. With channels the stored image lacks,
    /// the whole image is widened first, so it holds both formats.
    pub(crate) fn update(&mut self, image: &ImageData, origin: &[usize; 2]) {
        let wider = self.image_type.union(image.image_type);
        if image.size == self.size {
            // The rectangle is the whole image, so no stored pixel survives:
            // nothing is widened only to be overwritten.
            let len = self.size[0] * self.size[1] * wider.bytes_per_pixel();
            replace_bytes(&mut self.data, len, |target| {
                write_pixels(image, wider, target)
            });
            self.image_type = wider;
            return;
        }
        if wider != self.image_type {
            let from = self.image_type;
            let mut data = Vec::new();
            let len = self.size[0] * self.size[1] * wider.bytes_per_pixel();
            replace_bytes(&mut data, len, |target| {
                widen(from, wider, &self.data, target)
            });
            self.data = data;
            self.image_type = wider;
        }

        let pixel_size = self.image_type.bytes_per_pixel();
        let [top, left] = *origin;
        let row = image.size[1] * pixel_size;
        for i in 0..image.size[0] {
            let start = ((top + i) * self.size[1] + left) * pixel_size;
            let target = &mut self.data[start..start + row];
            widen_into(image.image_type, self.image_type, image.row(i), target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two gray rows of two pixels, 3 bytes apart, with no bytes after the
    /// last row.
    fn strided() -> ImageData<'static> {
        ImageData {
            size: [2, 2],
            stride: 3,
            image_type: ImageType::Gray,
            data: &[1, 2, 0, 3, 4],
        }
    }

    #[test]
    fn strided_rows_end_at_the_last_pixel() {
        let image = strided();
        assert!(!image.contiguous());

        let mut message = FastVec::<32>::new();
        image.append(&mut message, 1, 3);
        assert_eq!(message.into_bytes().as_ref(), [2, 3, 4]);

        let stored = StoredImage::new(&image);
        assert_eq!(stored.data(), [1, 2, 3, 4]);
        assert_eq!(stored.image_type(), ImageType::Gray);

        let mut target = StoredImage::filled([3, 2], ImageFill::Gray([0]));
        target.update(&image, &[1, 0]);
        assert_eq!(target.data(), [0, 0, 1, 2, 3, 4]);
    }

    #[test]
    fn the_same_byte_length_reuses_the_allocation() {
        let image = ImageData::packed(&[7; 6], [2, 3], ImageType::Gray);
        let mut stored = StoredImage::new(&image);
        let allocation = stored.data().as_ptr();
        stored.set(&image);
        assert_eq!(stored.data().as_ptr(), allocation);
        // Three gray-alpha pixels hold the six bytes of six gray ones.
        stored.fill([1, 3], ImageFill::GrayAlpha([5, 8]));
        assert_eq!(stored.data().as_ptr(), allocation);
        assert_eq!(stored.data(), [5, 8, 5, 8, 5, 8]);
        stored.set(&ImageData::packed(&[1; 3], [1, 3], ImageType::Gray));
        assert_eq!(stored.data(), [1; 3]);
    }

    #[test]
    fn a_fill_is_stored_in_its_format_and_sent_as_the_same_color() {
        for (fill, image_type, pixel, rgba) in [
            (
                ImageFill::Gray([1]),
                ImageType::Gray,
                &[1][..],
                [1, 1, 1, 255],
            ),
            (
                ImageFill::GrayAlpha([1, 4]),
                ImageType::GrayAlpha,
                &[1, 4],
                [1, 1, 1, 4],
            ),
            (
                ImageFill::Color([1, 2, 3]),
                ImageType::Color,
                &[1, 2, 3],
                [1, 2, 3, 255],
            ),
            (
                ImageFill::ColorAlpha([1, 2, 3, 4]),
                ImageType::ColorAlpha,
                &[1, 2, 3, 4],
                [1, 2, 3, 4],
            ),
        ] {
            let stored = StoredImage::filled([2, 1], fill);
            assert_eq!(stored.image_type(), image_type);
            assert_eq!(stored.data(), pixel.repeat(2));
            assert_eq!(fill.rgba(), rgba);
        }
    }

    #[test]
    fn an_update_with_fewer_channels_keeps_the_stored_format() {
        let mut stored = StoredImage::filled([1, 2], ImageFill::ColorAlpha([1, 2, 3, 4]));
        stored.update(&ImageData::packed(&[9], [1, 1], ImageType::Gray), &[0, 1]);
        assert_eq!(stored.image_type(), ImageType::ColorAlpha);
        assert_eq!(stored.data(), [1, 2, 3, 4, 9, 9, 9, 255]);
    }

    #[test]
    fn an_update_with_more_channels_widens_the_whole_image_first() {
        let mut stored = StoredImage::filled([1, 2], ImageFill::Gray([7]));
        stored.update(
            &ImageData::packed(&[1, 2, 3], [1, 1], ImageType::Color),
            &[0, 1],
        );
        assert_eq!(stored.image_type(), ImageType::Color);
        assert_eq!(stored.data(), [7, 7, 7, 1, 2, 3]);

        // Gray-alpha and color meet at color-alpha.
        stored.update(
            &ImageData::packed(&[5, 6], [1, 1], ImageType::GrayAlpha),
            &[0, 0],
        );
        assert_eq!(stored.image_type(), ImageType::ColorAlpha);
        assert_eq!(stored.data(), [5, 5, 5, 6, 1, 2, 3, 255]);

        // Only a set narrows it again.
        stored.set(&ImageData::packed(&[4, 4], [1, 2], ImageType::Gray));
        assert_eq!(stored.image_type(), ImageType::Gray);
        assert_eq!(stored.data(), [4, 4]);
    }

    #[test]
    fn an_update_of_the_whole_image_replaces_every_pixel() {
        // Widening: the format still holds both, as for any update.
        let mut stored = StoredImage::filled([2, 1], ImageFill::GrayAlpha([7, 8]));
        let rows = ImageData {
            size: [2, 1],
            stride: 4,
            image_type: ImageType::Color,
            data: &[1, 2, 3, 0, 4, 5, 6],
        };
        stored.update(&rows, &[0, 0]);
        assert_eq!(stored.image_type(), ImageType::ColorAlpha);
        assert_eq!(stored.data(), [1, 2, 3, 255, 4, 5, 6, 255]);

        // Fewer channels: converted to the stored format, in place.
        let allocation = stored.data().as_ptr();
        stored.update(
            &ImageData::packed(&[9, 10], [2, 1], ImageType::Gray),
            &[0, 0],
        );
        assert_eq!(stored.image_type(), ImageType::ColorAlpha);
        assert_eq!(stored.data(), [9, 9, 9, 255, 10, 10, 10, 255]);
        assert_eq!(stored.data().as_ptr(), allocation);
    }

    #[test]
    fn contains_checks_both_axes_and_overflow() {
        let stored = StoredImage::filled([2, 3], ImageFill::Gray([0]));
        assert!(stored.contains(&[0, 0], [2, 3]));
        assert!(stored.contains(&[1, 2], [1, 1]));
        assert!(!stored.contains(&[1, 0], [2, 1]));
        assert!(!stored.contains(&[0, 3], [1, 1]));
        assert!(!stored.contains(&[usize::MAX, 0], [1, 1]));
    }
}
