//! Owned pixels from libghostty, shared by frames instead of copied on each redraw.
use anyhow::Result;
use std::{
    collections::HashMap,
    ffi::c_void,
    mem::MaybeUninit,
    sync::{Arc, OnceLock},
};
#[derive(Debug)]
pub struct Image {
    pub id: u32,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub opaque: bool,
    pub rgba: Arc<[u8]>,
}
#[derive(Clone, Debug)]
pub struct Placement {
    pub image: Arc<Image>,
    pub layer: u32,
    pub z: i32,
    pub col: i32,
    pub row: i32,
    pub ox: u32,
    pub oy: u32,
    pub width: u32,
    pub height: u32,
    pub sx: u32,
    pub sy: u32,
    pub sw: u32,
    pub sh: u32,
}
#[repr(C)]
#[derive(Default, PartialEq, Eq)]
struct ImageState {
    placements: u64,
    storage: u64,
    cw: u32,
    ch: u32,
    cols: u16,
    rows: u16,
}
#[repr(C)]
struct RawImage {
    generation: u64,
    id: u32,
    width: u32,
    height: u32,
    format: u32,
    layer: u32,
    z: i32,
    col: i32,
    row: i32,
    ox: u32,
    oy: u32,
    dw: u32,
    dh: u32,
    sx: u32,
    sy: u32,
    sw: u32,
    sh: u32,
}
#[repr(C)]
struct Decoded {
    width: u32,
    height: u32,
    data: *mut u8,
    len: usize,
}
type Decoder =
    unsafe extern "C" fn(*mut c_void, *const c_void, *const u8, usize, *mut Decoded) -> bool;
unsafe extern "C" {
    fn rp_animation_tick(terminal: *mut c_void, now: u64, next: *mut u64, playing: *mut u8, generation: *mut u64) -> i32;
    fn rp_graphics_init(decoder: Decoder) -> i32;
    fn rp_copy_rgba(src: *const u8, dst: *mut u8, blocks: usize) -> bool;
    fn rp_expand_rgb(src: *const u8, dst: *mut u8, blocks: usize) -> bool;
    fn rp_sub_row(row: *mut u8, delta: *const u8, bytes: usize, channels: usize) -> bool;
    fn rp_png_paeth(row: *mut u8, delta: *const u8, count: usize, channels: usize) -> bool;
    fn rp_graphics_alloc(allocator: *const c_void, len: usize) -> *mut u8;
    fn rp_graphics_free(allocator: *const c_void, ptr: *mut u8, len: usize);
    fn rp_storage_generation(terminal: *mut c_void, generation: *mut u64) -> i32;
    fn rp_image_state(terminal: *mut c_void, state: *mut ImageState) -> i32;
    fn rp_images(
        terminal: *mut c_void,
        state: *const ImageState,
        callback: unsafe extern "C" fn(*mut c_void, *const RawImage, *const u8, usize),
        userdata: *mut c_void,
    ) -> i32;
}
const MAX_BYTES: usize = 32 * 1024 * 1024;

use zune_jpeg::zune_core::bytestream::{ZByteIoError, ZByteReaderTrait, ZSeekFrom};

// The blanket BufRead + Seek reader loops over partial reads even
// for the decoder's single bytes and four-byte entropy refills. Use
// a cursor with direct position access; let it handle short reads,
// peeks, and the usual rewind after JPEG marker lookahead.
struct JpegInput<'a>(std::io::Cursor<&'a [u8]>);
impl<'a> JpegInput<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self(std::io::Cursor::new(bytes))
    }
    #[cold]
    fn short_read(&mut self, buf: &mut [u8]) -> Result<(), ZByteIoError> {
        self.0.read_exact_bytes(buf)
    }
}
impl ZByteReaderTrait for JpegInput<'_> {
    #[inline(always)]
    fn read_byte_no_error(&mut self) -> u8 {
        let Ok(pos) = usize::try_from(self.0.position()) else { return 0 };
        let Some(&byte) = self.0.get_ref().get(pos) else { return 0 };
        self.0.set_position((pos + 1) as u64);
        byte
    }
    #[inline(always)]
    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), ZByteIoError> {
        if let Ok(start) = usize::try_from(self.0.position())
            && let Some(end) = start.checked_add(buf.len())
            && let Some(bytes) = self.0.get_ref().get(start..end)
        {
            buf.copy_from_slice(bytes);
            self.0.set_position(end as u64);
            Ok(())
        } else {
            self.short_read(buf)
        }
    }
    fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, ZByteIoError> {
        self.0.read_bytes(buf)
    }
    fn peek_bytes(&mut self, buf: &mut [u8]) -> Result<usize, ZByteIoError> {
        self.0.peek_bytes(buf)
    }
    fn peek_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), ZByteIoError> {
        self.0.peek_exact_bytes(buf)
    }
    #[inline(always)]
    fn z_seek(&mut self, from: ZSeekFrom) -> Result<u64, ZByteIoError> {
        self.0.z_seek(from)
    }
    fn is_eof(&mut self) -> Result<bool, ZByteIoError> {
        self.0.is_eof()
    }
    fn z_position(&mut self) -> Result<u64, ZByteIoError> {
        self.0.z_position()
    }
    fn read_remaining(&mut self, sink: &mut Vec<u8>) -> Result<usize, ZByteIoError> {
        self.0.read_remaining(sink)
    }
}

type Jpeg<'a> = zune_jpeg::JpegDecoder<JpegInput<'a>>;

fn jpeg_decoder(bytes: &[u8]) -> Jpeg<'_> {
    use zune_jpeg::zune_core::{colorspace::ColorSpace, options::DecoderOptions};
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(8192)
        .set_max_height(8192);
    zune_jpeg::JpegDecoder::new_with_options(JpegInput::new(bytes), options)
}

// Keep the decoder's large tables in one place. dimensions() reads the
// header fields directly; info() also clones optional metadata buffers.
fn jpeg_layout(decoder: &mut Jpeg<'_>) -> Option<(u32, u32, usize)> {
    decoder.decode_headers().ok()?;
    let (w, h) = decoder.dimensions()?;
    let out_len = w.checked_mul(h)?.checked_mul(4)?;
    if w == 0 || h == 0 || out_len > 16 * 1024 * 1024 || decoder.output_buffer_size() != Some(out_len) {
        return None;
    }
    Some((w as u32, h as u32, out_len))
}
fn prepare_png(bytes: &[u8]) -> Option<(png::Reader<std::io::Cursor<&[u8]>>, u32, u32, usize, usize)> {
    let mut decoder = png::Decoder::new_with_limits(
        std::io::Cursor::new(bytes),
        png::Limits {
            bytes: 16 * 1024 * 1024,
        },
    );
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let reader = decoder.read_info().ok()?;
    let info = reader.info();
    let (w, h) = (info.width, info.height);
    let output = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if w == 0 || h == 0 || w > 8192 || h > 8192 || output > 16 * 1024 * 1024 {
        return None;
    }
    let size = reader.output_buffer_size()?;
    if size > 16 * 1024 * 1024 {
        return None;
    }
    Some((reader, w, h, output, size))
}
fn png_format(color: png::ColorType) -> Option<u32> {
    match color {
        png::ColorType::Rgba => Some(1),
        png::ColorType::Rgb => Some(0),
        png::ColorType::GrayscaleAlpha => Some(3),
        png::ColorType::Grayscale => Some(4),
        _ => None,
    }
}
/// JPEG in the PNG slot is a Rexling extension for streamed video and windows, where lossless
/// frames are too large to send. Senders must opt in; other terminals reject such data.
#[cfg(test)]
fn decode_jpeg(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = jpeg_decoder(bytes);
    let (w, h, out_len) = jpeg_layout(&mut decoder)?;
    let pixels = decoder.decode().ok()?;
    (pixels.len() == out_len).then_some((w, h, pixels))
}
#[cfg(test)]
fn decode_image(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        decode_jpeg(bytes)
    } else {
        decode_png(bytes)
    }
}
#[cfg(test)]
fn decode_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let (mut reader, w, h, output, size) = prepare_png(bytes)?;
    let mut pixels = vec![0; size];
    let info = reader.next_frame(&mut pixels).ok()?;
    pixels.truncate(info.buffer_size());
    if info.color_type == png::ColorType::Rgba && pixels.len() == output {
        return Some((w, h, pixels));
    }
    let (out, _) = rgba(&pixels, png_format(info.color_type)?, w, h)?;
    Some((w, h, out.to_vec()))
}
/// Check the source layout before allocating the expanded image.
fn rgba_size(bytes: &[u8], format: u32, width: u32, height: u32) -> Option<usize> {
    let channels = match format {
        0 => 3,
        1 => 4,
        3 => 2,
        4 => 1,
        _ => return None,
    };
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return None;
    }
    let count = (width as usize).checked_mul(height as usize)?;
    let size = count.checked_mul(4)?;
    (size <= MAX_BYTES && bytes.len() == count.checked_mul(channels)?).then_some(size)
}

