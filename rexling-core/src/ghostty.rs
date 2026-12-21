//! Safe, single-thread-owned libghostty-vt replica for Rex's terminal stream.
use crate::snapshot::SnapshotBuffer;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    borrow::Cow,
    ffi::c_void,
    marker::PhantomData,
    ptr::{self, NonNull},
    rc::Rc,
    sync::Arc,
};

type ApcFn = unsafe extern "C" fn(*mut c_void, u8, *const u8, usize);
type Notifications = Vec<(u8, Vec<u8>)>;
#[repr(C)]
struct RawTail {
    bytes: *const u8,
    len: usize,
}
#[repr(C)]
struct Progress {
    consumed: usize,
    status: i32,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct RawCell {
    attributes: u32,
    underline_color: u32,
    x: u16,
    y: u16,
    foreground: [u8; 3],
    background: [u8; 3],
    width: u8,
    underline_style: u8,
}
type CellFn = unsafe extern "C" fn(
    *mut c_void, *const RawCell, *const u32, usize, *const u8, usize,
);
#[repr(C)]
#[derive(Clone, Copy)]
struct RawCompact {
    flags: u32,
    y: u16,
    start: u16,
    len: u16,
    link_x: u16,
    link_len: u16,
    uri_len: u16,
}
#[repr(C)]
struct GlyphRun {
    codepoint: u32,
    repeat: u16,
    width: u8,
}
#[repr(C)]
struct RawBatch {
    attributes: u32,
    y: u16,
    len: u16,
}
type PlainFn = unsafe extern "C" fn(
    *mut c_void, *const u8, u64, RawBatch, *const GlyphRun, usize,
);
// Function addresses only. All mutable capture state and loans are
// supplied separately on each invocation of the native walker.
#[repr(C)]
struct FrameCallbacks {
    begin: unsafe extern "C" fn(*mut c_void, *const RawFrame, i32, i32) -> u8,
    row: unsafe extern "C" fn(*mut c_void, i32) -> *mut c_void,
    plain: PlainFn,
    cell: CellFn,
    compact: unsafe extern "C" fn(*mut c_void, *const RawCompact, *const RawFrame,
        *const u8, *const AsciiCell, *const u8),
}
#[repr(C)]
#[derive(Default)]
struct RawFrame {
    columns: u16,
    rows: u16,
    cursor_x: u16,
    cursor_y: u16,
    cursor_visible: u8,
    foreground: [u8; 3],
    background: [u8; 3],
    scroll_total: u64,
    scroll_offset: u64,
    scroll_visible: u64,
    input_flags: u8,
    overscan_above: u16,
    overscan_below: u16,
    cursor_style: u8,
    cursor_blinking: u8,
    cursor_has_position: u8,
}
unsafe extern "C" {
    fn rp_new(cols: u16, rows: u16, out: *mut *mut c_void) -> i32;
    fn rp_decode(bytes: *const u8, len: usize, out: *mut *mut c_void, offset: *mut usize) -> i32;
    fn rp_free(term: *mut c_void);
    fn rp_decode_ready(bytes:*const u8,len:usize,out:*mut *mut c_void,consumed:*mut usize)->i32;
    fn rp_decode_next(term:*mut c_void,bytes:*const u8,len:usize,consumed:*mut usize,finished:*mut u8)->i32;
    fn rp_write(
        term: *mut c_void,
        bytes: *const u8,
        len: usize,
        tail: *const RawTail,
        callback: ApcFn,
        userdata: *mut c_void,
    ) -> Progress;
    fn rp_resize(term: *mut c_void, cols: u16, rows: u16, cw: u32, ch: u32) -> i32;
    fn rp_color(term: *mut c_void, which: i32, rgb: *const u8) -> i32;
    fn rp_palette(term: *mut c_void, index: u8, rgb: *const u8) -> i32;
    fn rp_text(term: *mut c_void, out: *mut *mut u8, len: *mut usize) -> i32;
    fn rp_command_text(term: *mut c_void,col:u16,row:u16,output:i32,out:*mut *mut u8,len:*mut usize)->i32;
    fn rp_encode(term: *mut c_void, out: *mut *mut u8, len: *mut usize) -> i32;
    fn rp_bytes_free(bytes: *mut u8, len: usize);
    fn rp_scroll(term: *mut c_void, lines: i32, bottom: i32);
    fn rp_scroll_prompts(term: *mut c_void,prompts: i32);
    fn rp_input_flags(term: *mut c_void, flags: *mut u8) -> i32;
    fn rp_render_hold_state(term: *mut c_void,held: *mut u8,generation: *mut u64) -> i32;
    fn rp_wheel(term: *mut c_void, down: i32, col: i32, row: i32, cw: u32, ch: u32, out: *mut u8, capacity: usize, len: *mut usize) -> i32;
    fn rp_click(term: *mut c_void, col: i32, row: i32, cw: u32, ch: u32, out: *mut u8, capacity: usize, len: *mut usize) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn rp_pointer(term: *mut c_void, button: i32, phase: i32, x: f32, y: f32, cw: u32, ch: u32, out: *mut u8, capacity: usize, len: *mut usize) -> i32;
    fn rp_frame(
        term: *mut c_void,
        frame: *mut RawFrame,
        callbacks: *const FrameCallbacks,
        userdata: *mut c_void,
    ) -> i32;
}
/// Snapshots share immutable rows, never Ghostty pointers or image placements.
/// A renderer may keep any previous snapshot as its wire base.
pub type CellRow = Arc<CellLine>;

/// A uniform prefix of single-column ASCII, possibly ending in empty columns.
/// Only the displayed characters need storage. Position is row-local.
#[derive(Clone, Debug, Default, Eq)]
pub struct AsciiLine {
    pub text: Vec<u8>,
    pub columns: u16,
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub attributes: u32,
}

impl PartialEq for AsciiLine {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        let appearance = |line: &Self| {
            let [lo, hi] = line.columns.to_ne_bytes();
            let [r, g, b] = line.foreground;
            let [br, bg, bb] = line.background;
            [lo, hi, r, g, b, br, bg, bb]
        };
        appearance(self) == appearance(other) && self.attributes == other.attributes
            && same_text_bytes(&self.text, &other.text)
    }
}

/// Exact comparison for repeatedly delivered text such as link targets
/// and session metadata. Some static targets use a scalar byte-loop
/// memcmp. Keep full words together, with a bounded overlapping tail.
#[inline]
pub fn same_text_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if a.len() < 8 {
        // Short pane keys and link targets need at most two full
        // words. The windows can overlap but never extend past a slice.
        return match a.len() {
            0 => true,
            1 => a[0] == b[0],
            2..=3 => a.first_chunk::<2>() == b.first_chunk::<2>()
                && a.last_chunk::<2>() == b.last_chunk::<2>(),
            _ => a.first_chunk::<4>() == b.first_chunk::<4>()
                && a.last_chunk::<4>() == b.last_chunk::<4>(),
        };
    }
    let (words, tail) = a.as_chunks::<8>();
    words.iter().zip(b.as_chunks::<8>().0).all(|(x, y)| x == y)
        && (tail.is_empty() || a.last_chunk::<8>() == b.last_chunk::<8>())
}

/// Sparse OSC 8 range; end is exclusive and includes wide-cell spacers.
#[derive(Clone, Debug, Eq)]
pub struct LinkSpan {
    pub start: u16,
    pub end: u16,
    pub uri: Box<str>,
}
impl PartialEq for LinkSpan {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.start == other.start && self.end == other.end
            && same_text_bytes(self.uri.as_bytes(), other.uri.as_bytes())
    }
}

// Most linked lines have just one destination. Keep the retired box
// inside its original slot for one capture; only a live span is visible.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SingleTarget {
    span: LinkSpan,
    live: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Links {
    #[default]
    Empty,
    One(SingleTarget),
    Many(Vec<LinkSpan>),
}
impl std::ops::Deref for Links {
    type Target = [LinkSpan];
    fn deref(&self) -> &[LinkSpan] {
        match self {
            Self::One(one) if one.live => std::slice::from_ref(&one.span),
            Self::Many(links) => links,
            _ => &[],
        }
    }
}
impl Links {
    fn last_mut(&mut self) -> Option<&mut LinkSpan> {
        match self {
            Self::One(one) if one.live => Some(&mut one.span),
            Self::Many(links) => links.last_mut(),
            _ => None,
        }
    }
    #[inline]
    fn reset(&mut self) {
        match self {
            Self::Empty => {}
            Self::One(one) if one.live && one.span.uri.len() <= 256 => one.live = false,
            _ => *self = Self::Empty,
        }
    }
    #[inline]
    fn single(&mut self, start: u16, end: u16, bytes: &[u8]) {
        // Common recapture: change only the bytes of the existing
        // exact-size allocation. UTF-8 and lossy targets still use the
        // ordinary path when any non-ASCII byte is present.
        if let Self::One(one) = self && !one.live
            && one.span.uri.len() == bytes.len() && bytes.is_ascii()
        {
            // SAFETY: both slices have identical length; the complete
            // replacement consists solely of ASCII, hence is valid UTF-8.
            unsafe { one.span.uri.as_bytes_mut() }.copy_from_slice(bytes);
            one.span.start = start;
            one.span.end = end;
            one.live = true;
            return;
        }
        let uri = match std::str::from_utf8(bytes) {
            Ok(s) => Cow::Borrowed(s),
            Err(_) => String::from_utf8_lossy(bytes),
        };
        self.set_first(start, end, uri);
    }
    #[inline(always)]
    fn set_first(&mut self, start: u16, end: u16, text: Cow<'_, str>) {
        if let Self::One(one) = self && !one.live
            && let Cow::Borrowed(s) = text && one.span.uri.len() == s.len()
        {
            // Keep UTF-8 validation and exact-length reuse without
            // replacing the containing enum or its range storage.
            let mut uri = std::mem::take(&mut one.span.uri).into_string();
            uri.clear();
            uri.push_str(s);
            one.span.uri = uri.into_boxed_str();
            one.span.start = start;
            one.span.end = end;
            one.live = true;
        } else {
            *self = Self::One(SingleTarget {
                span: LinkSpan { start, end, uri: Box::from(text) },
                live: true,
            });
        }
    }
    fn push(&mut self, start: u16, end: u16, uri: Cow<'_, str>) {
        match self {
            Self::One(one) if one.live => {
                let Self::One(first) = std::mem::take(self) else { unreachable!() };
                *self = Self::Many(vec![first.span, LinkSpan { start, end, uri: Box::from(uri) }]);
            }
            Self::Many(links) => links.push(LinkSpan { start, end, uri: Box::from(uri) }),
            _ => self.set_first(start, end, uri),
        }
    }
}

/// A one-column glyph without an extended underline. Its position is
/// implicit, and the row owns its OSC 8 ranges. Zero means no text.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq)]
pub struct AsciiCell {
    pub attributes: u32,
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub byte: u8,
    pub underline_style: u8,
}
impl PartialEq for AsciiCell {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        let fields = |c: &Self| {
            let [r, g, b] = c.foreground;
            let [br, bg, bb] = c.background;
            [r, g, b, br, bg, bb, c.byte, c.underline_style]
        };
        self.attributes == other.attributes && fields(self) == fields(other)
    }
}
impl AsciiCell {
    fn expand(self, x: u16, y: u16) -> Cell {
        Cell {
            x, y, width: 1, attributes: self.attributes,
            foreground: self.foreground, background: self.background,
            text: if self.byte == 0 { Cow::Borrowed("") } else { cell_text(&[self.byte.into()]) },
            hyperlink: None, underline_style: self.underline_style, underline_color: 0,
        }
    }
}

/// Keep the first cell of a trailing run of identical plain blanks, and
/// count the remaining columns. The direct encoder and row diff can then
/// operate on just the stored cells. Diagnostics still see every column.
#[derive(Clone, Debug, Default)]
pub struct CellLine {
    cells: Vec<Cell>,
    simple: Vec<AsciiCell>,
    links: Links,
    // Zero columns means absent. Keep the byte capacity on recapture.
    ascii: (u16, AsciiLine),
    columns: u16,
    capacity_hint: u16,
    extra: u16,
    expanded: std::sync::OnceLock<Vec<Cell>>,
}
impl CellLine {
    #[inline]
    pub fn ascii(&self) -> Option<&AsciiLine> {
        (self.ascii.1.columns != 0).then_some(&self.ascii.1)
    }
    /// Compare rows made entirely of one-column ASCII and empty cells,
    /// ignoring y. OSC 8 spans are canonical here: no wide spacers or
    /// individually edited cells can conceal a per-cell destination.
    /// Other representations need the general shifted comparison.
    #[inline]
    pub fn same_compact_text(&self, other: &Self) -> Option<bool> {
        if !self.cells.is_empty() || !other.cells.is_empty()
            || self.prefix_len() != other.prefix_len()
        {
            return None;
        }
        if self.prefix_len() != 0 && self.ascii.1 != other.ascii.1 {
            return Some(false);
        }
        if self.simple.is_empty() && other.simple.is_empty() {
            return Some(true);
        }
        if self.extra != other.extra {
            return None;
        }
        Some(self.simple == other.simple && self.link_spans() == other.link_spans())
    }
    /// Only one suffix representation is populated. Promote to general
    /// cells at the first cluster, wide glyph or extended underline.
    #[inline]
    pub fn stored_suffix(&self) -> (&[AsciiCell], &[Cell], u16) {
        let extra = if self.simple.is_empty() && self.cells.is_empty() { 0 } else { self.extra };
        (&self.simple, &self.cells, extra)
    }
    fn push_simple(&mut self, y: u16, glyph: AsciiCell, repeat: u16) {
        if self.simple.is_empty() {
            self.ascii.0 = y;
            // A cluster or wide glyph may immediately force promotion.
            // Don't reserve a whole viewport of both kinds of cells.
            let hint = self.capacity_hint.saturating_sub(self.prefix_len());
            self.simple.reserve_exact(usize::from(hint.min(16)));
        }
        if repeat == 1 {
            self.simple.push(glyph);
        } else {
            self.simple.resize(self.simple.len() + usize::from(repeat), glyph);
        }
    }
    #[inline(never)]
    fn promote(&mut self) {
        let x = self.prefix_len();
        self.cells.reserve_exact(usize::from(self.capacity_hint.saturating_sub(x)));
        let y = self.ascii.0;
        let simple = std::mem::take(&mut self.simple);
        self.cells.extend(simple.into_iter().enumerate().map(|(i, c)| c.expand(x + i as u16, y)));
    }
    /// Logical suffix with absolute x coordinates. For direct encoding
    /// use stored_suffix() and the separate sparse link ranges.
    pub fn suffix(&self) -> (&[Cell], u16) {
        if !self.simple.is_empty() {
            let start = usize::from(self.prefix_len());
            return (&self[start..start + self.simple.len()], self.extra);
        }
        (&self.cells, if self.cells.is_empty() { 0 } else { self.extra })
    }
    #[inline]
    pub fn link_spans(&self) -> &[LinkSpan] {
        &self.links
    }
    fn record_link(&mut self, x: u16, width: u8, bytes: &[u8]) {
        let end = x.saturating_add(u16::from(width));
        // Query the destination on every cell, validating UTF-8 only for
        // new bytes. Equal bytes necessarily match the stored valid URI.
        if let Some(last) = self.links.last_mut()
            && last.end == x && same_text_bytes(last.uri.as_bytes(), bytes)
        {
            last.end = end;
            return;
        }
        let uri = String::from_utf8_lossy(bytes);
        if let Some(last) = self.links.last_mut() && last.end == x && *last.uri == *uri {
            // Distinct malformed inputs may have identical replacement text.
            last.end = end;
            return;
        }
        self.links.push(x, end, uri);
    }
    #[inline]
    fn prefix_len(&self) -> u16 {
        self.ascii.1.columns // Zero also represents an absent prefix.
    }
    /// The last cell represents `extra` more blanks at consecutive x's.
    pub fn compact(&self) -> (&[Cell], u16) {
        if self.ascii().is_some() || !self.links.is_empty() || !self.simple.is_empty() {
            (&self[..usize::from(self.columns - self.extra)], self.extra)
        } else {
            (&self.cells, self.extra)
        }
    }
    fn expand(&self) -> Vec<Cell> {
        let mut cells = Vec::with_capacity(usize::from(self.columns));
        if let Some(line) = self.ascii() {
            let y = self.ascii.0;
            cells.extend((0..line.columns).map(|x| Cell {
                x, y, width: 1, attributes: line.attributes,
                foreground: line.foreground, background: line.background,
                text: line.text.get(usize::from(x)).map_or(Cow::Borrowed(""), |&ch| cell_text(&[ch.into()])),
                hyperlink: None, underline_style: 0, underline_color: 0,
            }));
        }
        let start = self.prefix_len();
        cells.extend(self.simple.iter().enumerate().map(|(i, c)| c.expand(start + i as u16, self.ascii.0)));
        cells.extend_from_slice(&self.cells);
        for link in self.link_spans() {
            // A clipped wide glyph need not have a visible spacer.
            let end = usize::from(link.end).min(cells.len());
            for cell in &mut cells[usize::from(link.start)..end] {
                if cell.width != 0 {
                    cell.hyperlink = Some(link.uri.clone());
                }
            }
        }
        if (self.cells.is_empty() && self.simple.is_empty()) || self.extra == 0 {
            return cells;
        }
        let blank = cells.last().unwrap().clone();
        for dx in 1..=self.extra {
            cells.push(Cell { x: blank.x + dx, ..blank.clone() });
        }
        cells
    }
}
impl FromIterator<Cell> for CellLine {
    fn from_iter<T: IntoIterator<Item = Cell>>(cells: T) -> Self {
        Self { cells: cells.into_iter().collect(), ..Self::default() }
    }
}
impl std::ops::Deref for CellLine {
    type Target = [Cell];
    fn deref(&self) -> &[Cell] {
        if self.extra == 0 && self.ascii().is_none() && self.links.is_empty() && self.simple.is_empty() {
            &self.cells
        } else {
            self.expanded.get_or_init(|| self.expand())
        }
    }
}
impl std::ops::DerefMut for CellLine {
    fn deref_mut(&mut self) -> &mut [Cell] {
        if self.extra != 0 || self.ascii().is_some() || !self.links.is_empty() || !self.simple.is_empty() {
            self.cells = self.expanded.take().unwrap_or_else(|| self.expand());
            self.links = Links::Empty;
            self.simple = Vec::new();
            self.ascii = Default::default();
            self.extra = 0;
        }
        &mut self.cells
    }
}
impl PartialEq for CellLine {
    fn eq(&self, other: &Self) -> bool {
        if self.prefix_len() == other.prefix_len() && self.extra == other.extra
            && self.links.is_empty() == other.links.is_empty()
            && self.simple.is_empty() == other.simple.is_empty()
        {
            (self.prefix_len() == 0 || self.ascii == other.ascii)
                && (self.simple.is_empty() || (self.ascii.0 == other.ascii.0 && self.simple == other.simple))
                && self.link_spans() == other.link_spans() && self.cells == other.cells
        } else {
            **self == **other
        }
    }
}
impl Eq for CellLine {}

// Snapshots normally change just one or two rows. Group ownership so taking
// a snapshot doesn't update a reference count for every row of the screen.
// Only the last block may be short.
const ROWS_PER_BLOCK: usize = 8;

#[derive(Clone, Debug, Default)]
pub struct CellGrid {
    blocks: Arc<[Arc<[CellRow]>]>,
    len: usize,
    // A typing burst usually replaces only the cursor row. Keep that
    // replacement separate so the entire background can remain shared.
    edit: Option<(usize, CellRow)>,
}
impl From<Vec<CellRow>> for CellGrid {
    fn from(rows: Vec<CellRow>) -> Self {
        Self {
            blocks: rows.chunks(ROWS_PER_BLOCK).map(Arc::from).collect(),
            len: rows.len(),
            edit: None,
        }
    }
}
impl PartialEq for CellGrid {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.rows().eq(other.rows())
    }
}
impl Eq for CellGrid {}
impl CellGrid {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    fn edited(&self) -> Option<usize> {
        self.edit.as_ref().map(|(y, _)| *y)
    }
    #[inline]
    pub fn get(&self, y: usize) -> Option<&CellRow> {
        if let Some((i, row)) = &self.edit && *i == y {
            return Some(row);
        }
        self.blocks.get(y / ROWS_PER_BLOCK)?.get(y % ROWS_PER_BLOCK)
    }
    fn base_mut(&mut self, y: usize) -> &mut CellRow {
        let blocks = Arc::make_mut(&mut self.blocks);
        &mut Arc::make_mut(&mut blocks[y / ROWS_PER_BLOCK])[y % ROWS_PER_BLOCK]
    }
    fn cursor_row(&mut self, y: usize) -> &mut CellRow {
        if self.edited() != Some(y) {
            if let Some((old, row)) = self.edit.take() {
                *self.base_mut(old) = row;
            }
            self.edit = Some((y, self[y].clone()));
        }
        &mut self.edit.as_mut().unwrap().1
    }
    /// Only one row can differ when both frames share the complete grid
    /// and any earlier override is at the same position. The receiver may
    /// still have missed several edits, or the edits may cancel each other.
    #[inline]
    pub fn single_edit_since<'a>(&'a self, old: &'a Self) -> Option<(usize, &'a CellRow, &'a CellRow)> {
        let (y, row) = self.edit.as_ref()?;
        if !Arc::ptr_eq(&self.blocks, &old.blocks) || old.edited().is_some_and(|i| i != *y) {
            return None;
        }
        Some((*y, row, old.get(*y)?))
    }
    /// A receiver may have missed intervening frames. Include blocks
    /// touched by either override, even when their backing storage agrees.
    pub fn unshared_rows<'a>(&'a self, old: &'a Self) -> impl Iterator<Item = (usize, &'a CellRow)> {
        let same_base = Arc::ptr_eq(&self.blocks, &old.blocks) && self.edited() == old.edited();
        let edit = self.edit.as_ref().filter(|(y, row)| {
            same_base && old.get(*y).is_none_or(|prev| !Arc::ptr_eq(row, prev))
        });
        let blocks = if same_base { &[][..] } else { &self.blocks[..] };
        let edited_block = |grid: &Self| grid.edited().map(|y| y / ROWS_PER_BLOCK);
        blocks.iter().enumerate().filter_map(move |(i, block)| {
            let shared = old.blocks.get(i).is_some_and(|b| Arc::ptr_eq(block, b));
            let edited = edited_block(self) == Some(i) || edited_block(old) == Some(i);
            let start = i * ROWS_PER_BLOCK;
            (!shared || edited).then_some(start..start + block.len())
        }).flatten().map(|y| (y, &self[y]))
            .chain(edit.map(|(y, row)| (*y, row)))
    }
    pub fn rows(&self) -> impl Iterator<Item = &CellRow> {
        (0..self.len).map(|y| &self[y])
    }
    pub fn iter(&self) -> impl Iterator<Item = &Cell> {
        self.rows().flat_map(|row| row.iter())
    }
}
impl std::ops::Index<usize> for CellGrid {
    type Output = CellRow;
    #[inline]
    fn index(&self, y: usize) -> &CellRow {
        self.get(y).expect("row out of bounds")
    }
}
impl std::ops::IndexMut<usize> for CellGrid {
    fn index_mut(&mut self, y: usize) -> &mut CellRow {
        if self.edited() == Some(y) {
            &mut self.edit.as_mut().unwrap().1
        } else {
            self.base_mut(y)
        }
    }
}

