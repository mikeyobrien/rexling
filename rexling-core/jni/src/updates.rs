//! Local JNI format, not Rex wire protocol. One decoder per native handle.
use crate::engine::Shared;
use rex_core::ghostty::{Cell, CellLine, Frame, LinkSpan};
use rex_core::graphics::Image;
#[cfg(test)]
use rex_core::ghostty::CellGrid;
use std::{collections::VecDeque, sync::{Arc, Condvar, Mutex}};

#[derive(Default)]
pub struct Updates {
    state: Mutex<(u64, bool)>,
    ready: Condvar,
}
impl Updates {
    pub fn publish(&self, revision: u64) {
        if let Ok(mut state) = self.state.lock() {
            state.0 = revision;
            self.ready.notify_all();
        }
    }
    pub fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.1 = true;
            self.ready.notify_all();
        }
    }
    pub fn wait(&self, after: u64, ms: u64) -> i64 {
        let Ok(state) = self.state.lock() else {
            return -1;
        };
        let Ok((state, _)) =
            self.ready
                .wait_timeout_while(state, std::time::Duration::from_millis(ms), |s| {
                    !s.1 && s.0 <= after
                })
        else {
            return -1;
        };
        if state.1 { -1 } else { state.0 as i64 }
    }
}
#[derive(Default)]
pub struct WireBase {
    revision: u64,
    metadata: String,
    activity: Arc<serde_json::Value>,
    key: String,
    frame: Option<Arc<Frame>>,
    pane_frames: VecDeque<(String, Arc<Frame>)>,
    blanks: BlankRecords,
    placements: PlacementRecords,
}
// While dst has room the packet lives entirely in its prefix. On
// overflow, move that prefix to the vector and retire the slice once.
// A reusable vector starts in this second state.
struct Sink<'a> {
    dst: &'a mut [u8],
    len: usize,
    overflow: &'a mut Vec<u8>,
}
impl<'a> Sink<'a> {
    fn vector(out: &'a mut Vec<u8>) -> Self {
        Self { dst: &mut [], len: 0, overflow: out }
    }
    #[inline]
    fn push(&mut self, byte: u8) {
        self.extend_from_slice(&[byte]);
    }
    // Keep constant-size headers visible to the compiler, without inlining
    // the fallback allocation path into every cell and placement field.
    #[inline]
    fn extend_from_slice(&mut self, bytes: &[u8]) {
        if let Some(dst) = self.direct_space(bytes.len()) {
            dst.copy_from_slice(bytes);
        } else {
            self.append_to_vec(bytes);
        }
    }
    #[inline]
    fn direct_space(&mut self, size: usize) -> Option<&mut [u8]> {
        let end = self.len.checked_add(size)?;
        let space = self.dst.get_mut(self.len..end)?;
        self.len = end;
        Some(space)
    }
    fn pixels(&mut self, rgba: &[u8]) {
        let Some(dst) = self.direct_space(rgba.len()) else {
            return self.append_to_vec(rgba);
        };
        // The variable-length metadata and 25-byte image header leave
        // the pixel destination unaligned. Align complete cache lines on
        // the write side without introducing any padding on the wire.
        let head = dst.as_ptr().align_offset(64).min(dst.len());
        let (front, dst) = dst.split_at_mut(head);
        let (first, rgba) = rgba.split_at(head);
        front.copy_from_slice(first);
        let (src, last) = rgba.as_chunks::<128>();
        let (blocks, tail) = dst.as_chunks_mut::<128>();
        for (out, input) in blocks.iter_mut().zip(src) {
            *out = *input;
        }
        tail.copy_from_slice(last);
    }
    #[inline(never)]
    fn append_to_vec(&mut self, bytes: &[u8]) {
        if !self.dst.is_empty() {
            self.spill(bytes.len());
        }
        self.overflow.extend_from_slice(bytes);
    }
    #[inline(never)]
    fn spill(&mut self, additional: usize) {
        // The main frame may still be followed by the preview count.
        // Leave two bytes of slack so that field can't double a large Vec.
        self.overflow.reserve(self.len + additional + 2);
        self.overflow.extend_from_slice(&self.dst[..self.len]);
        self.dst = &mut [];
        self.len = 0;
    }
    // Called only for a known number of forthcoming bytes. If the
    // picture won't fit, don't copy it into the direct buffer first.
    fn reserve(&mut self, additional: usize) {
        if additional > self.dst.len() - self.len {
            self.spill(additional);
        }
    }
}
pub enum DirectEncode {
    Empty,
    Written(usize),
    Overflow(Vec<u8>),
}
fn u16le(out: &mut Sink<'_>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn u32le(out: &mut Sink<'_>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn u64le(out: &mut Sink<'_>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn text(out: &mut Sink<'_>, v: &str) {
    u32le(out, v.len() as u32);
    out.extend_from_slice(v.as_bytes());
}
fn rgb(v: [u8; 3]) -> u32 {
    0xff000000 | ((v[0] as u32) << 16) | ((v[1] as u32) << 8) | v[2] as u32
}
/// Cells compare without `y`, so a row that only moved still matches.
fn same_row(a: &[Cell], b: &[Cell]) -> bool {
    // Compare the two RGB triples and small flags together without
    // reading struct padding or depending on Cell's in-memory layout.
    let appearance = |c: &Cell| {
        let [r, g, b] = c.foreground;
        let [br, bg, bb] = c.background;
        [r, g, b, br, bg, bb, c.width, c.underline_style]
    };
    std::ptr::eq(a, b) || a.len() == b.len() && a.iter().zip(b).all(|(a, b)| {
        a.x == b.x
            && [a.attributes, a.underline_color] == [b.attributes, b.underline_color]
            && appearance(a) == appearance(b)
            // Borrowed ASCII and blanks normally point at the same text.
            && (std::ptr::eq(&*a.text, &*b.text) || a.text == b.text)
            && a.hyperlink == b.hyperlink
    })
}
fn same_line(a: &CellLine, b: &CellLine) -> bool {
    if std::ptr::eq(a, b) {
        return true;
    }
    if let Some(equal) = a.same_compact_text(b) {
        return equal;
    }
    same_mixed_line(a, b)
}
#[inline(never)]
fn same_mixed_line(a: &CellLine, b: &CellLine) -> bool {
    if a.ascii().map(|p| p.columns) == b.ascii().map(|p| p.columns)
        && a.link_spans().is_empty() == b.link_spans().is_empty()
    {
        let ((ls, l, n), (rs, r, m)) = (a.stored_suffix(), b.stored_suffix());
        if n == m && ls.is_empty() == rs.is_empty() {
            return a.ascii() == b.ascii() && a.link_spans() == b.link_spans()
                && ls == rs && same_row(l, r);
        }
    }
    let ((left, n), (right, m)) = (a.compact(), b.compact());
    if n == m {
        return same_row(left, right);
    }
    // Different run boundaries can still describe identical cells.
    let common = left.len().min(right.len());
    left.len() + usize::from(n) == right.len() + usize::from(m)
        && same_row(&left[..common], &right[..common])
        && same_row(&a[common..], &b[common..])
}
/// RXT5 moves the old rows first. Keep the mismatches found when verifying
/// the proposed shift, so accepted scrolls compare the overlap only once.
fn row_delta(frame: &Frame, previous: Option<&Frame>) -> (i16, Vec<usize>) {
    let next = &frame.cells;
    let Some(previous) = previous else { return (0, (0..next.len()).collect()) };
    let old = &previous.cells;
    let distance = frame.scroll_offset.abs_diff(previous.scroll_offset);
    let mut changed = Vec::new();
    if distance > 0 && distance < next.len() as u64 && distance <= i16::MAX as u64 {
        let shift = if frame.scroll_offset > previous.scroll_offset {
            distance as i16
        } else {
            -(distance as i16)
        };
        let overlap = next.len() - distance as usize;
        let max_changes = next.len() - overlap.div_ceil(2);
        for (y, row) in next.rows().enumerate() {
            let from = y.wrapping_add_signed(isize::from(shift));
            if old.get(from).is_none_or(|base| !same_line(base, row)) {
                changed.push(y);
                if changed.len() > max_changes {
                    break; // A majority match is impossible, even if the rest agree.
                }
            }
        }
        if changed.len() <= max_changes {
            return (shift, changed);
        }
        changed.clear();
    }
    for (y, row) in next.unshared_rows(old) {
        if old.get(y).is_none_or(|base| !same_line(base, row)) {
            changed.push(y);
        }
    }
    (0, changed)
}
// A record template, never a claim that a column is still blank. The
// caller supplies a newly resolved run and the entire fixed appearance.
// One small template per receiver can serve any range of those columns.
#[derive(Default)]
struct BlankRecords(Vec<[u8; 19]>);
impl BlankRecords {
    fn write(&mut self, out: &mut Sink<'_>, start: u16, count: u16, header: &[u8; 20]) {
        let begin = usize::from(start);
        let end = begin + usize::from(count);
        if count < 24 || end > 256 {
            return encode_blanks(out, start, count, header);
        }
        if self.0.len() < end || self.0[0][2..15] != header[2..15] {
            self.populate(end, header);
        }
        out.extend_from_slice(self.0[begin..end].as_flattened());
    }
    #[inline(never)]
    fn populate(&mut self, end: usize, header: &[u8; 20]) {
        let mut record = [0; 19];
        record[2..15].copy_from_slice(&header[2..15]);
        self.0.clear();
        self.0.reserve_exact(end);
        self.0.extend((0..end).map(|x| {
            record[..2].copy_from_slice(&(x as u16).to_le_bytes());
            record
        }));
    }
}
fn encode_blanks(out: &mut Sink<'_>, start: u16, count: u16, header: &[u8; 20]) {
    let mut record = [0; 19];
    record[2..15].copy_from_slice(&header[2..15]);
    if let Some(dst) = out.direct_space(usize::from(count) * record.len()) {
        // Two stores per column. Byte 3 (the low attribute byte)
        // agrees in both stores, and neither touches the next record.
        let fixed = u32::from_le_bytes([0, 0, record[2], record[3]]);
        for (i, cell) in dst.as_chunks_mut::<19>().0.iter_mut().enumerate() {
            let first = fixed | u32::from(start + i as u16);
            cell[..4].copy_from_slice(&first.to_le_bytes());
            cell[3..].copy_from_slice(&record[3..]);
        }
    } else {
        for dx in 0..count {
            record[..2].copy_from_slice(&(start + dx).to_le_bytes());
            out.extend_from_slice(&record);
        }
    }
}
#[inline]
fn pack_ascii(dst: &mut [u8; 20], x: u16, c: &rex_core::ghostty::AsciiCell) {
    dst[..2].copy_from_slice(&x.to_le_bytes());
    dst[2] = 1;
    dst[3..7].copy_from_slice(&c.attributes.to_le_bytes());
    let [r, g, b] = c.foreground;
    let [br, bg, bb] = c.background;
    dst[7..15].copy_from_slice(&[b, g, r, 255, bb, bg, br, 255]);
    dst[15..].copy_from_slice(&[u8::from(c.byte != 0), 0, 0, 0, c.byte]);
}
#[inline(always)]
fn ascii_record(ascii: &rex_core::ghostty::AsciiLine) -> [u8; 20] {
    let mut record = [0; 20];
    record[2] = 1;
    record[3..7].copy_from_slice(&ascii.attributes.to_le_bytes());
    record[7..11].copy_from_slice(&rgb(ascii.foreground).to_le_bytes());
    record[11..15].copy_from_slice(&rgb(ascii.background).to_le_bytes());
    record[15] = 1;
    record
}
#[inline(always)]
fn pack_prefix(dst: &mut [u8], ascii: &rex_core::ghostty::AsciiLine, record: &[u8; 20]) {
    for (x, (cell, &ch)) in dst.as_chunks_mut::<20>().0.iter_mut().zip(&ascii.text).enumerate() {
        cell[..2].copy_from_slice(&(x as u16).to_le_bytes());
        cell[2..18].copy_from_slice(&record[2..18]);
        cell[18..].copy_from_slice(&[0, ch]);
    }
}
// For a complete reservation only: the caller will overwrite the
// three bytes immediately after the prefix. Start with x=0, width=1,
// then emit attributes through length as one invariant 16-byte store
// and the glyph plus next x and width as one four-byte store.
#[inline(always)]
fn pack_followed(dst: &mut [u8], text: &[u8], record: &[u8; 20]) {
    let span = &mut dst[..3 + text.len() * 20];
    span[..3].copy_from_slice(&record[..3]);
    let mut next = (1u32 << 24) | (1 << 8);
    for (slot, &ch) in span[3..].as_chunks_mut::<20>().0.iter_mut().zip(text) {
        slot[..16].copy_from_slice(&record[3..19]);
        slot[16..].copy_from_slice(&(next | u32::from(ch)).to_le_bytes());
        next += 1 << 8;
    }
}
// A history side often contains multiple records with distinct ASCII
// prefixes followed by identical styled columns. Keep only a reference
// to the first such suffix and the range we just encoded for it, never
// bytes from another packet. No storage survives this call.
#[inline(never)]
fn side_rows(out: &mut Sink<'_>, rows: &[rex_core::ghostty::CellRow], blanks: &mut BlankRecords) {
    use rex_core::ghostty::AsciiCell;
    struct Example<'a> {
        columns: u16,
        suffix: &'a [AsciiCell],
        extra: u16,
        offset: usize,
        size: usize,
    }
    let mut example: Option<Example<'_>> = None;
    for row in rows {
        let (chars, rich, extra) = row.stored_suffix();
        if !out.dst.is_empty() && !chars.is_empty() && rich.is_empty() && row.link_spans().is_empty()
            && let Some(lead) = row.ascii()
            && usize::from(lead.columns) == lead.text.len()
        {
            let split = out.len;
            let head = 2 + lead.text.len() * 20;
            if let Some(e) = &example
                && e.columns == lead.columns && extra == e.extra && chars == e.suffix
                && e.size <= out.dst.len() - split
            {
                // All column counts, internal blanks, trailing padding
                // and the two empty range tables agree. Re-emit only
                // the current prefix; its colors and flags can change.
                let (old, rest) = out.dst.split_at_mut(split);
                let dst = &mut rest[..e.size];
                dst[..2].copy_from_slice(&old[e.offset..e.offset + 2]);
                pack_followed(&mut dst[2..], &lead.text, &ascii_record(lead));
                dst[head..].copy_from_slice(&old[e.offset+head..e.offset+e.size]);
                out.len += e.size;
                continue;
            }
            encode_row(out, row, blanks);
            if !out.dst.is_empty() {
                example = Some(Example {
                    columns: lead.columns, suffix: chars, extra, offset: split, size: out.len - split,
                });
            }
        } else {
            encode_row(out, row, blanks);
        }
    }
}
fn encode_row(out: &mut Sink<'_>, line: &CellLine, blanks: &mut BlankRecords) {
    let (chars, suffix, extra) = line.stored_suffix();
    let tail = chars.len() as u16 + suffix.len() as u16 + extra;
    let start = line.ascii().map_or(0, |a| a.columns);
    u16le(out, start + tail);
    if let Some(ascii) = line.ascii() {
        let mut record = ascii_record(ascii);
        if let Some(dst) = out.direct_space(ascii.text.len() * record.len()) {
            pack_prefix(dst, ascii, &record);
        } else {
            for (x, &ch) in ascii.text.iter().enumerate() {
                record[..2].copy_from_slice(&(x as u16).to_le_bytes());
                record[19] = ch;
                out.extend_from_slice(&record);
            }
        }
        let end = ascii.text.len() as u16;
        blanks.write(out, end, ascii.columns - end, &record);
    }
    if !chars.is_empty() {
        // The representative of a compressed blank run is itself
        // blank. Send it with the run, leaving the printable suffix
        // eligible for a single direct reservation.
        let (body, tail) = if extra == 0 { (chars, None) } else {
            let (blank, rest) = chars.split_last().unwrap();
            (rest, Some(blank))
        };
        let mut record = [0; 20];
        if body.iter().all(|c| c.byte != 0)
            && let Some(dst) = out.direct_space(body.len() * 20)
        {
            for (i, (dst, c)) in dst.as_chunks_mut::<20>().0.iter_mut().zip(body).enumerate() {
                pack_ascii(dst, start + i as u16, c);
            }
        } else {
            for (i, c) in body.iter().enumerate() {
                pack_ascii(&mut record, start + i as u16, c);
                if c.byte == 0 {
                    out.extend_from_slice(&record[..19]);
                } else {
                    out.extend_from_slice(&record);
                }
            }
        }
        if let Some(blank) = tail {
            let x = start + body.len() as u16;
            pack_ascii(&mut record, x, blank);
            blanks.write(out, x, extra + 1, &record);
        }
        u16le(out, line.link_spans().len() as u16);
        for span in line.link_spans() {
            u16le(out, span.start);
            u16le(out, span.end);
            text(out, &span.uri);
        }
        u16le(out, 0);
    } else if suffix.is_empty() {
        u32le(out, 0);
    } else {
        encode_cell_body(out, suffix, extra, line.link_spans());
    }
}
#[cfg(test)]
fn encode_cells(out: &mut Sink<'_>, row: &[Cell], extra: u16) {
    u16le(out, row.len() as u16 + extra);
    encode_cell_body(out, row, extra, &[]);
}
#[inline(never)]
fn encode_cell_body(out: &mut Sink<'_>, row: &[Cell], extra: u16, spans: &[LinkSpan]) {
    let mut links: Vec<(u16, u16, &str)> = Vec::new();
    let mut underlines: Vec<(u16, u16, u8, u32)> = Vec::new();
    for cell in row {
        // RXT9 has a 19-byte fixed prefix. Write blank and ASCII cells in
        // one bounds-checked operation, with no padding in the wire format.
        let bytes = cell.text.as_bytes();
        let mut record = [0; 20];
        record[..2].copy_from_slice(&cell.x.to_le_bytes());
        record[2] = cell.width;
        record[3..7].copy_from_slice(&cell.attributes.to_le_bytes());
        record[7..11].copy_from_slice(&rgb(cell.foreground).to_le_bytes());
        record[11..15].copy_from_slice(&rgb(cell.background).to_le_bytes());
        record[15..19].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        match bytes {
            [] => out.extend_from_slice(&record[..19]),
            &[byte] => {
                record[19] = byte;
                out.extend_from_slice(&record);
            }
            _ => {
                out.extend_from_slice(&record[..19]);
                out.extend_from_slice(bytes);
            }
        }

        // Gather both sparse range tables while the cell is hot. Spacer
        // cells never start or extend ranges.
        if cell.width == 0 {
            continue;
        }
        if let Some(uri) = cell.hyperlink.as_deref() {
            let end = cell.x + u16::from(cell.width);
            if let Some(last) = links.last_mut().filter(|last| last.1 == cell.x && last.2 == uri) {
                last.1 = end;
            } else {
                links.push((cell.x, end, uri));
            }
        }
        // Plain single underlines use attribute bit 6.
        if cell.underline_style >= 2 || (cell.underline_style == 1 && cell.underline_color != 0) {
            let end = cell.x + u16::from(cell.width);
            if let Some(last) = underlines.last_mut().filter(|last| {
                last.1 == cell.x && last.2 == cell.underline_style && last.3 == cell.underline_color
            }) {
                last.1 = end;
            } else {
                underlines.push((cell.x, end, cell.underline_style, cell.underline_color));
            }
        }
    }
    if extra != 0 {
        let blank = row.last().unwrap();
        let mut record = [0; 20];
        record[2] = blank.width;
        record[3..7].copy_from_slice(&blank.attributes.to_le_bytes());
        record[7..11].copy_from_slice(&rgb(blank.foreground).to_le_bytes());
        record[11..15].copy_from_slice(&rgb(blank.background).to_le_bytes());
        encode_blanks(out, blank.x + 1, extra, &record);
    }
    debug_assert!(spans.is_empty() || links.is_empty());
    u16le(out, (spans.len() + links.len()) as u16);
    for span in spans {
        u16le(out, span.start);
        u16le(out, span.end);
        text(out, &span.uri);
    }
    for (start, end, uri) in links {
        u16le(out, start);
        u16le(out, end);
        text(out, uri);
    }
    u16le(out, underlines.len() as u16);
    for (start, end, style, color) in underlines {
        u16le(out, start);
        u16le(out, end);
        out.push(style);
        u32le(out, color);
    }
}
/// Image keys determine packet order, but only shared pixel ownership proves
/// that the receiver already has an asset (different panes may reuse keys).
fn changed_images<'a>(
    frame: &'a Frame,
    previous: Option<&Frame>,
) -> std::collections::BTreeMap<(u32, u64), &'a Arc<Image>> {
    use std::collections::{BTreeMap, btree_map::Entry};
    let old = previous.map_or(&[][..], |f| f.images.as_ref());
    let mut changed = BTreeMap::new();
    for p in frame.images.iter() {
        changed.insert((p.image.id, p.image.generation), &p.image);
    }
    for p in old {
        if changed.is_empty() {
            break;
        }
        if let Entry::Occupied(entry) = changed.entry((p.image.id, p.image.generation))
            && Arc::ptr_eq(entry.get(), &p.image)
        {
            entry.remove();
        }
    }
    changed
}