#[inline]
fn shuffle_supported() -> bool {
    #[cfg(target_arch = "x86_64")]
    { std::is_x86_feature_detected!("ssse3") }
    #[cfg(not(target_arch = "x86_64"))]
    { true }
}

/// Write every byte on success. Ghostty lends pixels only during a callback;
/// compute opacity as we copy so even large images need just one source pass.
fn expand_to_rgba(
    bytes: &[u8],
    format: u32,
    out: &mut [MaybeUninit<u8>],
) -> Option<bool> {
    let (pixels, tail) = out.as_chunks_mut::<4>();
    if !tail.is_empty() {
        return None;
    }
    match format {
        0 if bytes.len() == pixels.len() * 3 => {
            let blocks = pixels.len() / 16;
            let supported = shuffle_supported();
            // SAFETY: input and output are disjoint and hold exactly
            // three and four bytes per pixel. Only whole groups of 16
            // go to the native expansion, which initializes all 64 bytes.
            let done = if blocks != 0 && supported && unsafe {
                rp_expand_rgb(bytes.as_ptr(), pixels.as_mut_ptr().cast(), blocks)
            } { blocks * 16 } else { 0 };
            let bytes = &bytes[done * 3..];
            let pixels = &mut pixels[done..];
            // Four pixels fit in twelve bytes. Overlap the first three
            // loads, then back up one byte for the final load so the last
            // pixel never reads past the end of a scanline.
            let (groups, tail) = bytes.as_chunks::<12>();
            let (dest, rest) = pixels.as_chunks_mut::<4>();
            for (src, dst) in groups.iter().zip(dest) {
                let words = [
                    u32::from_le_bytes(src[0..4].try_into().unwrap()),
                    u32::from_le_bytes(src[3..7].try_into().unwrap()),
                    u32::from_le_bytes(src[6..10].try_into().unwrap()),
                    u32::from_le_bytes(src[8..12].try_into().unwrap()) >> 8,
                ];
                *dst = words.map(|v| (v | 0xff00_0000).to_le_bytes().map(MaybeUninit::new));
            }
            for (&[r, g, b], dst) in tail.as_chunks::<3>().0.iter().zip(rest) {
                *dst = [r, g, b, 255].map(MaybeUninit::new);
            }
            Some(true)
        }
        1 if bytes.len() == pixels.len() * 4 => {
            // Test opacity once per bounded strip. After the first
            // translucent pixel the rest needs copying, not examining.
            let mut src = bytes;
            let mut dst = out;
            while src.len() >= 64 {
                let blocks = (src.len() / 64).min(256);
                let n = blocks * 64;
                // SAFETY: equal disjoint slices of whole pixels with at
                // least n bytes. The shim always initializes n bytes.
                let opaque = unsafe {
                    rp_copy_rgba(src.as_ptr(), dst.as_mut_ptr().cast(), blocks)
                };
                src = &src[n..];
                dst = &mut dst[n..];
                if !opaque {
                    dst.write_copy_of_slice(src);
                    return Some(false);
                }
            }
            dst.write_copy_of_slice(src);
            Some(src.as_chunks::<4>().0.iter().all(|p| p[3] == 255))
        }
        3 if bytes.len() == pixels.len() * 2 => {
            let mut acc = 255;
            for (&[g, a], dst) in bytes.as_chunks::<2>().0.iter().zip(pixels) {
                *dst = [g, g, g, a].map(MaybeUninit::new);
                acc &= a;
            }
            Some(acc == 255)
        }
        4 if bytes.len() == pixels.len() => {
            for (&g, dst) in bytes.iter().zip(pixels) {
                *dst = [g, g, g, 255].map(MaybeUninit::new);
            }
            Some(true)
        }
        _ => None,
    }
}
fn rgba(bytes: &[u8], format: u32, width: u32, height: u32) -> Option<(Arc<[u8]>, bool)> {
    let size = rgba_size(bytes, format, width, height)?;
    let mut out = Arc::<[u8]>::new_uninit_slice(size);
    let opaque = expand_to_rgba(bytes, format, Arc::get_mut(&mut out)?)?;
    // SAFETY: every successful branch writes all four bytes of each output
    // pixel after checking both lengths and rejecting any partial pixel.
    Some((unsafe { out.assume_init() }, opaque))
}
// The decoder callback must hand Ghostty its own allocation. Keep it
// guarded until a complete decode, including the panic-to-error path.
struct DecodeBuffer {
    allocator: *const c_void,
    data: *mut u8,
    len: usize,
}
impl DecodeBuffer {
    fn new(allocator: *const c_void, len: usize) -> Option<Self> {
        let data = unsafe { rp_graphics_alloc(allocator, len) };
        (!data.is_null()).then(|| Self { allocator, data, len })
    }
    fn uninit(&mut self) -> &mut [MaybeUninit<u8>] {
        // SAFETY: new reserved len writable bytes, exclusively owned here.
        unsafe { std::slice::from_raw_parts_mut(self.data.cast(), self.len) }
    }
    fn zeroed(&mut self) -> &mut [u8] {
        // ghostty_alloc returns uninitialized memory. Decoders accepting
        // &mut [u8] require initialized bytes, even on malformed input.
        // Decoding begins at the top. Clear the large trailing strips
        // first, so the first scanlines are still warm when it starts.
        // Each strip is contiguous and can use the normal memset.
        for strip in self.uninit().chunks_mut(256 * 1024).rev() {
            strip.fill(MaybeUninit::new(0));
        }
        // SAFETY: the strips together initialized the entire allocation.
        unsafe { std::slice::from_raw_parts_mut(self.data, self.len) }
    }
    fn finish(self, width: u32, height: u32) -> Decoded {
        let decoded = Decoded { width, height, data: self.data, len: self.len };
        std::mem::forget(self); // Ghostty now owns data.
        decoded
    }
}
impl Drop for DecodeBuffer {
    fn drop(&mut self) {
        unsafe { rp_graphics_free(self.allocator, self.data, self.len) };
    }
}

// PNG callbacks shouldn't reserve the JPEG decoder's stack frame.
#[inline(never)]
fn decode_jpeg_into_allocator(allocator: *const c_void, bytes: &[u8]) -> Option<Decoded> {
    let mut decoder = jpeg_decoder(bytes);
    let (width, height, len) = jpeg_layout(&mut decoder)?;
    let mut buffer = DecodeBuffer::new(allocator, len)?;
    decoder.decode_into(buffer.zeroed()).ok()?;
    Some(buffer.finish(width, height))
}

// Restore a noninterlaced RGB8/RGBA8 row over its predecessor. Terminal
// surfaces often have long runs of zero residuals. For Sub those pixels
// repeat the left pixel. For Paeth, if left == upper-left, the prediction
// is exactly the pixel above, so that equality holds inductively.
fn restore_row<const N: usize>(row: &mut [u8], filter: u8, data: &[u8]) -> Option<()> {
    if data.len() != row.len() || row.len() % N != 0 {
        return None;
    }
    match filter {
        0 => row.copy_from_slice(data),
        2 => {
            for (v, d) in row.iter_mut().zip(data) {
                *v = v.wrapping_add(*d);
            }
        }
        1 => {
            // SAFETY: the slices are disjoint and cover the exact
            // same number of whole pixels, verified above.
            if !shuffle_supported() || !unsafe {
                rp_sub_row(row.as_mut_ptr(), data.as_ptr(), row.len(), N)
            } {
                predict_row::<N, 1>(row, data);
            }
        }
        3 => predict_row::<N, 3>(row, data),
        4 => {
            // SAFETY: the distinct slices have equal length, exactly
            // count * N, and stay live for the entire native loop.
            if !unsafe { rp_png_paeth(row.as_mut_ptr(), data.as_ptr(), row.len() / N, N) } {
                predict_row::<N, 4>(row, data);
            }
        }
        _ => return None,
    }
    Some(())
}

fn predict_row<const N: usize, const FILTER: u8>(row: &mut [u8], data: &[u8]) {
    // RGBA can copy an unchanged eight-pixel block as full native
    // words. For RGB, smaller groups avoid serial work around edges.
    if N == 4 {
        predict_groups::<N, FILTER, 8>(row, data);
    } else {
        predict_groups::<N, FILTER, 4>(row, data);
    }
}