#[derive(Default)]
struct FrameCells {
    cells: CellGrid,
    scroll_spare: Option<(CellGrid, Arc<[CellRow]>, Arc<[CellRow]>)>,
    above: Arc<[CellRow]>,
    below: Arc<[CellRow]>,
    columns: u16,
    offset: u64,
    foreground: [u8; 3],
    background: [u8; 3],
    input_range: (i32, i32),
    cursor_row: Option<u16>,
    spare_cursor: Option<CellRow>,
    published: Option<Arc<FrameLayers>>,
}
impl FrameCells {
    fn publish(&mut self, images: &Arc<[crate::graphics::Placement]>) -> Arc<FrameLayers> {
        if let Some(old) = &self.published
            && Arc::ptr_eq(images, &old.images)
            && Arc::ptr_eq(&self.above, &old.above)
            && Arc::ptr_eq(&self.below, &old.below)
        {
            return old.clone();
        }
        self.published.insert(Arc::new(FrameLayers {
            images: images.clone(),
            above: self.above.clone(),
            below: self.below.clone(),
        })).clone()
    }
}
// A capture lives only for the synchronous rp_frame call. On a full
// update, borrow all slots once per block rather than rechecking both
// Arc owners on every row. Incremental updates still touch dirty rows only.
#[derive(Default)]
struct Capture<'a> {
    cache: Option<&'a mut FrameCells>,
    slots: Vec<&'a mut CellRow>,
    above: usize,
    columns: u16,
}
impl Capture<'_> {
    unsafe extern "C" fn begin(
        userdata: *mut c_void, frame: *const RawFrame, input_start: i32, input_end: i32,
    ) -> u8 {
        let capture = unsafe { &mut *userdata.cast::<Self>() };
        let f = unsafe { &*frame };
        let out = capture.cache.take().expect("one begin per capture");
        // Ghostty's dirty iterator includes full redraws for palette and
        // screen changes. Our resolved colors, viewport and input flags
        // (including bit 30 on cursor motion) must agree independently.
        let input_range = (input_start, input_end);
        let incremental = out.columns == f.columns
            && out.offset == f.scroll_offset
            && out.cells.len() == usize::from(f.rows)
            && out.above.len() == usize::from(f.overscan_above)
            && out.below.len() == usize::from(f.overscan_below)
            && out.foreground == f.foreground && out.background == f.background
            && out.input_range == input_range;
        // Don't retain the sides while recapturing or rotating their storage.
        if !incremental {
            out.published = None;
        }
        // During sustained scrolling the receiver typically still owns
        // the last frame, but has released the one before it. Alternate
        // buffers only on a full recapture: never use the spare's contents
        // as a base for a dirty-row update. COW still protects slow readers.
        if out.offset != f.scroll_offset && out.columns == f.columns
            && out.cells.len() == usize::from(f.rows)
            && (usize::from(f.rows) + out.above.len() + out.below.len())
                .saturating_mul(usize::from(f.columns)) <= 32 * 1024
        {
            if let Some((cells, above, below)) = &mut out.scroll_spare {
                std::mem::swap(cells, &mut out.cells);
                std::mem::swap(above, &mut out.above);
                std::mem::swap(below, &mut out.below);
            } else {
                out.scroll_spare = Some((out.cells.clone(), out.above.clone(), out.below.clone()));
            }
        } else {
            out.scroll_spare = None;
        }
        if !incremental {
            out.spare_cursor = None;
            if out.cells.len() != usize::from(f.rows) {
                out.cells = vec![CellRow::default(); usize::from(f.rows)].into();
            }
            if out.above.len() != usize::from(f.overscan_above) {
                out.above = vec![CellRow::default(); usize::from(f.overscan_above)].into();
            }
            if out.below.len() != usize::from(f.overscan_below) {
                out.below = vec![CellRow::default(); usize::from(f.overscan_below)].into();
            }
            out.columns = f.columns;
            out.offset = f.scroll_offset;
            out.foreground = f.foreground;
            out.background = f.background;
            out.input_range = input_range;
        }
        out.cursor_row = (incremental && f.cursor_has_position != 0).then_some(f.cursor_y);
        if incremental {
            capture.cache = Some(out);
        } else {
            capture.columns = f.columns;
            capture.above = out.above.len();
            capture.slots.reserve_exact(out.above.len() + out.cells.len() + out.below.len());
            capture.slots.extend(Arc::make_mut(&mut out.above));
            if let Some((y, row)) = out.cells.edit.take() {
                *out.cells.base_mut(y) = row;
            }
            for block in Arc::make_mut(&mut out.cells.blocks) {
                capture.slots.extend(Arc::make_mut(block));
            }
            capture.slots.extend(Arc::make_mut(&mut out.below));
        }
        u8::from(incremental)
    }
    unsafe extern "C" fn row(userdata: *mut c_void, y: i32) -> *mut c_void {
        let capture = unsafe { &mut *userdata.cast::<Self>() };
        let Some(out) = capture.cache.as_deref_mut() else {
            let i = capture.above.wrapping_add_signed(y as isize);
            return match capture.slots.get_mut(i) {
                Some(slot) => Self::reset(slot, capture.columns, None),
                None => ptr::null_mut(),
            };
        };
        let rows = out.cells.len();
        if y < 0 || y as usize >= rows {
            out.published = None;
        }
        let slot = if y < 0 {
            let i = out.above.len().checked_sub(y.unsigned_abs() as usize);
            i.and_then(|i| Arc::make_mut(&mut out.above).get_mut(i))
        } else if (y as usize) < rows && out.cursor_row == Some(y as u16) {
            Some(out.cells.cursor_row(y as usize))
        } else if (y as usize) < rows {
            Some(&mut out.cells[y as usize])
        } else {
            Arc::make_mut(&mut out.below).get_mut(y as usize - rows)
        };
        let Some(slot) = slot else { return ptr::null_mut() };
        let cursor = y >= 0 && out.cursor_row == Some(y as u16);
        Self::reset(slot, out.columns, cursor.then_some(&mut out.spare_cursor))
    }
    fn reset(slot: &mut CellRow, columns: u16, cursor: Option<&mut Option<CellRow>>) -> *mut c_void {
        // Short lines and blank picture backgrounds seldom need a full
        // viewport's width of storage. The last captured prefix is only
        // an allocation hint: Vec grows normally when a line gets longer.
        let capacity = if slot.extra == 0 {
            usize::from(columns)
        } else {
            (usize::from(slot.columns - slot.extra) + 1).min(usize::from(columns))
        };
        if let Some(cursor) = cursor
            && slot.cells.is_empty() && slot.simple.is_empty()
            && Arc::strong_count(slot) > 1
        {
            // This count only decides whether to try swapping storage.
            // An independent reader may still hold either allocation.
            std::mem::swap(slot, cursor.get_or_insert_with(CellRow::default));
        }
        // We overwrite the whole row. If another strong or weak owner
        // remains, start afresh instead of cloning any old cells.
        let line = if let Some(exclusive) = Arc::get_mut(slot) {
            exclusive
        } else {
            *slot = CellRow::default();
            Arc::get_mut(slot).expect("fresh row")
        };
        line.cells.clear();
        line.simple.clear();
        line.links.reset();
        line.ascii.1.text.clear();
        line.ascii.1.columns = 0;
        line.capacity_hint = capacity as u16;
        line.extra = 0;
        line.columns = columns;
        line.expanded.take();
        // rp_frame only uses this pointer before the next row().
        ptr::from_mut(line).cast()
    }
}
// Keep formatting and its argument storage off every successful VT,
// input and render call, including calls from the graphics module.
#[inline]
pub(crate) fn check(code: i32, action: &str) -> Result<()> {
    #[cold]
    #[inline(never)]
    fn failure(code: i32, action: &str) -> anyhow::Error {
        anyhow::anyhow!("libghostty {action} failed (result {code})")
    }
    if code == 0 { Ok(()) } else { Err(failure(code, action)) }
}

/// Single ASCII characters can borrow immutable storage across every terminal
/// and frame. Everything else owns its full UTF-8 cluster, never Ghostty data.
fn cell_text(points: &[u32]) -> Cow<'static, str> {
    static ASCII: [u8; 128] = {
        let mut bytes = [0; 128];
        let mut i = 0;
        while i < bytes.len() {
            bytes[i] = i as u8;
            i += 1;
        }
        bytes
    };
    // Validate the whole ASCII sequence at compile time, not a separate
    // one-byte UTF-8 slice for every resolved glyph.
    const TEXT: &str = match std::str::from_utf8(&ASCII) {
        Ok(text) => text,
        Err(_) => panic!("invalid ASCII table"),
    };
    match points {
        [] | [0x10eeee, ..] => Cow::Borrowed(""),
        &[cp] if cp < 128 => {
            let i = cp as usize;
            Cow::Borrowed(&TEXT[i..=i])
        }
        _ => Cow::Owned(points.iter().map(|&cp| char::from_u32(cp).unwrap_or('\u{fffd}')).collect()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub x: u16,
    pub y: u16,
    pub text: Cow<'static, str>,
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub attributes: u32,
    pub width: u8,
    // Immutable destinations don't need string capacity in every cell.
    pub hyperlink: Option<Box<str>>,
    pub underline_style: u8,
    pub underline_color: u32,
}
#[derive(Debug)]
pub struct Frame {
    pub columns: u16,
    pub rows: u16,
    pub cursor: Option<(u16, u16)>,
    /// Viewport position even when the application hides its cursor glyph.
    pub cursor_position: Option<(u16,u16)>,
    pub cursor_style: u8,
    pub cursor_blinking: bool,
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub cells: CellGrid,
    pub scroll_total: u64,
    pub scroll_offset: u64,
    pub scroll_visible: u64,
    pub input_flags: u8,
    pub next_image_delay_ms:Option<u64>,
    pub image_cell_width: u32,
    pub image_cell_height: u32,
    pub layers: Arc<FrameLayers>,
}
/// Layers not owned by the visible text grid. A cursor edit can publish
/// all three by sharing one owner, without copying any rows or pixels.
#[derive(Clone, Debug, Default)]
pub struct FrameLayers {
    pub images: Arc<[crate::graphics::Placement]>,
    /// Scrollback rows just above the viewport, top to bottom (nearest last),
    /// for smooth sub-line scrolling. Cells keep `y` 0 within their row.
    pub above: Arc<[CellRow]>,
    /// Rows just below the viewport while scrolled back, top to bottom.
    pub below: Arc<[CellRow]>,
}
impl std::ops::Deref for Frame {
    type Target = FrameLayers;
    fn deref(&self) -> &FrameLayers { &self.layers }
}
impl Frame {
    pub fn text(&self) -> String {
        self.cells.rows()
            .map(|row| {
                row.iter()
                    .filter(|c| c.width > 0)
                    .map(|c| if c.text.is_empty() { " " } else { &c.text })
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_owned()
    }
    /// ANSI output is only a diagnostic renderer; Android will draw these cells itself.
    pub fn ansi(&self, local_cols: u16, local_rows: u16) -> Vec<u8> {
        use std::fmt::Write;
        let mut s = String::from("\x1b[?25l\x1b[0m\x1b[2J\x1b[H");
        for c in self.cells.iter() {
            if c.x >= local_cols || c.y >= local_rows || c.width == 0 {
                continue;
            }
            let (fg, bg) = if c.attributes & 8 != 0 {
                (c.background, c.foreground)
            } else {
                (c.foreground, c.background)
            };
            let _ = write!(
                s,
                "\x1b[{};{}H\x1b[0;38;2;{};{};{};48;2;{};{};{}m",
                c.y + 1,
                c.x + 1,
                fg[0],
                fg[1],
                fg[2],
                bg[0],
                bg[1],
                bg[2]
            );
            for (mask, code) in [(1, 1), (2, 3), (4, 2), (16, 8), (32, 9), (64, 4)] {
                if c.attributes & mask != 0 {
                    let _ = write!(s, "\x1b[{code}m");
                }
            }
            if c.text.is_empty() {
                s.push(' ');
            } else {
                s.push_str(&c.text);
            }
        }
        s.push_str("\x1b[0m");
        if let Some((x, y)) = self
            .cursor
            .filter(|(x, y)| *x < local_cols && *y < local_rows)
        {
            let _ = write!(s, "\x1b[{};{}H\x1b[?25h", y + 1, x + 1);
        }
        s.into_bytes()
    }
}

pub struct Terminal {
    handle: NonNull<c_void>,
    _owner_thread: PhantomData<Rc<()>>,
    images:crate::graphics::Images,
    frame_cells: FrameCells,
    graphics_clock:std::time::Instant,
    render_hold:Option<(u64,u64)>,
}
impl Drop for Terminal {
    fn drop(&mut self) {
        unsafe {
            rp_free(self.handle.as_ptr());
        }
    }
}
impl Terminal {
    pub fn new(columns: u16, rows: u16) -> Result<Self> {
        ensure!(
            columns > 0 && rows > 0,
            "terminal dimensions must be positive"
        );
        crate::graphics::init()?;
        let mut handle = ptr::null_mut();
        check(unsafe { rp_new(columns, rows, &mut handle) }, "create")?;
        Ok(Self {
            handle: NonNull::new(handle).context("null terminal")?,
            frame_cells: FrameCells::default(),
            _owner_thread: PhantomData,images:Default::default(),graphics_clock:std::time::Instant::now(),render_hold:None,
        })
    }
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize)> {
        crate::graphics::init()?;
        let mut handle = ptr::null_mut();
        let mut offset = 0;
        check(
            unsafe { rp_decode(bytes.as_ptr(), bytes.len(), &mut handle, &mut offset) },
            "decode snapshot",
        )?;
        Ok((
            Self {
                handle: NonNull::new(handle).context("null decoded terminal")?,
                frame_cells: FrameCells::default(),
                _owner_thread: PhantomData,images:Default::default(),graphics_clock:std::time::Instant::now(),render_hold:None,
            },
            offset,
        ))
    }
    fn decode_ready(bytes:&[u8])->Result<(Self,usize)> {
        crate::graphics::init()?;
        let mut handle=ptr::null_mut();let mut consumed=0;
        check(unsafe {rp_decode_ready(bytes.as_ptr(),bytes.len(),&mut handle,&mut consumed)},"decode snapshot READY")?;
        Ok((Self {handle:NonNull::new(handle).context("null decoded terminal")?,
            frame_cells: FrameCells::default(),
            _owner_thread:PhantomData,images:Default::default(),graphics_clock:std::time::Instant::now(),render_hold:None},consumed))
    }
    fn decode_next(&mut self,bytes:&[u8])->Result<(usize,bool)> {
        let mut consumed=0;let mut finished=0;
        check(unsafe {rp_decode_next(self.handle.as_ptr(),bytes.as_ptr(),bytes.len(),&mut consumed,&mut finished)},"decode snapshot history")?;
        Ok((consumed,finished!=0))
    }
    // One callback batch per parser stop, including a retained/fresh
    // pair. Most writes never notify; materialize a queue only from the
    // callback, not a three-word Vec for each empty graphics stop.
    #[inline(always)]
    fn step(&mut self, bytes: &[u8], tail: &[u8], batch: &mut Option<Notifications>) -> Result<usize> {
        unsafe extern "C" fn apc(userdata: *mut c_void, kind: u8, bytes: *const u8, len: usize) {
            // Synchronous callback, borrowed bytes copied before native code returns.
            unsafe {
                let batch = &mut *userdata.cast::<Option<Notifications>>();
                let events = batch.get_or_insert_with(Vec::new);
                if kind==1 {events.retain(|(kind,_)|*kind!=1);}
                let data=if len==0 {Vec::new()} else {std::slice::from_raw_parts(bytes,len).to_vec()};
                events.push((kind,data));
            }
        }
        debug_assert!(batch.is_none());
        let suffix = RawTail { bytes: tail.as_ptr(), len: tail.len() };
        // No input or callback pointers survive the synchronous write.
        let Progress { consumed, status } = unsafe {
            rp_write(
                self.handle.as_ptr(), bytes.as_ptr(), bytes.len(),
                if tail.is_empty() { ptr::null() } else { &suffix },
                apc, ptr::from_mut(batch).cast(),
            )
        };
        check(status, "write VT")?;
        ensure!(
            consumed > 0 && consumed <= bytes.len() + tail.len(),
            "Ghostty parser made no progress"
        );
        Ok(consumed)
    }
    pub fn write(&mut self, mut bytes: &[u8]) -> Result<()> {
        // This API does not return notifications. Keep disposal of
        // nonempty batches separate from the normal empty stop loop.
        #[inline(never)]
        fn release(events: Notifications) { drop(events); }
        while !bytes.is_empty() {
            let mut events = None;
            let n = self.step(bytes, &[], &mut events)?;
            if let Some(events) = events { release(events); }
            bytes = &bytes[n..];
        }
        Ok(())
    }
    pub fn resize(&mut self, cols: u16, rows: u16, cw: u32, ch: u32) -> Result<()> {
        ensure!(cols > 0 && rows > 0, "invalid resize");
        check(
            unsafe { rp_resize(self.handle.as_ptr(), cols, rows, cw, ch) },
            "resize",
        )
    }
    fn buffer(&mut self, encode: bool) -> Result<Vec<u8>> {
        let mut bytes = ptr::null_mut();
        let mut len = 0;
        let code = unsafe {
            if encode {
                rp_encode(self.handle.as_ptr(), &mut bytes, &mut len)
            } else {
                rp_text(self.handle.as_ptr(), &mut bytes, &mut len)
            }
        };
        check(code, if encode { "encode snapshot" } else { "format" })?;
        let result = if len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(bytes, len) }.to_vec()
        };
        unsafe {
            rp_bytes_free(bytes, len);
        }
        Ok(result)
    }
    pub fn text(&mut self) -> Result<String> {
        Ok(String::from_utf8(self.buffer(false)?)?)
    }
    pub fn encode(&mut self) -> Result<Vec<u8>> {
        self.buffer(true)
    }
    pub fn input_flags(&mut self) -> Result<u8> {
        let mut flags=0;check(unsafe {rp_input_flags(self.handle.as_ptr(),&mut flags)},"input modes")?;Ok(flags)
    }
    pub fn wheel(&mut self,down: bool,col: i32,row: i32,cw: u32,ch: u32) -> Result<Vec<u8>> {
        let mut bytes=[0u8;64];let mut len=0;
        check(unsafe {rp_wheel(self.handle.as_ptr(),i32::from(down),col,row,cw,ch,bytes.as_mut_ptr(),bytes.len(),&mut len)},"wheel encoding")?;
        ensure!(len<=bytes.len(),"mouse encoder exceeded buffer");Ok(bytes[..len].to_vec())
    }
    /// Encode a pointer event at an exact pixel: phase 0 is a whole click, 1 press, 2 release,
    /// 3 motion with the button held. Programs that asked for pixel reports get the pixel.
    pub fn pointer(&mut self,button: i32,phase: i32,x: f32,y: f32,cw: u32,ch: u32) -> Result<Vec<u8>> {
        let mut bytes=[0u8;128];let mut len=0;
        check(unsafe {rp_pointer(self.handle.as_ptr(),button,phase,x,y,cw,ch,bytes.as_mut_ptr(),bytes.len(),&mut len)},"pointer encoding")?;
        ensure!(len<=bytes.len(),"mouse encoder exceeded buffer");Ok(bytes[..len].to_vec())
    }
    /// Encode a whole tap atomically using the application's negotiated mouse mode.
    pub fn click(&mut self,col: i32,row: i32,cw: u32,ch: u32) -> Result<Vec<u8>> {
        let mut bytes=[0u8;128];let mut len=0;
        check(unsafe {rp_click(self.handle.as_ptr(),col,row,cw,ch,bytes.as_mut_ptr(),bytes.len(),&mut len)},"click encoding")?;
        ensure!(len<=bytes.len(),"mouse encoder exceeded buffer");Ok(bytes[..len].to_vec())
    }
    pub fn scroll_viewport(&mut self, lines: i32) {
        unsafe { rp_scroll(self.handle.as_ptr(), lines, 0) };
    }
    pub fn command_text(&mut self,col:u16,row:u16,output:bool)->Result<Option<String>> {
        let mut bytes=ptr::null_mut();let mut len=0;
        let code=unsafe {rp_command_text(self.handle.as_ptr(),col,row,output as i32,&mut bytes,&mut len)};
        // GHOSTTY_NO_VALUE means this location has no matching command/output.
        if code== -4 {return Ok(None);}
        check(code,"select semantic command")?;
        let data=if len==0 {Vec::new()} else {unsafe {std::slice::from_raw_parts(bytes,len)}.to_vec()};
        unsafe {rp_bytes_free(bytes,len)};
        let text=String::from_utf8(data)?;
        ensure!(text.len()<=262144,"Command is too large to copy (256 KiB limit)");
        Ok(Some(text))
    }
    pub fn scroll_prompts(&mut self,prompts: i32) {
        unsafe {rp_scroll_prompts(self.handle.as_ptr(),prompts)};
    }
    pub fn scroll_to_bottom(&mut self) {
        unsafe { rp_scroll(self.handle.as_ptr(), 0, 1) };
    }
    /// Keep the previous complete screen during DEC synchronized output.
    /// A missing reset must not freeze the display indefinitely.
    pub fn render_ready(&mut self) -> Result<bool> {
        self.check_render_hold(|clock| clock.elapsed().as_millis() as u64)
    }
    #[cfg(test)]
    fn render_ready_at(&mut self, now: u64) -> Result<bool> {
        self.check_render_hold(|_| now)
    }
    fn check_render_hold(&mut self, now_ms: impl FnOnce(&std::time::Instant) -> u64) -> Result<bool> {
        let mut held = 0;
        let mut generation = 0;
        check(unsafe {
            rp_render_hold_state(self.handle.as_ptr(), &mut held, &mut generation)
        }, "render hold")?;
        if held == 0 {
            self.render_hold = None;
            return Ok(true);
        }
        // Only synchronized output has a timeout. The frame's animation
        // clock is sampled independently when we actually render it.
        let now = now_ms(&self.graphics_clock);
        let start = match self.render_hold {
            Some((epoch, start)) if epoch == generation => start,
            _ => {
                self.render_hold = Some((generation, now));
                now
            }
        };
        Ok(now.saturating_sub(start) >= 1000)
    }
    pub fn frame(&mut self) -> Result<Frame> {
        let clock = self.graphics_clock;
        self.frame_with_clock(|| clock.elapsed().as_millis() as u64)
    }
    #[cfg(test)]
    pub(crate) fn frame_at(&mut self, now: u64) -> Result<Frame> {
        self.frame_with_clock(|| now)
    }
    fn frame_with_clock(&mut self, clock: impl FnOnce() -> u64) -> Result<Frame> {
        let (generation, next_image_delay_ms) = crate::graphics::tick_images(self.handle.as_ptr(), clock)?;
        unsafe extern "C" fn plain(
            userdata: *mut c_void, ascii: *const u8, prefix: u64, batch: RawBatch,
            runs: *const GlyphRun, len: usize,
        ) {
            let RawBatch { attributes, y, len: ascii_len } = batch;
            // No pointer escapes the callback. The complete prefix
            // appearance is laid out as native width and two RGB triples.
            let line = unsafe { &mut *userdata.cast::<CellLine>() };
            let mut runs = unsafe { std::slice::from_raw_parts(runs, len) };
            if runs.is_empty() || (line.cells.is_empty() && line.simple.is_empty() && line.ascii().is_none()) {
                let bytes = prefix.to_ne_bytes();
                let mut columns = u16::from_ne_bytes(bytes[..2].try_into().unwrap());
                if let Some((first, rest)) = runs.split_first()
                    && first.codepoint == 0 && first.width == 1
                {
                    columns += first.repeat;
                    runs = rest;
                }
                if columns != 0 {
                    let (row, lead) = &mut line.ascii;
                    *row = y;
                    lead.columns = columns;
                    lead.foreground = bytes[2..5].try_into().unwrap();
                    lead.background = bytes[5..].try_into().unwrap();
                    lead.attributes = attributes;
                    lead.text.extend_from_slice(unsafe {
                        std::slice::from_raw_parts(ascii, usize::from(ascii_len))
                    });
                    if columns == line.columns {
                        line.extra = (columns - ascii_len).saturating_sub(1);
                    }
                }
            }
            if !runs.is_empty() {
                append_runs(line, y, runs, prefix, attributes);
            }
        }
        // Keep the full prefix word intact across allocation/copy.
        // No RGB unpacking for the common empty run list.
        #[inline(never)]
        fn append_runs(
            line: &mut CellLine, y: u16, runs: &[GlyphRun], prefix: u64, attributes: u32,
        ) {
            let bytes = prefix.to_ne_bytes();
            let foreground = bytes[2..5].try_into().unwrap();
            let background = bytes[5..].try_into().unwrap();
            // After the first rich glyph this row cannot go back to
            // compact storage. Consume a whole compact span without
            // constructing text or entering the general expansion loop.
            let mut rest = runs;
            if line.cells.is_empty() {
                let mut start = line.prefix_len() + line.simple.len() as u16;
                while let Some((run, next)) = rest.split_first() {
                    if run.width != 1 || run.codepoint >= 128 {
                        line.promote();
                        break;
                    }
                    let glyph = AsciiCell {
                        attributes, foreground, background, byte: run.codepoint as u8, underline_style: 0,
                    };
                    start += run.repeat;
                    let trailing = run.codepoint == 0 && start == line.columns;
                    if trailing { line.extra = run.repeat - 1; }
                    line.push_simple(y, glyph, if trailing { 1 } else { run.repeat });
                    rest = next;
                }
            }
            if !rest.is_empty() {
                append_rich_runs(line, y, rest, foreground, background, attributes);
            }
        }
        #[inline(never)]
        fn append_rich_runs(
            line: &mut CellLine, y: u16, runs: &[GlyphRun],
            foreground: [u8; 3], background: [u8; 3], attributes: u32,
        ) {
            let prefix = line.prefix_len();
            for run in runs {
                let start = prefix + line.cells.len() as u16;
                let trailing = run.codepoint == 0 && run.width == 1 && run.repeat > 1
                    && start.checked_add(run.repeat) == Some(line.columns);
                let out = &mut line.cells;
                let make = |x, text| Cell {
                    x, y, text, foreground, background, attributes, width: run.width,
                    hyperlink: None, underline_style: 0, underline_color: 0,
                };
                if trailing {
                    out.push(make(start, Cow::Borrowed("")));
                    line.extra = run.repeat - 1;
                    continue;
                }
                let text = if run.codepoint == 0 {
                    Cow::Borrowed("")
                } else {
                    cell_text(&[run.codepoint])
                };
                match text {
                    Cow::Borrowed(glyph) => out.extend(
                        (0..run.repeat).map(|i| make(start + i, Cow::Borrowed(glyph)))
                    ),
                    owned => {
                        for i in 1..run.repeat {
                            out.push(make(start + i - 1, owned.clone()));
                        }
                        out.push(make(start + (run.repeat - 1), owned));
                    }
                }
            }
        }
        unsafe extern "C" fn compact(
            userdata: *mut c_void, info: *const RawCompact, frame: *const RawFrame,
            prefix: *const u8, cells: *const AsciiCell, target: *const u8,
        ) {
            let RawCompact { flags, y, start, len, link_x, link_len, uri_len } = unsafe { *info };
            let (start, len) = (usize::from(start), usize::from(len));
            // The shim has proved the full row, including all trailing
            // blanks. Only the initialized portions of its buffers are read.
            let line = unsafe { &mut *userdata.cast::<CellLine>() };
            let f = unsafe { &*frame };
            line.ascii.0 = y;
            if start != 0 {
                let a = &mut line.ascii.1;
                a.foreground = f.foreground;
                a.background = f.background;
                a.attributes = flags;
                a.columns = start as u16;
                a.text.extend_from_slice(unsafe { std::slice::from_raw_parts(prefix, start) });
            }
            line.simple.extend_from_slice(unsafe { std::slice::from_raw_parts(cells, len) });
            line.extra = f.columns - (start + len) as u16;
            if uri_len != 0 {
                let bytes = unsafe { std::slice::from_raw_parts(target, usize::from(uri_len)) };
                line.links.single(link_x, link_x + link_len, bytes);
            }
        }
        unsafe extern "C" fn cell(
            userdata: *mut c_void, raw: *const RawCell,
            points: *const u32, len: usize, uri: *const u8, uri_len: usize,
        ) {
            // SAFETY: the shim supplies a live, exclusive row and a complete
            // descriptor. Nonempty side buffers last for this callback only.
            let line = unsafe { &mut *userdata.cast::<CellLine>() };
            let RawCell {
                attributes, underline_color, x, y, foreground, background, width, underline_style,
            } = unsafe { *raw };
            let points = if len == 0 { &[] } else {
                unsafe { std::slice::from_raw_parts(points, len) }
            };
            if uri_len != 0 {
                line.record_link(x, width, unsafe { std::slice::from_raw_parts(uri, uri_len) });
            }
            if line.cells.is_empty() && width == 1 && underline_style <= 1 && underline_color == 0
                && matches!(points, [] | [1..=127])
            {
                let byte = points.first().copied().unwrap_or(0) as u8;
                line.push_simple(y, AsciiCell {
                    attributes, foreground, background, byte, underline_style,
                }, 1);
                return;
            }
            if line.cells.is_empty() { line.promote(); }
            line.cells.push(Cell {
                x, y, text: cell_text(points), foreground, background, attributes, width, hyperlink: None,
                underline_style, underline_color,
            });
        }
        static CALLBACKS: FrameCallbacks = FrameCallbacks {
            begin: Capture::begin, row: Capture::row, plain, cell, compact,
        };
        let mut raw = RawFrame::default();
        // The callbacks run synchronously and never retain row pointers.
        // Update in place; only allocate an empty cache after an error.
        let status = unsafe {
            let mut capture = Capture { cache: Some(&mut self.frame_cells), ..Capture::default() };
            rp_frame(
                self.handle.as_ptr(),
                &mut raw,
                &CALLBACKS,
                ptr::from_mut(&mut capture).cast(),
            )
        };
        if status != 0 {
            self.frame_cells = FrameCells::default();
            check(status, "render state")?;
        }
        let (image_cell_width,image_cell_height,images)=self.images.frame(self.handle.as_ptr(), raw.columns, raw.rows, generation)?;
        let next_image_delay_ms=next_image_delay_ms.filter(|_|!images.is_empty());
        Ok(Frame {
            columns: raw.columns,
            rows: raw.rows,
            cursor: (raw.cursor_visible != 0).then_some((raw.cursor_x, raw.cursor_y)),
            cursor_position: (raw.cursor_has_position != 0).then_some((raw.cursor_x,raw.cursor_y)),
            cursor_style: raw.cursor_style,
            cursor_blinking: raw.cursor_blinking != 0,
            foreground: raw.foreground,
            background: raw.background,
            scroll_total: raw.scroll_total,
            scroll_offset: raw.scroll_offset,
            scroll_visible: raw.scroll_visible,
            input_flags: raw.input_flags,
            cells: self.frame_cells.cells.clone(),
            layers: self.frame_cells.publish(images),
            image_cell_width,image_cell_height,next_image_delay_ms,
        })
    }
    fn theme(&mut self, event: &Value) -> Result<()> {
        for (which, name) in ["foreground", "background", "cursor"].iter().enumerate() {
            let rgb = event
                .get(*name)
                .filter(|v| !v.is_null())
                .map(|v| color(v.as_str().context("theme color must be text")?))
                .transpose()?;
            check(
                unsafe {
                    rp_color(
                        self.handle.as_ptr(),
                        which as i32,
                        rgb.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
                    )
                },
                "set theme color",
            )?;
        }
        check(
            unsafe { rp_color(self.handle.as_ptr(), 3, ptr::null()) },
            "reset palette",
        )?;
        if let Some(entries) = event.get("palette").filter(|v| !v.is_null()) {
            for entry in entries.as_array().context("palette must be an array")? {
                let (index, rgb) = entry
                    .as_str()
                    .context("palette entry must be text")?
                    .split_once('=')
                    .context("palette entry needs index=color")?;
                let index = index.parse::<u8>()?;
                let rgb = color(rgb)?;
                check(
                    unsafe { rp_palette(self.handle.as_ptr(), index, rgb.as_ptr()) },
                    "set palette color",
                )?;
            }
        }
        Ok(())
    }
}
fn color(s: &str) -> Result<[u8; 3]> {
    let s = s.strip_prefix('#').unwrap_or(s);
    ensure!(s.len() == 6 && s.is_ascii(), "invalid RGB color");
    Ok([
        u8::from_str_radix(&s[0..2], 16)?,
        u8::from_str_radix(&s[2..4], 16)?,
        u8::from_str_radix(&s[4..6], 16)?,
    ])
}