#[cfg(test)]
fn encode_frame(out: &mut Sink<'_>, frame: &Frame, previous: Option<&Frame>) {
    encode_frame_with_blanks(out, frame, previous, &mut BlankRecords::default());
}
#[inline(always)]
fn frame_header(frame: &Frame, kind: u8) -> [u8; 47] {
    // RXT9 fixed fields preceding the shift and changed row count.
    let mut header = [0; 47];
    header[0] = kind;
    header[1..3].copy_from_slice(&frame.columns.to_le_bytes());
    header[3..5].copy_from_slice(&frame.rows.to_le_bytes());
    let (x, y) = frame.cursor.map_or((-1, -1), |(x,y)| (i32::from(x), i32::from(y)));
    header[5..9].copy_from_slice(&x.to_le_bytes());
    header[9..13].copy_from_slice(&y.to_le_bytes());
    header[13..17].copy_from_slice(&rgb(frame.foreground).to_le_bytes());
    header[17..21].copy_from_slice(&rgb(frame.background).to_le_bytes());
    header[21..29].copy_from_slice(&frame.scroll_total.to_le_bytes());
    header[29..37].copy_from_slice(&frame.scroll_offset.to_le_bytes());
    header[37..45].copy_from_slice(&frame.scroll_visible.to_le_bytes());
    header[45] = frame.input_flags;
    header[46] = frame.cursor_style | (u8::from(frame.cursor_blinking) << 2);
    header
}
fn encode_frame_with_blanks(
    out: &mut Sink<'_>, frame: &Frame, previous: Option<&Frame>, blanks: &mut BlankRecords,
) {
    let header = frame_header(frame, if previous.is_some() { 2 } else { 3 });
    out.extend_from_slice(&header);
    if let Some(old) = previous
        && frame.scroll_offset == old.scroll_offset
        && let Some((y, row, base)) = frame.cells.single_edit_since(&old.cells)
    {
        // Ordinary typing: no shift, no change list allocation.
        if same_line(row, base) {
            u32le(out, 0);
        } else {
            u32le(out, 1 << 16); // i16 shift = 0, u16 count = 1
            u16le(out, y as u16);
            encode_row(out, row, blanks);
        }
    } else {
        let (shift, changed) = row_delta(frame, previous);
        out.extend_from_slice(&shift.to_le_bytes());
        u16le(out, changed.len() as u16);
        for y in changed {
            u16le(out, y as u16);
            encode_row(out, &frame.cells[y], blanks);
        }
    }
    // RXT5: 255 retains an unchanged overscan side on a delta. Ordinary typing
    // must not resend the same history rows on every frame.
    let shared_layers = previous.is_some_and(|old| Arc::ptr_eq(&old.layers, &frame.layers));
    if shared_layers {
        u16le(out, 0xffff);
    } else {
        for (side,old) in [(&frame.above,previous.map(|f|&f.above)),(&frame.below,previous.map(|f|&f.below))] {
            if old==Some(side) {out.push(255);} else {
                out.push(side.len() as u8);
                side_rows(out, side, blanks);
            }
        }
    }
    u32le(out, frame.image_cell_width);
    u32le(out, frame.image_cell_height);
    if frame.images.is_empty() {
        u32le(out, 0); // No assets and no placements.
    } else {
        if shared_layers || previous.is_some_and(|old| Arc::ptr_eq(&frame.images, &old.images)) {
            u16le(out, 0); // Typing over static pictures still sends geometry.
        } else {
            encode_changed_assets(out, frame, previous);
        }
        encode_placements(out, frame);
    }
    // RXT7: input/IME anchoring is independent of whether the cursor is drawn.
    let (x,y)=frame.cursor_position.map_or((-1,-1),|(x,y)|(i32::from(x),i32::from(y)));
    out.extend_from_slice(&x.to_le_bytes());out.extend_from_slice(&y.to_le_bytes());
}
#[inline(never)]
fn encode_changed_assets(out: &mut Sink<'_>, frame: &Frame, previous: Option<&Frame>) {
    let changed = changed_images(frame, previous);
    // Exact remainder of this frame: asset and placement counts,
    // payloads, geometry, and the two final cursor coordinates.
    let assets = changed.values().map(|image| image.rgba.len() + 25).sum::<usize>();
    out.reserve(assets + frame.images.len() * 57 + 4 + 8);
    u16le(out, changed.len() as u16);
    for image in changed.into_values() {
        let mut header = [0; 25];
        header[..4].copy_from_slice(&image.id.to_le_bytes());
        header[4..12].copy_from_slice(&image.generation.to_le_bytes());
        header[12..16].copy_from_slice(&image.width.to_le_bytes());
        header[16..20].copy_from_slice(&image.height.to_le_bytes());
        header[20] = u8::from(image.opaque);
        header[21..].copy_from_slice(&(image.rgba.len() as u32).to_le_bytes());
        out.extend_from_slice(&header);
        out.pixels(&image.rgba);
    }
}
#[inline(always)]
fn pack_placement(p: &rex_core::graphics::Placement, record: &mut [u8; 57]) {
    record[..4].copy_from_slice(&p.image.id.to_le_bytes());
    record[4..12].copy_from_slice(&p.image.generation.to_le_bytes());
    record[12] = p.layer as u8;
    let geometry = [
        p.z as u32, p.col as u32, p.row as u32, p.ox, p.oy,
        p.width, p.height, p.sx, p.sy, p.sw, p.sh,
    ];
    for (dst, word) in record[13..].chunks_exact_mut(4).zip(geometry) {
        dst.copy_from_slice(&word.to_le_bytes());
    }
}
fn encode_placements(out: &mut Sink<'_>, frame: &Frame) {
    u16le(out, frame.images.len() as u16);
    // RXT9 sends geometry even when the receiver has all the pixels.
    // The entire list has a known length and does not require padding.
    if let Some(dst) = out.direct_space(57 * frame.images.len()) {
        for (p, record) in frame.images.iter().zip(dst.as_chunks_mut::<57>().0) {
            pack_placement(p, record);
        }
    } else {
        let mut record = [0; 57];
        for p in frame.images.iter() {
            pack_placement(p, &mut record);
            out.extend_from_slice(&record);
        }
    }
}
pub fn encode(state: &mut Shared, after: u64) -> Vec<u8> {
    encode_reusing(state, after, Vec::new())
}
struct Changes {
    key: bool,
    activity: bool,
    metadata: bool,
}
impl Changes {
    #[inline]
    fn since_delivery(state: &Shared) -> Self {
        use rex_core::ghostty::same_text_bytes;
        let base = &state.wire;
        Self {
            key: !same_text_bytes(base.key.as_bytes(), state.key.as_bytes()),
            activity: !Arc::ptr_eq(&base.activity, &state.activity),
            metadata: !same_text_bytes(base.metadata.as_bytes(), state.json.as_bytes()),
        }
    }
}
// Key only the immutable layer allocation. Keeping a Weak prevents
// address reuse while allowing every actual image and pixel to drop.
// Live dimensions, IME anchor, metadata and assets are never cached.
#[derive(Default)]
struct PlacementRecords {
    owner: std::sync::Weak<rex_core::ghostty::FrameLayers>,
    bytes: Vec<[u8; 57]>,
}
impl PlacementRecords {
    #[inline]
    fn write(&mut self, dst: &mut [u8], frame: &Frame) {
        if dst.is_empty() { return; }
        if !std::ptr::eq(self.owner.as_ptr(), Arc::as_ptr(&frame.layers)) {
            self.build(dst, frame);
            return;
        }
        dst.copy_from_slice(self.bytes.as_flattened());
    }
    #[inline(never)]
    fn build(&mut self, dst: &mut [u8], frame: &Frame) {
        let records = dst.as_chunks_mut::<57>().0;
        for (p, r) in frame.images.iter().zip(records.iter_mut()) {
            pack_placement(p, r);
        }
        // Bound the receiver's additional storage even for arbitrary
        // tiled desktops, falling back to normal packing above it.
        self.owner = std::sync::Weak::new();
        self.bytes.clear();
        if records.len() <= 128 {
            self.bytes.reserve_exact(records.len());
            self.bytes.extend_from_slice(records);
            self.owner = Arc::downgrade(&frame.layers);
        }
    }
}
// A stationary, plain cursor edit has a fixed envelope, one row,
// unchanged history and no new assets. Reserve the *whole* packet
// before writing anything. All other packets use the ordinary sink.
fn plain_delta(
    out: &mut Sink<'_>, envelope: &[u8; 16], old: &Frame, frame: &Frame, blanks: &BlankRecords,
    records: &mut PlacementRecords,
) -> Option<()> {
    if frame.scroll_offset != old.scroll_offset || !Arc::ptr_eq(&frame.layers, &old.layers) {
        return None;
    }
    let (y, line, base) = frame.cells.single_edit_since(&old.cells)?;
    let ascii = line.ascii()?;
    let prior = base.ascii()?;
    // Both descriptions must cover the entire row. A change to the
    // spelling, colors or attributes then proves a row must be sent.
    let plain = |row: &CellLine| {
        let (simple, cells, _) = row.stored_suffix();
        simple.is_empty() && cells.is_empty()
    };
    if ascii.columns != prior.columns || !plain(line) || !plain(base) || ascii == prior {
        return None;
    }
    let record = ascii_record(ascii);
    let len = ascii.text.len();
    let padding = if len == usize::from(ascii.columns) {
        &[][..]
    } else {
        let blank = blanks.0.get(len..usize::from(ascii.columns))?;
        if blank[0][2..15] != record[2..15] { return None; }
        blank.as_flattened()
    };
    let placements = frame.images.len() * 57;
    // 16 byte envelope, 47 byte frame header, shift, count, y, columns;
    // body; two empty span tables, sides, geometry, assets, placements;
    // placement bodies; IME anchor and the empty pane list.
    let dst = out.direct_space(71 + len * 20 + padding.len() + 18 + placements + 10)?;
    let (head, rest) = dst.split_at_mut(71);
    head[..16].copy_from_slice(envelope);
    head[16..63].copy_from_slice(&frame_header(frame, 2));
    head[63..67].copy_from_slice(&[0, 0, 1, 0]);
    head[67..69].copy_from_slice(&(y as u16).to_le_bytes());
    head[69..].copy_from_slice(&ascii.columns.to_le_bytes());
    pack_followed(rest, &ascii.text, &record);
    let (pad, rest) = rest[len * 20..].split_at_mut(padding.len());
    pad.copy_from_slice(padding);
    let (meta, rest) = rest.split_at_mut(18);
    meta[..6].copy_from_slice(&[0, 0, 0, 0, 255, 255]);
    meta[6..10].copy_from_slice(&frame.image_cell_width.to_le_bytes());
    meta[10..14].copy_from_slice(&frame.image_cell_height.to_le_bytes());
    meta[14..16].fill(0);
    meta[16..18].copy_from_slice(&(frame.images.len() as u16).to_le_bytes());
    let (images, end) = rest.split_at_mut(placements);
    records.write(images, frame);
    let (x,y) = frame.cursor_position.map_or((-1,-1), |(x,y)| (i32::from(x), i32::from(y)));
    end[..4].copy_from_slice(&x.to_le_bytes());
    end[4..8].copy_from_slice(&y.to_le_bytes());
    end[8..].fill(0);
    Some(())
}
fn encode_into_sink(state: &mut Shared, after: u64, out: &mut Sink<'_>) {
    if after >= state.revision {
        return;
    }
    let changes = Changes::since_delivery(state);
    let base = &mut state.wire;
    // A delivered main-only delta needs no pane traversal, metadata
    // serialization, or resets. Prove identity against this receiver,
    // not against the last captured frame or a revision increment.
    if after == base.revision && state.pending_previews.is_empty()
        && let (Some(old), Some(frame)) = (&base.frame, &state.frame)
        && !Arc::ptr_eq(old, frame)
        && (old.columns, old.rows) == (frame.columns, frame.rows)
        && !changes.key && !changes.activity && !changes.metadata
    {
        let mut header = [0; 16];
        header[..4].copy_from_slice(b"RXT9");
        header[4..12].copy_from_slice(&state.revision.to_le_bytes());
        if plain_delta(out, &header, old, frame, &base.blanks, &mut base.placements).is_none() {
            out.extend_from_slice(&header);
            encode_frame_with_blanks(out, frame, Some(old), &mut base.blanks);
            u16le(out, 0);
        }
        base.revision = state.revision;
        base.frame = Some(frame.clone());
        return;
    }
    encode_general(state, after, out, changes);
}
#[inline(never)]
fn encode_general(state: &mut Shared, after: u64, out: &mut Sink<'_>, changes: Changes) {
    let base = &mut state.wire;
    let Changes { key: key_changed, activity: activity_changed, metadata: metadata_changed } = changes;
    let reset = after != base.revision || key_changed;
    out.extend_from_slice(b"RXT9");
    u64le(out, state.revision);
    let previews = std::mem::take(&mut state.pending_previews).into_iter().take(32);
    if reset || metadata_changed || activity_changed {
        let mut metadata: serde_json::Value =
            serde_json::from_str(&state.json).expect("internal metadata JSON");
        if reset || activity_changed {
            metadata["activity"] = state.activity.as_ref().clone();
        }
        text(out, &metadata.to_string());
    } else {
        text(out, "");
    }
    match &state.frame {
        None => out.push(1),
        Some(frame)
            if !reset
                && base
                    .frame
                    .as_ref()
                    .is_some_and(|old| Arc::ptr_eq(old, frame)) =>
        {
            out.push(0)
        }
        Some(frame) => {
            let previous = base
                .frame
                .as_ref()
                .filter(|old| !reset && old.columns == frame.columns && old.rows == frame.rows);
            encode_frame_with_blanks(out, frame, previous.map(Arc::as_ref), &mut base.blanks);
        }
    }
    u16le(out, previews.len() as u16);
    // Retain the last transmitted frame for each pane. JNI can coalesce any number of
    // native updates, so deltas must use the receiver's frame, not the last rendered one.
    let base = &mut state.wire;
    let pane_frames = &mut base.pane_frames;
    if after != base.revision {
        pane_frames.clear();
    }
    for (id, frame) in previews {
        text(out, &id);
        let previous = pane_frames.iter().position(|(key, _)| *key == id)
            .and_then(|index| pane_frames.remove(index)).map(|(_, frame)| frame);
        let previous = previous.as_deref().filter(|old| old.columns == frame.columns && old.rows == frame.rows);
        encode_frame_with_blanks(out, &frame, previous, &mut base.blanks);
        pane_frames.push_back((id, frame));
        if pane_frames.len() > 16 {
            pane_frames.pop_front();
        }
    }
    // On most interactions only the frame and revision change. Keep the
    // delivered metadata and activity instead of copying them every time.
    base.revision = state.revision;
    if metadata_changed {
        base.metadata.clone_from(&state.json);
    }
    if key_changed {
        base.key.clone_from(&state.key);
    }
    if activity_changed {
        base.activity = state.activity.clone();
    }
    base.frame = state.frame.clone();
}
/// Encode into a caller-owned slice without allocating unless it overflows.
pub fn encode_into_slice(state: &mut Shared, after: u64, dst: &mut [u8]) -> DirectEncode {
    if after >= state.revision {
        return DirectEncode::Empty;
    }
    let mut overflow = Vec::new();
    let mut sink = Sink { dst, len: 0, overflow: &mut overflow };
    encode_into_sink(state, after, &mut sink);
    if sink.overflow.is_empty() {
        DirectEncode::Written(sink.len)
    } else {
        DirectEncode::Overflow(overflow)
    }
}
/// Encode into a buffer the caller keeps between updates. Streamed video carries megabytes of
/// pixels per update, and a fresh buffer each time is mostly page faults.
pub fn encode_reusing(state: &mut Shared, after: u64, mut out: Vec<u8>) -> Vec<u8> {
    out.clear();
    let mut sink = Sink::vector(&mut out);
    encode_into_sink(state, after, &mut sink);
    out
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notification_wakes_for_updates_and_shutdown() {
        let updates = Arc::new(Updates::default());
        let writer = updates.clone();
        let thread = std::thread::spawn(move || {
            writer.publish(4);
        });
        assert_eq!(updates.wait(0, 1000), 4);
        thread.join().unwrap();
        assert_eq!(updates.wait(4, 1), 4);
        updates.close();
        assert_eq!(updates.wait(4, 1), -1);
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use std::collections::BTreeMap;
    fn frame() -> Frame {
        Frame {
            columns: 100,
            rows: 50,
            cursor: Some((0, 0)),
            cursor_position: Some((0,0)),
            cursor_style: 1,
            cursor_blinking: false,
            foreground: [255; 3],
            background: [0; 3],
            cells: CellGrid::from((0..50)
                .map(|y| {
                    Arc::new((0..100).map(move |x| Cell {
                        x,
                        y,
                        text: "x".into(),
                        foreground: [255; 3],
                        background: [0; 3],
                        attributes: 0,
                        width: 1,
                        hyperlink: None,
                        underline_style: 0,
                        underline_color: 0,
                    }).collect())
                })
                .collect::<Vec<_>>()),
            scroll_total: 50,
            scroll_offset: 0,
            scroll_visible: 50,
            input_flags: 0,
            next_image_delay_ms: None,
            image_cell_width: 8,
            image_cell_height: 16,
            layers: Arc::default(),
        }
    }
    #[test]
    fn compact_comparison_matches_independent_expansion_across_row_shapes() {
        let mut t = rex_core::ghostty::Terminal::new(40, 5).unwrap();
        let mut saved = Vec::new();
        for line in ["", "a", "a ", "aa", "aa", "aa\x1b[32mxx", "aa\x1b[32mx\x1b[0mx",
                     "aa\x1b]8;;u\x07xx\x1b]8;;\x07", "aa\x1b]8;;v\x07xx\x1b]8;;\x07",
                     "aa\x1b[3Cz", "aa界", "aa\x1b[4:3mxx", "a\u{301}a", "aa\x1b[7mx"] {
            t.write(format!("\r\x1b[0m\x1b[2K{line}").as_bytes()).unwrap();
            saved.push(t.frame().unwrap().cells[0].clone());
        }
        for a in &saved {
            for b in &saved {
                assert_eq!(same_line(a, b), same_row(a, b));
            }
        }
    }
    #[test]
    fn blank_record_ranges_match_uncached_writes_across_appearance_changes() {
        let mut blanks = BlankRecords::default();
        let mut header = [0x91; 20];
        for field in 0..20 {
            header[field] ^= 0x42;
            for (start, count) in [(0, 32), (5, 25), (25, 0), (3, 23), (1, 24), (4, 252), (4, 253), (9, 47)] {
                let mut expected = Vec::new();
                encode_blanks(&mut Sink::vector(&mut expected), start, count, &header);
                for cap in [0, 17, expected.len().saturating_sub(1), expected.len(), expected.len()+2] {
                    let mut buf = vec![0x81; cap + 2];
                    let mut spill = Vec::new();
                    let mut out = Sink { dst: &mut buf[1..=cap], len: 0, overflow: &mut spill };
                    blanks.write(&mut out, start, count, &header);
                    let Sink { dst, len, overflow } = out;
                    assert_eq!(if overflow.is_empty() { &dst[..len] } else { &*overflow }, &expected);
                    assert_eq!((buf[0], buf[cap+1]), (0x81, 0x81));
                }
                assert!(blanks.0.len() <= 256);
            }
        }
    }
    #[test]
    fn reused_blank_ranges_follow_layout_modes_and_compact_style_switches() {
        let mut t = rex_core::ghostty::Terminal::new(64, 3).unwrap();
        let mut blanks = BlankRecords::default();
        for columns in [64, 63, 128, 24, 256, 257, 80] {
            t.resize(columns, 3, 8, 16).unwrap();
            for input in ["\x1b[0m\x1b[H\x1b[2J", "a", "\x1b[?5h", "\x1b[?5l",
                          "\x1b[31mZ\x1b[0m", "\x1b]8;;uri\x07link\x1b]8;;\x07",
                          "\x1b[3Cz", "\r\x1b[2K", "\x1b[?1049h", "\x1b[?1049l"] {
                t.write(input.as_bytes()).unwrap();
                let f = t.frame().unwrap();
                for row in f.cells.rows() {
                    let mut expected = Vec::new();
                    encode_cells(&mut Sink::vector(&mut expected), row, 0);
                    for cap in [0, expected.len() - 1, expected.len(), expected.len()+1] {
                        let mut buf = vec![0x81; cap+2];
                        let mut spill = Vec::new();
                        let mut out = Sink { dst: &mut buf[1..=cap], len: 0, overflow: &mut spill };
                        encode_row(&mut out, row, &mut blanks);
                        let Sink { dst, len, overflow } = out;
                        assert_eq!(if overflow.is_empty() { &dst[..len] } else { &*overflow }, &expected);
                        assert_eq!((buf[0], buf[cap+1]), (0x81, 0x81));
                    }
                }
            }
        }
    }
    #[test]
    fn compressed_blanks_match_explicit_columns_and_overflow_bytes() {
        let mut t = rex_core::ghostty::Terminal::new(32, 5).unwrap();
        t.write(b"a\x1b[4m!\x1b[0m\x1b[3;31Hz\x1b[4;1Habc aaa  \x1b[5;1H0123456789abcdef0123456789abcdef").unwrap();
        t.write(b"\x1b[2;1Habc \x1b[4:3m!\x1b[0m\x1b]8;;https://link\x1b\\def\x1b]8;;\x1b\\").unwrap();
        t.write("\x1b[3;1H\x1b]8;;link\x1b\\a界\x1b[32mZ\x1b[0m\x1b]8;;other\x1b\\!\x1b]8;;\x1b\\".as_bytes()).unwrap();
        let f = t.frame().unwrap();
        for row in f.cells.rows() {
            let full = row.iter().cloned().collect::<CellLine>();
            assert!(same_line(row, &full));
            let mut expected = Vec::new();
            encode_row(&mut Sink::vector(&mut expected), &full, &mut BlankRecords::default());
            for cap in 0..=expected.len() {
                let mut buf = vec![0; cap];
                let mut out = Sink { dst: &mut buf, len: 0, overflow: &mut Vec::new() };
                encode_row(&mut out, row, &mut BlankRecords::default());
                let Sink { dst, len, overflow } = out;
                assert_eq!(if overflow.is_empty() { &dst[..len] } else { &*overflow }, &expected);
            }
        }
    }
    #[test]
    fn compact_printable_body_and_last_blank_match_expanded_cells() {
        let mut term = rex_core::ghostty::Terminal::new(96, 4).unwrap();
        let mut blanks = BlankRecords::default();
        for count in [0, 1, 2, 23, 24, 25, 69, 70, 71, 72, 91, 92, 93] {
            for lead in ["", "a", "\x1b[1C"] {
                term.write(format!("\r\x1b[2K\x1b[38;2;33;104;229;48;2;121;65;10mS\x1b[0m{lead}\x1b]8;;url\x07{}\x1b]8;;\x07", "x".repeat(count)).as_bytes()).unwrap();
                let f = term.frame().unwrap();
                let row = &f.cells[0];
                let mut expected = Vec::new();
                encode_cells(&mut Sink::vector(&mut expected), row, 0);
                for cap in [0, 19, 22, 20*count+21, 20*count+22, expected.len()-1, expected.len(), expected.len()+4] {
                    let mut buf = vec![0x88; cap+2];
                    let mut spill = Vec::new();
                    let mut out = Sink { dst: &mut buf[1..=cap], len: 0, overflow: &mut spill };
                    encode_row(&mut out, row, &mut blanks);
                    let Sink { dst, len, overflow } = out;
                    assert_eq!(if overflow.is_empty() { &dst[..len] } else { &*overflow }, &expected);
                    assert_eq!((buf[0], buf[cap+1]), (0x88, 0x88));
                }
            }
        }
    }
    #[test]
    fn adjacent_history_suffixes_reuse_only_the_current_packet_and_full_matching_paint() {
        let mut t = rex_core::ghostty::Terminal::new(47, 13).unwrap();
        for (i, text) in [
            "aa\x1b[31mX", "ab\x1b[31mX", "ac\x1b[31mX", "ad\x1b[32mX",
            "ba\x1b[32mY", "bb\x1b[32mY\x1b[0m\x1b[3C!", "bc\x1b[32mY\x1b[0m\x1b[3C!",
            "bd\x1b[32mY\x1b[0m\x1b]8;;u\x07L\x1b]8;;\x07",
            "be\x1b[32mY\x1b[0m\x1b]8;;v\x07L\x1b]8;;\x07",
            "w\x1b[32mΩ", "x\x1b[32mΩ", "abc", "abcd",
        ].iter().enumerate() {
            t.write(format!("\x1b[0m\x1b[{};1H{text}", i + 1).as_bytes()).unwrap();
        }
        let f = t.frame().unwrap();
        let rows = f.cells.rows().cloned().collect::<Vec<_>>();
        let mut expected = b"before".to_vec();
        let mut boundaries = Vec::new();
        for row in &rows {
            encode_cells(&mut Sink::vector(&mut expected), row, 0);
            boundaries.push(expected.len());
        }
        let mut blanks = BlankRecords::default();
        for cap in boundaries.into_iter().flat_map(|n| [0, n-1, n, n+1]) {
            let mut guarded = vec![0x5b; cap+2];
            let mut overflow = Vec::new();
            let mut out = Sink { dst: &mut guarded[1..=cap], len: 0, overflow: &mut overflow };
            out.extend_from_slice(b"before");
            side_rows(&mut out, &rows, &mut blanks);
            let Sink { dst, len, overflow } = out;
            assert_eq!(if overflow.is_empty() { &dst[..len] } else { &*overflow }, &expected);
            assert_eq!((guarded[0], guarded[cap+1]), (0x5b,0x5b));
        }
    }
    #[test]
    fn simple_suffixes_match_expanded_wire_and_compare_without_y() {
        let mut t = rex_core::ghostty::Terminal::new(27, 5).unwrap();
        for (i, data) in ["", "abc", "abc", "xyz", "abc"].iter().enumerate() {
            let url = if i == 4 { "other" } else { "url" };
            t.write(format!("\x1b[{};1H{data}\x1b[31;4m!!\x1b[0m \x1b]8;;{url}\x07link\x1b]8;;\x07\x1b[3Cz",i+1).as_bytes()).unwrap();
        }
        let f = t.frame().unwrap();
        for row in f.cells.rows() {
            assert!(!row.stored_suffix().0.is_empty());
            let mut expanded = Vec::new();
            encode_cells(&mut Sink::vector(&mut expanded), row, 0);
            for cap in 0..=expanded.len() {
                let mut dst = vec![0; cap];
                let mut out = Sink { dst: &mut dst, len: 0, overflow: &mut Vec::new() };
                encode_row(&mut out, row, &mut BlankRecords::default());
                let Sink { dst, len, overflow } = out;
                assert_eq!(if overflow.is_empty() { &dst[..len] } else { &*overflow }, &expanded);
            }
        }
        assert!(same_line(&f.cells[1], &f.cells[2]));
        assert!(!same_line(&f.cells[1], &f.cells[3]));
        assert!(!same_line(&f.cells[1], &f.cells[4]));
    }
    #[test]
    fn long_direct_spans_match_full_records_at_unaligned_offsets() {
        let mut term = rex_core::ghostty::Terminal::new(513, 3).unwrap();
        term.write(&[b'K'; 256]).unwrap();
        term.write(b"\r\n\x1b[1;32mZ\x1b[0m").unwrap();
        let frame = term.frame().unwrap();
        for line in frame.cells.rows() {
            let mut expected = Vec::new();
            encode_cells(&mut Sink::vector(&mut expected), line, 0);
            for offset in 0..16 {
                let mut buf = vec![0xab; offset + expected.len() + 1];
                let dst = &mut buf[offset..offset + expected.len()];
                let mut out = Sink { dst, len: 0, overflow: &mut Vec::new() };
                encode_row(&mut out, line, &mut BlankRecords::default());
                let Sink { dst, len, overflow } = out;
                assert!(overflow.is_empty());
                assert_eq!(&dst[..len], &expected);
                assert!(buf[..offset].iter().all(|&b| b == 0xab));
                assert_eq!(buf.last(), Some(&0xab));
            }
        }
    }
    #[test]
    fn pixel_records_keep_alignment_gaps_and_tails_out_of_the_wire() {
        for offset in 0..64 {
            for n in [0usize, 4, 60, 64, 128, 188, 256, 504, 4096] {
                let bytes: Vec<_> = (0..n).map(|i| i as u8).collect();
                for size in [n.saturating_sub(1), n, n + 1] {
                    let mut buf = vec![0xcd; offset + size + 1];
                    let mut sink = Sink {
                        dst: &mut buf[offset..offset + size], len: 0, overflow: &mut Vec::new(),
                    };
                    sink.pixels(&bytes);
                    let Sink { dst, len, overflow } = sink;
                    assert_eq!(if overflow.is_empty() { &dst[..len] } else { &*overflow }, &bytes);
                    assert!(buf[..offset].iter().all(|&v| v == 0xcd));
                    assert!(buf[offset + len..].iter().all(|&v| v == 0xcd));
                }
            }
        }
    }
    #[test]
    fn preflight_spills_only_if_the_remaining_frame_will_not_fit() {
        let pixels = vec![0x66; 8192];
        let expected = [b"header".as_slice(), &pixels, b"anchor"].concat();
        for cap in [0, 1, 6, 8198, expected.len()-1, expected.len(), expected.len()+1] {
            let mut buf = vec![0xab; cap];
            let mut overflow = Vec::new();
            let mut out = Sink { dst: &mut buf, len: 0, overflow: &mut overflow };
            out.extend_from_slice(b"header");
            out.reserve(pixels.len() + 6);
            out.pixels(&pixels);
            out.extend_from_slice(b"anchor");
            if cap < expected.len() {
                assert_eq!(overflow, expected);
                assert!(buf.iter().skip(6).all(|&b| b == 0xab));
            } else {
                assert!(overflow.is_empty());
                assert_eq!(&buf[..expected.len()], expected);
            }
        }
    }
    #[test]
    fn spill_retires_the_direct_buffer_even_if_later_fields_fit() {
        let mut buf = [0x55; 16];
        let mut overflow = Vec::new();
        let mut out = Sink { dst: &mut buf, len: 0, overflow: &mut overflow };
        out.extend_from_slice(b"first");
        assert!(out.direct_space(usize::MAX).is_none());
        out.pixels(b"ABCDEFGHIJKLMNOP");
        out.extend_from_slice(b"");
        out.push(7);
        u16le(&mut out, 0x0302);
        assert_eq!(overflow, b"firstABCDEFGHIJKLMNOP\x07\x02\x03");
        assert_eq!(&buf[..5], b"first");
        assert_eq!(&buf[5..], &[0x55; 11]);
    }
    #[test]
    fn direct_row_matches_vector_at_every_overflow_boundary() {
        let mut f = frame();
        let cells = &mut Arc::make_mut(&mut f.cells[0])[..5];
        cells[0].text = "".into();
        cells[1].text = "中".into();
        cells[2].text = "e\u{301}".into();
        cells[3].hyperlink = Some("https://e.test/".into());
        cells[4].underline_style = 3;
        let mut expected = Vec::new();
        encode_cells(&mut Sink::vector(&mut expected), cells, 0);
        for capacity in 0..=expected.len() + 1 {
            let mut dst = vec![0xcc; capacity + 2];
            let mut sink = Sink { dst: &mut dst[1..=capacity], len: 0, overflow: &mut Vec::new() };
            encode_cells(&mut sink, cells, 0);
            let Sink { dst: written, len, overflow } = sink;
            if capacity < expected.len() {
                assert_eq!(*overflow, expected);
            } else {
                assert!(overflow.is_empty());
                assert_eq!(&written[..len], expected.as_slice());
            }
            assert_eq!(dst[0], 0xcc);
            assert_eq!(dst[capacity + 1], 0xcc);
        }
    }
    #[test]
    fn placement_records_expire_without_holding_pixels_or_trusting_equal_ids() {
        let mut term = rex_core::ghostty::Terminal::new(32, 4).unwrap();
        term.write(b"\x1b_Ga=T,f=24,s=1,v=1,C=1,i=1;/wAA\x1b\\").unwrap();
        let mut cache = PlacementRecords::default();
        let mut f = term.frame().unwrap();
        let weak = Arc::downgrade(&f.images[0].image);
        let p = f.images[0].clone();
        drop(term);
        for n in [1, 2, 2, 0, 1, 128, 129, 127, 1] {
            let images: Vec<_> = (0..n).map(|i| {
                let mut item = p.clone();
                item.z = n - i;
                item.col = i * 19 - n;
                item
            }).collect();
            Arc::make_mut(&mut f.layers).images = images.into();
            let mut bytes = Vec::new();
            encode_placements(&mut Sink::vector(&mut bytes), &f);
            for _ in 0..2 {
                let mut dst = vec![0xaf; 57 * n as usize];
                cache.write(&mut dst, &f);
                assert_eq!(&dst[..], &bytes[2..]);
                assert!(cache.bytes.len() <= 128);
            }
        }
        drop(p);
        drop(f);
        assert!(cache.owner.upgrade().is_none());
        assert!(weak.upgrade().is_none());
    }
    #[test]
    fn direct_plain_edits_decline_cancelled_and_mixed_old_or_current_rows() {
        let mut term = rex_core::ghostty::Terminal::new(48, 3).unwrap();
        let mut frames = Vec::new();
        for text in ["echo", "echo", "ech\x1b[31mo\x1b[0m", "echo", "echo"] {
            term.write(format!("\r\x1b[2K{text}").as_bytes()).unwrap();
            frames.push(term.frame().unwrap());
        }
        let mut blanks = BlankRecords::default();
        encode_row(&mut Sink::vector(&mut Vec::new()), &frames[0].cells[0], &mut blanks);
        for before in &frames {
            for after in &frames {
                let mut buf = [0xa5; 1200];
                let mut out = Sink { dst: &mut buf, len: 0, overflow: &mut Vec::new() };
                assert!(plain_delta(&mut out, &[0; 16], before, after, &blanks, &mut PlacementRecords::default()).is_none());
                assert_eq!(out.len, 0);
                assert_eq!(buf, [0xa5; 1200]);
            }
        }
    }
    #[test]
    fn packed_glyph_followers_never_touch_more_than_the_reserved_three_bytes() {
        let mut record = [0; 20];
        record[2] = 1;
        record[3..15].copy_from_slice(b"fd984xkq1kqm");
        record[15] = 1;
        for n in (0..=260).chain([511, 512, 513, u16::MAX as usize]) {
            let a = rex_core::ghostty::AsciiLine {
                text: (0..n).map(|x| ((x * 127 + 11) % 95 + 32) as u8).collect(),
                columns: n as u16,
                ..Default::default()
            };
            let mut expected = vec![0; 20*n];
            pack_prefix(&mut expected, &a, &record);
            for offset in 0..16 {
                let end = offset + 20*n;
                let mut buf = vec![0xab; end+9];
                pack_followed(&mut buf[offset..end+3], &a.text, &record);
                assert_eq!(buf[offset..end], expected);
                assert!(buf[..offset].iter().chain(&buf[end+3..]).all(|&b| b==0xab));
            }
        }
    }
    #[test]
    fn exact_plain_packet_matches_general_at_every_spill_and_image_boundary() {
        let mut term = rex_core::ghostty::Terminal::new(64, 4).unwrap();
        let mut records = PlacementRecords::default();
        let mut envelope = [0; 16];
        envelope[..4].copy_from_slice(b"RXT9");
        envelope[4..12].copy_from_slice(&302u64.to_le_bytes());
        for count in 0..=2 {
            if count != 0 {
                term.write(format!("\x1b_Ga=T,f=24,s=1,v=1,C=1,i={count};/wAA\x1b\\").as_bytes()).unwrap();
            }
            term.write(b"\x1b[H\x1b[2Kabc").unwrap();
            let old = term.frame().unwrap();
            for n in [1, 24, 40, 63, 64] {
                term.write(format!("\x1b[?25l\r\x1b[2K{}", "z".repeat(n)).as_bytes()).unwrap();
                let mut f = term.frame().unwrap();
                f.image_cell_width += 7;
                f.image_cell_height += 11;
                if n % 2 == 0 { f.cursor_position = None; }
                let mut blanks = BlankRecords::default();
                encode_row(&mut Sink::vector(&mut Vec::new()), &old.cells[0], &mut blanks);
                let mut expected = envelope.to_vec();
                encode_frame(&mut Sink::vector(&mut expected), &f, Some(&old));
                expected.extend_from_slice(&[0; 2]);
                for cap in 0..=expected.len()+1 {
                    let mut bytes = vec![0x95; cap+2];
                    let mut sink = Sink { dst: &mut bytes[1..=cap], len: 0, overflow: &mut Vec::new() };
                    let ok = plain_delta(&mut sink, &envelope, &old, &f, &blanks, &mut records).is_some();
                    assert_eq!(ok, cap >= expected.len(), "width {n} images {count} cap {cap}");
                    if ok {
                        assert_eq!(&sink.dst[..sink.len], &expected);
                    } else {
                        assert_eq!(sink.len, 0);
                        assert!(sink.dst.iter().all(|&v| v == 0x95));
                    }
                    assert_eq!((bytes[0], bytes[cap+1]), (0x95,0x95));
                }
            }
        }
    }
    #[test]
    fn main_only_delivery_matches_general_encoding_through_coalescing_and_resets() {
        let mut t = rex_core::ghostty::Terminal::new(33, 5).unwrap();
        let mut state = Shared {
            revision: 0, frame: None, key: "one".into(), json: "{}".into(),
            wire: WireBase::default(), activity: Arc::default(), pending_previews: Default::default(),
        };
        let mut reference = Shared {
            revision: 0, frame: None, key: String::new(), json: String::new(),
            wire: WireBase::default(), activity: Arc::default(), pending_previews: Default::default(),
        };
        for i in 0..32 {
            let after = if i == 23 { 1 } else { state.revision };
            state.revision += 3;
            if i == 7 { t.resize(40, 7, 10, 20).unwrap(); }
            if i == 11 { state.json = r#"{"hello":1}"#.into(); }
            if (12..=16).contains(&i) { state.key = ["pane", "paNe", "pan", "pAn", "p"][i-12].into(); }
            if i == 17 { state.activity = Arc::new(serde_json::json!([2])); }
            if i == 19 { state.pending_previews.insert("p".into(), state.frame.clone().unwrap()); }
            t.write(format!("\r\nrow {i}").as_bytes()).unwrap();
            match i {
                24 => state.frame = None,
                25 | 29 => {},
                _ => state.frame = Some(Arc::new(t.frame().unwrap())),
            }
            reference.revision = state.revision;
            reference.frame = state.frame.clone();
            reference.key.clone_from(&state.key);
            reference.json.clone_from(&state.json);
            reference.activity = state.activity.clone();
            reference.pending_previews = state.pending_previews.clone();
            let mut expected = Vec::new();
            let changes = Changes {
                key: reference.wire.key != reference.key,
                activity: !Arc::ptr_eq(&reference.wire.activity, &reference.activity),
                metadata: reference.wire.metadata != reference.json,
            };
            encode_general(&mut reference, after, &mut Sink::vector(&mut expected), changes);
            let cap = [0, 1, 15, 16, expected.len()-1, expected.len(), expected.len()+1][i%7];
            let mut buf = vec![0x8a; cap];
            match encode_into_slice(&mut state, after, &mut buf) {
                DirectEncode::Written(n) => assert_eq!(&buf[..n], &expected),
                DirectEncode::Overflow(data) => assert_eq!(data, expected),
                DirectEncode::Empty => panic!("missed an update"),
            }
            assert_eq!(state.wire.revision, reference.wire.revision);
            assert_eq!(state.wire.pane_frames.len(), reference.wire.pane_frames.len());
            assert!(state.pending_previews.is_empty());
        }
    }
    #[test]
    fn single_row_updates_match_an_independent_base_after_coalescing() {
        let mut t = rex_core::ghostty::Terminal::new(30, 12).unwrap();
        t.write(b"keep\x1b[9;1Hfirst").unwrap();
        let mut frames = vec![t.frame().unwrap()];
        for edit in [b"\rnext ".as_slice(), b"\rfirst", b"\rfirst", b"\r\x1b[1mfirst",
                     b"\x1b[2;1Hother", b"\x1b[9;1H\x1b[0mfirst"] {
            t.write(edit).unwrap();
            frames.push(t.frame().unwrap());
        }
        assert!(frames[2].cells.single_edit_since(&frames[0].cells).is_some());
        for old in &frames {
            for new in &frames {
                let mut bytes = Vec::new();
                encode_frame(&mut Sink::vector(&mut bytes), new, Some(old));
                for cap in (0..=54).chain([bytes.len()-1, bytes.len()]) {
                    let mut buf = vec![0; cap];
                    let mut out = Sink { dst: &mut buf, len: 0, overflow: &mut Vec::new() };
                    encode_frame(&mut out, new, Some(old));
                    let Sink { dst, len, overflow } = out;
                    assert_eq!(if overflow.is_empty() { &dst[..len] } else { &*overflow }, &bytes);
                }
                let (shift, changed) = row_delta(new, Some(old));
                let mut expected = 0usize;
                for (a, b) in new.cells.rows().zip(old.cells.rows()) {
                    expected += usize::from(!same_row(a, b));
                }
                assert_eq!(shift, 0);
                assert_eq!(changed.len(), expected);
                assert_eq!(u16::from_le_bytes(bytes[49..51].try_into().unwrap()) as usize, expected);
                if expected != 0 {
                    assert_eq!(u16::from_le_bytes(bytes[51..53].try_into().unwrap()) as usize, changed[0]);
                }
            }
        }
    }
    #[test]
    fn cursor_only_changes_encode_without_repeating_rows() {
        let old=frame();let mut next=frame();next.cursor_style=0;next.cursor_blinking=true;
        let mut bytes=Vec::new();encode_frame(&mut Sink::vector(&mut bytes),&next,Some(&old));
        // Geometry 4, cursor 8, colors 8, scroll 24, input 1, cursor flags 1.
        assert_eq!(bytes[46],4);
        assert_eq!(u16::from_le_bytes(bytes[49..51].try_into().unwrap()),0);
    }
    #[test] fn hidden_cursor_position_is_carried_without_drawing_a_cursor_or_resending_rows() {
        let old=frame();let mut next=frame();next.cursor=None;next.cursor_position=Some((4,6));
        let mut bytes=Vec::new();encode_frame(&mut Sink::vector(&mut bytes),&next,Some(&old));
        assert_eq!(i32::from_le_bytes(bytes[5..9].try_into().unwrap()),-1);
        assert_eq!(u16::from_le_bytes(bytes[49..51].try_into().unwrap()),0);
        assert_eq!(&bytes[bytes.len()-8..],&[4,0,0,0,6,0,0,0]);
    }
    #[test]
    fn packets_diff_against_delivered_frame_and_reset_on_unknown_base() {
        let mut state = Shared {
            revision: 1,
            json: "{}".into(),
            pending_previews: BTreeMap::new(),
            frame: Some(Arc::new(frame())),
            key: "a".into(),
            wire: WireBase::default(),
            activity: Arc::default(),
        };
        let full = encode(&mut state, 0);
        let metadata_len = u32::from_le_bytes(full[12..16].try_into().unwrap()) as usize;
        assert_eq!(full[16 + metadata_len], 3);
        let mut next = frame();
        Arc::make_mut(&mut next.cells[2])[0].text = "λ🦀".into();
        state.frame = Some(Arc::new(next));
        state.revision = 3;
        let delta = encode(&mut state, 1);
        assert_eq!(delta[16], 2);
        assert!(delta.len() < full.len() / 20);
        state.revision = 4;
        let reset = encode(&mut state, 1);
        assert_eq!(
            reset[16 + u32::from_le_bytes(reset[12..16].try_into().unwrap()) as usize],
            3
        );
        state.key = "other host pane".into();
        state.revision = 5;
        let reset = encode(&mut state, 4);
        assert_eq!(
            reset[16 + u32::from_le_bytes(reset[12..16].try_into().unwrap()) as usize],
            3
        );
        assert!(encode(&mut state, 5).is_empty());
        println!(
            "wire payload bytes: full={} one-row delta={}",
            full.len(),
            delta.len()
        );
    }
    #[test]
    fn pane_only_updates_use_their_own_wire_baseline_without_metadata() {
        let original = Arc::new(frame());
        let mut state = Shared {
            revision: 1,
            json: r#"{"selectedBlock":"focused","phase":"connected"}"#.into(),
            pending_previews: BTreeMap::from([
                ("left".into(), original.clone()), ("right".into(), original.clone()),
            ]),
            frame: Some(original.clone()),
            key: "focused".into(),
            wire: WireBase::default(),
            activity: Arc::default(),
        };
        encode(&mut state, 0);

        let mut changed = frame();
        Arc::make_mut(&mut changed.cells[1])[0].text = "z".into();
        let changed = Arc::new(changed);
        state.revision = 3; // A native update coalesced before Android read it.
        state.pending_previews.insert("right".into(), changed.clone());
        let delta = encode(&mut state, 1);
        assert_eq!(&delta[12..19], &[0, 0, 0, 0, 0, 1, 0]); // Metadata omitted and main frame unchanged.
        let flag = 19 + 4 + "right".len();
        assert_eq!(delta[flag], 2);
        let mut old_frame = Vec::new();
        encode_frame(&mut Sink::vector(&mut old_frame), &changed, None);
        assert!(delta.len() < old_frame.len() / 20);

        state.revision = 4;
        state.pending_previews.insert("left".into(), changed.clone());
        let second_pane = encode(&mut state, 3);
        assert_eq!(second_pane[19 + 4 + "left".len()], 2);
        assert_eq!(second_pane.len()+1,delta.len());

        state.revision = 5;
        state.pending_previews.insert("right".into(), changed);
        let reset = encode(&mut state, 3);
        let metadata = u32::from_le_bytes(reset[12..16].try_into().unwrap()) as usize;
        let mut main_full = Vec::new();
        encode_frame(&mut Sink::vector(&mut main_full), &original, None);
        assert_eq!(reset[16 + metadata + main_full.len() + 2 + 4 + "right".len()], 3);
        println!("one-row mirror update: {} bytes (full frame), {} bytes (JNI packet)", old_frame.len(), delta.len());
    }

    #[test]
    fn a_closed_notifier_wakes_a_blocked_reader() {
        let updates = Arc::new(Updates::default());
        let reader = updates.clone();
        let thread = std::thread::spawn(move || reader.wait(0, 1000));
        updates.close();
        assert_eq!(thread.join().unwrap(), -1);
    }
    #[test]
    fn hyperlink_only_changes_emit_a_sparse_row_delta_and_removal() {
        let mut first = frame();
        for c in &mut Arc::make_mut(&mut first.cells[0])[..3] {
            c.hyperlink = Some("https://example.com/one".into());
        }
        let mut state = Shared {
            revision: 1,
            json: "{}".into(),
            pending_previews: BTreeMap::new(),
            frame: Some(Arc::new(first)),
            key: "a".into(),
            wire: WireBase::default(),
            activity: Arc::default(),
        };
        let full = encode(&mut state, 0);
        assert_eq!(&full[..4], b"RXT9");
        assert_eq!(
            full.windows(b"https://example.com/one".len())
                .filter(|w| *w == b"https://example.com/one")
                .count(),
            1
        );
        let mut next = frame();
        for c in &mut Arc::make_mut(&mut next.cells[0])[..3] {
            c.hyperlink = Some("https://example.com/two".into());
        }
        state.frame = Some(Arc::new(next));
        state.revision = 2;
        let delta = encode(&mut state, 1);
        assert_eq!(delta[16], 2);
        assert!(delta.len() < full.len() / 20);
        assert!(
            delta
                .windows(b"https://example.com/two".len())
                .any(|w| w == b"https://example.com/two")
        );
        state.frame = Some(Arc::new(frame()));
        state.revision = 3;
        let removed = encode(&mut state, 2);
        assert_eq!(removed[16], 2);
        assert!(removed.ends_with(&[0, 0]));
    }

    #[test]
    fn activity_catalog_is_sent_only_when_changed_and_resets_clear_it() {
        let mut state = Shared {
            revision: 1,
            json: "{}".into(),
            activity: Arc::new(serde_json::json!([{"title":"Task"}])),
            pending_previews: BTreeMap::new(),
            frame: None,
            key: "a".into(),
            wire: WireBase::default(),
        };
        let metadata = |packet: &[u8]| -> serde_json::Value {
            let n = u32::from_le_bytes(packet[12..16].try_into().unwrap()) as usize;
            serde_json::from_slice(&packet[16..16 + n]).unwrap()
        };
        assert!(metadata(&encode(&mut state, 0))["activity"].is_array());
        state.revision = 2;
        state.json = "{\"titles\":{\"a\":\"Changed\"}}".into();
        assert!(metadata(&encode(&mut state, 1)).get("activity").is_none());
        state.revision = 3;
        state.activity = Arc::default();
        assert!(metadata(&encode(&mut state, 2))["activity"].is_null());
        state.revision = 4;
        assert!(metadata(&encode(&mut state, 1))["activity"].is_null());
        state.revision = 5;
        state.key = "other".into();
        let switched = metadata(&encode(&mut state, 4));
        assert!(switched["activity"].is_null());
        assert_eq!(switched["titles"]["a"], "Changed");
        state.revision = 6;
        assert_eq!(&encode(&mut state, 5)[12..16], &[0; 4]);
    }
    fn scrolled(offset: u64) -> Frame {
        // Rows show scrollback line numbers: row y shows line offset+y.
        let mut f = frame();
        f.scroll_total = 1000;
        f.scroll_offset = offset;
        for y in 0..f.cells.len() {
            for c in Arc::make_mut(&mut f.cells[y]).iter_mut() {
                c.text = format!("{}", (offset + u64::from(c.y)) % 10).into();
                c.attributes = (offset + u64::from(c.y)) as u32;
            }
        }
        f
    }
    fn shift_and_rows(packet: &[u8]) -> (i16, u16) {
        // Header: magic 4, revision 8, metadata len 4 (+ bytes), flag 1, cols 2, rows 2, cursor 8, colors 8, scroll 24, input 1.
        let meta = u32::from_le_bytes(packet[12..16].try_into().unwrap()) as usize;
        let at = 16 + meta + 1 + 2 + 2 + 8 + 8 + 24 + 1 + 1;
        (i16::from_le_bytes(packet[at..at + 2].try_into().unwrap()), u16::from_le_bytes(packet[at + 2..at + 4].try_into().unwrap()))
    }
    #[test]
    fn ordinary_typing_reuses_unchanged_overscan_without_resending_history() {
        let mut old = frame();
        Arc::make_mut(&mut old.layers).above = vec![old.cells[0].clone()].into();
        Arc::make_mut(&mut old.layers).below = vec![old.cells[0].clone()].into();
        let mut next = frame();
        next.layers = old.layers.clone();
        next.cursor = Some((1, 0));
        let mut delta=Vec::new();encode_frame(&mut Sink::vector(&mut delta),&next,Some(&old));
        // Fixed frame header through changed-row count is 51 bytes. No cell
        // changed here, so the two overscan retain markers immediately follow it.
        assert_eq!(&delta[51..53],&[255,255]);
        let mut full=Vec::new();encode_frame(&mut Sink::vector(&mut full),&next,None);
        assert!(delta.len()*10<full.len());
    }
    #[test]
    fn shifted_equality_ignores_only_y_and_checks_text_contents() {
        let base = frame();
        let a = &base.cells[0][0];
        let mut b = a.clone();
        b.y = 25;
        b.text = String::from("x").into();
        let same = |c: &Cell| same_row(std::slice::from_ref(a), std::slice::from_ref(c));
        assert!(same(&b));
        for change in [
            |c: &mut Cell| c.x += 1,
            |c: &mut Cell| c.width = 2,
            |c: &mut Cell| c.foreground[2] ^= 1,
            |c: &mut Cell| c.background[0] ^= 1,
            |c: &mut Cell| c.underline_style = 3,
            |c: &mut Cell| c.underline_color = 1,
            |c: &mut Cell| c.attributes ^= 1,
            |c: &mut Cell| c.text = "y".into(),
            |c: &mut Cell| c.hyperlink = Some("u".into()),
        ] {
            let mut changed = b.clone();
            change(&mut changed);
            assert!(!same(&changed));
        }
    }
    #[test]
    fn shifted_rows_require_at_least_half_the_overlap_to_match() {
        let old = scrolled(10);
        let mut next = scrolled(12);
        for y in 0..24 {
            Arc::make_mut(&mut next.cells[y])[0].text = "changed".into();
        }
        let (shift, changed) = row_delta(&next, Some(&old));
        assert_eq!(shift, 2);
        assert_eq!(changed, (0..24).chain([48, 49]).collect::<Vec<_>>());
        Arc::make_mut(&mut next.cells[24])[0].text = "changed".into();
        assert_eq!(row_delta(&next, Some(&old)), (0, (0..50).collect()));
    }
    #[test]
    fn scrolling_sends_a_shift_and_only_the_new_rows() {
        let mut state = Shared {
            revision: 1, json: "{}".into(), pending_previews: BTreeMap::new(),
            frame: Some(Arc::new(scrolled(100))), key: "a".into(), wire: WireBase::default(), activity: Arc::default(),
        };
        let full = encode(&mut state, 0);
        assert_eq!(shift_and_rows(&full), (0, 50));
        // Scroll down 3 lines: rows move up by 3, three new rows at the bottom.
        state.frame = Some(Arc::new(scrolled(103)));
        state.revision = 2;
        let delta = encode(&mut state, 1);
        assert_eq!(shift_and_rows(&delta), (3, 3));
        assert!(delta.len() < full.len() / 10, "{} vs {}", delta.len(), full.len());
        // Scroll back up 2: shift -2, two new rows at the top.
        state.frame = Some(Arc::new(scrolled(101)));
        state.revision = 3;
        assert_eq!(shift_and_rows(&encode(&mut state, 2)), (-2, 2));
        // A jump larger than the screen is a full repaint, no shift.
        state.frame = Some(Arc::new(scrolled(500)));
        state.revision = 4;
        assert_eq!(shift_and_rows(&encode(&mut state, 3)), (0, 50));
    }
}

#[cfg(test)]
mod graphics_tests {
    use super::*;
    use std::collections::BTreeMap;
    #[test]
    fn unchanged_image_pixels_are_not_retransmitted_and_previews_keep_images() {
        let mut terminal = rex_core::ghostty::Terminal::new(10, 5).unwrap();
        terminal.resize(10, 5, 8, 16).unwrap();
        terminal
            .write(b"\x1b_Ga=T,f=32,s=2,v=1,i=7,c=2,r=1;/wAA/wD/AP8=\x1b\\")
            .unwrap();
        let frame = Arc::new(terminal.frame().unwrap());
        assert_eq!(frame.images.len(), 1);
        let mut state = Shared {
            revision: 1,
            json: r#"{"phase":"preview","selectedBlock":"image"}"#.into(),
            activity: Arc::default(),
            pending_previews: BTreeMap::new(),
            frame: Some(frame.clone()),
            key: "image".into(),
            wire: WireBase::default(),
        };
        let full = encode(&mut state, 0);
        terminal.write(b"x").unwrap();
        let next = Arc::new(terminal.frame().unwrap());
        assert!(Arc::ptr_eq(&frame.images[0].image, &next.images[0].image));
        state.frame = Some(next);
        state.revision = 2;
        let delta = encode(&mut state, 1);
        assert!(delta.len() < full.len());
        state.pending_previews.insert("other".into(), frame);
        state.revision = 3;
        let preview = encode(&mut state, 2);
        assert!(preview.len() > delta.len());
        terminal.write(b"\x1b_Ga=d,d=I,i=7\x1b\\").unwrap();
        state.frame = Some(Arc::new(terminal.frame().unwrap()));
        state.revision = 4;
        let deleted = encode(&mut state, 3);
        if let Ok(path) = std::env::var("REXLING_GRAPHICS_FIXTURES") {
            std::fs::create_dir_all(&path).unwrap();
            for (name, bytes) in [
                ("full", full),
                ("delta", delta),
                ("preview", preview),
                ("deleted", deleted),
            ] {
                std::fs::write(
                    std::path::Path::new(&path).join(format!("kitty_{name}.rxt")),
                    bytes,
                )
                .unwrap();
            }
        }
    }
    #[test]
    fn shared_and_distinct_static_placement_vectors_encode_the_same_geometry() {
        let mut t = rex_core::ghostty::Terminal::new(17, 3).unwrap();
        t.write(b"\x1b_Ga=T,f=24,s=1,v=1,i=9;/wAA\x1b\\\x1b_Ga=T,f=24,s=1,v=1,i=2;AP8A\x1b\\").unwrap();
        let old = t.frame().unwrap();
        let mut next = t.frame().unwrap();
        assert!(Arc::ptr_eq(&old.images, &next.images));
        let encode = |frame: &Frame| {
            let mut bytes = Vec::new();
            encode_frame(&mut Sink::vector(&mut bytes), frame, Some(&old));
            bytes
        };
        let shared = encode(&next);
        Arc::make_mut(&mut next.layers).images = next.images.to_vec().into();
        assert!(!Arc::ptr_eq(&old.images, &next.images));
        assert_eq!(shared, encode(&next));
        Arc::make_mut(&mut Arc::make_mut(&mut next.layers).images)[0].col += 1;
        let moved = encode(&next);
        assert_ne!(shared, moved);
        assert_eq!(shared.len(), moved.len());
        Arc::make_mut(&mut next.layers).images = Arc::default();
        assert_eq!(encode(&next).len() + 2 * 57, shared.len());
    }
    #[test]
    fn direct_placement_span_handles_reordered_duplicates_and_partial_capacity() {
        let mut t = rex_core::ghostty::Terminal::new(24, 4).unwrap();
        t.write(b"\x1b_Ga=T,f=24,s=1,v=1,i=3;/wAA\x1b\\").unwrap();
        let mut f = t.frame().unwrap();
        let mut placements = vec![f.images[0].clone(); 17];
        for (i, p) in placements.iter_mut().enumerate() {
            p.col = i as i32;
            p.row = 1 - i as i32;
            p.z = -3 * i as i32;
            p.layer = i as u32 % 3;
            p.ox = i as u32 * 5;
        }
        placements.reverse();
        Arc::make_mut(&mut f.layers).images = placements.into();
        let mut expected = Vec::new();
        encode_placements(&mut Sink::vector(&mut expected), &f);
        assert_eq!(expected.len(), 2 + 17 * 57);
        for cap in 0..=expected.len() + 1 {
            let mut bytes = vec![0x71; cap + 2];
            let mut spill = Vec::new();
            let mut out = Sink { dst: &mut bytes[1..=cap], len: 0, overflow: &mut spill };
            encode_placements(&mut out, &f);
            if cap < expected.len() {
                assert_eq!(spill, expected);
            } else {
                assert_eq!(out.len, expected.len());
                assert_eq!(&out.dst[..out.len], expected);
            }
            assert_eq!((bytes[0], bytes[cap + 1]), (0x71, 0x71));
        }
    }
    #[test]
    fn asset_deltas_deduplicate_reordered_placements_but_not_foreign_pixels() {
        let mut t = rex_core::ghostty::Terminal::new(12, 4).unwrap();
        t.write(b"\x1b_Ga=T,f=24,s=1,v=1,i=9;/wAA\x1b\\\x1b_Ga=T,f=24,s=1,v=1,i=2;AP8A\x1b\\").unwrap();
        let old = t.frame().unwrap();
        let mut next = t.frame().unwrap();
        assert_eq!(old.images.len(), 2);
        let mut moved = next.images.to_vec();
        moved.reverse();
        moved.push(moved[0].clone());
        Arc::make_mut(&mut next.layers).images = moved.into();
        assert!(changed_images(&next, Some(&old)).is_empty());
        assert_eq!(changed_images(&next, None).keys().map(|k| k.0).collect::<Vec<_>>(), [2, 9]);
        let p = &mut Arc::make_mut(&mut Arc::make_mut(&mut next.layers).images)[1];
        let id = p.image.id;
        p.image = Arc::new(Image {
            id, generation: p.image.generation, width: 1, height: 1,
            opaque: true, rgba: [1, 2, 3, 255].into(),
        });
        let changed = changed_images(&next, Some(&old));
        assert_eq!(changed.len(), 1);
        assert_eq!(changed.values().next().unwrap().id, id);
    }
    #[test]
    fn rxt9_writes_image_opaque_flag_and_direct_slice_matches_vec_encoding() {
        use rex_core::graphics::{Image, Placement};
        let make_state = |rev: u64, opaque: bool| Shared {
            revision: rev,
            json: r#"{"phase":"connected"}"#.into(),
            activity: Arc::default(),
            pending_previews: BTreeMap::new(),
            frame: Some(Arc::new(Frame {
                columns: 2,
                rows: 1,
                cursor: None,
                cursor_position: None,
                cursor_style: 1,
                cursor_blinking: false,
                foreground: [255; 3],
                background: [0; 3],
                cells: CellGrid::from(vec![Arc::new(vec![Cell {
                    x: 0, y: 0, text: "a".into(), foreground: [255; 3], background: [0; 3],
                    attributes: 0, width: 1, hyperlink: None, underline_style: 0, underline_color: 0,
                }].into_iter().collect())]),
                scroll_total: 1, scroll_offset: 0, scroll_visible: 1, input_flags: 0,
                next_image_delay_ms: None, image_cell_width: 8, image_cell_height: 16,
                layers: Arc::new(rex_core::ghostty::FrameLayers {
                    images: vec![Placement {
                        image: Arc::new(Image {
                            id: 7, generation: rev, width: 1, height: 1, opaque,
                            rgba: vec![1, 2, 3, if opaque { 255 } else { 128 }].into(),
                        }),
                        layer: 2, z: -13, col: 7, row: -1, ox: 3, oy: 4, width: 8, height: 16,
                        sx: 0, sy: 0, sw: 1, sh: 1,
                    }].into(),
                    ..Default::default()
                }),
            })),
            key: "direct".into(),
            wire: WireBase::default(),
        };
        let mut expected_state = make_state(1, true);
        let expected = encode(&mut expected_state, 0);
        let mut direct_state = make_state(1, true);
        let mut buf = vec![0u8; expected.len() + 64];
        match encode_into_slice(&mut direct_state, 0, &mut buf) {
            DirectEncode::Written(len) => assert_eq!(&buf[..len], expected.as_slice()),
            other => panic!("expected Written, got {}", match other { DirectEncode::Empty => "Empty", DirectEncode::Overflow(_) => "Overflow", _ => "" }),
        }
        assert!(matches!(encode_into_slice(&mut direct_state, 1, &mut buf), DirectEncode::Empty));

        let mut small_state = make_state(1, false);
        let mut tiny = vec![0u8; 32];
        let overflow = match encode_into_slice(&mut small_state, 0, &mut tiny) {
            DirectEncode::Overflow(bytes) => bytes,
            _ => panic!("expected Overflow"),
        };
        let mut expected_translucent = make_state(1, false);
        assert_eq!(overflow, encode(&mut expected_translucent, 0));
        // Asset payload ends with [flags(1), len(4)=4, rgba(4)], followed by placement count(2)+57+anchor(8)+previews(2).
        let tail = 2 + 57 + 8 + 2;
        assert_eq!(expected[expected.len() - tail - 9], 1);
        assert_eq!(overflow[overflow.len() - tail - 9], 0);
        let start = expected.len() - tail + 2;
        let placement = &expected[start..start + 57];
        assert_eq!(&placement[..4], &7u32.to_le_bytes());
        assert_eq!(&placement[4..12], &1u64.to_le_bytes());
        assert_eq!(placement[12], 2);
        let geometry: Vec<_> = placement[13..].chunks_exact(4)
            .map(|bytes| i32::from_le_bytes(bytes.try_into().unwrap())).collect();
        assert_eq!(geometry, [-13, 7, -1, 3, 4, 8, 16, 0, 0, 1, 1]);
        for cap in start - 1..=start + 57 {
            let mut state = make_state(1, true);
            let DirectEncode::Overflow(bytes) = encode_into_slice(&mut state, 0, &mut buf[..cap])
                else { panic!("expected overflow at {cap}") };
            assert_eq!(bytes, expected);
        }
    }
    #[test]
    fn styled_underline_changes_invalidate_rows_and_encode_sparsely() {
        let make_frame = |first_style: u8| Frame {
            columns: 4, rows: 1, cursor: None, cursor_position: None, cursor_style: 1, cursor_blinking: false,
            foreground: [255; 3], background: [0; 3],
            cells: CellGrid::from(vec![Arc::new(vec![
                Cell { x: 0, y: 0, text: "a".into(), foreground: [255; 3], background: [0; 3], attributes: 64, width: 1, hyperlink: None, underline_style: first_style, underline_color: 0 },
                Cell { x: 1, y: 0, text: "b".into(), foreground: [255; 3], background: [0; 3], attributes: 64, width: 1, hyperlink: None, underline_style: 3, underline_color: 0xffff4422 },
                Cell { x: 2, y: 0, text: "c".into(), foreground: [255; 3], background: [0; 3], attributes: 64, width: 1, hyperlink: None, underline_style: 3, underline_color: 0xffff4422 },
            ].into_iter().collect())]),
            scroll_total: 1, scroll_offset: 0, scroll_visible: 1, input_flags: 0, next_image_delay_ms: None,
            image_cell_width: 8, image_cell_height: 16, layers: Arc::default(),
        };
        let mut state = Shared {
            revision: 1, json: "{}".into(), activity: Arc::default(), pending_previews: BTreeMap::new(),
            frame: Some(Arc::new(make_frame(1))), key: "u".into(), wire: WireBase::default(),
        };
        let full = encode(&mut state, 0);
        // Only the coalesced [1,3) curly orange range appears in the sparse table (1 range of 9 bytes).
        assert!(full.windows(9).any(|w| w == [1, 0, 3, 0, 3, 0x22, 0x44, 0xff, 0xff]));
        // Changing underline style only on cell 0 produces a delta rather than 0 changed rows.
        state.frame = Some(Arc::new(make_frame(2)));
        state.revision = 2;
        let delta = encode(&mut state, 1);
        assert!(delta.windows(9).any(|w| w == [0, 0, 1, 0, 2, 0, 0, 0, 0]));
    }
}