fn predict_groups<const N: usize, const FILTER: u8, const GROUP: usize>(
    row: &mut [u8], data: &[u8],
) {
    let mut left = [0u8; N];
    let mut corner = [0u8; N];
    let (blocks, tail) = row.as_chunks_mut::<N>().0.as_chunks_mut::<GROUP>();
    let (residuals, rest) = data.as_chunks::<N>().0.as_chunks::<GROUP>();
    for (dst, src) in blocks.iter_mut().zip(residuals) {
        if FILTER != 3 {
            // Only whole words, even for three-byte pixels. No alignment
            // requirements or per-byte early exits on a blank block.
            let words = src.as_flattened().as_chunks::<4>().0;
            let zero = words.iter().fold(0u32, |bits, &w| bits | u32::from_ne_bytes(w)) == 0;
            if FILTER == 1 {
                if zero {
                    *dst = [left; GROUP];
                    continue;
                }
            } else {
                if zero && left == corner {
                    left = dst[GROUP - 1];
                    corner = left;
                    continue;
                }
                let same = [corner; GROUP];
                let prev = dst.as_flattened().as_chunks::<4>().0;
                let repeated = same.as_flattened().as_chunks::<4>().0;
                if prev.iter().zip(repeated).all(|(a, b)| a == b) {
                    // For a constant predecessor b == c throughout:
                    // Paeth equals Sub even for nonzero residuals.
                    if zero {
                        *dst = [left; GROUP];
                    } else {
                        for (pixel, delta) in dst.iter_mut().zip(src) {
                            restore_pixel::<N, 1>(pixel, delta, &mut left, &mut corner);
                        }
                    }
                    continue;
                }
            }
        }
        for (pixel, delta) in dst.iter_mut().zip(src) {
            restore_pixel::<N, FILTER>(pixel, delta, &mut left, &mut corner);
        }
    }
    for (pixel, delta) in tail.iter_mut().zip(rest) {
        restore_pixel::<N, FILTER>(pixel, delta, &mut left, &mut corner);
    }
}

// Paeth picks the closest of a, b and c to a+b-c. For lo and hi
// the ordered endpoints of a and b, the cutoffs between hi, c and
// lo are 3*c = a+b+lo and 3*c = a+b+hi. Endpoints win both ties.
#[inline(always)]
fn paeth(a: i16, b: i16, c: i16) -> i16 {
    let threshold = 3 * c - (a + b);
    let (lo, hi) = (a.min(b), a.max(b));
    if threshold <= lo { hi } else if threshold >= hi { lo } else { c }
}

#[inline(always)]
fn restore_pixel<const N: usize, const FILTER: u8>(
    pixel: &mut [u8; N], delta: &[u8; N], left: &mut [u8; N], corner: &mut [u8; N],
) {
    let above = *pixel;
    for j in 0..N {
        let a = i16::from(left[j]);
        let b = i16::from(above[j]);
        let c = i16::from(corner[j]);
        let prediction = match FILTER {
            1 => a,
            3 => (a + b) / 2,
            _ => paeth(a, b, c),
        };
        left[j] = delta[j].wrapping_add(prediction as u8);
    }
    *corner = above;
    *pixel = *left;
}

// Use the same png inflater, CRC checks and exact frame byte limit as
// Reader. Only replay a fixed-size IHDR immediately followed by IDAT:
// StreamingDecoder has no public metadata limit, so never feed it any
// ancillary chunk contents. Stop at the end of that IDAT sequence.
fn simple_png<const N: usize>(
    mut bytes: &[u8], width: u32, height: u32, out: &mut [MaybeUninit<u8>],
) -> Option<()> {
    if bytes.get(8..16)? != b"\0\0\0\rIHDR" || bytes.get(37..41)? != b"IDAT" {
        return None;
    }
    let stride = width as usize * 4;
    let row_bytes = width as usize * N + 1;
    let mut remaining = row_bytes * height as usize;
    let mut rows = out.chunks_exact_mut(stride);
    let mut row = vec![0; row_bytes - 1];
    // Room for the DEFLATE dictionary, a partial row, and fresh bytes.
    let mut raw = vec![0; remaining.min(128 * 1024)];
    let mut region = png::UnfilterRegion::default();
    let mut start = 0;
    let mut decoder = png::StreamingDecoder::new();
    while !bytes.is_empty() {
        if remaining != 0 && region.filled == raw.len() {
            let discard = region.available.min(start);
            if discard == 0 { return None; }
            raw.copy_within(discard..region.filled, 0);
            region.available -= discard;
            region.filled -= discard;
            start -= discard;
            raw.truncate(region.filled + remaining);
        }
        let filled = region.filled;
        let (n, event) = if remaining == 0 {
            decoder.update(bytes, None)
        } else {
            decoder.update(bytes, Some(&mut region.as_buf(&mut raw)))
        }.ok()?;
        bytes = &bytes[n..];
        remaining = remaining.checked_sub(region.filled - filled)?;
        while region.filled - start >= row_bytes {
            let end = start + row_bytes;
            restore_row::<N>(&mut row, raw[start], &raw[start+1..end])?;
            let dst = rows.next()?;
            if N == 4 {
                dst.write_copy_of_slice(&row);
            } else {
                expand_to_rgba(&row, 0, dst)?;
            }
            start = end;
        }
        if matches!(event, png::Decoded::ImageDataFlushed) {
            return (remaining == 0 && rows.len() == 0).then_some(());
        }
        if n == 0 && region.filled == filled {
            return None;
        }
    }
    None
}