pub struct Replica {
    nonce: u64,
    snapshot: SnapshotBuffer,
    terminal: Option<Terminal>,
    pub events: Vec<Value>,
    /// The newest frame number a picture sender announced and that has not been acknowledged.
    pub cast_frame: Option<u64>,
    stop_at_frames: bool,
    stopped: bool,
    unread: Vec<u8>,
    pub snapshot_bytes: usize,
    pub clipboard_write: Option<String>,
}
impl Replica {
    pub fn new(nonce: u64) -> Self {
        Self {
            nonce,
            snapshot: SnapshotBuffer::default(),
            terminal: None,
            events: Vec::new(),
            cast_frame: None,
            stop_at_frames: false,
            stopped: false,
            unread: Vec::new(),
            snapshot_bytes: 0,
            clipboard_write: None,
        }
    }
    pub fn ready(&self) -> bool {
        self.terminal.is_some()
    }
    pub fn terminal(&mut self) -> Result<&mut Terminal> {
        self.terminal.as_mut().context("snapshot is incomplete")
    }
    pub fn snapshot_complete(&self)->bool {self.snapshot_bytes>0}
    pub fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        if !self.snapshot_complete() {
            self.snapshot.append(bytes)?;
            while let Some(step)=self.snapshot.next_step()? {
                let input=self.snapshot.input(step);
                let consumed=if step.ready {
                    let (terminal,consumed)=Terminal::decode_ready(input)?;
                    self.terminal=Some(terminal);consumed
                } else {
                    let (consumed,finished)=self.terminal.as_mut().context("snapshot READY missing")?.decode_next(input)?;
                    ensure!(finished==step.finish,"snapshot FINISH boundary mismatch");
                    consumed
                };
                self.snapshot.advance(step,consumed)?;
                if step.finish {
                    let (total,tail)=self.snapshot.finish();self.snapshot_bytes=total;
                    return self.live(&tail);
                }
            }
            return Ok(());
        }
        self.live(bytes)
    }
    /// Like `feed`, but stops right after a picture sender's frame number and returns true, with
    /// the unread bytes kept for the next call. The screen then holds exactly that frame, so
    /// it can be shown before the next one starts to arrive. Returns false once all is read.
    pub fn feed_frame(&mut self, bytes: &[u8]) -> Result<bool> {
        self.stop_at_frames = true;
        let result = self.feed(bytes);
        self.stop_at_frames = false;
        result.map(|()| std::mem::take(&mut self.stopped))
    }
    fn live(&mut self, bytes: &[u8]) -> Result<()> {
        let held = std::mem::take(&mut self.unread);
        // A stop often leaves just the backslash of ESC \. Keep the
        // two slices separate rather than copying the next picture.
        let (mut head, mut tail) = if held.is_empty() {
            (bytes, &[][..])
        } else {
            (held.as_slice(), bytes)
        };
        while !head.is_empty() {
            if self.stopped {
                self.unread.reserve(head.len() + tail.len());
                self.unread.extend_from_slice(head);
                self.unread.extend_from_slice(tail);
                return Ok(());
            }
            let mut apcs = None;
            let n = self.terminal()?.step(head, tail, &mut apcs)?;
            if n < head.len() {
                head = &head[n..];
            } else {
                head = &tail[n - head.len()..];
                tail = &[];
            }
            let Some(apcs) = apcs else { continue };
            for (kind,apc) in apcs {
                if kind==1 {
                    if let Ok(text)=String::from_utf8(apc) {self.clipboard_write=Some(text);}
                    continue;
                }
                let Ok(apc) = std::str::from_utf8(&apc) else {
                    continue;
                };
                // A picture sender numbers its frames so the viewer can report which one it has shown.
                if let Some(frame) = apc.strip_prefix("rexcast;frame=") {
                    self.cast_frame = frame.parse().ok().or(self.cast_frame);
                    self.stopped = self.stop_at_frames;
                    continue;
                }
                let Some(json) = apc.strip_prefix(&format!("rex1;{};", self.nonce)) else {
                    continue;
                };
                let event: Value =
                    serde_json::from_str(json).context("invalid nonce-matching Rex APC")?;
                match event["type"].as_str() {
                    Some("resize") => {
                        let cols =
                            u16::try_from(event["cols"].as_u64().context("resize cols missing")?)?;
                        let rows =
                            u16::try_from(event["rows"].as_u64().context("resize rows missing")?)?;
                        let cw = u32::try_from(event["cell_width_px"].as_u64().unwrap_or(0))?;
                        let ch = u32::try_from(event["cell_height_px"].as_u64().unwrap_or(0))?;
                        self.terminal()?.resize(cols, rows, cw, ch)?;
                    }
                    Some("theme") => self.terminal()?.theme(&event)?,
                    _ => (),
                }
                ensure!(
                    self.events.len() < 4096,
                    "too many undrained Rex APC events"
                );
                self.events.push(event);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn snapshot_records(bytes:&[u8])->Vec<(u16,usize,usize)> {
        let mut records=Vec::new();let mut start=10;
        while start+10<=bytes.len() {
            let tag=u16::from_le_bytes(bytes[start..start+2].try_into().unwrap());
            let end=start+10+u32::from_le_bytes(bytes[start+2..start+6].try_into().unwrap()) as usize;
            records.push((tag,start,end));start=end;if tag==6 {break;}
        }
        records
    }
    #[test]
    fn renders_ready_prefix_before_history_and_restores_fragmented_history_without_jumping() {
        let mut original=Terminal::new(32,6).unwrap();
        for n in 0..1600 {original.write(format!("history row {n:04}\r\n").as_bytes()).unwrap();}
        original.write(b"CURRENT PROMPT").unwrap();
        let bytes=original.encode().unwrap();let records=snapshot_records(&bytes);
        let ready=records.iter().find(|r|r.0==5).unwrap().2;
        assert!(ready<bytes.len()/4,"fixture must have substantial history after READY");
        let mut replica=Replica::new(7);
        for b in &bytes[..ready] {replica.feed(&[*b]).unwrap();}
        assert!(replica.ready());assert!(!replica.snapshot_complete());
        assert!(replica.terminal().unwrap().frame().unwrap().text().contains("CURRENT PROMPT"));
        let mut anchored=None;
        for chunk in bytes[ready..].chunks(137) {
            replica.feed(chunk).unwrap();
            let terminal=replica.terminal().unwrap();
            let frame=terminal.frame().unwrap();
            if let Some(ref expected)=anchored {assert_eq!(&frame.text(),expected,"prepending history moved the viewport");}
            else if frame.scroll_total>30 {terminal.scroll_viewport(-3);anchored=Some(terminal.frame().unwrap().text());}
        }
        assert!(anchored.is_some());assert!(replica.snapshot_complete());
        assert_eq!(replica.snapshot_bytes,bytes.len());
        assert_eq!(replica.terminal().unwrap().text().unwrap(),original.text().unwrap());
        replica.terminal().unwrap().scroll_to_bottom();
        replica.feed(b" LIVE_AFTER_FINISH").unwrap();
        assert!(replica.terminal().unwrap().frame().unwrap().text().contains("LIVE_AFTER_FINISH"));
    }
    #[test]
    fn incremental_history_checks_crcs_after_the_first_frame_and_never_replays_snapshot_clipboard() {
        let mut original=Terminal::new(32,6).unwrap();
        for n in 0..2000 {original.write(format!("history row {n:04}\r\n").as_bytes()).unwrap();}
        original.write(b"\x1b]52;c;c2VjcmV0\x07current").unwrap();
        let mut bytes=original.encode().unwrap();let records=snapshot_records(&bytes);
        let ready=records.iter().find(|r|r.0==5).unwrap().2;
        let mut invalid_prefix=bytes[..ready].to_vec();invalid_prefix[16]^=1;
        let mut rejected=Replica::new(1);assert!(rejected.feed(&invalid_prefix).is_err());assert!(!rejected.ready());
        let page=records.iter().find(|r|r.0==3 && r.1>ready).unwrap();
        bytes[page.1+6]^=1;
        let mut replica=Replica::new(1);replica.feed(&bytes[..ready]).unwrap();
        assert!(replica.ready());assert!(replica.clipboard_write.is_none());
        assert!(replica.feed(&bytes[ready..]).is_err());
        assert!(!replica.snapshot_complete());assert!(replica.clipboard_write.is_none());
    }
    #[test]
    fn incremental_kitty_pixels_and_history_placements_survive_every_byte_boundary() {
        let mut original=Terminal::new(32,6).unwrap();
        original.write(b"\x1b_Ga=T,f=32,s=2,v=1,i=41,c=2,r=1;/wAA/wD/AP8=\x1b\\").unwrap();
        for n in 0..2000 {original.write(format!("image history {n:04}\r\n").as_bytes()).unwrap();}
        original.write(b"\x1b_Ga=T,f=32,s=2,v=1,i=42,c=2,r=1;/wAA/wD/AP8=\x1b\\").unwrap();
        let bytes=original.encode().unwrap();let records=snapshot_records(&bytes);
        assert!(records.iter().any(|r|r.0==9),"fixture needs late image pixels");
        assert!(records.iter().any(|r|r.0==10),"fixture needs history image placements");
        let mut replica=Replica::new(1);
        let ready=records.iter().find(|r|r.0==5).unwrap().2;
        replica.feed(&bytes[..ready]).unwrap();
        let _=replica.terminal().unwrap().frame().unwrap(); // Cache a frame before image pixels arrive.
        for b in &bytes[ready..] {replica.feed(&[*b]).unwrap();}
        assert!(replica.snapshot_complete());
        let frame=replica.terminal().unwrap().frame().unwrap();
        assert!(frame.images.iter().any(|p|p.image.id==42));
        let terminal=replica.terminal().unwrap();terminal.scroll_viewport(-10000);
        let frame=terminal.frame().unwrap();
        assert!(frame.images.iter().any(|p|p.image.id==41));
    }
    #[test] fn hidden_tui_cursor_keeps_its_input_position_without_becoming_visible() {
        let mut terminal=Terminal::new(40,12).unwrap();
        terminal.write(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[9;3H\x1b[?25l").unwrap();
        let frame=terminal.frame().unwrap();
        assert!(frame.cursor.is_none());assert_eq!(frame.cursor_position,Some((2,8)));
        let mut replica=Replica::new(1);replica.feed(&terminal.encode().unwrap()).unwrap();
        let restored=replica.terminal().unwrap().frame().unwrap();
        assert!(restored.cursor.is_none());assert_eq!(restored.cursor_position,Some((2,8)));
        terminal.write(b"\x1b[?25h").unwrap();let visible=terminal.frame().unwrap();
        assert_eq!(visible.cursor,Some((2,8)));assert_eq!(visible.cursor_position,visible.cursor);
    }
    #[test] fn program_cursor_shapes_and_blink_modes_reach_frames() {
        let mut terminal=Terminal::new(20,5).unwrap();
        for (sequence,style,blinking) in [(b"\x1b[1 q".as_slice(),1,true),(b"\x1b[2 q",1,false),(b"\x1b[3 q",2,true),(b"\x1b[4 q",2,false),(b"\x1b[5 q",0,true),(b"\x1b[6 q",0,false)] {
            terminal.write(sequence).unwrap();let frame=terminal.frame().unwrap();
            assert_eq!((frame.cursor_style,frame.cursor_blinking),(style,blinking));
        }
        terminal.write(b"\x1b[?12h").unwrap();assert!(terminal.frame().unwrap().cursor_blinking);
        terminal.write(b"\x1b[?12l").unwrap();assert!(!terminal.frame().unwrap().cursor_blinking);
        terminal.write(b"\x1b[?25l").unwrap();assert!(terminal.frame().unwrap().cursor.is_none());
    }

    #[test] fn default_cursor_blinks_but_explicit_steady_survives_snapshot_and_reset() {
        let mut terminal=Terminal::new(20,5).unwrap();
        assert!(terminal.frame().unwrap().cursor_blinking);
        for request in [b"\x1b[2 q".as_slice(),b"\x1b[4 q",b"\x1b[6 q"] {
            terminal.write(request).unwrap();assert!(!terminal.frame().unwrap().cursor_blinking);
            let (mut restored,_)=Terminal::decode(&terminal.encode().unwrap()).unwrap();
            assert!(!restored.frame().unwrap().cursor_blinking,"explicit steady request must survive reconnect: {:?}",request);
            restored.write(b"\x1b[0 q").unwrap();assert!(restored.frame().unwrap().cursor_blinking);
            terminal.write(b"\x1b[0 q").unwrap();assert!(terminal.frame().unwrap().cursor_blinking);
        }
        terminal.write(b"\x1b[2 q\x1bc").unwrap();assert!(terminal.frame().unwrap().cursor_blinking);
    }
    #[test] fn osc52_delivers_decoded_text_only_from_live_writes() {
        let mut terminal=Terminal::new(30,6).unwrap();
        terminal.write(b"\x1b]52;c;b2xk\x07").unwrap();
        let mut replica=Replica::new(42);replica.feed(&terminal.encode().unwrap()).unwrap();
        assert!(replica.clipboard_write.is_none(),"snapshot must not repeat clipboard side effects");
        for byte in b"\x1b]52;c;aGVsbG8K8J+mgA==\x1b\\" {replica.feed(&[*byte]).unwrap();}
        assert_eq!(replica.clipboard_write.take().as_deref(),Some("hello\n🦀"));
        replica.feed(b"\x1b]52;c;?\x07").unwrap();
        assert!(replica.clipboard_write.is_none(),"read queries cannot become writes");
        replica.feed(b"\x1b]52;c;!!!!\x07\x1b]52;c;/w==\x07").unwrap();
        assert!(replica.clipboard_write.is_none(),"malformed base64 and non-UTF-8 are ignored");
        replica.feed(b"\x1b]52;p;b25l\x07\x1b]52;c;dHdv\x07").unwrap();
        assert_eq!(replica.clipboard_write.take().as_deref(),Some("two"));
        let large=format!("\x1b]52;c;{}\x07","YWFh".repeat(90000));
        replica.feed(large.as_bytes()).unwrap();assert!(replica.clipboard_write.is_none());
        replica.feed(b"\x1b]52;c;b2s=\x07").unwrap();
        assert_eq!(replica.clipboard_write.take().as_deref(),Some("ok"));
    }
    fn input_rows(frame: &Frame) -> Vec<u16> {
        let mut rows=frame.cells.iter().filter(|c|c.attributes & (1<<30)!=0).map(|c|c.y).collect::<Vec<_>>();
        rows.sort();rows.dedup();rows
    }
    #[test] fn semantic_input_tracks_command_lifecycle_and_only_current_prompt() {
        let mut t=Terminal::new(30,8).unwrap();
        t.write(b"\x1b]133;A\x07$ ").unwrap();
        assert_eq!(t.frame().unwrap().input_flags & 16,0);
        t.write(b"\x1b]133;B\x07").unwrap();
        assert_eq!(input_rows(&t.frame().unwrap()),vec![0]);
        t.write(b"echo hi\x1b]133;C\x07").unwrap();
        assert!(input_rows(&t.frame().unwrap()).is_empty());
        t.write(b"\r\nhi\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07").unwrap();
        assert_eq!(input_rows(&t.frame().unwrap()),vec![2]);
        let snapshot=t.encode().unwrap();let (mut restored,_)=Terminal::decode(&snapshot).unwrap();
        assert_eq!(input_rows(&restored.frame().unwrap()),vec![2]);
        t.write(b"\x1b[?1049h").unwrap();assert!(input_rows(&t.frame().unwrap()).is_empty());
        t.write(b"\x1b[?1049l").unwrap();assert_eq!(input_rows(&t.frame().unwrap()),vec![2]);
    }
    #[test] fn semantic_input_handles_line_limited_and_wrapped_input() {
        let mut t=Terminal::new(10,8).unwrap();
        t.write(b"\x1b]133;A\x07$ \x1b]133;B\x07abcdefghijklmnop").unwrap();
        assert_eq!(input_rows(&t.frame().unwrap()),vec![0,1]);
        t.write(b"\r\n\x1b]133;P;k=c\x07> \x1b]133;B\x07more").unwrap();
        assert_eq!(input_rows(&t.frame().unwrap()),vec![0,1,2]);
        t.write(b"\x1b]133;C\x07\r\n\x1b]133;D\x07\x1b]133;A\x07$ \x1b]133;I\x07x").unwrap();
        assert_eq!(input_rows(&t.frame().unwrap()),vec![3]);
        t.write(b"\r\noutput").unwrap();assert!(input_rows(&t.frame().unwrap()).is_empty());
    }
    #[test] fn semantic_copy_is_available_after_restoring_a_running_command() {
        let mut t=Terminal::new(30,4).unwrap();
        t.write(b"\x1b]133;A\x07$ \x1b]133;B\x07long-task\x1b]133;C\x07\r\none\r\ntwo\r\nthree\r\nfour\r\nfive").unwrap();
        let (mut restored,_)=Terminal::decode(&t.encode().unwrap()).unwrap();
        assert_eq!(restored.frame().unwrap().input_flags & 32,32);
        assert_eq!(restored.command_text(0,1,false).unwrap().as_deref(),Some("long-task"));
    }
    #[test] fn semantic_copy_uses_command_boundaries_and_unwraps_long_commands() {
        let mut t=Terminal::new(20,5).unwrap();
        t.write(b"\x1b]133;A\x07project $ \x1b]133;B\x07echo abcdefghijklmnopqrstuvwxyz\x1b]133;C\x07\r\nfirst\r\nsecond\r\nthird\r\nfourth\r\nfifth\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07").unwrap();
        t.scroll_viewport(-1000);
        assert_eq!(t.command_text(10,0,false).unwrap().as_deref(),Some("echo abcdefghijklmnopqrstuvwxyz"));
        assert_eq!(t.command_text(10,0,true).unwrap().as_deref(),Some("first\nsecond\nthird\nfourth\nfifth"));
        assert_eq!(t.command_text(0,2,false).unwrap().as_deref(),Some("echo abcdefghijklmnopqrstuvwxyz"));
        let (mut restored,_)=Terminal::decode(&t.encode().unwrap()).unwrap();restored.scroll_viewport(-1000);
        assert_eq!(restored.command_text(0,2,true).unwrap().as_deref(),Some("first\nsecond\nthird\nfourth\nfifth"));
    }
    #[test] fn semantic_copy_omits_multiline_prompt_text_and_rejects_unmarked_apps() {
        let mut t=Terminal::new(30,8).unwrap();
        t.write("\x1b]133;A\x07$ \x1b]133;B\x07echo 'λ\r\n\x1b]133;P;k=c\x07> \x1b]133;B\x07🦀'\x1b]133;C\x07\r\nλ\r\n🦀\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07".as_bytes()).unwrap();
        assert_eq!(t.command_text(0,2,false).unwrap().as_deref(),Some("echo 'λ\n🦀'"));
        assert_eq!(t.command_text(0,2,true).unwrap().as_deref(),Some("λ\n🦀"));
        t.write(b"\x1b[?1049hneovim").unwrap();assert!(t.command_text(0,0,true).unwrap().is_none());
        let mut plain=Terminal::new(20,4).unwrap();plain.write(b"$ fake command\r\nfake output").unwrap();
        assert!(plain.command_text(0,1,true).unwrap().is_none());
    }
    #[test] fn prompt_navigation_uses_retained_semantic_boundaries_after_restore() {
        let mut t=Terminal::new(30,4).unwrap();
        for command in 0..8 {
            t.write(format!("\x1b]133;A\x07$ \x1b]133;B\x07command_{command}\x1b]133;C\x07\r\noutput_{command}\r\n\x1b]133;D;0\x07").as_bytes()).unwrap();
        }
        t.write(b"\x1b]133;A\x07$ \x1b]133;B\x07").unwrap();
        let (mut restored,_)=Terminal::decode(&t.encode().unwrap()).unwrap();
        let bottom=restored.frame().unwrap().scroll_offset;
        restored.scroll_prompts(-1);let previous=restored.frame().unwrap();
        assert!(previous.scroll_offset<bottom);assert!(previous.text().starts_with("$ command_"));
        restored.scroll_prompts(-1);let earlier=restored.frame().unwrap();assert!(earlier.scroll_offset<previous.scroll_offset);
        restored.scroll_prompts(1);assert_eq!(restored.frame().unwrap().scroll_offset,previous.scroll_offset);
        restored.write(b"\x1b[?1049hfullscreen").unwrap();restored.scroll_prompts(-1);
        assert_eq!(restored.frame().unwrap().scroll_offset,0);
        let mut plain=Terminal::new(20,4).unwrap();plain.write(b"a\r\nb\r\nc\r\nd\r\ne").unwrap();
        let before=plain.frame().unwrap().scroll_offset;plain.scroll_prompts(-1);assert_eq!(plain.frame().unwrap().scroll_offset,before);
    }
    #[test] fn semantic_input_remains_tappable_when_the_program_hides_the_cursor() {
        let mut t=Terminal::new(20,6).unwrap();
        t.write(b"\x1b]133;A\x07$ \x1b]133;B\x07hello\x1b[?25l").unwrap();
        let frame=t.frame().unwrap();assert!(frame.cursor.is_none());
        assert_eq!(input_rows(&frame),vec![0]);
    }
    #[test] fn semantic_input_survives_prompt_redraws_and_reflow() {
        let mut t=Terminal::new(20,8).unwrap();
        t.write(b"\x1b]133;A\x07$ \x1b]133;B\x07abcdefghijklmnop").unwrap();
        t.resize(10,8,8,16).unwrap();assert_eq!(input_rows(&t.frame().unwrap()),vec![0,1]);
        t.write(b"\r\x1b[1A\x1b]133;P;k=i\x07$ \x1b]133;B\x07redrawn\x1b[K").unwrap();
        assert!(t.frame().unwrap().input_flags & 16!=0);
        t.write(b"\x1b]133;C\x07").unwrap();assert!(input_rows(&t.frame().unwrap()).is_empty());
    }
    #[test] fn semantic_input_is_not_exposed_over_history() {
        let mut t=Terminal::new(20,4).unwrap();
        t.write(b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\n\x1b]133;A\x07$ \x1b]133;B\x07").unwrap();
        assert!(!input_rows(&t.frame().unwrap()).is_empty());
        t.scroll_viewport(-100);assert!(input_rows(&t.frame().unwrap()).is_empty());
        t.scroll_to_bottom();assert!(!input_rows(&t.frame().unwrap()).is_empty());
    }
    #[test]
    fn overscan_rows_carry_scrollback_around_the_viewport_for_smooth_scrolling() {
        let mut terminal = Terminal::new(10, 3).unwrap();
        for i in 0..20 {terminal.write(format!("L{i:02}\r\n").as_bytes()).unwrap();}
        terminal.write(b"END").unwrap();
        let bottom = terminal.frame().unwrap();
        // At the bottom: history above, nothing below; cells stay in the grid.
        assert_eq!(bottom.below.len(), 0);
        assert!(!bottom.above.is_empty() && bottom.above.len() <= 16); // RP_OVERSCAN in native/ghostty_shim.c
        let line = |row: &[Cell]| row.iter().map(|c| &*c.text).collect::<String>();
        assert_eq!(line(bottom.above.last().unwrap()).trim(), "L17", "nearest row above the visible L18, L19, END");
        assert!(bottom.cells.iter().all(|c| c.y < 3));
        assert!(bottom.above.iter().flat_map(|row| row.iter()).all(|c| c.y == 0));
        assert!(bottom.text().contains("END"));
        // Scrolled back: rows below the viewport too, still in order.
        terminal.scroll_viewport(-5);
        let back = terminal.frame().unwrap();
        assert!(!back.below.is_empty());
        let first_visible: String = back.cells.iter().filter(|c| c.y == 0).map(|c| &*c.text).collect();
        let nearest_above = line(back.above.last().unwrap());
        assert_eq!(nearest_above.trim()[1..].parse::<u32>().unwrap() + 1, first_visible.trim()[1..].parse::<u32>().unwrap());
    }
    #[test]
    fn restored_scrollback_scrolls_locally_and_keeps_new_output_anchored() {
        let mut original = Terminal::new(30, 4).unwrap();
        for i in 0..40 {
            original
                .write(format!("HISTORY_{i:03}\r\n").as_bytes())
                .unwrap();
        }
        let snapshot = original.encode().unwrap();
        let (mut terminal, _) = Terminal::decode(&snapshot).unwrap();
        let bottom = terminal.frame().unwrap();
        assert!(bottom.scroll_total > bottom.scroll_visible);
        assert!(bottom.text().contains("HISTORY_039"));
        terminal.scroll_viewport(-10000);
        let top = terminal.frame().unwrap();
        assert_eq!(top.scroll_offset, 0);
        assert!(top.text().contains("HISTORY_000"));
        terminal.write(b"NEW_WHILE_SCROLLED\r\n").unwrap();
        assert!(terminal.frame().unwrap().text().contains("HISTORY_000"));
        terminal.scroll_to_bottom();
        assert!(
            terminal
                .frame()
                .unwrap()
                .text()
                .contains("NEW_WHILE_SCROLLED")
        );
        terminal.write(b"\x1b[?1049hALTERNATE").unwrap();
        terminal.scroll_viewport(-1000);
        let alternate = terminal.frame().unwrap();
        assert_eq!(alternate.scroll_total, alternate.scroll_visible);
        assert!(alternate.text().contains("ALTERNATE"));
    }
    #[test]
    fn restores_binary_snapshot_then_handles_fragmented_vt_and_nonce_apcs() {
        let mut terminal = Terminal::new(40, 6).unwrap();
        terminal
            .write("before \x1b[1;38;2;12;200;90mgreen\x1b[0m λ🦀\r\n".as_bytes())
            .unwrap();
        let snapshot = terminal.encode().unwrap();
        let mut replica = Replica::new(9876543210123456789);
        for byte in &snapshot {
            replica.feed(&[*byte]).unwrap();
        }
        assert_eq!(
            replica.terminal().unwrap().text().unwrap(),
            terminal.text().unwrap()
        );
        let frame = replica.terminal().unwrap().frame().unwrap();
        let g = frame.cells.iter().find(|c| c.text == "g").unwrap();
        assert_eq!(g.foreground, [12, 200, 90]);
        assert_ne!(g.attributes & 1, 0);
        let live = "\x1b_rex1;1;{\"type\":\"resize\",\"cols\":1,\"rows\":1}\x1b\\\x1b_rex1;9876543210123456789;{\"type\":\"resize\",\"cols\":55,\"rows\":9}\x1b\\after 🦀";
        for b in live.as_bytes() {
            replica.feed(&[*b]).unwrap();
        }
        let frame = replica.terminal().unwrap().frame().unwrap();
        assert_eq!((frame.columns, frame.rows), (55, 9));
        assert!(frame.text().contains("after 🦀"));
        assert_eq!(replica.events.len(), 1);
        let theme = "\x1b_rex1;9876543210123456789;{\"type\":\"theme\",\"background\":\"#112233\",\"palette\":[\"2=abcdef\"]}\x1b\\\x1b[32mT";
        replica.feed(theme.as_bytes()).unwrap();
        let frame = replica.terminal().unwrap().frame().unwrap();
        assert_eq!(frame.background, [17, 34, 51]);
        assert_eq!(
            frame
                .cells
                .iter()
                .find(|c| c.text == "T")
                .unwrap()
                .foreground,
            [171, 205, 239]
        );
    }
    #[test]
    fn native_decoder_rejects_corruption_and_truncation() {
        let mut terminal = Terminal::new(20, 4).unwrap();
        terminal.write(b"test").unwrap();
        let mut bytes = terminal.encode().unwrap();
        assert!(Terminal::decode(&bytes[..bytes.len() - 1]).is_err());
        bytes[25] ^= 0x40;
        assert!(Terminal::decode(&bytes).is_err());
    }

    #[test]
    fn snapshot_restores_incomplete_utf8_and_csi_and_alternate_screen() {
        for (prefix, suffix) in [
            (b"\xf0\x9f".as_slice(), b"\xa6\x80".as_slice()),
            (b"\x1b[38;2;12;200;90", b"mX"),
        ] {
            let mut original = Terminal::new(20, 4).unwrap();
            original.write(prefix).unwrap();
            let bytes = original.encode().unwrap();
            let (mut decoded, _) = Terminal::decode(&bytes).unwrap();
            decoded.write(suffix).unwrap();
            original.write(suffix).unwrap();
            assert_eq!(decoded.text().unwrap(), original.text().unwrap());
        }
        let mut original = Terminal::new(20, 4).unwrap();
        original
            .write(b"PRIMARY\x1b[?1049h\x1b[HALTERNATE")
            .unwrap();
        let (mut decoded, _) = Terminal::decode(&original.encode().unwrap()).unwrap();
        assert!(decoded.frame().unwrap().text().contains("ALTERNATE"));
        decoded.write(b"\x1b[?1049l").unwrap();
        assert!(decoded.frame().unwrap().text().contains("PRIMARY"));
    }
    #[test]
    fn ghostty_results_preserve_the_operation_and_signed_code() {
        assert!(check(0, "write VT").is_ok());
        for code in [1, -1, i32::MIN, i32::MAX] {
            let action = String::from("image animation tick");
            let error = check(code, &action).unwrap_err();
            drop(action);
            assert_eq!(error.to_string(), format!("libghostty image animation tick failed (result {code})"));
        }
    }
    #[test]
    fn animation_clock_is_deferred_only_on_a_pristine_graphics_store() {
        let mut t = Terminal::new(12, 3).unwrap();
        t.write(b"hello").unwrap();
        let frame = t.frame_with_clock(|| panic!("empty terminal")).unwrap();
        assert!(frame.images.is_empty());
        t.write(b"\x1b_Ga=T,f=24,s=1,v=1,i=7,q=2;/wAA\x1b\\").unwrap();
        let calls = std::cell::Cell::new(0);
        let clock = || { calls.set(calls.get() + 1); calls.get() };
        t.frame_with_clock(clock).unwrap();
        t.write(b"\r\n\r\n\r\n\r\n\r\n").unwrap();
        assert!(t.frame_with_clock(clock).unwrap().images.is_empty());
        assert_eq!(calls.get(), 2);
        t.write(b"\x1b[?1049h").unwrap();
        t.frame_with_clock(|| panic!("new screen")).unwrap();
        t.write(b"\x1b[?1049l").unwrap();
        t.frame_with_clock(clock).unwrap();
        assert_eq!(calls.get(), 3);
    }
    #[test]
    fn clean_rows_are_shared_but_old_frames_and_pixels_stay_immutable() {
        let mut t = Terminal::new(16, 4).unwrap();
        t.write(b"keep\r\nold").unwrap();
        let first = t.frame().unwrap();
        t.write(b"\rnew").unwrap();
        let second = t.frame().unwrap();
        assert!(Arc::ptr_eq(&first.cells[0], &second.cells[0]));
        assert!(!Arc::ptr_eq(&first.cells[1], &second.cells[1]));
        assert_eq!(first.text(), "keep\nold");
        assert_eq!(second.text(), "keep\nnew");
        t.write(b"\x1b_Ga=T,C=1,f=24,s=1,v=1,i=7,q=2;/wAA\x1b\\").unwrap();
        let picture = t.frame().unwrap();
        assert_eq!(&*picture.images[0].image.rgba, &[255, 0, 0, 255]);
        t.write(b"\x1b_Ga=d,d=I,i=7\x1b\\").unwrap();
        assert!(t.frame().unwrap().images.is_empty());
        assert_eq!(&*picture.images[0].image.rgba, &[255, 0, 0, 255]);
    }
    #[test]
    fn row_blocks_share_untouched_cells_across_boundaries_and_resize() {
        let mut t = Terminal::new(12, 19).unwrap();
        // Keep both old and new cursor positions out of the last block:
        // Ghostty may invalidate both cursor rows on a move.
        t.write(b"old\x1b[19;1Hlast\x1b[8;1H").unwrap();
        let first = t.frame().unwrap();
        t.write(b"\x1b[8;1HA\x1b[9;1HB").unwrap();
        let second = t.frame().unwrap();
        assert!(Arc::ptr_eq(&first.cells.blocks[2], &second.cells.blocks[2]));
        assert_eq!(second.cells.unshared_rows(&first.cells).count(), 16);
        assert_eq!(second.cells.unshared_rows(&second.cells).count(), 0);
        assert!(Arc::ptr_eq(&first.cells[0], &second.cells[0]));
        for y in [7, 8] {
            assert!(!Arc::ptr_eq(&first.cells[y], &second.cells[y]));
            assert!(first.cells[y][0].text.is_empty());
        }
        assert_eq!(second.cells[7][0].text, "A");
        assert_eq!(second.cells[8][0].text, "B");
        assert_eq!(second.cells.rows().count(), 19);
        assert!(second.cells.get(19).is_none());
        t.resize(15, 7, 10, 20).unwrap();
        let small = t.frame().unwrap();
        assert_eq!(small.cells.len(), 7);
        assert_eq!(small.cells.iter().count(), 7 * 15);
        assert_eq!(first.cells[18][0].text, "l");
    }

    #[test]
    fn repeated_cursor_edits_share_background_and_diff_against_older_bases() {
        let mut t = Terminal::new(16, 19).unwrap();
        t.write(b"base").unwrap();
        let old = t.frame().unwrap();
        t.write(b"A").unwrap();
        let a = t.frame().unwrap();
        t.write(b"B").unwrap();
        let b = t.frame().unwrap();
        assert!(Arc::ptr_eq(&a.cells.blocks, &b.cells.blocks));
        assert_eq!(b.cells.unshared_rows(&a.cells).map(|(y, _)| y).collect::<Vec<_>>(), [0]);
        assert_eq!(a.cells.unshared_rows(&a.cells).count(), 0);
        t.write(b"\x1b[12;1Hother").unwrap();
        let c = t.frame().unwrap();
        t.write(b"\x1b[1;7HC\x1b[19;1Hend").unwrap();
        let d = t.frame().unwrap();
        for before in [&old, &a, &b, &c, &d] {
            for after in [&old, &a, &b, &c, &d] {
                let maybe_changed: Vec<_> = after.cells.unshared_rows(&before.cells)
                    .map(|(y, row)| { assert!(Arc::ptr_eq(row, &after.cells[y])); y }).collect();
                assert!(maybe_changed.is_sorted());
                for y in 0..19 {
                    assert!(maybe_changed.contains(&y) || before.cells[y] == after.cells[y]);
                }
            }
        }
        assert_eq!(old.text(), "base");
        assert_eq!(a.text(), "baseA");
        assert_eq!(b.text(), "baseAB");
        t.frame_cells = FrameCells::default();
        assert_eq!(d.cells, t.frame().unwrap().cells);
    }
    #[test]
    fn dirty_indices_account_for_captured_not_requested_history() {
        for above in [0, 1, 7, 15, 16, 25] {
            let mut t = Terminal::new(20, 7).unwrap();
            for i in 0..above+6 {
                t.write(format!("line {i}\r\n").as_bytes()).unwrap();
            }
            let before = t.frame().unwrap();
            assert_eq!(before.above.len(), above.min(16));
            t.write(b"\x1b[1;1Ha\x1b[4;1Hb\x1b[7;1Hc").unwrap();
            let edited = t.frame().unwrap();
            for (y, ch) in [(0, "a"), (3, "b"), (6, "c")] {
                assert_eq!(edited.cells[y][0].text, ch);
                assert_eq!(edited.cells[y][0].y, y as u16);
            }
            assert_eq!(before.above, edited.above);
            if above > 0 {
                t.scroll_viewport(-1);
                let scrolled = t.frame().unwrap();
                assert_eq!(scrolled.below[0][0].text, "c");
                t.write(b"\x1b[7;1Hd").unwrap();
                let changed = t.frame().unwrap();
                assert_eq!(changed.below[0][0].text, "d");
                assert_eq!(changed.below[0][0].y, 0);
                assert_eq!(scrolled.below[0][0].text, "c");
                assert_eq!(scrolled.cells, changed.cells);
            }
        }
    }
    #[test]
    fn full_capture_after_cursor_edit_borrows_partial_blocks_and_both_history_sides() {
        let mut t = Terminal::new(21, 11).unwrap();
        for i in 0..49 {
            t.write(format!("{i} \x1b[31m*\x1b[0m\r\n").as_bytes()).unwrap();
        }
        let base = t.frame().unwrap();
        t.write(b"edit").unwrap();
        let edited = t.frame().unwrap();
        assert!(edited.cells.edit.is_some());
        for shift in [-6, -4, -4, 2, 12] {
            t.scroll_viewport(shift);
            let warm = t.frame().unwrap();
            assert!(warm.cells.edit.is_none());
            let cache = std::mem::take(&mut t.frame_cells);
            let cold = t.frame().unwrap();
            assert_eq!(warm.cells, cold.cells);
            assert_eq!(warm.above, cold.above);
            assert_eq!(warm.below, cold.below);
            t.frame_cells = cache;
        }
        assert!(edited.text().ends_with("edit"));
        assert!(!base.text().ends_with("edit"));
    }
    #[test]
    fn compact_scrolling_uses_the_correct_overscan_origin_and_held_slots() {
        let mut t = Terminal::new(64, 7).unwrap();
        let mut held = Vec::new();
        for i in 0..43 {
            let line = format!("\r\np{i}\x1b[33mxyz\x1b[0m \x1b]8;;u{i}\x1b\\abc\x1b]8;;\x1b\\");
            t.write(line.as_bytes()).unwrap();
            let f = t.frame().unwrap();
            for y in 0..usize::min(i + 1, 7) {
                let row = &f.cells[6.min(i + 1) - y];
                assert_eq!(row.link_spans().len(), 1);
                assert_eq!(&*row.link_spans()[0].uri, format!("u{}", i-y));
            }
            if i % 4 == 0 { held.push((f.text(), f)); }
        }
        for offset in [-19, -7, 3, 11, 10, 2] {
            t.scroll_viewport(offset);
            let f = t.frame().unwrap();
            let old = std::mem::take(&mut t.frame_cells);
            let cold = t.frame().unwrap();
            t.frame_cells = old;
            assert_eq!(cold.cells, f.cells);
            assert_eq!(cold.above, f.above);
            assert_eq!(cold.below, f.below);
            for row in f.above.iter().chain(f.below.iter()) {
                assert!(row.iter().all(|cell| cell.y == 0 && cell.hyperlink.is_none()));
            }
        }
        for (text, f) in held { assert_eq!(f.text(), text); }
    }
    #[test]
    fn repeated_mixed_suffixes_verify_every_key_and_live_destination() {
        let mut t = Terminal::new(96, 5).unwrap();
        for x in 0..96 {
            let mut input = String::from("\x1b[H");
            for y in 0..5 {
                input.push_str(&format!(
                    "\x1b[2K{y} \x1b[92mOK\x1b[0m  \x1b]8;;tag{y}\x1b\\go\x1b]8;;\x1b\\"
                ));
                if y < 4 { input.push_str("\r\n"); }
            }
            input.push_str(&format!("\x1b[4;{}H\x1b[94m!\x1b[0m",x+1));
            t.write(input.as_bytes()).unwrap();
            let f = t.frame().unwrap();
            for y in 0..5 {
                let row = &f.cells[y];
                let uri = format!("tag{y}");
                for i in 0..96 {
                    let changed = y == 3 && i == x;
                    let expected = (!changed && (6..8).contains(&i)).then_some(uri.as_str());
                    assert_eq!(row[i].hyperlink.as_deref(), expected);
                    assert_eq!(row[i].text == "!", changed);
                    assert_eq!(row[i].y, y as u16);
                }
            }
        }
    }
    #[test]
    fn compact_single_target_matches_per_cell_utf8_and_lossy_normalization() {
        let mut compact = Links::default();
        let mut line = CellLine::default();
        for n in [1usize, 2, 3, 7, 8, 9, 15, 16, 17, 63, 127, 255, 256] {
            for suffix in [b"/abc".as_slice(), "é中".as_bytes(), b"\xf0\x90", b"\xff\xfe", b"\0z"] {
                let mut data = vec![b'x'; n.saturating_sub(suffix.len())];
                data.extend_from_slice(suffix);
                for x in [0, 2, 7] {
                    compact.reset();
                    line.links.reset();
                    compact.single(x, x + 4, &data);
                    for col in x..x + 4 { line.record_link(col, 1, &data); }
                    assert_eq!(&*compact, line.link_spans());
                }
            }
        }
    }
    #[test]
    fn viewport_link_queries_preserve_wide_coordinates_and_scroll_origin() {
        let mut t = Terminal::new(300, 264).unwrap();
        for y in [1, 2, 92, 255, 256, 257, 263, 264] {
            for x in [1, 2, 255, 256, 257, 299] {
                t.write(format!("\x1b[{y};{x}H\x1b]8;;t-{y}-{x}\x07z\x1b]8;;\x07").as_bytes()).unwrap();
            }
        }
        let first = t.frame().unwrap();
        t.write(b"\r\n\r\n").unwrap();
        let bottom = t.frame().unwrap();
        t.scroll_viewport(-1);
        let scrolled = t.frame().unwrap();
        for (f, shift) in [(&first, 0), (&bottom, 2), (&scrolled, 1)] {
            for y in [1, 2, 92, 255, 256, 257, 263, 264] {
                if y <= shift { continue; }
                let row = &f.cells[y - shift - 1];
                for x in [1, 2, 255, 256, 257, 299] {
                    assert_eq!(row[x-1].hyperlink.as_deref(), Some(format!("t-{y}-{x}").as_str()));
                }
            }
        }
    }
    #[test]
    fn contiguous_link_targets_check_every_position_across_window_rollovers() {
        let mut t = Terminal::new(40, 3).unwrap();
        for size in [1, 7, 8, 15, 16, 17, 22, 32, 33, 63, 64, 65, 127, 128, 129, 170, 171, 255, 256, 257] {
            let uri = "d".repeat(size);
            for pos in 0..=30 {
                let mut other = uri.clone();
                let change = (pos * 13) % size;
                other.replace_range(change..change+1, "q");
                let mut line = String::from("\x1b[32mK\x1b[0m");
                for x in 0..30 {
                    let addr = if pos == x { &other } else { &uri };
                    line.push_str(&format!("\x1b]8;;{addr}\x07a\x1b]8;;\x07"));
                }
                t.write(format!("\x1b[H{line}\r\n{line}").as_bytes()).unwrap();
                let frame = t.frame().unwrap();
                for y in 0..2 {
                    let row = &frame.cells[y];
                    for x in 0..30 {
                        let expected = if x == pos { other.as_str() } else { uri.as_str() };
                        assert_eq!(row[x+1].hyperlink.as_deref(), Some(expected), "{size}/{pos}/{x}");
                    }
                    assert!(row[31].hyperlink.is_none());
                }
            }
        }
    }
    #[test]
    fn compact_destinations_check_every_byte_and_refuse_disconnected_ranges() {
        let mut t = Terminal::new(48, 4).unwrap();
        for size in [1, 3, 7, 8, 9, 15, 16, 23, 31, 255, 256, 257] {
            let uri = "u".repeat(size);
            for pos in 0..size {
                let mut other = uri.clone();
                other.replace_range(pos..pos+1, "v");
                let linked = |text: &str| format!("\x1b]8;;{text}\x1b\\a\x1b]8;;\x1b\\");
                let a = linked(&uri);
                let b = linked(&other);
                let line = format!("\x1b[32mX\x1b[0m{a}{a}{b}{a} {a}");
                t.write(format!("\x1b[H{line}\r\n{line}").as_bytes()).unwrap();
                let frame = t.frame().unwrap();
                for y in 0..2 {
                    let links = frame.cells[y].link_spans();
                    assert_eq!(links.len(), 4);
                    assert_eq!((links[0].start, links[0].end), (1,3));
                    assert_eq!(&*links[1].uri, other);
                    assert_eq!(&*links[2].uri, uri);
                    assert_eq!((links[3].start, links[3].end), (6,7));
                }
            }
        }
    }
    #[test]
    fn compact_suffix_words_preserve_every_channel_and_underline() {
        let mut t = Terminal::new(63, 4).unwrap();
        for value in 0u8..=255 {
            let fg = [value, !value, value.wrapping_add(51)];
            let bg = [value.wrapping_mul(91), value ^ 0xa1, value.rotate_left(3)];
            let [r, g, b] = fg;
            let [x, y, z] = bg;
            let underline = value & 1;
            let ul = if underline != 0 { "4;" } else { "" };
            let line = format!("a\x1b[{ul}38;2;{r};{g};{b};48;2;{x};{y};{z}mAZ0!\x1b[0mbc");
            t.write(format!("\x1b[H{line}\r\n{line}").as_bytes()).unwrap();
            let frame = t.frame().unwrap();
            for row in frame.cells.rows().take(2) {
                for (i, ch) in "AZ0!".chars().enumerate() {
                    let c = &row[i+1];
                    assert_eq!(c.foreground, fg);
                    assert_eq!(c.background, bg);
                    assert_eq!(c.underline_style, underline);
                    assert_eq!(c.text, ch.to_string());
                }
                for (i, ch) in ["b", "c", ""].iter().enumerate() {
                    let c = &row[5+i];
                    assert_eq!(c.foreground, frame.foreground);
                    assert_eq!(c.background, frame.background);
                    assert_eq!(c.underline_style, 0);
                    assert_eq!(c.text, *ch);
                }
            }
        }
    }
    #[test]
    fn mixed_batches_keep_fresh_style_targets_and_exact_fallback_boundaries() {
        assert_eq!(std::mem::size_of::<AsciiCell>(), 12);
        let mut warm = Terminal::new(90, 5).unwrap();
        let mut held = Vec::new();
        for n in [0, 1, 4, 5, 28, 29, 30, 31, 32, 33, 60] {
            let link = |uri: &str, label: &str| format!("\x1b]8;;{uri}\x1b\\{label}\x1b]8;;\x1b\\");
            let addr = format!("https://site/{n}/{}", "x".repeat(n % 4 * 58));
            let first = link(&addr, "aaaa");
            let second = link("other", "aa");
            let repeated = "x".repeat(n);
            for suffix in [first.clone(), format!("{first}{second}"), "中a".into(),
                "\x1b[4:3mhi\x1b[0m".into(), format!("\x1b[35m{second}\x1b[0m")] {
                let line = format!("head \x1b[92mVV\x1b[0m {repeated}{suffix}");
                // Repeated rows seed the exact glyph and within-frame paint
                // slots. The first row of a fresh terminal cannot reuse paint.
                warm.write(format!("\x1b[H\x1b[2K{line}\r\n\x1b[2K{line}\r\n\x1b[2K{line}").as_bytes()).unwrap();
                let w = warm.frame().unwrap();
                let mut fresh = Terminal::new(90, 5).unwrap();
                fresh.write(line.as_bytes()).unwrap();
                let f = fresh.frame().unwrap();
                for y in 0..3 {
                    assert_eq!(w.cells[y].ascii(), f.cells[0].ascii());
                    assert_eq!(w.cells[y].link_spans(), f.cells[0].link_spans());
                    for (i, cell) in w.cells[y].iter().enumerate() {
                        let mut expected = f.cells[0][i].clone();
                        expected.y = y as u16;
                        assert_eq!(*cell, expected);
                    }
                }
                held.push((w, f));
            }
        }
        for (w, f) in held { assert_eq!(w.cells[0], f.cells[0]); }
    }
    #[test]
    fn full_scroll_targets_are_reused_without_overwriting_held_frames() {
        let mut t = Terminal::new(28, 6).unwrap();
        for i in 0..24 {
            t.write(format!("line \x1b[31m{i}\x1b[0m\r\n").as_bytes()).unwrap();
        }
        let first = t.frame().unwrap();
        let text = first.text();
        let row_ptr = Arc::as_ptr(&first.cells[2]);
        t.write(b"one\r\n").unwrap();
        let second = t.frame().unwrap();
        assert!(t.frame_cells.scroll_spare.is_some());
        t.write(b"two\r\n").unwrap();
        let third = t.frame().unwrap();
        assert_ne!(row_ptr, Arc::as_ptr(&third.cells[2]));
        assert_eq!(first.text(), text);
        let next_ptr = Arc::as_ptr(&second.cells[2]);
        let prefix = second.cells[2].ascii().unwrap().text.as_ptr();
        let history = Arc::as_ptr(&second.above[1]);
        drop(second);
        t.write(b"three\r\n").unwrap();
        let fourth = t.frame().unwrap();
        assert_eq!(next_ptr, Arc::as_ptr(&fourth.cells[2]));
        assert_eq!(prefix, fourth.cells[2].ascii().unwrap().text.as_ptr());
        assert_eq!(history, Arc::as_ptr(&fourth.above[1]));
        assert!(fourth.text().ends_with("three"));
        assert!(third.text().ends_with("two"));
        t.write(b"partial").unwrap();
        let partial = t.frame().unwrap();
        assert!(t.frame_cells.scroll_spare.is_none());
        assert!(partial.text().ends_with("three\npartial"));
        for n in [-4, -3, 2, -1, 6] {
            t.scroll_viewport(n);
            let warm = t.frame().unwrap();
            let cache = std::mem::take(&mut t.frame_cells);
            let cold = t.frame().unwrap();
            assert_eq!(warm.cells, cold.cells);
            assert_eq!(warm.above, cold.above);
            assert_eq!(warm.below, cold.below);
            t.frame_cells = cache;
        }
        t.resize(17, 4, 7, 16).unwrap();
        let _ = t.frame().unwrap();
        assert!(t.frame_cells.scroll_spare.is_none());
        assert_eq!(first.text(), text);
    }
    #[test]
    fn layer_sharing_requires_both_history_sides_and_live_placements() {
        let mut t = Terminal::new(24, 6).unwrap();
        for i in 0..32 {
            t.write(format!("line {i}\r\n").as_bytes()).unwrap();
        }
        t.write(b"\x1b_Ga=T,i=9,f=24,s=1,v=1,C=1;/wAA\x1b\\").unwrap();
        let first = t.frame().unwrap();
        assert_eq!(first.images.len(), 1);
        let pixel = Arc::downgrade(&first.images[0].image);
        t.write(b"xyz").unwrap();
        let second = t.frame().unwrap();
        assert!(Arc::ptr_eq(&first.layers, &second.layers));
        t.write(b"\x1b_Ga=d,d=I,i=9\x1b\\").unwrap();
        let removed = t.frame().unwrap();
        assert!(removed.images.is_empty());
        assert!(!Arc::ptr_eq(&first.layers, &removed.layers));
        assert!(Arc::ptr_eq(&first.above, &removed.above));
        drop(first);
        drop(second);
        assert!(pixel.upgrade().is_none());
        t.scroll_viewport(-8);
        let history = t.frame().unwrap();
        assert!(!Arc::ptr_eq(&history.layers, &removed.layers));
        assert!(!history.below.is_empty());
        assert!(removed.below.is_empty());
        t.resize(32, 8, 9, 20).unwrap();
        let resized = t.frame().unwrap();
        assert!(!Arc::ptr_eq(&resized.layers, &history.layers));
        assert!(history.below.iter().all(|r| r.len() == 24));
    }
    #[test]
    fn full_recapture_orders_partial_blocks_between_both_overscan_sides() {
        let mut t = Terminal::new(25, 9).unwrap();
        for i in 0..72 {
            t.write(format!("row{i}\r\n").as_bytes()).unwrap();
        }
        let mut saved = Vec::new();
        for (rows, scroll) in [(9, -1), (17, -20), (3, -5), (16, 10), (7, 14)] {
            t.resize(25, rows, 8, 16).unwrap();
            t.scroll_viewport(scroll);
            let frame = t.frame().unwrap();
            assert_eq!(frame.cells.len(), usize::from(rows));
            let offset = frame.scroll_offset as usize;
            let above = frame.above.len();
            let all = frame.above.iter().chain(frame.cells.rows()).chain(frame.below.iter());
            for (i, line) in all.enumerate() {
                let n = offset - above + i;
                let s = line.iter().map(|c| c.text.as_ref()).collect::<String>();
                if n < 72 {
                    assert_eq!(s, format!("row{n}"));
                }
            }
            let again = t.frame().unwrap();
            assert_eq!(again.cells, frame.cells);
            saved.push(frame);
        }
        assert_eq!(saved[0].cells.len(), 9);
    }
    #[test]
    fn dirty_cursor_prefix_never_displaces_another_dirty_row_or_held_cell() {
        let mut t = Terminal::new(73, 9).unwrap();
        let mut prior = Vec::new();
        for i in 0..36 {
            let y = 2 + i % 6;
            t.write(format!("\x1b[1;1Hab{i}\x1b[9;1H\x1b[32mcd{i}\x1b[0m\x1b[{y};1Haa{i}").as_bytes()).unwrap();
            let hot = t.frame().unwrap();
            let saved = std::mem::take(&mut t.frame_cells);
            let cold = t.frame().unwrap();
            t.frame_cells = saved;
            assert_eq!(hot.cells, cold.cells);
            prior.push((hot, cold));
        }
        for (hot, cold) in prior { assert!(hot.cells.iter().eq(cold.cells.iter())); }
    }
    #[test]
    fn complete_cursor_lines_match_full_captures_during_moves_and_mixed_edits() {
        for columns in [8, 64, 255, 256, 257, 309] {
            let mut live = Terminal::new(columns, 5).unwrap();
            let mut reference = Terminal::new(columns, 5).unwrap();
            let mut held = Vec::new();
            for (i, seq) in [
                "aaaa", "\r\x1b[2Kaaaa", "\r\x1b[2K", "\x1b[4;1Haaaa", "\x1b[1;1Haaaa",
                "\x1b[3;1H\x1b[31ma\x1b[0m", "\r\x1b[2Kaaaa", "\r\x1b[2K",
                &"a".repeat(columns.into()), "\r\x1b[2Kaaaa", "\x1b[?25l\raaaa",
                "\x1b[2;1H\x1b]8;;test\x07aa\x1b]8;;\x07", "\r\x1b[2Kaaaa",
                "\x1b[?5h", "\r\x1b[2Kaaaa", "\x1b[?5l",
            ].iter().enumerate() {
                live.write(seq.as_bytes()).unwrap();
                reference.write(seq.as_bytes()).unwrap();
                reference.frame_cells = FrameCells::default();
                let frame = live.frame().unwrap();
                let cold = reference.frame().unwrap();
                assert_eq!(frame.cells, cold.cells, "{columns} {i}");
                held.push((frame, cold));
            }
            for (frame, cold) in held {
                assert!(frame.cells.iter().eq(cold.cells.iter()));
            }
        }
    }
    #[test]
    fn exclusive_rows_drop_only_populated_storage_even_after_expansion() {
        let mut t = Terminal::new(48, 3).unwrap();
        for i in 0..24 {
            let text = ["a", "\x1b]8;;key\x07b\x1b]8;;\x07", "c", "\x1b[4:3md\x1b[0m", "ef", "中", "g", "h"][i % 8];
            t.write(format!("\r\x1b[2K{text}").as_bytes()).unwrap();
            let row = &t.frame().unwrap().cells[0];
            assert!(row.expanded.get().is_none());
            let expected = ["a", "b", "c", "d", "e", "中", "g", "h"][i % 8];
            assert_eq!(row[0].text, expected);
            assert_eq!(row[0].hyperlink.as_deref(), (i % 8 == 1).then_some("key"));
            assert_eq!(row[0].underline_style, if i % 8 == 3 { 3 } else { 0 });
            assert_eq!(row[1].text, if i % 8 == 4 { "f" } else { "" });
        }
    }
    #[test]
    fn cursor_recapture_never_updates_a_row_observed_by_a_weak_reader() {
        let mut t = Terminal::new(23, 3).unwrap();
        t.frame().unwrap();
        t.write(b"a").unwrap();
        let a = t.frame().unwrap();
        let weak = Arc::downgrade(&a.cells[0]);
        t.write(b"b").unwrap();
        let b = t.frame().unwrap();
        drop(a);
        let reader = weak.upgrade().unwrap();
        t.write(b"c").unwrap();
        let c = t.frame().unwrap();
        assert_eq!(reader.ascii().unwrap().text, b"a");
        assert_eq!(b.text(), "ab");
        assert_eq!(c.text(), "abc");
        drop(reader);
        assert!(weak.upgrade().is_none());
        let weak_b = Arc::downgrade(&b.cells[0]);
        drop(b);
        t.write(b"d").unwrap();
        assert_eq!(t.frame().unwrap().text(), "abcd");
        assert!(weak_b.upgrade().is_none());
        assert_eq!(c.text(), "abc");
    }
    #[test]
    fn cursor_spare_reuses_only_released_rows_and_resets_on_resize() {
        let mut t = Terminal::new(40, 3).unwrap();
        let base = t.frame().unwrap();
        t.write(b"one").unwrap();
        let first = t.frame().unwrap();
        let first_ptr = Arc::as_ptr(&first.cells[0]);
        assert_eq!(first.text(), "one"); // Force expansion of the recycled row.
        t.write(b" two").unwrap();
        let second = t.frame().unwrap();
        assert_eq!(Arc::as_ptr(t.frame_cells.spare_cursor.as_ref().unwrap()), first_ptr);
        drop(first);
        t.write(b" three").unwrap();
        let third = t.frame().unwrap();
        assert_eq!(Arc::as_ptr(&third.cells[0]), first_ptr);
        assert_eq!(third.text(), "one two three");
        t.write(b"\r\x1b[K\x1b[35mnew\x1b[0m").unwrap();
        let fourth = t.frame().unwrap();
        assert!(!Arc::ptr_eq(&fourth.cells[0], &second.cells[0]));
        assert_eq!(fourth.text(), "new");
        t.resize(36, 3, 9, 19).unwrap();
        t.frame().unwrap();
        assert!(t.frame_cells.spare_cursor.is_none());
        assert_eq!(base.text(), "");
        assert_eq!(second.text(), "one two");
        assert_eq!(third.text(), "one two three");
    }
    #[test]
    fn reused_rows_match_fresh_capture_through_terminal_changes() {
        fn check_rows(t: &mut Terminal) {
            let warm = t.frame().unwrap();
            t.frame_cells = FrameCells::default();
            let cold = t.frame().unwrap();
            assert_eq!(warm.cells, cold.cells);
            assert_eq!(warm.above, cold.above);
            assert_eq!(warm.below, cold.below);
            assert_eq!(warm.input_flags, cold.input_flags);
        }
        let mut t = Terminal::new(14, 4).unwrap();
        t.write(b"one\r\ntwo\r\nthree\r\nfour\r\n\x1b[31mred\x1b[0m\r\n").unwrap();
        check_rows(&mut t);
        for bytes in [
            b"\x1b]133;A\x07$ \x1b]133;B\x07echo".as_slice(),
            b"\x1b[1;1H", b"\x1b[4;6H", b"\x1b]133;C\x07",
            b"\x1b[?5h", b"\x1b[?5l", b"\x1b[?1000h",
            b"\x1b[?1049h\x1b[Hscreen", b"\x1b[?1049l",
        ] {
            t.write(bytes).unwrap();
            check_rows(&mut t);
        }
        t.theme(&serde_json::json!({
            "foreground": "#123456", "background": "#654321", "palette": ["1=#789abc"]
        })).unwrap();
        check_rows(&mut t);
        t.scroll_viewport(-2);
        check_rows(&mut t);
        t.resize(9, 5, 10, 20).unwrap();
        check_rows(&mut t);
        t.scroll_to_bottom();
        check_rows(&mut t);
    }
    #[test]
    fn blank_suffix_keeps_coordinates_colors_and_owned_snapshots() {
        let mut t = Terminal::new(80, 3).unwrap();
        t.write(b"\x1b[2;4Hx").unwrap();
        let first = t.frame().unwrap();
        let row = &first.cells[1];
        assert_eq!(row.compact().1, 75);
        assert_eq!(first.cells[2].compact().1, 79);
        assert_eq!(row.len(), 80);
        for (x, c) in row.iter().enumerate() {
            assert_eq!((c.x, c.y, c.width), (x as u16, 1, 1));
            assert_eq!(c.text, if x == 3 { "x" } else { "" });
            assert_eq!(c.background, first.background);
        }
        let mut copy = row.clone();
        Arc::make_mut(&mut copy)[79].text = "Z".into();
        assert_eq!(copy.compact().1, 0);
        assert_ne!(&copy, row);
        assert_eq!(row[79].text, "");
        t.write(b"\x1b[2;80H!\x1b[3;1H\x1b[41m\x1b[K").unwrap();
        let next = t.frame().unwrap();
        assert_eq!(next.cells[1][79].text, "!");
        assert_ne!(next.cells[2][79].background, first.background);
        assert_eq!(first.text(), "\n   x");
        drop(next);
        t.resize(12, 2, 7, 13).unwrap();
        assert_eq!(t.frame().unwrap().cells[0].len(), 12);
    }
    #[test]
    fn plain_ascii_rows_preserve_spaces_flags_and_transitions_to_styled_text() {
        let mut t = Terminal::new(100, 3).unwrap();
        t.write(b"\x1b[2;1Haaa bbb  ").unwrap();
        let plain = t.frame().unwrap();
        let row = &plain.cells[1];
        assert_eq!(row.ascii().unwrap().text, b"aaa bbb  ");
        assert_eq!(row[8].text, " ");
        assert_eq!(row[9].text, "");
        assert_eq!(row[99].y, 1);
        let full: CellLine = row.iter().cloned().collect();
        assert_eq!(&full, &**row);
        let mut copy = row.clone();
        Arc::make_mut(&mut copy)[5].text = "Ω".into();
        assert!(copy.ascii().is_none());
        assert_eq!(row[5].text, "b");
        t.write(b"\x1b[2;1H\x1b[31mred\x1b[0m").unwrap();
        let mixed = t.frame().unwrap();
        assert!(mixed.cells[1].ascii().is_none());
        assert_ne!(mixed.cells[1][0].foreground, plain.foreground);
        t.write(b"\r\x1b[Kabc").unwrap();
        let back = t.frame().unwrap();
        assert_eq!(back.cells[1].ascii().unwrap().text, b"abc");
        assert_eq!(plain.text(), "\naaa bbb");
        assert_eq!(back.text(), "\nabc");
    }
    #[test]
    fn compressed_row_capacity_is_only_a_hint() {
        let mut t = Terminal::new(256, 2).unwrap();
        let first = t.frame().unwrap();
        t.write(b"a").unwrap();
        let second = t.frame().unwrap();
        assert!(second.cells[0].cells.capacity() < 256);
        let full = "Z".repeat(256);
        t.write(format!("\r{full}").as_bytes()).unwrap();
        let third = t.frame().unwrap();
        assert_eq!(third.text(), full);
        assert_eq!(second.text(), "a");
        assert!(first.text().is_empty());
    }
    #[test]
    fn short_styled_rows_do_not_reserve_two_full_width_suffixes() {
        let mut t = Terminal::new(512, 3).unwrap();
        t.write("\x1b[32mOK\r\nOK界\r\n".as_bytes()).unwrap();
        let frame = t.frame().unwrap();
        assert!(frame.cells[0].simple.capacity() < 512);
        assert_eq!(frame.cells[0].cells.capacity(), 0);
        assert_eq!(frame.cells[1].simple.capacity(), 0);
        assert_eq!(frame.cells[1][2].width, 2);
        let mut line = frame.cells[0].clone();
        Arc::make_mut(&mut line)[2].text = "x".into();
        assert_eq!(line.simple.capacity(), 0);
        assert_eq!(frame.cells[0][2].text, "");
    }
    #[test]
    fn linked_ascii_retains_all_colors_and_flags_before_and_after_promotion() {
        assert_eq!(std::mem::size_of::<RawCell>(), 20);
        let mut t = Terminal::new(32, 2).unwrap();
        let sequence = "\x1b]8;;abc\x07\x1b[1;4;38;2;17;25;35;48;2;44;55;66mA\x1b[0mX\x1b]8;;\x07";
        t.write(format!("{sequence}界{sequence}").as_bytes()).unwrap();
        let first = t.frame().unwrap();
        let row = &first.cells[0];
        assert_eq!(row[0].text, "A");
        assert_eq!(row[0].foreground, [17,25,35]);
        assert_eq!(row[0].background, [44,55,66]);
        assert_eq!(row[0].attributes & 65, 65);
        assert_eq!(row[0].underline_style, 1);
        for i in 0..2 {
            assert_eq!(row[i].hyperlink.as_deref(), Some("abc"));
            assert_eq!(Cell { x: i as u16 + 4, ..row[i].clone() }, row[i+4]);
        }
        t.write(format!("\r\x1b[2K{sequence}").as_bytes()).unwrap();
        let next = t.frame().unwrap();
        assert_eq!(&next.cells[0][..2], &row[..2]);
        assert!(!next.cells[0].stored_suffix().0.is_empty());
    }
    #[test]
    fn compact_styled_suffix_promotes_before_wide_text_or_rich_underline() {
        let mut t = Terminal::new(100, 4).unwrap();
        for (i, end) in ["", "界", "\x1b[4:3mZ", "a\u{301}"].iter().enumerate() {
            t.write(format!("\x1b[{};1Hhead\x1b[31mOK\x1b[0m  \x1b]8;;link\x07abc\x1b]8;;\x07{end}\x1b[0m",i+1).as_bytes()).unwrap();
        }
        let frame = t.frame().unwrap();
        for (y, line) in frame.cells.rows().enumerate() {
            assert_eq!(!line.stored_suffix().0.is_empty(), y == 0);
            assert_eq!(line[9].hyperlink.as_deref(), Some("link"));
            assert_eq!(line[4].text, "O");
            assert_ne!(line[4].foreground, frame.foreground);
            assert_eq!(line[99].y, y as u16);
            assert_eq!(line[99].x, 99);
            assert_eq!(&**line, &line.iter().cloned().collect::<CellLine>());
        }
        let mut changed = frame.cells[0].clone();
        Arc::make_mut(&mut changed)[99].text = "Z".into();
        assert!(changed.stored_suffix().0.is_empty());
        assert_eq!(frame.cells[0][99].text, "");
        assert_eq!(frame.cells[1][11].width, 2);
        assert_eq!(frame.cells[2][11].underline_style, 3);
        assert_eq!(frame.cells[3][11].text, "a\u{301}");
    }
    #[test]
    fn promotion_after_an_arbitrary_number_of_simple_runs_keeps_the_full_suffix() {
        let mut t = Terminal::new(384, 3).unwrap();
        for len in [0, 1, 2, 62, 63, 64, 65, 126, 128, 129, 256] {
            let simple = &"ab".repeat(128)[..len];
            t.write(format!("\r\x1b[2Kx\x1b[32m!\x1b[0m{simple}   \x1b[2C界aaββ\x1b]8;;url\x07Z\x1b]8;;\x07").as_bytes()).unwrap();
            let f = t.frame().unwrap();
            let row = &f.cells[0];
            let wide = len + 7;
            assert!(row.simple.is_empty());
            assert_eq!(row[wide].text, "界");
            assert_eq!(row[wide+1].width, 0);
            assert_eq!(row[wide+2].text, "a");
            assert_eq!(row[wide+5].text, "β");
            assert_eq!(row[wide+6].hyperlink.as_deref(), Some("url"));
            assert_eq!(row[383].x, 383);
            assert_eq!(f.text(), format!("x!{simple}     界aaββZ"));
            t.write(format!("\r\x1b[2Kx\x1b[31m!\x1b[0m{simple}  ").as_bytes()).unwrap();
            let next = t.frame().unwrap();
            assert!(next.cells[0].cells.is_empty());
            assert!(next.cells[0].link_spans().is_empty());
            assert_eq!(row[wide+6].hyperlink.as_deref(), Some("url"));
        }
    }
    #[test]
    fn plain_prefix_before_styles_preserves_absolute_coordinates_and_suffixes() {
        let mut t = Terminal::new(100, 3).unwrap();
        t.write("first\x1b[32mOK\x1b[0m 路\x1b]8;;https://example.org\x1b\\abc\x1b]8;;\x1b\\".as_bytes()).unwrap();
        let f = t.frame().unwrap();
        let row = &f.cells[0];
        assert_eq!(row.ascii().unwrap().text, b"first");
        assert_eq!(row.suffix().0[0].x, 5);
        assert_eq!(row[10].hyperlink.as_deref(), Some("https://example.org"));
        assert_eq!(row[9].width, 0);
        assert_eq!(row.len(), 100);
        for (x, cell) in row.iter().enumerate() {
            assert_eq!(usize::from(cell.x), x);
        }
        let full = row.iter().cloned().collect::<CellLine>();
        assert_eq!(&full, &**row);
        t.write(b"\r\x1b[Kabc\x1b[10G\x1b[1m!").unwrap();
        let next = t.frame().unwrap();
        assert_eq!(next.cells[0][8].text, "");
        assert_eq!(next.cells[0][9].text, "!");
        assert_eq!(f.text(), "firstOK 路abc");
    }
    #[test]
    fn ascii_prefix_boundaries_keep_gaps_and_the_first_complex_cell() {
        for len in [0, 1, 63, 64, 255, 256, 257, 410] {
            let mut t = Terminal::new(480, 2).unwrap();
            let prefix = "ab".repeat(205)[..len].to_owned();
            t.write(format!("{prefix}\x1b[31m!\x1b[0mλ\x1b[4Cend").as_bytes()).unwrap();
            let f = t.frame().unwrap();
            assert_eq!(f.text(), format!("{prefix}!λ    end"));
            assert_eq!(f.cells[0][len].text, "!");
            assert_ne!(f.cells[0][len].foreground, f.foreground);
            assert_eq!(f.cells[0][len+6].text, "e");
            assert_eq!(f.cells[0].len(), 480);
            for (x, c) in f.cells[0].iter().enumerate() {
                assert_eq!(x, usize::from(c.x));
            }
        }
    }
    #[test]
    fn interleaved_glyph_slots_keep_full_keys_and_live_links() {
        let mut t = Terminal::new(120, 4).unwrap();
        for i in 0..94u8 {
            let text: String = (0..94).map(|j| char::from(33 + (i + j) % 94)).collect();
            let next = format!("\r\x1b[2K{text}\x1b]8;;t{i}\x07a\x1b]8;;\x07\x1b[33mA\x1b[0maλ");
            t.write(next.as_bytes()).unwrap();
            let f = t.frame().unwrap();
            let row = &f.cells[0];
            assert_eq!(row.ascii().unwrap().text, text.as_bytes());
            assert_eq!(row[94].hyperlink.as_deref(), Some(format!("t{i}").as_str()));
            assert_ne!(row[95].foreground, row[96].foreground);
            assert_eq!(row[97].text, "λ");
        }
    }
    #[test]
    fn interleaved_captures_keep_dirty_plain_mixed_and_rich_rows_local() {
        let mut a = Terminal::new(36, 5).unwrap();
        let mut b = Terminal::new(36, 5).unwrap();
        let mut saved = Vec::new();
        for round in 0..6 {
            for (t, label) in [(&mut a, "alpha"), (&mut b, "bravo")] {
                let uri = format!("https://{label}/{round}");
                let data = format!("\x1b[H{label}:{round}\r\n\x1b[32mOK\x1b[0m\r\nmore \x1b[32mOK\x1b[0m \x1b]8;;{uri}\x1b\\here\x1b]8;;\x1b\\\r\nΔ中");
                t.write(data.as_bytes()).unwrap();
                let f = t.frame().unwrap();
                assert_eq!(&*f.cells[0].ascii().unwrap().text, format!("{label}:{round}").as_bytes());
                assert_eq!(f.cells[2][8].hyperlink.as_deref(), Some(uri.as_str()));
                assert_eq!(f.cells[3][1].width, 2);
                saved.push((f.text(), uri, f));
            }
        }
        drop((a,b));
        for (text, uri, f) in saved {
            assert_eq!(f.text(), text);
            assert_eq!(f.cells[2][11].hyperlink.as_deref(), Some(uri.as_str()));
        }
    }
    #[test]
    fn repeated_plain_groups_never_hide_a_changed_or_annotated_cell() {
        let mut t = Terminal::new(80, 2).unwrap();
        let plain = "abcdefgh".repeat(10);
        for _ in 0..3 {
            t.write(format!("\x1b[H{plain}").as_bytes()).unwrap();
            assert_eq!(t.frame().unwrap().cells[0].ascii().unwrap().text, plain.as_bytes());
        }
        for x in 0..80 {
            let pos = format!("\x1b[1;{}H", x+1);
            let ch = plain.as_bytes()[x] as char;
            t.write(format!("{pos}\x1b[31m\x1b]8;;test:{x}\x1b\\{ch}\x1b]8;;\x1b\\\x1b[0m").as_bytes()).unwrap();
            let linked = t.frame().unwrap();
            let uri = format!("test:{x}");
            assert_eq!(linked.cells[0][x].hyperlink.as_deref(), Some(uri.as_str()));
            t.write(format!("{pos}#").as_bytes()).unwrap();
            let changed = t.frame().unwrap();
            assert_eq!(changed.cells[0][x].text, "#");
            assert_eq!(changed.cells[0][x].hyperlink, None);
            assert_ne!(linked.cells[0][x].foreground, changed.cells[0][x].foreground);
            t.write(format!("{pos}{ch}").as_bytes()).unwrap();
            assert_eq!(t.frame().unwrap().cells[0].ascii().unwrap().text, plain.as_bytes());
        }
    }
    #[test]
    fn warm_prefix_limit_merges_only_a_complete_unstyled_blank_tail() {
        for n in [254, 255, 256, 257, 318, 319] {
            let mut t = Terminal::new(320, 2).unwrap();
            let text = "a".repeat(n);
            t.write(text.as_bytes()).unwrap();
            let first = t.frame().unwrap();
            for end in ["", "\x1b[320G\x1b[32mX\x1b[0m", ""] {
                t.write(format!("\r\x1b[2K{text}{end}").as_bytes()).unwrap();
                let frame = t.frame().unwrap();
                let row = &frame.cells[0];
                assert_eq!(row.len(), 320);
                assert!(row[..n].iter().all(|c| c.text == "a"));
                assert!(row[n..319].iter().all(|c| c.text.is_empty()));
                if end.is_empty() {
                    assert_eq!(row, &first.cells[0]);
                } else {
                    assert_eq!(row[319].text, "X");
                    assert_ne!(row[319].foreground, frame.foreground);
                }
                assert!(first.cells[0][319].text.is_empty());
            }
        }
    }
    #[test]
    fn warmed_ascii_prefix_stops_at_links_and_flushes_full_rows() {
        for width in [1, 8, 255, 256, 257, 400] {
            let mut t = Terminal::new(width, 3).unwrap();
            let text = "a".repeat(width as usize);
            t.write(text.as_bytes()).unwrap();
            let first = t.frame().unwrap();
            t.write(format!("\r{text}").as_bytes()).unwrap();
            let warmed = t.frame().unwrap();
            assert_eq!(warmed.cells, first.cells);
            let col = width / 2 + 1;
            t.write(format!("\r\x1b[{col}G\x1b]8;;target\x1b\\a\x1b]8;;\x1b\\").as_bytes()).unwrap();
            let linked = t.frame().unwrap();
            for (i, c) in linked.cells[0].iter().enumerate() {
                assert_eq!(c.hyperlink.as_deref(), (i + 1 == col as usize).then_some("target"));
            }
            t.write(format!("\r{text}").as_bytes()).unwrap();
            assert_eq!(t.frame().unwrap().cells, first.cells);
        }
    }
    #[test]
    fn warm_blank_candidate_checks_every_column_before_shortcutting() {
        for columns in [1, 7, 8, 9, 15, 16, 17, 37, 256, 257] {
            let mut t = Terminal::new(columns, 2).unwrap();
            let _ = t.frame().unwrap();
            for x in 0..columns {
                t.write(format!("\r\x1b[2K\x1b[{}G\x1b[35mX\x1b[0m", x+1).as_bytes()).unwrap();
                let f = t.frame().unwrap();
                let line = &f.cells[0];
                assert_eq!(line.len(), columns as usize);
                for (i, c) in line.iter().enumerate() {
                    assert_eq!(c.text, if i == x as usize { "X" } else { "" });
                }
                t.write(b"\r\x1b[2K").unwrap();
                let empty = t.frame().unwrap();
                assert!(empty.cells[0].iter().all(|c| c.text.is_empty()));
                assert_eq!(line[x as usize].text, "X");
            }
        }
    }
    #[test]
    fn blank_tails_stop_at_interior_nonblank_or_styled_columns() {
        for width in [15, 16, 17, 33, 127, 256, 1025] {
            let mut t = Terminal::new(width, 2).unwrap();
            let full = t.frame().unwrap();
            assert_eq!(full.cells[0].ascii().unwrap().columns, width);
            for x in [2, width / 2, width - 1] {
                t.write(format!("\r\x1b[K\x1b[{x}G\x1b[31mZ\x1b[0m").as_bytes()).unwrap();
                let frame = t.frame().unwrap();
                let row = &frame.cells[0];
                assert_eq!(row.len(), usize::from(width));
                for (i, cell) in row.iter().enumerate() {
                    assert_eq!(cell.x as usize, i);
                    assert_eq!(cell.text, if i + 1 == usize::from(x) { "Z" } else { "" });
                }
            }
            assert!(full.cells[0].iter().all(|c| c.text.is_empty()));
        }
    }
    #[test]
    fn underline_palette_is_fresh_after_default_only_frames() {
        let mut t = Terminal::new(16, 4).unwrap();
        t.write(b"abc").unwrap();
        let plain = t.frame().unwrap();
        t.theme(&serde_json::json!({"palette": ["2=#123456"]})).unwrap();
        t.write(b"\x1b[4:3;58:5:2mxx\x1b[0m").unwrap();
        let first = t.frame().unwrap();
        assert_eq!(first.cells[0][3].underline_color, 0xff123456);
        t.write(b"\r\nplain").unwrap();
        let _ = t.frame().unwrap();
        t.theme(&serde_json::json!({"palette": ["2=#cd9876"]})).unwrap();
        let next = t.frame().unwrap();
        for x in [3, 4] {
            assert_eq!(next.cells[0][x].underline_color, 0xffcd9876);
            assert_eq!(first.cells[0][x].underline_color, 0xff123456);
            assert_eq!(plain.cells[0][x].underline_color, 0);
        }
    }
    #[test]
    fn adjacent_runs_flush_at_batch_and_style_boundaries() {
        let mut t = Terminal::new(256, 2).unwrap();
        let prefix = "ab".repeat(65);
        let suffix = "cd".repeat(33);
        t.write(format!("{prefix}\x1b[1mX\x1b[0m{suffix}λλλ").as_bytes()).unwrap();
        let f = t.frame().unwrap();
        assert_eq!(f.text(), format!("{prefix}X{suffix}λλλ"));
        assert_eq!(f.cells[0].len(), 256);
        for (x, cell) in f.cells[0].iter().enumerate() {
            assert_eq!(cell.x as usize, x);
            assert_eq!(cell.attributes & 1 != 0, x == 130);
        }
    }
    #[test]
    fn ascii_slices_cover_every_byte_without_splitting_clusters() {
        for code in 0..128 {
            let Cow::Borrowed(text) = cell_text(&[code]) else { panic!("expected static glyph") };
            assert_eq!(text.as_bytes(), &[code as u8]);
        }
        assert_eq!(cell_text(&[]), "");
        assert_eq!(cell_text(&[0x10eeee, 0x301]), "");
        assert_eq!(cell_text(&[0x80]), "\u{80}");
        assert_eq!(cell_text(&[b'e' as u32, 0x301]), "e\u{301}");
        assert_eq!(cell_text(&[u32::MAX]), "\u{fffd}");
    }
    #[test]
    fn plain_runs_preserve_columns_blanks_unicode_and_links() {
        let mut t = Terminal::new(18, 2).unwrap();
        t.write("aaa   ΔΔΔ\x1b]8;;https://e.test\x1b\\aaa\x1b]8;;\x1b\\".as_bytes()).unwrap();
        let frame = t.frame().unwrap();
        let row = &frame.cells[0];
        assert_eq!(row.len(), 18);
        for (x, cell) in row.iter().enumerate() {
            assert_eq!((cell.x, cell.y, cell.width), (x as u16, 0, 1));
            assert_eq!(cell.hyperlink.is_some(), (9..12).contains(&x));
            if x >= 12 { assert!(cell.text.is_empty()); }
        }
        assert_eq!(frame.text(), "aaa   ΔΔΔaaa");
        assert_eq!(row[9].hyperlink.as_deref(), Some("https://e.test"));
        t.write(b"\x1b[1;11H\x1b]8;;https://other.test\x1b\\a\x1b]8;;\x1b\\").unwrap();
        let next = t.frame().unwrap();
        assert_eq!(next.cells[0][10].hyperlink.as_deref(), Some("https://other.test"));
        assert_eq!(next.cells[0][11].hyperlink.as_deref(), Some("https://e.test"));
        assert_eq!(row[10].hyperlink.as_deref(), Some("https://e.test"));
    }
    #[test]
    fn clipped_wide_link_can_expand_without_its_spacer() {
        let mut term = Terminal::new(8, 2).unwrap();
        term.write("界".as_bytes()).unwrap();
        let frame = term.frame().unwrap();
        let mut line: CellLine = frame.cells[0][..1].iter().cloned().collect();
        assert_eq!(line.cells[0].width, 2);
        line.record_link(0, 2, b"wide");
        assert_eq!(line[0].hyperlink.as_deref(), Some("wide"));
        assert_eq!(line.len(), 1);
        assert_eq!(line.links[0].end, 2);
    }
    #[test]
    fn word_comparison_matches_all_unaligned_lengths_and_positions() {
        let bytes: Vec<u8> = (0..=255).collect();
        for len in 0..=128 {
            for offset in 0..8 {
                let a = &bytes[offset..offset + len];
                let mut buf = vec![0; len + 9];
                let b = &mut buf[7 - offset..7 - offset + len];
                b.copy_from_slice(a);
                assert!(same_text_bytes(a, b));
                assert!(!same_text_bytes(a, &bytes[..len + 1]));
                for i in 0..len {
                    b[i] ^= 1;
                    assert!(!same_text_bytes(a, b));
                    b[i] ^= 1;
                }
            }
        }
    }
    #[test]
    fn uri_spans_compare_canonical_text_and_preserve_gaps() {
        let mut line = CellLine::default();
        line.record_link(0, 1, b"hello");
        line.record_link(1, 1, b"hello");
        line.record_link(2, 1, b"\xff");
        line.record_link(3, 1, b"\xfe");
        line.record_link(4, 2, "�".as_bytes());
        line.record_link(7, 1, b"\xff");
        let spans: Vec<_> = line.links.iter().map(|s| (s.start, s.end, &*s.uri)).collect();
        assert_eq!(spans, [(0, 2, "hello"), (2, 6, "�"), (7, 8, "�")]);
    }
    #[test]
    fn inline_link_promotes_on_a_distinct_range_and_resets_after_recapture() {
        let mut t = Terminal::new(32, 2).unwrap();
        t.write(b"\x1b]8;;one\x07abc\x1b]8;;\x07").unwrap();
        let first = t.frame().unwrap();
        assert!(matches!(first.cells[0].links, Links::One(_)));
        t.write(b" \x1b]8;;one\x07d\x1b]8;;two\x07e\x1b]8;;\x07").unwrap();
        let second = t.frame().unwrap();
        assert!(matches!(second.cells[0].links, Links::Many(_)));
        let targets: Vec<_> = second.cells[0].link_spans().iter()
            .map(|s| (s.start, s.end, &*s.uri)).collect();
        assert_eq!(targets, [(0, 3, "one"), (4, 5, "one"), (5, 6, "two")]);
        t.write(b"\r\x1b[2Kplain").unwrap();
        assert!(t.frame().unwrap().cells[0].link_spans().is_empty());
        assert_eq!(first.cells[0][0].hyperlink.as_deref(), Some("one"));
        assert_eq!(second.cells[0][5].hyperlink.as_deref(), Some("two"));
    }
    #[test]
    fn fresh_ascii_target_must_validate_every_byte_and_restore_utf8() {
        let mut links = Links::default();
        for n in [1, 2, 7, 8, 9, 15, 16, 17, 23, 24, 31, 32, 33, 63, 64, 129, 255, 256] {
            for j in 0..n {
                let mut text = vec![b'0'; n];
                links.single(3, 9, &text);
                let ptr = links[0].uri.as_ptr();
                links.reset();
                text[j] = b'Z';
                links.single(4, 11, &text);
                assert_eq!(links[0].uri.as_ptr(), ptr);
                assert_eq!(links[0].uri.as_bytes(), text);
                links.reset();
                text[j] = 0x80;
                links.single(1, 3, &text);
                assert_eq!(&*links[0].uri, String::from_utf8_lossy(&text));
                links.reset();
            }
        }
    }
    #[test]
    fn singleton_retirement_keeps_exact_targets_and_drops_unconsumed_spares() {
        for len in [1, 2, 8, 16, 31, 32, 33, 128, 255, 256, 257] {
            let mut links = Links::default();
            links.single(2, 3, &vec![b'y'; len]);
            let held = links.clone();
            let ptr = links[0].uri.as_ptr();
            links.reset();
            assert!(links.is_empty());
            assert_eq!(matches!(&links, Links::One(one) if !one.live), len <= 256);
            links.single(4, 10, &vec![b'z'; len]);
            if len <= 256 { assert_eq!(links[0].uri.as_ptr(), ptr); }
            assert_eq!(&*links[0].uri, "z".repeat(len));
            assert_eq!(&*held[0].uri, "y".repeat(len));
            links.push(10, 11, Cow::Borrowed("next"));
            assert_eq!(links.len(), 2);
            links.reset();
            assert!(matches!(links, Links::Empty));
            links.single(0, 1, b"x");
            links.reset();
            links.reset();
            assert!(matches!(links, Links::Empty));
        }
    }
    #[test]
    fn link_recycle_matches_fresh_targets_and_drops_unused_storage() {
        let mut line = CellLine::default();
        line.record_link(0, 1, b"https://one");
        let held = line.clone();
        let ptr = line.links[0].uri.as_ptr();
        line.links.reset();
        assert_eq!(line, CellLine::default());
        line.record_link(1, 2, b"https://two");
        assert_eq!(line.links[0].uri.as_ptr(),ptr);
        assert_eq!(&*line.links[0].uri,"https://two");
        assert_eq!(&*held.links[0].uri,"https://one");
        line.links.reset();
        line.record_link(1, 1, b"\xff");
        assert_eq!(&*line.links[0].uri,"\u{fffd}");
        line.links.reset();
        line.links.reset();
        assert!(matches!(line.links, Links::Empty));
        line.record_link(1, 1, &[b'x'; 257]);
        line.links.reset();
        assert!(matches!(line.links, Links::Empty));
        line.record_link(1, 1, b"first");
        line.record_link(2, 1, b"second");
        line.links.reset();
        assert!(matches!(line.links, Links::Empty));
    }
    #[test]
    fn sparse_links_join_across_styles_but_skip_spacers_and_survive_cow() {
        let mut t = Terminal::new(26, 3).unwrap();
        t.write("P\x1b]8;;first\x1b\\ab\x1b[31m界Z\x1b[0m\x1b]8;;second\x1b\\d\x1b]8;;\x1b\\".as_bytes()).unwrap();
        let frame = t.frame().unwrap();
        let row = &frame.cells[0];
        let spans = row.link_spans();
        assert_eq!(spans.len(), 2);
        assert_eq!((spans[0].start, spans[0].end, &*spans[0].uri), (1, 6, "first"));
        assert_eq!((spans[1].start, spans[1].end, &*spans[1].uri), (6, 7, "second"));
        assert_eq!(row[3].hyperlink.as_deref(), Some("first"));
        assert_eq!(row[4].width, 0);
        assert_eq!(row[4].hyperlink, None);
        let full = row.iter().cloned().collect::<CellLine>();
        assert_eq!(&full, &**row);
        let mut edit = row.clone();
        Arc::make_mut(&mut edit)[3].hyperlink = None;
        assert!(edit.link_spans().is_empty());
        assert_ne!(&edit, row);
        assert_eq!(row[3].hyperlink.as_deref(), Some("first"));
    }
    #[test]
    fn cached_link_presence_never_reuses_the_destination() {
        let mut t = Terminal::new(12, 2).unwrap();
        for (style, url) in [("0", "one"), ("0", "two"), ("31", "red"), ("0", "new")] {
            let text = format!("\r\x1b[{style}m\x1b]8;;https://{url}\x1b\\xxx\x1b]8;;\x1b\\\x1b[0mxxx");
            t.write(text.as_bytes()).unwrap();
            let f = t.frame().unwrap();
            for (x, cell) in f.cells[0][..6].iter().enumerate() {
                assert_eq!(cell.text, "x");
                assert_eq!(cell.foreground != f.foreground, x < 3 && style == "31");
                assert_eq!(cell.hyperlink.as_deref(), (x < 3).then_some(format!("https://{url}").as_str()));
            }
        }
        t.write(b"\r\n\r\n").unwrap();
        let f = t.frame().unwrap();
        assert!(f.above.last().unwrap().iter().all(|c| c.hyperlink.is_none()));
    }
    #[test]
    fn linked_runs_regain_destinations_on_entering_the_viewport() {
        let mut t = Terminal::new(25, 4).unwrap();
        for i in 0..20 {
            let line = format!("\x1b]8;;link{i}\x07aa界b\x1b[31mcc\x1b[0m\x1b]8;;\x07\r\n");
            t.write(line.as_bytes()).unwrap();
        }
        let bottom = t.frame().unwrap();
        for offset in [-1, -3, -6, 5, 5] {
            t.scroll_viewport(offset);
            let f = t.frame().unwrap();
            for row in f.above.iter().chain(f.below.iter()) {
                assert!(row.link_spans().is_empty());
                assert!(row.iter().all(|c| c.hyperlink.is_none() && c.y == 0));
            }
            for (y, row) in f.cells.rows().enumerate() {
                let number = f.scroll_offset + y as u64;
                if number >= 20 { continue; }
                let link = format!("link{number}");
                let range = &row.link_spans()[0];
                assert_eq!((range.start, range.end, &*range.uri), (0, 7, link.as_str()));
                assert_eq!(row[3].width, 0);
                assert_eq!(row[3].hyperlink, None);
                assert_ne!(row[5].foreground, f.foreground);
            }
        }
        assert_eq!(bottom.cells, t.frame().unwrap().cells);
    }
    #[test]
    fn equal_styles_only_share_appearance_within_the_same_update() {
        let mut t = Terminal::new(8, 6).unwrap();
        t.write(b"\x1b[31;44;4:3;58:5:3mABCDEFGH12\x1b]8;;one\x07a\x1b]8;;two\x07b\x1b]8;;\x07c").unwrap();
        let a = t.frame().unwrap();
        let row = &a.cells[1];
        assert_ne!(row[0].attributes & (1 << 28), 0);
        assert_eq!(a.cells[0][0].attributes & (1 << 28), 0);
        assert_eq!(row[2].hyperlink.as_deref(), Some("one"));
        assert_eq!(row[3].hyperlink.as_deref(), Some("two"));
        assert_eq!(row[4].hyperlink, None);
        assert_eq!(row[3].underline_style, 3);
        for (index, rgb) in [(1, [1,2,3]), (4, [4,5,6]), (3, [7,8,9])] {
            check(unsafe { rp_palette(t.handle.as_ptr(), index, rgb.as_ptr()) }, "palette").unwrap();
        }
        let b = t.frame().unwrap();
        for cell in b.cells[0].iter().chain(b.cells[1][..5].iter()) {
            assert_eq!(cell.foreground, [1,2,3]);
            assert_eq!(cell.background, [4,5,6]);
            assert_eq!(cell.underline_color, 0xff070809);
        }
        assert_ne!(row[3].underline_color, 0xff070809);
        t.write("\x1b[0m\x1b[3;1H\x1b[45m\x1b[K\x1b[1;31mZ\u{301}Z\x1b[0m!".as_bytes()).unwrap();
        let c = t.frame().unwrap();
        assert_eq!(c.cells[2][0].text, "Z\u{301}");
        assert_eq!(c.cells[2][1].text, "Z");
        assert_ne!(c.cells[2][2].background, c.cells[2][3].background);
    }
    #[test]
    fn styled_codepoints_use_current_colors_links_and_graphemes() {
        let mut t = Terminal::new(30, 3).unwrap();
        for (url, palette, rgb) in [
            ("first", "1=#123456", [0x12, 0x34, 0x56]),
            ("other", "1=#fedcba", [0xfe, 0xdc, 0xba]),
        ] {
            t.theme(&serde_json::json!({"palette": [palette]})).unwrap();
            let text = format!("\r\x1b[31;48;2;4;5;6;4:3;58:5:1m\x1b]8;;https://{url}\x1b\\aaa\x1b]8;;\x1b\\a\u{301}\x1b[0;41;38;2;7;8;9ma\x1b[0m");
            t.write(text.as_bytes()).unwrap();
            let frame = t.frame().unwrap();
            let row = &frame.cells[0];
            for x in 0..4 {
                assert_eq!(row[x].foreground, rgb);
                assert_eq!(row[x].background, [4, 5, 6]);
                assert_eq!(row[x].underline_style, 3);
                assert_eq!(row[x].underline_color, u32::from_be_bytes([255, rgb[0], rgb[1], rgb[2]]));
            }
            assert_eq!(row[2].hyperlink.as_deref(), Some(format!("https://{url}").as_str()));
            assert_eq!(row[3].hyperlink, None);
            assert_eq!(row[3].text, "a\u{301}");
            assert_eq!(row[4].foreground, [7, 8, 9]);
            assert_eq!(row[4].background, rgb);
        }
    }
    #[test]
    fn raw_plain_glyphs_do_not_cache_colors_styles_links_or_graphemes() {
        let mut t = Terminal::new(18, 3).unwrap();
        t.write(b"axxa").unwrap();
        let old = t.frame().unwrap();
        t.theme(&serde_json::json!({"foreground":"#123456","background":"#789abc"})).unwrap();
        t.write("\r\x1b[31ma\x1b[0mx\u{301}\x1b]8;;https://x\x1b\\x\x1b]8;;\x1b\\a".as_bytes()).unwrap();
        let frame = t.frame().unwrap();
        let row = &frame.cells[0];
        assert_ne!(row[0].foreground, row[3].foreground);
        assert_eq!(row[1].text, "x\u{301}");
        assert_eq!(row[2].hyperlink.as_deref(), Some("https://x"));
        assert_eq!(row[3].foreground, [0x12, 0x34, 0x56]);
        assert_eq!(row[3].background, [0x78, 0x9a, 0xbc]);
        assert_ne!(old.cells[0][3].foreground, row[3].foreground);
        t.write(b"\rax xa").unwrap();
        let reset = t.frame().unwrap();
        assert_eq!(reset.text(), "ax xa");
        assert!(reset.cells.iter().all(|c| c.hyperlink.is_none()));
    }
    #[test]
    fn plain_cells_interleave_with_styled_graphemes_and_wide_spacers() {
        let mut terminal = Terminal::new(16, 3).unwrap();
        terminal.write("a漢e\u{301}\x1b[31mZ\x1b[0m b".as_bytes()).unwrap();
        let frame = terminal.frame().unwrap();
        let cells = &frame.cells[0];
        assert_eq!(cells[0].text, "a");
        assert_eq!((&*cells[1].text, cells[1].width), ("漢", 2));
        assert_eq!(cells[2].width, 0);
        assert_eq!(cells[3].text, "e\u{301}");
        assert_eq!(cells[4].text, "Z");
        assert_ne!(cells[4].attributes & (1 << 9), 0);
        assert_eq!(cells[5].text, " ");
        assert_eq!(cells[6].text, "b");
        assert_eq!(cells[7].text, "");
        assert_eq!(cells[7].attributes, cells[0].attributes);
        assert_eq!(cells[7].background, frame.background);
    }
    #[test]
    fn frame_retains_color_roles_for_client_side_appearance() {
        let mut terminal = Terminal::new(20, 3).unwrap();
        terminal
            .write(b"A\x1b[31mB\x1b[38;2;12;34;56mC\x1b[0m\x1b[42m \x1b[0m\x1b[48;2;244;244;244mP")
            .unwrap();
        let frame = terminal.frame().unwrap();
        let a = &frame.cells[0][0];
        let b = &frame.cells[0][1];
        let c = &frame.cells[0][2];
        let bg = &frame.cells[0][3];
        assert_ne!(a.attributes & 128, 0);
        assert_ne!(a.attributes & 256, 0);
        assert_ne!(b.attributes & 512, 0);
        assert_eq!((b.attributes >> 11) & 255, 1);
        assert_eq!(c.attributes & (128 | 512), 0);
        assert_eq!(c.foreground, [12, 34, 56]);
        assert_ne!(bg.attributes & 1024, 0);
        assert_eq!((bg.attributes >> 19) & 255, 2);
        let prompt = &frame.cells[0][4];
        assert_ne!(prompt.attributes & 128, 0);
        assert_eq!(prompt.attributes & (256 | 1024), 0);
        assert_eq!(prompt.background, [244, 244, 244]);
    }
    #[test] fn synchronized_redraw_holds_partial_frames_and_has_a_bounded_timeout() {
        let mut terminal=Terminal::new(40,5).unwrap();
        terminal.write(b"complete screen").unwrap();
        assert!(terminal.check_render_hold(|_| panic!("no timeout to check")).unwrap());
        assert!(terminal.render_ready_at(0).unwrap());
        terminal.write(b"\x1b[?2026h\x1b[2J\x1b[H").unwrap();
        assert!(!terminal.render_ready_at(10).unwrap());
        terminal.write(b"new screen").unwrap();
        assert!(!terminal.render_ready_at(500).unwrap());
        terminal.write(b"\x1b[?2026l").unwrap();
        assert!(terminal.render_ready_at(510).unwrap());
        assert!(terminal.frame().unwrap().text().contains("new screen"));
        terminal.write(b"\x1b[?2026h").unwrap();
        assert!(!terminal.render_ready_at(600).unwrap());
        assert!(terminal.render_ready_at(1600).unwrap());
        assert!(terminal.render_ready_at(1700).unwrap());
        // A new hold must reset the timer even if its end/start share one chunk.
        terminal.write(b"\x1b[?2026l\x1b[?2026h").unwrap();
        assert!(!terminal.render_ready_at(1800).unwrap());
        terminal.resize(40,6,8,16).unwrap();
        assert!(terminal.render_ready_at(1810).unwrap());
        assert!(terminal.check_render_hold(|_| panic!("hold ended")).unwrap());
    }

    #[test] fn pointers_report_the_exact_pixel_button_and_drag_to_programs_that_ask() {
        let mut terminal=Terminal::new(80,24).unwrap();
        assert!(terminal.pointer(1,0,123.0,45.0,10,20).unwrap().is_empty());
        terminal.write(b"\x1b[?1002h\x1b[?1006h").unwrap();
        // Without pixel reports a pointer still names its cell.
        assert_eq!(terminal.pointer(1,0,123.0,45.0,10,20).unwrap(),b"\x1b[<0;13;3M\x1b[<0;13;3m");
        terminal.write(b"\x1b[?1016h").unwrap();
        assert_eq!(terminal.pointer(1,0,123.0,45.0,10,20).unwrap(),b"\x1b[<0;123;45M\x1b[<0;123;45m");
        // A drag is a press, motion with the button held, and a release where the finger lifted.
        assert_eq!(terminal.pointer(1,1,123.0,45.0,10,20).unwrap(),b"\x1b[<0;123;45M");
        assert_eq!(terminal.pointer(1,3,300.0,46.0,10,20).unwrap(),b"\x1b[<32;300;46M");
        assert_eq!(terminal.pointer(1,2,300.0,46.0,10,20).unwrap(),b"\x1b[<0;300;46m");
        // The right button, with a position outside the grid pulled back to its edge.
        assert_eq!(terminal.pointer(2,0,5000.0,-3.0,10,20).unwrap(),b"\x1b[<2;799;0M\x1b[<2;799;0m");
    }
    #[test]
    fn pointer_guard_tracks_current_mouse_flag_across_screen_changes() {
        let mut t = Terminal::new(20, 6).unwrap();
        for mode in ["1006h", "1049h", "1007h", "1000h", "1000l", "1002h", "1049l", "1002l", "1003h"] {
            t.write(format!("\x1b[?{mode}").as_bytes()).unwrap();
            let enabled = t.input_flags().unwrap() & 1 != 0;
            assert_eq!(!t.click(2, 3, 8, 16).unwrap().is_empty(), enabled);
            assert_eq!(!t.pointer(1, 1, 16.0, 48.0, 8, 16).unwrap().is_empty(), enabled);
        }
    }
    #[test]
    fn atomic_tap_respects_capacity_and_never_publishes_a_partial_release() {
        let mut t = Terminal::new(400, 80).unwrap();
        t.write(b"\x1b[?1000h\x1b[?1006h").unwrap();
        for m in [1006, 1016, 1005, 1015, 9] {
            t.write(format!("\x1b[?{m}h").as_bytes()).unwrap();
            for &(x, y, cw, ch) in &[(0.0, 0.0, 1, 1), (129.0, 37.0, 10, 24), (19876543.0, 932567.0, 60000, 20000)] {
                let start = t.pointer(1, 1, x, y, cw, ch).unwrap();
                let end = t.pointer(1, 2, x, y, cw, ch).unwrap();
                let expected = [start.as_slice(), end.as_slice()].concat();
                for cap in (0..=expected.len()+1).chain([63, 64, 127, 128, 129]) {
                    let mut guarded = [0xb6; 131];
                    let mut n = 0;
                    let r = unsafe { rp_pointer(t.handle.as_ptr(), 1, 0, x, y, cw, ch,
                        guarded[1..].as_mut_ptr(), cap, &mut n) };
                    assert_eq!(r == 0, cap >= expected.len());
                    assert_eq!((guarded[0], guarded[cap+1]), (0xb6, 0xb6));
                    if r == 0 {
                        assert_eq!(&guarded[1..1+n], expected);
                    } else {
                        assert_eq!(n, start.len());
                    }
                }
            }
            t.write(format!("\x1b[?{m}l").as_bytes()).unwrap();
        }
    }
    #[test]
    fn paired_taps_match_independent_press_and_release_in_all_mouse_modes() {
        let mut t = Terminal::new(257, 33).unwrap();
        for mode in [9, 1000, 1002, 1003] {
            t.write(format!("\x1b[?{mode}h").as_bytes()).unwrap();
            for format in [1006, 1016, 1005, 1015] {
                t.write(format!("\x1b[?{format}h").as_bytes()).unwrap();
                for &(cw, ch) in &[(0, 0), (8, 16), (105, 91)] {
                    for &(x, y) in &[(0.0, 0.0), (0.5, 3.5), (75.9, 18.1), (-5.0, 39.0), (1e6, 1e6)] {
                        for button in [0, 1, 2, 3, 4, 5, 6, 8, 9, 10, 255] {
                            let pair = t.pointer(button, 0, x, y, cw, ch).unwrap();
                            let mut expected = t.pointer(button, 1, x, y, cw, ch).unwrap();
                            expected.extend(t.pointer(button, 2, x, y, cw, ch).unwrap());
                            assert_eq!(pair, expected, "{mode}, {format}, {button}, {x}/{y}, {cw}/{ch}");
                        }
                    }
                }
                t.write(format!("\x1b[?{format}l").as_bytes()).unwrap();
                let mut expected = t.pointer(1, 1, 100.0, 99.0, 10, 22).unwrap();
                expected.extend(t.pointer(1, 2, 100.0, 99.0, 10, 22).unwrap());
                assert_eq!(t.pointer(1, 0, 100.0, 99.0, 10, 22).unwrap(), expected);
            }
            t.write(format!("\x1b[?{mode}l").as_bytes()).unwrap();
        }
        // Mode bits need not be exclusive. The live encoder decides
        // which event and format actually apply, including after restore.
        for mode in ["1006h", "1000h", "9h", "1002h", "1016h", "1000l", "9h"] {
            t.write(format!("\x1b[?{mode}").as_bytes()).unwrap();
            let (mut fresh, _) = Terminal::decode(&t.encode().unwrap()).unwrap();
            let mut expected = fresh.pointer(1, 1, 25.0, 49.5, 10, 11).unwrap();
            expected.extend(fresh.pointer(1, 2, 25.0, 49.5, 10, 11).unwrap());
            assert_eq!(t.click(2, 4, 10, 11).unwrap(), expected);
        }
    }
    #[test]
    fn reused_mouse_settings_match_new_encoders_for_mixed_events() {
        let mut t = Terminal::new(32, 7).unwrap();
        for &(cols, rows, cw, ch) in &[(32, 7, 7, 16), (8, 5, 7, 16), (8, 5, 3, 9), (8, 5, 0, 0), (32, 7, 7, 16)] {
            t.resize(cols, rows, 8, 16).unwrap();
            for mode in ["1002h", "1006h", "1016h", "1016l", "1002l", "1003h", "1003l"] {
                t.write(format!("\x1b[?{mode}").as_bytes()).unwrap();
                let snapshot = t.encode().unwrap();
                for (button, phase) in [(1, 3), (1, 3), (2, 1), (1, 2), (1, 0), (2, 3)] {
                    let (mut fresh, _) = Terminal::decode(&snapshot).unwrap();
                    assert_eq!(t.pointer(button, phase, 73.0, 57.0, cw, ch).unwrap(),
                        fresh.pointer(button, phase, 73.0, 57.0, cw, ch).unwrap());
                }
                let (mut fresh, _) = Terminal::decode(&snapshot).unwrap();
                assert_eq!(t.wheel(true, 13, 4, cw, ch).unwrap(), fresh.wheel(true, 13, 4, cw, ch).unwrap());
                assert_eq!(t.click(4, 3, cw, ch).unwrap(), fresh.click(4, 3, cw, ch).unwrap());
            }
        }
    }
    #[test]
    fn repeated_pointer_reports_follow_current_geometry_and_modes() {
        let mut t = Terminal::new(80, 24).unwrap();
        t.write(b"\x1b[?1002h\x1b[?1006h").unwrap();
        for _ in 0..3 {
            assert_eq!(t.pointer(1, 3, 30.0, 44.0, 10, 20).unwrap(), b"\x1b[<32;4;3M");
        }
        t.resize(8, 4, 6, 12).unwrap();
        assert_eq!(t.pointer(2, 1, 30.0, 44.0, 6, 12).unwrap(), b"\x1b[<2;6;4M");
        assert_eq!(t.wheel(true, 3, 2, 6, 12).unwrap(), b"\x1b[<65;4;3M");
        t.write(b"\x1b[?1002l").unwrap();
        assert!(t.pointer(1, 3, 30.0, 44.0, 6, 12).unwrap().is_empty());
        t.write(b"\x1b[?1002h\x1b[?1016h").unwrap();
        assert_eq!(t.pointer(1, 3, 30.0, 44.0, 6, 12).unwrap(), b"\x1b[<32;30;44M");
    }
    #[test] fn feeding_can_stop_at_each_numbered_frame_without_losing_bytes() {
        let mut replica=Replica::new(7);
        replica.feed(&Terminal::new(40,5).unwrap().encode().unwrap()).unwrap();
        let stream=b"one\x1b_rexcast;frame=1\x1b\\ two\x1b_rexcast;frame=2\x1b\\ three";
        assert!(replica.feed_frame(stream).unwrap());
        assert_eq!((replica.cast_frame,replica.terminal().unwrap().text().unwrap().trim_end().to_owned()),(Some(1),"one".to_owned()));
        assert!(replica.feed_frame(b"").unwrap());
        assert_eq!((replica.cast_frame,replica.terminal().unwrap().text().unwrap().trim_end().to_owned()),(Some(2),"one two".to_owned()));
        assert!(!replica.feed_frame(b"").unwrap());
        assert_eq!(replica.terminal().unwrap().text().unwrap().trim_end(),"one two three");
        // Plain feeding reads through frame numbers and anything a stop left behind.
        assert!(replica.feed_frame(b"\x1b_rexcast;frame=3\x1b\\ four").unwrap());
        replica.feed(b" five").unwrap();
        assert_eq!(replica.terminal().unwrap().text().unwrap().trim_end(),"one two three four five");
    }
    #[test]
    fn short_vt_writes_match_boundary_parser_in_every_pending_state() {
        // An explicit second slice always uses vt_write_until, and a
        // boundary in its first slice must leave that second slice untouched.
        fn compare(prefix: &[u8], input: &[u8]) {
            let mut a = Terminal::new(32, 3).unwrap();
            let mut b = Terminal::new(32, 3).unwrap();
            for t in [&mut a, &mut b] { t.write(prefix).unwrap(); }
            let mut pending = input;
            while pending.len() > 1 {
                let (mut ea, mut eb) = (None, None);
                let n = a.step(pending, &[], &mut ea).unwrap();
                let (first, last) = pending.split_at(pending.len() - 1);
                assert_eq!(n, b.step(first, last, &mut eb).unwrap(), "{prefix:?} {input:?}");
                assert_eq!(ea, eb);
                pending = &pending[n..];
            }
            for t in [&mut a, &mut b] {
                t.write(pending).unwrap();
                t.write(b"\x1b\\\x1b[Htail").unwrap();
            }
            let fa = a.frame().unwrap();
            let fb = b.frame().unwrap();
            assert_eq!(fa.cells, fb.cells);
            assert_eq!(fa.cursor_position, fb.cursor_position);
            assert_eq!(fa.input_flags, fb.input_flags);
        }
        for prefix in [&b""[..], b"\x1b", b"\x1b[", b"\xe2\x82", b"\x1b_APC", b"\x1bX", b"\x1b^", b"\x1b]52;c;", b"\x1bP0q"] {
            for input in [&b"\x1b[2;4Hhello"[..], b"hello", b"_next", b"\x1b_new", b"YQ==\x07", b"\x1b\\after", b"[?25l"] {
                compare(prefix, input);
            }
        }
        for byte in 0..=255 {
            let mut batch = *b"text and suffix!";
            batch[byte as usize % 15] = byte;
            compare(b"\x1b_payload", &batch);
        }
        for byte in [0x18, 0x1a, 0x1b, 0x80, 0x90, 0x9b, 0x9c, 0x9d] {
            for i in 0..16 {
                let mut batch = [b'A'; 16];
                batch[i] = byte;
                compare(b"\x1b^pending", &batch);
            }
        }
        for len in (2..=17).chain([63, 64, 65]) {
            let mut batch = vec![b'z'; len];
            compare(b"", &batch);
            batch[0] = 0x1b;
            compare(b"\x1b_payload", &batch);
            for i in 1..len {
                batch[i] = 0x18;
                compare(b"\x1b_payload", &batch[1..]);
                batch[i] = b'z';
            }
        }
    }
    #[test]
    fn consecutive_stops_report_only_this_writes_progress_and_callbacks() {
        let stream = b"head\x1b]52;c;b25l\x07\x1b]52;c;dHdv\x07\x1b_Xone\x1b\\\x1b_Ga=T,i=1,f=24,s=1,v=1,m=1;AQID\x1b\\\x1b_Gm=0;\x1b\\after\x1b_Xtwo\x1b\\!";
        let snapshot = Terminal::new(28, 4).unwrap().encode().unwrap();
        for split in 1..=stream.len() {
            let (mut joined, _) = Terminal::decode(&snapshot).unwrap();
            let mut whole = Terminal::new(28, 4).unwrap();
            let mut events = Vec::new();
            let mut offset = 0;
            while offset < stream.len() {
                let input = &stream[offset..];
                let (head, tail) = input.split_at(if offset < split { split-offset } else { input.len() });
                let (mut left, mut right) = (None, None);
                let n = joined.step(head, tail, &mut left).unwrap();
                assert_eq!(n, whole.step(input, &[], &mut right).unwrap());
                assert_eq!(left, right);
                offset += n;
                events.extend(left.into_iter().flatten());
                assert_eq!(joined.frame().unwrap().cells, whole.frame().unwrap().cells);
            }
            assert_eq!(events, [(1, b"two".to_vec()), (0, b"Xone".to_vec()), (0, b"Xtwo".to_vec())]);
            let mut empty = None;
            assert_eq!(joined.step(b"more", &[], &mut empty).unwrap(), 4);
            assert!(empty.is_none());
        }
    }
    #[test]
    fn resume_numbered_frames_at_every_split_with_clipboard_and_resize() {
        let snapshot = Terminal::new(40, 5).unwrap().encode().unwrap();
        let start = b"A\x1b_rexcast;frame=1\x1b";
        let rest = b"\\\x1b]52;c;b25l\x07\x1b]52;c;/w==\x07\x1b_rex1;7;{\"type\":\"resize\",\"cols\":51,\"rows\":6}\x1b\\B\x1b_rexcast;frame=2\x1b\\C\x1b_rexcast;frame=3\x1b\\D";
        for split in 0..=rest.len() {
            let mut r = Replica::new(7);
            r.feed(&snapshot).unwrap();
            assert!(r.feed_frame(&[start.as_slice(), &rest[..split]].concat()).unwrap());
            assert_eq!(r.terminal().unwrap().frame().unwrap().text(), "A");
            assert!(r.feed_frame(&rest[split..]).unwrap());
            assert_eq!(r.cast_frame, Some(2));
            assert_eq!(r.events.len(), 1);
            assert!(r.clipboard_write.is_none(), "clipboard split {split}");
            let f = r.terminal().unwrap().frame().unwrap();
            assert_eq!((f.columns, f.rows), (51, 6));
            assert_eq!(f.text(), "AB");
            assert!(r.feed_frame(b"E").unwrap());
            assert_eq!(r.cast_frame, Some(3));
            assert_eq!(r.terminal().unwrap().frame().unwrap().text(), "ABC");
            r.feed(b"F").unwrap();
            assert_eq!(r.terminal().unwrap().frame().unwrap().text(), "ABCDEF");
        }
    }
    #[test] fn a_picture_senders_frame_number_is_kept_for_acknowledgement() {
        let mut replica=Replica::new(7);
        replica.feed(&Terminal::new(20,5).unwrap().encode().unwrap()).unwrap();
        assert_eq!(replica.cast_frame,None);
        replica.feed(b"\x1b_rexcast;frame=41\x1b\\\x1b_rexcast;frame=42\x1b\\").unwrap();
        assert_eq!(replica.cast_frame,Some(42));
        replica.feed(b"\x1b_rexcast;frame=type this\x1b\\").unwrap();
        assert_eq!(replica.cast_frame,Some(42));
        assert!(replica.events.is_empty());
    }
    #[test] fn clicks_obey_mouse_modes_and_pair_press_with_release() {
        let mut terminal=Terminal::new(80,24).unwrap();
        assert!(terminal.click(4,5,10,20).unwrap().is_empty());
        terminal.write(b"\x1b[?1000h\x1b[?1006h").unwrap();
        assert_eq!(terminal.click(4,5,10,20).unwrap(),b"\x1b[<0;5;6M\x1b[<0;5;6m");
        assert_eq!(terminal.click(-20,999,0,0).unwrap(),b"\x1b[<0;1;24M\x1b[<0;1;24m");
        let snapshot=terminal.encode().unwrap();let (mut restored,_)=Terminal::decode(&snapshot).unwrap();
        assert_eq!(restored.click(79,23,10,20).unwrap(),b"\x1b[<0;80;24M\x1b[<0;80;24m");
        restored.write(b"\x1b[?1006l").unwrap();
        assert_eq!(restored.click(4,5,10,20).unwrap(),b"\x1b[M %&\x1b[M#%&");
        restored.write(b"\x1b[?1000l").unwrap();assert!(restored.click(4,5,10,20).unwrap().is_empty());
    }

    #[test] fn mouse_modes_survive_snapshots_and_encode_wheel_direction() {
        let mut terminal=Terminal::new(80,24).unwrap();
        terminal.write(b"\x1b[?1049h\x1b[?1007l\x1b[?1000h\x1b[?1006h").unwrap();
        assert_eq!(terminal.input_flags().unwrap()&7,3);
        assert_eq!(terminal.wheel(false,4,5,10,20).unwrap(),b"\x1b[<64;5;6M");
        assert_eq!(terminal.wheel(true,4,5,10,20).unwrap(),b"\x1b[<65;5;6M");
        let snapshot=terminal.encode().unwrap();let (mut restored,_)=Terminal::decode(&snapshot).unwrap();
        assert_eq!(restored.frame().unwrap().input_flags&7,3);
        restored.write(b"\x1b[?1000l\x1b[?1007h").unwrap();assert_eq!(restored.input_flags().unwrap()&7,6);
    }

    #[test]
    fn osc8_destinations_survive_wrapping_snapshot_and_metadata_only_replacement() {
        let mut terminal=Terminal::new(8,5).unwrap();
        terminal.write(b"\x1b]8;id=docs;https://example.com/one\x1b\\Open docs now\x1b]8;;\x1b\\!").unwrap();
        let first=terminal.frame().unwrap();
        let linked: Vec<_>=first.cells.iter().filter(|c|c.hyperlink.is_some()).collect();
        assert!(linked.len()>=12);assert!(linked.iter().any(|c|c.y>0));
        assert!(linked.iter().all(|c|c.hyperlink.as_deref()==Some("https://example.com/one")));
        assert!(first.cells.iter().any(|c|c.text=="!" && c.hyperlink.is_none()));
        let snapshot=terminal.encode().unwrap();let (mut restored,_)=Terminal::decode(&snapshot).unwrap();
        assert_eq!(first.cells,restored.frame().unwrap().cells);
        restored.write(b"\x1b[H\x1b]8;;https://example.com/two\x07Open\x1b]8;;\x07").unwrap();
        let next=restored.frame().unwrap();
        assert_eq!(next.cells[0][0].text,first.cells[0][0].text);
        assert_eq!(next.cells[0][0].hyperlink.as_deref(),Some("https://example.com/two"));
        assert_ne!(next.cells[0][0],first.cells[0][0]);
    }

    #[test]
    fn soft_wrap_flags_survive_snapshots_and_distinguish_hard_newlines() {
        let mut terminal=Terminal::new(10,5).unwrap();
        terminal.write(b"https://example.com/abc\r\nNEXT").unwrap();
        let frame=terminal.frame().unwrap();
        let flags=|row:u16|frame.cells.iter().find(|c|c.x==0 && c.y==row).unwrap().attributes;
        assert_ne!(flags(0)&(1<<29),0);assert_ne!(flags(0)&(1<<27),0);
        assert_ne!(flags(1)&(1<<28),0);assert_ne!(flags(1)&(1<<27),0);
        assert_ne!(flags(2)&(1<<28),0);assert_eq!(flags(2)&(1<<27),0);
        assert_eq!(flags(3)&(1<<28),0);
        let (mut restored,_)=Terminal::decode(&terminal.encode().unwrap()).unwrap();
        assert_eq!(frame.cells,restored.frame().unwrap().cells);
    }

    #[test]
    fn styled_and_colored_underlines_preserve_sgr_modes_and_palette_or_rgb_colors() {
        let mut terminal = Terminal::new(20, 4).unwrap();
        // SGR 4:3 curly + 58:2::255:80:40 RGB color, then SGR 4:2 double + 58:5:9 palette color, then dotted/dashed.
        terminal
            .write(b"\x1b[4:3;58:2::255:80:40mAB\x1b[4:2;58:5:9mC\x1b[4:4;59mD\x1b[4:5mE\x1b[0m")
            .unwrap();
        let frame = terminal.frame().unwrap();
        let at = |col: u16| frame.cells.iter().find(|c| c.y == 0 && c.x == col).unwrap();
        assert_eq!(at(0).underline_style, 3);
        assert_eq!(at(0).underline_color, 0xffff5028);
        assert_eq!(at(1).underline_style, 3);
        assert_eq!(at(1).underline_color, 0xffff5028);
        assert_eq!(at(2).underline_style, 2);
        assert_ne!(at(2).underline_color, 0);
        assert_eq!(at(2).underline_color & 0xff000000, 0xff000000);
        assert_eq!(at(3).underline_style, 4);
        assert_eq!(at(3).underline_color, 0);
        assert_eq!(at(4).underline_style, 5);
        assert_eq!(at(4).underline_color, 0);
    }

}