fn decode_into_allocator(allocator: *const c_void, bytes: &[u8]) -> Option<Decoded> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return decode_jpeg_into_allocator(allocator, bytes);
    }
    let (mut reader, width, height, output, size) = prepare_png(bytes)?;
    let mut buffer = DecodeBuffer::new(allocator, output)?;
    // A non-interlaced still can be expanded in scanline order. Only
    // the scratch row needs initialized bytes; the destination is written
    // once. Adam7 passes and APNG subframes need next_frame's layout.
    let info = reader.info();
    if !info.interlaced && info.animation_control.is_none() && info.frame_control.is_none() {
        // The ordinary reader validates the header, limits and layout
        // first. Unsupported streams and decoding errors use that same
        // reader from its original position, overwriting any partial rows.
        if info.bit_depth == png::BitDepth::Eight && info.trns.is_none() {
            let done = match info.color_type {
                png::ColorType::Rgb => simple_png::<3>(bytes, width, height, buffer.uninit()),
                png::ColorType::Rgba => simple_png::<4>(bytes, width, height, buffer.uninit()),
                _ => None,
            };
            if done.is_some() {
                return Some(buffer.finish(width, height));
            }
        }
        let format = png_format(reader.output_color_type().0)?;
        let mut row = vec![0; reader.output_line_size(width)?];
        let stride = width as usize * 4;
        if rgba_size(&row, format, width, 1)? != stride {
            return None;
        }
        for dst in buffer.uninit().chunks_exact_mut(stride) {
            reader.read_row(&mut row).ok()??;
            if format == 1 {
                dst.write_copy_of_slice(&row);
            } else {
                expand_to_rgba(&row, format, dst)?;
            }
        }
        // The read after the last row flushes and checks the IDAT stream.
        if reader.read_row(&mut row).ok()?.is_some() {
            return None;
        }
    } else if reader.output_color_type().0 == png::ColorType::Rgba && size == output {
        let frame = reader.next_frame(buffer.zeroed()).ok()?;
        if frame.buffer_size() != output || frame.color_type != png::ColorType::Rgba {
            return None;
        }
    } else {
        let mut pixels = vec![0; size];
        let frame = reader.next_frame(&mut pixels).ok()?;
        pixels.truncate(frame.buffer_size());
        let format = png_format(frame.color_type)?;
        if rgba_size(&pixels, format, width, height)? != output {
            return None;
        }
        expand_to_rgba(&pixels, format, buffer.uninit())?;
    }
    Some(buffer.finish(width, height))
}
pub(crate) fn init() -> Result<()> {
    unsafe extern "C" fn decode(
        _: *mut c_void,
        allocator: *const c_void,
        data: *const u8,
        len: usize,
        out: *mut Decoded,
    ) -> bool {
        std::panic::catch_unwind(|| {
            if data.is_null() || out.is_null() || len > 16 * 1024 * 1024 {
                return false;
            }
            let Some(decoded) =
                decode_into_allocator(allocator, unsafe { std::slice::from_raw_parts(data, len) })
            else {
                return false;
            };
            unsafe {
                *out = decoded;
            }
            true
        })
        .unwrap_or(false)
    }
    static RESULT: OnceLock<i32> = OnceLock::new();
    super::ghostty::check(
        *RESULT.get_or_init(|| unsafe { rp_graphics_init(decode) }),
        "initialize PNG decoder",
    )
}
struct CachedImage {
    image: Arc<Image>,
    visible: bool,
}
#[derive(Default)]
pub(crate) struct Images {
    cache: HashMap<(u32, u64), CachedImage>,
    placements: Vec<Placement>,
    captured: Option<(ImageState, Arc<[Placement]>)>,
}
impl Images {
    pub fn frame(&mut self, terminal: *mut c_void, cols: u16, rows: u16, storage: u64) -> Result<(u32, u32, &Arc<[Placement]>)> {
        // Rendering reads the terminal without changing the Kitty store.
        // Use the generation sampled just after the animation tick.
        let mut state = ImageState { cols, rows, storage, ..ImageState::default() };
        super::ghostty::check(
            unsafe { rp_image_state(terminal, &mut state) },
            "image generations",
        )?;
        let (cw, ch) = (state.cw.max(1), state.ch.max(1));
        // Placement generation includes scrolling, virtual placeholders and
        // animation. Storage generation also catches arriving snapshot pixels
        // whose individual image generation hasn't changed.
        if self.captured.as_ref().is_some_and(|(old, _)| *old == state) {
            return Ok((cw, ch, &self.captured.as_ref().unwrap().1));
        }
        self.captured = None;
        self.placements.clear();
        unsafe extern "C" fn collect(
            user: *mut c_void,
            raw: *const RawImage,
            data: *const u8,
            len: usize,
        ) {
            let this = unsafe { &mut *user.cast::<Images>() };
            let r = unsafe { &*raw };
            if r.layer > 2
                || r.dw == 0
                || r.dh == 0
                || r.sw == 0
                || r.sh == 0
                || [r.ox, r.oy, r.dw, r.dh]
                    .iter()
                    .any(|v| *v > i32::MAX as u32)
                || u64::from(r.sx) + u64::from(r.sw) > u64::from(r.width)
                || u64::from(r.sy) + u64::from(r.sh) > u64::from(r.height)
            {
                return;
            }
            use std::collections::hash_map::Entry;
            let cached = match this.cache.entry((r.id, r.generation)) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let Some((rgba, opaque)) = rgba(
                        unsafe { std::slice::from_raw_parts(data, len) },
                        r.format,
                        r.width,
                        r.height,
                    ) else {
                        return;
                    };
                    entry.insert(CachedImage {
                        image: Arc::new(Image {
                            id: r.id,
                            generation: r.generation,
                            width: r.width,
                            height: r.height,
                            opaque,
                            rgba,
                        }),
                        visible: false,
                    })
                }
            };
            cached.visible = true;
            this.placements.push(Placement {
                image: cached.image.clone(),
                layer: r.layer,
                z: r.z,
                col: r.col,
                row: r.row,
                ox: r.ox,
                oy: r.oy,
                width: r.dw,
                height: r.dh,
                sx: r.sx,
                sy: r.sy,
                sw: r.sw,
                sh: r.sh,
            });
        }
        let result = if storage == 0 {
            0
        } else {
            unsafe { rp_images(terminal, &state, collect, (self as *mut Self).cast()) }
        };
        // Mark in the lookup above instead of allocating a second set of
        // visible keys. Reset the marks even on a failed iteration.
        self.cache.retain(|_, cached| std::mem::take(&mut cached.visible));
        super::ghostty::check(result, "image render state")?;
        self.placements.sort_by_key(|p| (p.layer, p.z));
        let placements: Arc<[Placement]> = self.placements.drain(..).collect();
        let captured = self.captured.insert((state, placements));
        Ok((cw, ch, &captured.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ghostty::Terminal;
    use zune_jpeg::zune_core::bytestream::ZCursor;
    /// An 8 by 8 block of one red, saved as a baseline JPEG.
    const JPEG: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/2wBDAQMEBAUEBQkFBQkUDQsNFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBT/wAARCAAIAAgDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwDwSiiivz8/uA//2Q==";
    #[test]
    fn jpeg_refills_match_stock_cursor_including_rewind_and_eof() {
        let data = b"0123456789\xff\0\xff\xd9".as_slice();
        let mut stock = ZCursor::new(data);
        let mut input = JpegInput::new(data);
        for direction in [
            ZSeekFrom::Current(-1), ZSeekFrom::End(-4), ZSeekFrom::Current(-4),
            ZSeekFrom::Start(0), ZSeekFrom::Current(3), ZSeekFrom::End(4),
            ZSeekFrom::Current(-5), ZSeekFrom::Start(5),
        ] {
            assert_eq!(input.z_seek(direction).ok(), stock.z_seek(direction).ok());
            assert_eq!(stock.read_byte_no_error(), input.read_byte_no_error());
            assert_eq!(stock.z_position().unwrap(), input.z_position().unwrap());
        }
        for start in 0..=data.len() + 2 {
            for len in 0..=data.len() + 1 {
                for cursor in [&mut stock as &mut dyn ZByteReaderTrait, &mut input] {
                    cursor.z_seek(ZSeekFrom::Start(start as u64)).unwrap();
                }
                let mut a = vec![77; len];
                let mut b = a.clone();
                assert_eq!(stock.read_exact_bytes(&mut a).is_ok(), input.read_exact_bytes(&mut b).is_ok());
                assert_eq!(a, b);
                assert_eq!(stock.z_position().unwrap(), input.z_position().unwrap());
                assert_eq!(stock.read_byte_no_error(), input.read_byte_no_error());
                assert_eq!(stock.z_position().unwrap(), input.z_position().unwrap());
                assert_eq!(stock.is_eof().unwrap(), input.is_eof().unwrap());
            }
        }
    }
    #[test]
    fn jpeg_input_preserves_stock_decode_at_every_truncation() {
        use zune_jpeg::zune_core::{colorspace::ColorSpace, options::DecoderOptions};
        let data = base64::engine::general_purpose::STANDARD.decode(JPEG).unwrap();
        let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
        for end in 0..=data.len() {
            let bytes = &data[..end];
            let mut stock = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), options);
            let mut fast = zune_jpeg::JpegDecoder::new_with_options(JpegInput::new(bytes), options);
            assert_eq!(stock.decode().ok(), fast.decode().ok(), "length {end}");
        }
    }
    #[test]
    fn jpeg_in_the_png_slot_decodes_to_opaque_pixels_and_damaged_data_is_refused() {
        let jpeg = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, JPEG).unwrap();
        let (width, height, rgba) = decode_image(&jpeg).unwrap();
        assert_eq!((width, height, rgba.len()), (8, 8, 8 * 8 * 4));
        assert!(rgba.as_chunks::<4>().0.iter().all(|p| p[0] > 180 && p[1] < 60 && p[2] < 70 && p[3] == 255));
        assert!(decode_image(&[0xff, 0xd8, 0xff, 0, 1, 2, 3]).is_none());
        assert!(decode_image(&jpeg[..40]).is_none());
    }
    #[test]
    fn jpeg_layout_ignores_metadata_and_rejects_oversized_outputs() {
        let original = base64::engine::general_purpose::STANDARD.decode(JPEG).unwrap();
        let mut tagged = original.clone();
        tagged.splice(2..2, *b"\xff\xe1\0\x0cExif\0\0tags");
        assert_eq!(decode_jpeg(&tagged).unwrap(), decode_jpeg(&original).unwrap());
        let sof = tagged.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
        for (w, h) in [(8193u16, 8u16), (2049, 2048), (8, 8193)] {
            tagged[sof+5..sof+7].copy_from_slice(&h.to_be_bytes());
            tagged[sof+7..sof+9].copy_from_slice(&w.to_be_bytes());
            assert!(jpeg_layout(&mut jpeg_decoder(&tagged)).is_none());
        }
    }
    #[test]
    fn every_byte_of_the_decoder_target_is_initialized_before_use() {
        let strip = 256 * 1024;
        for len in [4, 8192, strip-4, strip, strip+4, 2*strip-4, 3*strip+84, 4*1024*1024] {
            let mut target = DecodeBuffer::new(std::ptr::null(), len).unwrap();
            target.uninit().fill(MaybeUninit::new(0xa7));
            let bytes = target.zeroed();
            assert_eq!(bytes.len(), len);
            assert!(bytes.iter().all(|&v| v == 0));
        }
    }
    #[test]
    fn allocator_decode_matches_initialized_reference_and_rejects_short_png() {
        let mut rgba_png = Vec::new();
        let mut encoder = png::Encoder::new(&mut rgba_png, 17, 13);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header().unwrap().write_image_data(&[1, 22, 3, 4].repeat(17 * 13)).unwrap();
        let jpeg = base64::engine::general_purpose::STANDARD.decode(JPEG).unwrap();
        for input in [&jpeg, &rgba_png] {
            let (w, h, expected) = decode_image(input).unwrap();
            let result = decode_into_allocator(std::ptr::null(), input).unwrap();
            assert_eq!((result.width, result.height), (w, h));
            unsafe {
                assert_eq!(std::slice::from_raw_parts(result.data, result.len), expected);
                rp_graphics_free(std::ptr::null(), result.data, result.len);
            }
        }
        let truncated = &rgba_png[..rgba_png.len() - 20];
        assert!(decode_into_allocator(std::ptr::null(), truncated).is_none());
    }
    #[test]
    fn png_scanlines_match_full_frames_across_colors_and_depths() {
        for (color, channels) in [
            (png::ColorType::Grayscale, 1), (png::ColorType::GrayscaleAlpha, 2),
            (png::ColorType::Rgb, 3), (png::ColorType::Rgba, 4),
        ] {
            for (depth, bytes) in [(png::BitDepth::Eight, 1), (png::BitDepth::Sixteen, 2)] {
                let mut data = Vec::new();
                let mut encoder = png::Encoder::new(&mut data, 13, 23);
                encoder.set_color(color);
                encoder.set_depth(depth);
                let pixels: Vec<_> = (0..13 * 23 * channels * bytes).map(|i| (i * 71) as u8).collect();
                encoder.write_header().unwrap().write_image_data(&pixels).unwrap();
                let (_, _, expected) = decode_png(&data).unwrap();
                let got = decode_into_allocator(std::ptr::null(), &data).unwrap();
                unsafe {
                    assert_eq!(std::slice::from_raw_parts(got.data, got.len), expected);
                    rp_graphics_free(std::ptr::null(), got.data, got.len);
                }
                assert!(decode_into_allocator(std::ptr::null(), &data[..data.len() - 20]).is_none());
            }
        }
    }
    #[test]
    fn paeth_cutoffs_preserve_all_predictor_ties() {
        for a in 0..=255i16 {
            for b in 0..=255i16 {
                for c in 0..=255i16 {
                    let p = a + b - c;
                    let expected = [a, b, c].into_iter().min_by_key(|&v| (v - p).abs()).unwrap();
                    assert_eq!(paeth(a, b, c), expected, "left={a} above={b} corner={c}");
                }
            }
        }
    }
    #[test]
    fn rgb_window_heads_and_tails_match_scalar_for_unaligned_scanlines() {
        let data: Vec<_> = (0..4096).map(|i| (i * 17) as u8).collect();
        for i in 0..32 {
            for n in (1..=145).chain([191, 192, 193, 255, 256, 257, 511, 512, 513, 1024]) {
                let src = &data[i..i+3*n];
                let mut dst = vec![MaybeUninit::new(82); 4*n + 33];
                let start = 32-i;
                assert_eq!(expand_to_rgba(src, 0, &mut dst[start..start+4*n]), Some(true));
                // SAFETY: even the surrounding canaries were initialized.
                let got: Vec<_> = dst.into_iter().map(|b| unsafe { b.assume_init() }).collect();
                assert!(got[..start].iter().chain(&got[start+4*n..]).all(|&b| b == 82));
                for (rgb, px) in src.chunks_exact(3).zip(got[start..].chunks_exact(4)) {
                    assert_eq!(px, [rgb[0], rgb[1], rgb[2], 255]);
                }
            }
        }
    }
    #[test]
    fn vector_rows_cover_every_paeth_triple_and_wrap() {
        // The second pixel of each pair starts with (a,b,c). Adjust
        // its residual so the restored pixel equals b: the next first
        // pixel then starts with left == upper-left, hence predicts c.
        let mut previous = [0u8; 512 * 4];
        let mut residual = [0u8; 512 * 4];
        let mut expected = [0u8; 512 * 4];
        for c in 0..=255u8 {
            for block in 0..64 {
                for a in 0..=255u8 {
                    for lane in 0..4 {
                        let i = a as usize * 8 + lane;
                        let b = (block * 4 + lane) as u8;
                        previous[i] = c;
                        previous[i+4] = b;
                        residual[i] = a.wrapping_sub(c);
                        residual[i+4] = b.wrapping_sub(paeth(a.into(), b.into(), c.into()) as u8);
                        expected[i] = a;
                        expected[i+4] = b;
                    }
                }
                restore_row::<4>(&mut previous, 4, &residual).unwrap();
                assert_eq!(previous, expected, "corner {c}, above group {block}");
            }
        }
    }
    #[test]
    fn horizontal_rgb_and_rgba_carries_stop_at_scanline_ends() {
        fn check<const N: usize>() {
            for n in (0..=129).chain([255, 256, 257, 8192]) {
                for offset in 0..16 {
                    let mut source = vec![0; n * N + 16];
                    for (i, v) in source.iter_mut().enumerate() {
                        if (i / 41) % 3 != 1 { *v = (i * 77 + n * 227) as u8; }
                    }
                    let mut actual = vec![0xb7u8; n * N + 16];
                    let mut expected = actual.clone();
                    let data = &source[15 - offset..][..n * N];
                    predict_row::<N, 1>(&mut expected[offset..][..n * N], data);
                    restore_row::<N>(&mut actual[offset..][..n * N], 1, data).unwrap();
                    assert_eq!(actual, expected);
                }
            }
        }
        check::<3>();
        check::<4>();
    }
    #[test]
    fn native_paeth_matches_scalar_for_every_short_width_and_alignment() {
        fn check<const N: usize>() {
            for offset in 0..16 {
                for count in 1..=78 {
                    let mut seed = 745173u32;
                    let mut random = || {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        (seed >> 24) as u8
                    };
                    let len = count * N;
                    let mut data = vec![0; len + 16];
                    let mut row: Vec<_> = (0..len+16).map(|_| random()).collect();
                    let mut reference = row.clone();
                    for part in data.chunks_mut(23).step_by(3) {
                        part.fill_with(&mut random);
                    }
                    let source = &data[15-offset..][..len];
                    predict_row::<N, 4>(&mut reference[offset..][..len], source);
                    restore_row::<N>(&mut row[offset..][..len], 4, source).unwrap();
                    assert_eq!(row, reference);
                }
            }
        }
        check::<3>(); check::<4>();
    }
    #[test]
    fn flat_paeth_scans_match_each_possible_predecessor_break() {
        fn check<const N: usize, const GROUP: usize>() {
            let len = 4 * GROUP * N;
            for k in 0..=len {
                let mut data: Vec<u8> = (0..len).map(|n| (n * 211 + 9) as u8).collect();
                data[0] = 17;
                let mut row: Vec<_> = (0..len).map(|i| (i % N * 31 + 3) as u8).collect();
                if k < len { row[k] ^= 0x80; }
                let mut expected = row.clone();
                predict_row::<N, 4>(&mut expected, &data);
                restore_row::<N>(&mut row, 4, &data).unwrap();
                assert_eq!(row, expected);
            }
        }
        check::<3, 4>();
        check::<4, 8>();
    }
    #[test]

    fn zero_runs_end_before_each_possible_partial_paeth_tail() {
        fn check<const N: usize>() {
            for n in (1..=83).chain([255, 256, 257, 8192]) {
                let len = n * N;
                let prev: Vec<_> = (0..=len).map(|k| (k * 157 + k / 3) as u8).collect();
                let mut delta = vec![0; len];
                for remaining in 0..=len.min(16 * N) {
                    let mut row = prev.clone();
                    let mut reference = prev.clone();
                    if remaining != 0 { delta[len - remaining] = 251; }
                    predict_row::<N, 4>(&mut reference[..len], &delta);
                    restore_row::<N>(&mut row[..len], 4, &delta).unwrap();
                    assert_eq!(row, reference, "width {n}, distance {remaining}");
                    if remaining != 0 { delta[len - remaining] = 0; }
                }
            }
        }
        check::<3>();
        check::<4>();
    }
    #[test]

    fn paeth_copy_runs_restore_the_last_predecessor_before_edges() {
        fn check<const N: usize, const G: usize>() {
            for count in [1, 2, 3, 7, 24, 79] {
                for edge in 0..G*N {
                    let len = N * (G * count + G + 3);
                    let mut prev: Vec<u8> = (0..len).map(|i| (i * 231 + i / 11) as u8).collect();
                    let mut delta = vec![0; len];
                    delta[count * G * N + edge] = 199;
                    delta[len - 1] = 73;
                    let mut reference = prev.clone();
                    for i in 0..len {
                        let left = i.checked_sub(N).map_or(0, |p| reference[p]);
                        let corner = i.checked_sub(N).map_or(0, |p| prev[p]);
                        let v = paeth(left.into(), prev[i].into(), corner.into());
                        reference[i] = (v as u8).wrapping_add(delta[i]);
                    }
                    restore_row::<N>(&mut prev, 4, &delta).unwrap();
                    assert_eq!(prev, reference);
                }
            }
        }
        check::<3, 4>();
        check::<4, 8>();
    }
    #[test]
    fn png_zero_blocks_require_the_exact_prediction_state() {
        // Complete zero groups after eight pixels and before a tail.
        // Mismatch 32 is just past those groups, leaving them constant.
        for mismatch in 0..=32 {
            let mut previous = [61; 72];
            previous[32 + mismatch] = 222;
            let mut deltas = [0; 72];
            deltas[28..32].copy_from_slice(&[1, 2, 3, 4]);
            deltas[64] = 249;
            let mut expected = previous;
            for i in 0..72 {
                let a = if i >= 4 { expected[i - 4] as i32 } else { 0 };
                let b = previous[i] as i32;
                let c = if i >= 4 { previous[i - 4] as i32 } else { 0 };
                let p = a + b - c;
                let v = [a, b, c].into_iter().min_by_key(|v| (v - p).abs()).unwrap();
                expected[i] = (v as u8).wrapping_add(deltas[i]);
            }
            restore_row::<4>(&mut previous, 4, &deltas).unwrap();
            assert_eq!(previous, expected);
        }
    }
    #[test]
    fn png_sparse_filters_match_the_standard_reader_across_window_edges() {
        use png::Filter::*;
        for (color, n) in [(png::ColorType::Rgb, 3), (png::ColorType::Rgba, 4)] {
            for filter in [NoFilter, Sub, Up, Avg, Paeth, Adaptive] {
                for (w, h) in [(1, 3), (7, 9), (8, 17), (9, 17), (64, 6), (257, 279), (8192, 9)] {
                    let mut bytes = Vec::new();
                    let mut encoder = png::Encoder::new(&mut bytes, w, h);
                    encoder.set_color(color);
                    encoder.set_filter(filter);
                    let mut seed = 413u32;
                    let mut pixels = vec![0; (w * h) as usize * n];
                    let pitch = w as usize * n;
                    for i in 0..pixels.len() {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        pixels[i] = match (i / n / 20) % 4 {
                            1 if i >= pitch => pixels[i - pitch],
                            2 if i >= n => pixels[i - n],
                            3 => 173,
                            _ => (seed >> 24) as u8,
                        };
                    }
                    encoder.write_header().unwrap().write_image_data(&pixels).unwrap();
                    let (_, _, reference) = decode_png(&bytes).unwrap();
                    let mut dst = vec![MaybeUninit::new(0x75); reference.len()];
                    if n == 3 {
                        simple_png::<3>(&bytes, w, h, &mut dst).unwrap();
                    } else {
                        simple_png::<4>(&bytes, w, h, &mut dst).unwrap();
                    }
                    let got: Vec<_> = dst.into_iter().map(|v| unsafe { v.assume_init() }).collect();
                    assert_eq!(got, reference, "{color:?} {filter:?} {w}x{h}");
                }
            }
        }
    }
    #[test]
    fn zero_residual_spans_do_not_skip_any_edge_position() {
        for channels in [3usize, 4] {
            for filter in [1, 4] {
                let len = 49 * channels;
                for edge in 0..len {
                    let mut data = vec![0; len];
                    data[edge] = 145;
                    let mut row: Vec<_> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
                    let mut expected = row.clone();
                    for i in 0..len {
                        let left = i.checked_sub(channels).map_or(0, |j| expected[j]);
                        let corner = i.checked_sub(channels).map_or(0, |j| row[j]);
                        let pred = if filter == 1 { left } else {
                            paeth(left.into(), row[i].into(), corner.into()) as u8
                        };
                        expected[i] = pred.wrapping_add(data[i]);
                    }
                    if channels == 3 {
                        restore_row::<3>(&mut row, filter, &data).unwrap();
                    } else {
                        restore_row::<4>(&mut row, filter, &data).unwrap();
                    }
                    assert_eq!(row, expected);
                }
            }
        }
    }
    #[test]
    fn png_chunked_streams_and_metadata_match_limited_reader() {
        use std::io::Write;
        for mode in 0..4 {
            let mut bytes = Vec::new();
            let mut encoder = png::Encoder::new(&mut bytes, 51, 34);
            encoder.set_color(png::ColorType::Rgb);
            if mode == 1 {
                encoder.add_text_chunk("Comment".into(), "png".into()).unwrap();
            } else if mode == 2 {
                encoder.set_trns(vec![0, 5, 0, 6, 0, 7]);
            }
            let mut writer = encoder.write_header().unwrap();
            if mode == 3 {
                writer.write_chunk(png::chunk::IDAT, &[]).unwrap();
            }
            let mut pixels = [5, 6, 7].repeat(51 * 34);
            for i in (0..pixels.len()).step_by(11) {
                pixels[i] = i as u8;
            }
            let mut stream = writer.stream_writer_with_size(11).unwrap();
            stream.write_all(&pixels).unwrap();
            stream.finish().unwrap();
            writer.finish().unwrap();
            let (_, _, reference) = decode_png(&bytes).unwrap();
            let actual = decode_into_allocator(std::ptr::null(), &bytes).unwrap();
            unsafe {
                assert_eq!(std::slice::from_raw_parts(actual.data, actual.len), reference);
                rp_graphics_free(std::ptr::null(), actual.data, actual.len);
            }
            if mode == 0 {
                let mut dst = vec![MaybeUninit::new(0x75); reference.len()];
                simple_png::<3>(&bytes, 51, 34, &mut dst).unwrap();
            }
        }
    }
    #[test]
    fn png_stream_matches_reader_on_truncation_crc_and_bad_filter() {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 11, 4);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_filter(png::Filter::Paeth);
        encoder.write_header().unwrap().write_image_data(&[21, 33, 99].repeat(44)).unwrap();
        let check = |input: &[u8]| {
            let expected = decode_png(input).map(|(_, _, pixels)| pixels);
            let actual = decode_into_allocator(std::ptr::null(), input).map(|result| unsafe {
                let copy = std::slice::from_raw_parts(result.data, result.len).to_vec();
                rp_graphics_free(std::ptr::null(), result.data, result.len);
                copy
            });
            assert_eq!(actual, expected);
        };
        for i in 0..=bytes.len() {
            check(&bytes[..i]);
            if i >= 33 && i < bytes.len() {
                let mut corrupt = bytes.clone();
                corrupt[i] ^= 0x81;
                check(&corrupt);
            }
        }
        assert!(restore_row::<3>(&mut [0; 3], 5, &[0; 3]).is_none());
    }
    #[test]
    fn shared_pixels_expand_rgb_and_grayscale_without_padding() {
        let (pixels, opaque) = rgba(&[10, 20, 30, 40, 50, 60], 0, 2, 1).unwrap();
        assert!(opaque);
        assert_eq!(&*pixels, &[10, 20, 30, 255, 40, 50, 60, 255]);
        let (pixels, opaque) = rgba(&[9, 127, 8, 255], 3, 1, 2).unwrap();
        assert!(!opaque);
        assert_eq!(&*pixels, &[9, 9, 9, 127, 8, 8, 8, 255]);
        let (pixels, opaque) = rgba(&[3, 5], 4, 2, 1).unwrap();
        assert!(opaque);
        assert_eq!(&*pixels, &[3, 3, 3, 255, 5, 5, 5, 255]);
        assert!(rgba(&[1, 2], 0, 1, 1).is_none());
    }
    #[test]
    fn shared_pixels_reject_mismatched_buffers_and_cover_all_tails() {
        for (format, channels) in [(0, 3), (1, 4), (3, 2), (4, 1)] {
            for count in 1..=129 {
                let bytes: Vec<u8> = (0..count * channels + 2).map(|i| (i * 61) as u8).collect();
                let source = &bytes[1..=count * channels];
                let expected: Vec<u8> = source.chunks_exact(channels).flat_map(|p| match *p {
                    [r, g, b] => [r, g, b, 255],
                    [r, g, b, a] => [r, g, b, a],
                    [g, a] => [g, g, g, a],
                    [g] => [g, g, g, 255],
                    _ => unreachable!(),
                }).collect();
                let (got, opaque) = rgba(source, format, count as u32, 1).unwrap();
                assert_eq!(&*got, expected);
                assert_eq!(opaque, expected.chunks_exact(4).all(|p| p[3] == 255));
                assert!(rgba(&bytes[1..], format, count as u32, 1).is_none());
                assert!(rgba(&source[1..], format, count as u32, 1).is_none());
            }
        }
        assert!(rgba(&[], 1, 0, 0).is_none());
        assert!(rgba(&[], 2, 1, 1).is_none());
        assert!(rgba(&[], 1, u32::MAX, u32::MAX).is_none());
    }
    #[test]
    fn opacity_ignores_rgb_and_checks_every_alpha_including_the_tail() {
        for count in (1..=65).chain([127, 128, 129, 255, 256, 257, 1027]) {
            let mut bytes = [0, 1, 2, 255].repeat(count);
            assert!(rgba(&bytes, 1, count as u32, 1).unwrap().1);
            for i in (3..bytes.len()).step_by(4) {
                bytes[i] = 254;
                let (copy, opaque) = rgba(&bytes, 1, count as u32, 1).unwrap();
                assert!(!opaque);
                assert_eq!(&*copy, bytes.as_slice());
                bytes[i] = 255;
            }
        }
    }
    #[test]
    fn opacity_copy_handles_unaligned_source_and_destination_without_widening() {
        for src in 0..16 {
            for dst in 0..16 {
                let mut input = [0xaf; 1924 + 16];
                let mut output = [MaybeUninit::new(0x5b); 1924 + 16];
                let pixels = &mut input[src..src+1924];
                for p in pixels.chunks_exact_mut(4) { p[3] = 255; }
                for alpha in [None, Some(3), Some(127), Some(131), Some(383), Some(387), Some(511), Some(515), Some(1539), Some(1923)] {
                    if let Some(i) = alpha { pixels[i] = 1; }
                    assert_eq!(expand_to_rgba(pixels, 1, &mut output[dst..dst+1924]), Some(alpha.is_none()));
                    // Every byte was initialized, including both guard regions.
                    let bytes = output.map(|byte| unsafe { byte.assume_init() });
                    assert_eq!(&bytes[dst..dst+1924], pixels);
                    assert!(bytes[..dst].iter().chain(&bytes[dst+1924..]).all(|&v| v == 0x5b));
                    if let Some(i) = alpha { pixels[i] = 255; }
                }
            }
        }
    }
    #[test]
    fn rgba_copy_detects_every_alpha_lane_before_and_after_block_edges() {
        for n in 0..=82 {
            let mut input = [0x84, 0x00, 0x71, 255].repeat(n);
            let mut output = vec![MaybeUninit::uninit(); input.len()];
            for i in 0..=n {
                if i < n { input[4 * i + 3] = 254; }
                assert_eq!(expand_to_rgba(&input, 1, &mut output), Some(i == n));
                // SAFETY: Some guarantees that the entire slice was written.
                for (&actual, expected) in output.iter().zip(&input) {
                    assert_eq!(unsafe { actual.assume_init() }, *expected);
                }
                if i < n { input[4 * i + 3] = 255; }
            }
        }
    }
    #[test]
    fn opacity_exit_copies_the_entire_remainder_across_multiple_strips() {
        for n in [4095, 4096, 4097, 8191, 8192, 8193, 12289] {
            let mut input = Vec::new();
            for i in 0..n {
                input.extend_from_slice(&[i as u8, (i >> 8) as u8, 29, 255]);
            }
            let mut output = vec![MaybeUninit::new(0xee); input.len() + 2];
            for at in [0, 4095, 4096, 8191, 8192, n - 1, n] {
                if at < n { input[4 * at + 3] = 42; }
                output.fill(MaybeUninit::new(0xee));
                assert_eq!(expand_to_rgba(&input, 1, &mut output[1..=input.len()]), Some(at >= n));
                // SAFETY: both guards and the entire output are initialized.
                let actual: Vec<_> = output.iter().map(|b| unsafe { b.assume_init() }).collect();
                assert_eq!(&actual[1..=input.len()], &input);
                assert_eq!((actual[0], actual[input.len() + 1]), (0xee, 0xee));
                if at < n { input[4 * at + 3] = 255; }
            }
        }
    }
    #[test]
    fn rgba_import_lookahead_boundaries() {
        assert!(rgba(&[0; 8193 * 4], 1, 8193, 1).is_none());
        for n in [127, 128, 129, 255, 256, 257, 383, 384, 385, 511, 512, 513, 1023, 1024, 1025, 2047, 2048, 2049, 8191, 8192] {
            let mut bytes = [255, 0, 22, 255].repeat(n);
            for alpha in [None, Some(3), Some(4*(n/2)+3), Some(4*n-1)] {
                if let Some(i) = alpha { bytes[i] = 0; }
                let (out, opaque) = rgba(&bytes, 1, n as u32, 1).unwrap();
                assert_eq!(opaque, alpha.is_none());
                assert_eq!(&*out, &bytes);
                if let Some(i) = alpha { bytes[i] = 255; }
            }
        }
    }
    #[test]
    fn opaque_flag_tracks_rgb_jpeg_and_png_alpha_accuracy() {
        let mut terminal = Terminal::new(10, 5).unwrap();
        // RGB24 inline (f=24) -> opaque
        let rgb_payload = base64::engine::general_purpose::STANDARD.encode([255u8, 0, 0, 0, 255, 0]);
        terminal.write(format!("\x1b_Ga=T,f=24,s=2,v=1,i=1,q=2;{rgb_payload}\x1b\\").as_bytes()).unwrap();
        // JPEG via decode callback -> opaque
        terminal.write(format!("\x1b_Ga=T,f=100,i=2,c=2,r=1,q=2;{JPEG}\x1b\\").as_bytes()).unwrap();
        // Translucent RGBA (f=32) -> not opaque
        let alpha_payload = base64::engine::general_purpose::STANDARD.encode([255u8, 0, 0, 255, 0, 0, 255, 128]);
        terminal.write(format!("\x1b_Ga=T,f=32,s=2,v=1,i=3,q=2;{alpha_payload}\x1b\\").as_bytes()).unwrap();
        // Opaque RGBA PNG (f=100) and RGB PNG (f=100) -> opaque
        let mut opaque_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut opaque_png, 2, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&[10, 20, 30, 255, 40, 50, 60, 255]).unwrap();
        }
        let mut rgb_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut rgb_png, 2, 1);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&[11, 22, 33, 44, 55, 66]).unwrap();
        }
        let opq_b64 = base64::engine::general_purpose::STANDARD.encode(&opaque_png);
        let rgb_png_b64 = base64::engine::general_purpose::STANDARD.encode(&rgb_png);
        terminal.write(format!("\x1b_Ga=T,f=100,i=4,q=2;{opq_b64}\x1b\\\x1b_Ga=T,f=100,i=5,q=2;{rgb_png_b64}\x1b\\").as_bytes()).unwrap();
        // Damaged JPEG via Ghostty callback is refused cleanly alongside valid images.
        let bad_jpeg = base64::engine::general_purpose::STANDARD.encode([0xffu8, 0xd8, 0xff, 0, 1, 2]);
        terminal.write(format!("\x1b_Ga=T,f=100,i=6,q=2;{bad_jpeg}\x1b\\").as_bytes()).unwrap();
        let frame = terminal.frame().unwrap();
        let by_id = |id: u32| frame.images.iter().find(|p| p.image.id == id).unwrap().image.clone();
        assert!(by_id(1).opaque);
        assert!(by_id(2).opaque);
        assert!(!by_id(3).opaque);
        assert!(by_id(4).opaque);
        assert!(by_id(5).opaque);
        assert_eq!(&*by_id(5).rgba, &[11, 22, 33, 255, 44, 55, 66, 255]);
        assert!(frame.images.iter().all(|p| p.image.id != 6));
    }
    use base64::Engine;
    fn image(terminal: &mut Terminal, id: u32, pixels: &[u8], png: bool) {
        let payload = base64::engine::general_purpose::STANDARD.encode(pixels);
        terminal
            .write(
                format!(
                    "\x1b_Ga=T,f={},s=2,v=1,i={id},c=2,r=1;{payload}\x1b\\",
                    if png { 100 } else { 32 }
                )
                .as_bytes(),
            )
            .unwrap();
    }
    #[test]
    fn inline_rgba_placements_share_pixels_and_survive_snapshots() {
        let mut terminal = Terminal::new(10, 5).unwrap();
        terminal.resize(10, 5, 8, 16).unwrap();
        let pixels = [255, 0, 0, 255, 0, 255, 0, 128];
        image(&mut terminal, 7, &pixels, false);
        let first = terminal.frame().unwrap();
        assert_eq!(first.images.len(), 1);
        assert_eq!(&*first.images[0].image.rgba, &pixels);
        assert_eq!((first.image_cell_width, first.image_cell_height), (8, 16));
        assert_eq!(first.images[0].col, 0);
        assert_eq!(first.images[0].row, 0);
        terminal.write(b"text").unwrap();
        let next = terminal.frame().unwrap();
        assert!(Arc::ptr_eq(&first.images[0].image, &next.images[0].image));
        assert!(Arc::ptr_eq(&first.images, &next.images));
        terminal.write(b"\x1b[?1000h\x1b[?5h").unwrap();
        let modes = terminal.frame().unwrap();
        assert_eq!(&*modes.images[0].image.rgba, &pixels);
        let snapshot = terminal.encode().unwrap();
        let (mut restored, _) = Terminal::decode(&snapshot).unwrap();
        let replay = restored.frame().unwrap();
        assert_eq!(replay.images.len(), 1);
        assert_eq!(&*replay.images[0].image.rgba, &pixels);
        terminal.write(b"\x1b_Ga=d,d=I,i=7\x1b\\").unwrap();
        assert!(terminal.frame().unwrap().images.is_empty());
    }
    #[test]
    fn chunked_replacement_keeps_the_visible_image_until_complete() {
        let mut terminal = Terminal::new(10, 5).unwrap();
        let original = [255, 0, 0, 255, 0, 255, 0, 255];
        let replacement = [0, 0, 255, 255, 255, 255, 0, 255];
        image(&mut terminal, 7, &original, false);
        let before = terminal.frame().unwrap();
        let payload = base64::engine::general_purpose::STANDARD.encode(replacement);
        let (first, last) = payload.split_at(4);
        terminal
            .write(format!("\x1b_Ga=T,f=32,s=2,v=1,i=7,c=2,r=1,m=1;{first}\x1b\\").as_bytes())
            .unwrap();
        let pending = terminal.frame().unwrap();
        assert!(!pending.images.is_empty());
        assert_eq!(&*pending.images[0].image.rgba, &original);
        assert!(Arc::ptr_eq(&before.images[0].image, &pending.images[0].image));
        terminal
            .write(format!("\x1b_Gm=0;{last}\x1b\\").as_bytes())
            .unwrap();
        let complete = terminal.frame().unwrap();
        assert!(!complete.images.is_empty());
        assert_eq!(&*complete.images[0].image.rgba, &replacement);
        assert!(!Arc::ptr_eq(&before.images[0].image, &complete.images[0].image));
    }
    #[test]
    fn png_decoder_and_chunked_transmission_preserve_alpha() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[255, 0, 0, 255, 0, 0, 255, 64])
                .unwrap();
        }
        assert_eq!(
            decode_png(&bytes).unwrap().2,
            [255, 0, 0, 255, 0, 0, 255, 64]
        );
        let mut terminal = Terminal::new(10, 5).unwrap();
        let payload = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let (a, b) = payload.split_at(16);
        for byte in
            format!("\x1b_Ga=T,f=100,i=11,m=1,c=2,r=1;{a}\x1b\\\x1b_Gm=0;{b}\x1b\\").as_bytes()
        {
            terminal.write(&[*byte]).unwrap();
        }
        let frame = terminal.frame().unwrap();
        assert_eq!(frame.images.len(), 1);
        assert_eq!(
            &*frame.images[0].image.rgba,
            &[255, 0, 0, 255, 0, 0, 255, 64]
        );
        assert!(decode_png(b"not a png").is_none());
    }
    #[test]
    fn placeholders_follow_text_and_animations_use_library_deadlines() {
        let mut terminal = Terminal::new(10, 5).unwrap();
        terminal
            .write(b"\x1b_Ga=T,U=1,f=32,i=3,s=1,v=1,c=2,r=1,q=2;AP8A/w==\x1b\\")
            .unwrap();
        terminal
            .write(
                "\r\n\x1b[38;5;3m\u{10eeee}\u{0305}\u{0305}\u{10eeee}\u{0305}\u{030d}\x1b[39m"
                    .as_bytes(),
            )
            .unwrap();
        let frame = terminal.frame_at(0).unwrap();
        assert!(!frame.images.is_empty());
        assert!(frame.images.iter().all(|p| p.layer == 1 && p.row == 1));
        terminal.write(b"\x1b[2J\x1b[H").unwrap();
        assert!(terminal.frame_at(0).unwrap().images.is_empty());
        terminal.write(b"\x1b_Ga=T,f=32,i=2,s=1,v=1,q=2;/wAA/w==\x1b\\\x1b_Ga=f,f=32,i=2,s=1,v=1,z=40,q=2;AAD//w==\x1b\\\x1b_Ga=a,i=2,r=1,z=30,q=2\x1b\\\x1b_Ga=a,i=2,s=3,q=2\x1b\\").unwrap();
        let red = terminal.frame_at(0).unwrap();
        assert_eq!(red.next_image_delay_ms, Some(30));
        assert_eq!(&*red.images[0].image.rgba, &[255, 0, 0, 255]);
        let blue = terminal.frame_at(30).unwrap();
        assert_eq!(blue.next_image_delay_ms, Some(40));
        assert_eq!(&*blue.images[0].image.rgba, &[0, 0, 255, 255]);
        assert_ne!(
            red.images[0].image.generation,
            blue.images[0].image.generation
        );
        terminal.write(b"\x1b_Ga=a,i=2,s=1,q=2\x1b\\").unwrap();
        assert_eq!(terminal.frame_at(70).unwrap().next_image_delay_ms, None);
    }
    #[test]
    fn image_identity_and_geometry_survive_screen_switches_resizes_and_scrollback() {
        let mut terminal = Terminal::new(10, 5).unwrap();
        image(&mut terminal, 7, &[255; 8], false);
        let first = terminal.frame().unwrap();
        terminal.resize(10, 5, 16, 32).unwrap();
        let resized = terminal.frame().unwrap();
        assert_eq!(resized.image_cell_width, 16);
        assert_eq!(resized.image_cell_height, 32);
        assert!(Arc::ptr_eq(
            &first.images[0].image,
            &resized.images[0].image
        ));
        terminal.write(b"\x1b[?1049h").unwrap();
        image(&mut terminal, 7, &[0; 8], false);
        let alternate = terminal.frame().unwrap();
        assert_eq!(&*alternate.images[0].image.rgba, &[0; 8]);
        terminal.write(b"\x1b[?1049l").unwrap();
        assert_eq!(&*terminal.frame().unwrap().images[0].image.rgba, &[255; 8]);
        terminal.write(b"\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n").unwrap();
        assert!(terminal.frame().unwrap().images.is_empty());
        terminal.scroll_viewport(-100);
        assert!(!terminal.frame().unwrap().images.is_empty());
        terminal.scroll_to_bottom();
        assert!(terminal.frame().unwrap().images.is_empty());
    }
    #[test]
    fn overscan_keeps_partial_placements_and_drops_invisible_pixels() {
        let mut t = Terminal::new(10, 4).unwrap();
        t.write(b"\x1b_Ga=T,C=1,f=24,s=1,v=1,i=5,c=1,r=2,q=2;/wAA\x1b\\").unwrap();
        let first = t.frame().unwrap();
        let pixels = Arc::downgrade(&first.images[0].image);
        t.write(b"\r\n\r\n\r\n\r\n").unwrap();
        let partial = t.frame().unwrap();
        assert_eq!(partial.images[0].row, -1);
        assert!(Arc::ptr_eq(&partial.images[0].image, &first.images[0].image));
        drop((first, partial));
        t.write(b"\r\n").unwrap();
        assert!(t.frame().unwrap().images.is_empty());
        assert!(pixels.upgrade().is_none());
        t.scroll_viewport(-1);
        let shown = t.frame().unwrap();
        assert_eq!(&*shown.images[0].image.rgba, &[255, 0, 0, 255]);
    }
    #[test]
    fn deleting_and_replacing_the_same_id_changes_its_generation() {
        let mut terminal = Terminal::new(10, 5).unwrap();
        image(&mut terminal, 1, &[255; 8], false);
        let first = terminal.frame().unwrap();
        terminal.write(b"\x1b_Ga=d,d=I,i=1\x1b\\").unwrap();
        image(&mut terminal, 1, &[0; 8], false);
        let second = terminal.frame().unwrap();
        assert_ne!(
            first.images[0].image.generation,
            second.images[0].image.generation
        );
        assert_eq!(&*second.images[0].image.rgba, &[0; 8]);
    }
}

pub(crate) fn tick_images(
    terminal: *mut c_void, clock: impl FnOnce() -> u64,
) -> Result<(u64, Option<u64>)> {
    // A zero generation guarantees an empty active store, unlike an empty
    // visible placement list. Check again after every VT or screen change.
    let mut generation = 0;
    super::ghostty::check(unsafe { rp_storage_generation(terminal, &mut generation) }, "image generation")?;
    if generation == 0 {
        return Ok((0, None));
    }
    let now = clock();
    let mut next = 0;
    let mut playing = 0;
    super::ghostty::check(
        unsafe { rp_animation_tick(terminal, now, &mut next, &mut playing, &mut generation) },
        "image animation tick",
    )?;
    Ok((generation, (playing != 0).then(|| next.saturating_sub(now).max(16))))
}
