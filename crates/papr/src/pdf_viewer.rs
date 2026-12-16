//! Internal PDF viewer – optimised rendering pipeline.
//!
//! # Root-cause summary (why scrolling felt sluggish)
//!
//! ## Problem 1 – full image re-encoded every frame (THE bottleneck)
//! The old code called `picker.new_resize_protocol(cropped)` on **every scroll event**,
//! creating a brand-new `StatefulProtocol` with a zeroed hash.  When
//! `StatefulImage::render` called `needs_resize()` it compared source-hash ≠ stored-hash
//! and triggered `resize_encode()` → `transmit_virtual()` which base64-encodes the
//! entire RGBA pixel buffer (~8 MB) into a Kitty escape string on every frame.
//!
//! Fix: we now manage the Kitty protocol ourselves.  We call `transmit_virtual` once per
//! unique (page, `scroll_px`, `pixel_w`, `pixel_h`) crop, store the resulting escape string,
//! and write it directly to the ratatui buffer.  Subsequent frames that show the same
//! crop pay **zero** encode cost – only the unicode-placeholder rows are re-written,
//! which is negligible.
//!
//! ## Problem 2 – spring constant too high, hiding per-frame position change
//! A lerp factor of `1 - exp(-24 * dt)` at 16 ms dt ≈ 0.32.  Each frame only moves
//! 32% of the remaining distance, so the last few pixels drag for multiple frames.
//! We tightened the constant to 18 and added a snap threshold of 1.0 px.
//!
//! ## Problem 3 – event loop drew *before* reading events
//! The old loop: draw → compute timeout → read keys → `force_redraw`.  A keypress
//! therefore only affected the *next* loop iteration.  The new loop: read keys → draw.
//! (Handled in main.rs – see comments there.)
//!
//! ## Background rendering
//! Every page is rasterised by `pdftoppm` and decoded/scaled on a dedicated
//! OS thread so the draw path is never blocked on I/O.  The current page plus
//! two neighbours on each side are always pre-rendered.
//!
//! ## Path-scoped cache keys
//! Every cache entry is keyed by `(path, page, dpi, pixel_w)` so that
//! different PDFs never share cached images or temporary raster files.
//!
//! ## Continuous scrolling (full-screen viewer on Kitty-protocol terminals)
//! Re-encoding a viewport-sized crop for every animation frame cannot keep up
//! with smooth scrolling on high-DPI displays (~25 MB per frame on Retina).
//! The full-screen viewer therefore uploads every rendered page to the
//! terminal **once** (as its own Kitty image, preferably via a temporary file
//! so no base64 crosses the PTY) and scrolls by re-issuing tiny placement
//! commands that select a pixel-exact source rectangle of each visible page.
//! Pages are laid out as one continuous strip separated by a small gap, just
//! like a browser PDF viewer.  Placements use a z-index below
//! non-default-background cells, so popups and the status bar naturally
//! cover the document.  The placement commands are written right after each
//! Ratatui draw (see [`flush_terminal_graphics`]) inside a synchronized
//! update, so text and images change atomically.
//!
//! Environment overrides:
//! * `PAPR_PDF_CONTINUOUS=0` disables continuous mode (legacy crop renderer).
//! * `PAPR_KITTY_TRANSFER=direct|file` forces the image transfer medium.
//!   The default is `file`, except in SSH sessions where the terminal cannot
//!   read local files.

use crate::state::{App, AppMode, Page, PdfAnnotationTool};

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as FmtWrite;
use std::hash::{Hash, Hasher};
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::thread;

use anyhow::{Context, Result};
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use flate2::{Compression, write::ZlibEncoder};
use image::{DynamicImage, Rgba, RgbaImage};
use num_traits::ToPrimitive;
use papr_core::{PdfDocumentHighlights, PdfHighlightStroke};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph, Widget},
};
use ratatui_image::{
    Resize, StatefulImage,
    picker::{Picker, ProtocolType},
};

// ---------------------------------------------------------------------------
// Cache key helpers
// ---------------------------------------------------------------------------

fn path_fingerprint(path: &Path) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    h.finish()
}

// ---------------------------------------------------------------------------
// Rendered page
// ---------------------------------------------------------------------------

/// A single rasterised + scaled page, stored behind an `Arc` so it can be
/// cheaply cloned by the draw function without copying pixels.
#[derive(Clone)]
struct RenderedPage {
    pixel_h: u32,
    /// Unannotated full-page image scaled to the terminal pixel width.
    base_image: Arc<RgbaImage>,
    /// Full-page image with highlight strokes composited on top.
    image: Arc<RgbaImage>,
}

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

// (path, document generation, page, dpi, pixel_w). The generation prevents
// render jobs for an old on-disk PDF from repopulating a freshly invalidated
// cache entry after a live LaTeX rebuild.
type PageKey = (PathBuf, u64, usize, u32, u32);
/// Identifies one horizontal strip `(page_key, tile_index)` uploaded to the
/// terminal in continuous scrolling mode.
type TileKey = (PageKey, u32);

/// Maximum height (in pixels) of a single continuous-mode Kitty image tile.
/// Splitting tall Retina pages into bands keeps terminal VRAM small while
/// allowing neighbor tiles across page seams to prefetch in ~1 ms.
const CONTINUOUS_TILE_MAX_H: u32 = 2048;

/// Conservative cap (200 MiB of uncompressed RGBA texture data) on images kept
/// resident inside the terminal, staying well below Kitty/Ghostty's 320 MiB
/// default quota so the terminal never silently evicts an active image ID.
const MAX_TERMINAL_RGBA_BYTES: usize = 200 * 1024 * 1024;

/// Identifies the currently displayed crop.  When this is unchanged between
/// frames we skip ALL encoding work and only re-draw the unicode placeholders.
#[allow(clippy::struct_excessive_bools)]
#[derive(PartialEq, Clone)]
struct CropKey {
    path_fp: u64,
    page: usize,
    dpi: u32,
    pixel_w: u32,
    crop_y: u32,
    crop_h: u32,
    /// The embedded project preview displays a fitted full page instead of a
    /// scroll crop, so it must not reuse an encoded scroll-mode frame.
    page_fit: bool,
    transparent_padding: bool,
    dark_mode: bool,
    /// Records whether the stitched following page was available when a seam
    /// crop was encoded, so arrival of `next_page_data` triggers a re-encode.
    has_next_page: bool,
}

/// The result of one encode pass: the Kitty escape string that uploads the
/// image data, the Kitty image ID, and the cell area it occupies.
struct EncodedFrame {
    /// The full Kitty APC sequence (base64 RGBA payload + virtual placement).
    /// Empty string means "same image, no re-upload needed".
    transmit_seq: String,
    /// The 32-bit Kitty image ID reused across frames so the terminal can
    /// delete / replace rather than accumulate images.
    image_id: u32,
    /// Width / height in terminal cells.
    cols: u16,
    rows: u16,
    /// The id-color used for unicode placeholder rendering.
    id_color: String,
    /// Image data that can be deleted after this frame's placeholders have
    /// reached the terminal.  Keeping the old image alive until then avoids
    /// the blank interval caused by re-transmitting an in-use Kitty image ID.
    retire_image_id: Option<u32>,
}

#[derive(Clone)]
struct RenderJob {
    key: PageKey,
    pdf_path: PathBuf,
    generation: u64,
    page: usize,
    dpi: u32,
    pixel_w: u32,
    priority: bool,
    cancelled: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Default)]
struct LastViewerGeometry {
    pdf_area: Option<Rect>,
    page_fit: bool,
    continuous: bool,
    total_pages: usize,
}

/// Everything that lives inside the global singleton lock.
#[allow(clippy::struct_excessive_bools)]
struct PageCache {
    picker: Option<Picker>,
    pages: HashMap<PageKey, RenderedPage>,
    in_flight: std::collections::HashSet<PageKey>,
    document_generations: HashMap<PathBuf, u64>,
    page_counts: HashMap<(PathBuf, u64), usize>,
    page_count_in_flight: HashSet<(PathBuf, u64)>,
    document_widths: HashMap<PathBuf, u32>,
    /// Raster files are owned by their source PDF so closing one document can
    /// remove only its files without disturbing another open document.
    temp_files: Vec<(PathBuf, PathBuf)>,
    /// Pending raster work. Keeping jobs here instead of spawning one thread
    /// per request bounds both peak memory and the number of Poppler children.
    render_queue: VecDeque<RenderJob>,
    active_renders: usize,
    render_cancellations: HashMap<PageKey, Arc<AtomicBool>>,

    // ── Scroll state ─────────────────────────────────────────────────────
    last_viewport_h: u32,
    target_page: usize,
    target_scroll_px: f64,
    current_page: usize,
    current_scroll_px: f64,
    initial_scroll_ratio: Option<f64>,
    last_update: Option<std::time::Instant>,

    // ── Encode cache ──────────────────────────────────────────────────────
    /// Key of the last successfully encoded frame.
    last_crop_key: Option<CropKey>,
    /// The encoded frame ready to blit; `None` until first render.
    last_encoded: Option<EncodedFrame>,
    /// Next Kitty image ID.  A new ID is used for each crop so the old image
    /// stays visible until the new virtual placement is on screen.
    next_kitty_id: u32,
    /// Kitty image IDs that must be retired during the next Ratatui draw.
    /// Keeping this in the draw pipeline avoids writing graphics escapes
    /// directly to stdout while Ratatui owns terminal output.
    pending_kitty_deletes: Vec<u32>,
    /// Image data currently owned by the terminal. This is deliberately
    /// independent of `last_encoded`: invalidating a PDF must keep the last
    /// good preview visible until its replacement has been uploaded.
    resident_kitty_image: Option<(u64, u32)>,

    // ── Continuous scrolling ─────────────────────────────────────────────
    /// Vertical gap (pixels) between consecutive pages. Zero in legacy mode
    /// so the crop/stitch renderer keeps its exact geometry.
    page_gap: f64,
    /// Height estimate for pages that have not been rasterised yet.
    default_page_h: f64,
    /// Horizontal tile Kitty images `(PageKey, tile_idx)` currently preparing,
    /// ready, or resident in the terminal.
    uploads: HashMap<TileKey, KittyUpload>,
    /// Kitty image IDs that currently have an on-screen placement.
    placed: HashSet<u32>,
    /// Graphics commands to write after the next Ratatui draw.
    graphics_output: String,
    /// Set by the continuous renderer during a draw; consumed by
    /// [`flush_terminal_graphics`] to remove placements once the viewer
    /// is no longer drawn.
    continuous_drawn: bool,
    /// A visible page is still rendering or uploading.
    continuous_pending: bool,
    /// Last page intersecting the viewport during the previous draw.
    visible_last_page: usize,
    /// True when the latest scroll input moved forward (down) in the document.
    scrolling_forward: bool,

    // ── Highlights & annotations ─────────────────────────────────────────
    highlights: HashMap<(PathBuf, usize), Vec<PdfHighlightStroke>>,
    active_stroke: Option<(PathBuf, usize, PdfHighlightStroke)>,
    last_eraser_pos: Option<(PathBuf, usize, (f32, f32))>,
    last_geometry: LastViewerGeometry,
    dark_mode: bool,
}

/// Lifecycle of a horizontal page-tile Kitty image used by continuous scrolling.
enum KittyUpload {
    /// Pixel data is being converted / written on a helper thread.
    Preparing { id: u32, rgba_bytes: usize },
    /// The transmit command is ready to be written to the terminal.
    Ready {
        id: u32,
        command: String,
        file: Option<PathBuf>,
        rgba_bytes: usize,
    },
    /// The terminal owns the image; only placements are sent from now on.
    Uploaded {
        id: u32,
        file: Option<PathBuf>,
        rgba_bytes: usize,
    },
}

impl KittyUpload {
    fn id(&self) -> u32 {
        match self {
            Self::Preparing { id, .. } | Self::Ready { id, .. } | Self::Uploaded { id, .. } => *id,
        }
    }

    fn file(&self) -> Option<&PathBuf> {
        match self {
            Self::Preparing { .. } => None,
            Self::Ready { file, .. } | Self::Uploaded { file, .. } => file.as_ref(),
        }
    }

    fn rgba_bytes(&self) -> usize {
        match self {
            Self::Preparing { rgba_bytes, .. }
            | Self::Ready { rgba_bytes, .. }
            | Self::Uploaded { rgba_bytes, .. } => *rgba_bytes,
        }
    }
}

static CACHE: OnceLock<Arc<Mutex<PageCache>>> = OnceLock::new();

impl PageCache {
    fn new(picker: Option<Picker>) -> Self {
        Self {
            picker,
            pages: HashMap::new(),
            in_flight: std::collections::HashSet::new(),
            document_generations: HashMap::new(),
            page_counts: HashMap::new(),
            page_count_in_flight: HashSet::new(),
            document_widths: HashMap::new(),
            temp_files: Vec::new(),
            render_queue: VecDeque::new(),
            active_renders: 0,
            render_cancellations: HashMap::new(),
            last_viewport_h: 600,
            target_page: 1,
            target_scroll_px: 0.0,
            current_page: 1,
            current_scroll_px: 0.0,
            initial_scroll_ratio: None,
            last_update: None,
            last_crop_key: None,
            last_encoded: None,
            next_kitty_id: 1,
            pending_kitty_deletes: Vec::new(),
            resident_kitty_image: None,
            page_gap: 0.0,
            default_page_h: 1000.0,
            uploads: HashMap::new(),
            placed: HashSet::new(),
            graphics_output: String::new(),
            continuous_drawn: false,
            continuous_pending: false,
            visible_last_page: 0,
            scrolling_forward: true,
            highlights: HashMap::new(),
            active_stroke: None,
            last_eraser_pos: None,
            last_geometry: LastViewerGeometry::default(),
            dark_mode: false,
        }
    }
}

fn get_cache() -> Arc<Mutex<PageCache>> {
    CACHE
        .get_or_init(|| Arc::new(Mutex::new(PageCache::new(Picker::from_query_stdio().ok()))))
        .clone()
}

fn cancel_render_jobs(g: &mut PageCache, mut should_cancel: impl FnMut(&PageKey) -> bool) {
    for job in &g.render_queue {
        if should_cancel(&job.key) {
            job.cancelled.store(true, Ordering::Release);
        }
    }
    for (key, cancelled) in &g.render_cancellations {
        if should_cancel(key) {
            cancelled.store(true, Ordering::Release);
        }
    }

    let mut removed = Vec::new();
    g.render_queue.retain(|job| {
        let keep = !job.cancelled.load(Ordering::Acquire);
        if !keep {
            removed.push(job.key.clone());
        }
        keep
    });
    for key in removed {
        g.in_flight.remove(&key);
        g.render_cancellations.remove(&key);
    }
}

/// Free the terminal-side image data (and any transfer file) of every
/// tile upload matching `should_drop`.
fn drop_uploads(g: &mut PageCache, mut should_drop: impl FnMut(&TileKey) -> bool) {
    let keys = g
        .uploads
        .keys()
        .filter(|key| should_drop(key))
        .cloned()
        .collect::<Vec<_>>();
    for key in keys {
        let Some(upload) = g.uploads.remove(&key) else {
            continue;
        };
        let id = upload.id();
        if !matches!(upload, KittyUpload::Preparing { .. }) {
            g.graphics_output.push_str(&kitty_delete_image(id));
        }
        g.placed.remove(&id);
        if let Some(file) = upload.file() {
            let _ = std::fs::remove_file(file);
            g.temp_files.retain(|(_, owned)| owned != file);
        }
    }
}

// ---------------------------------------------------------------------------
// Public lifecycle API
// ---------------------------------------------------------------------------

/// Flush all state that belongs to a different document than `new_path`.
/// Always call this before entering `AppMode::PdfView` for a new file.
pub fn reset_for_new_document(new_path: &Path) {
    reset_for_new_document_at_page_with_scroll(new_path, 1, 0.0);
}

#[allow(dead_code)]
pub fn reset_for_new_document_at_page(new_path: &Path, initial_page: usize) {
    reset_for_new_document_at_page_with_scroll(new_path, initial_page, 0.0);
}

pub fn reset_for_new_document_at_page_with_scroll(
    new_path: &Path,
    initial_page: usize,
    initial_scroll_ratio: f64,
) {
    let initial_page = initial_page.max(1);
    let initial_scroll_ratio = initial_scroll_ratio.max(0.0);
    let cache = get_cache();
    if let Ok(mut g) = cache.lock() {
        cancel_render_jobs(&mut g, |(path, _, _, _, _)| path.as_path() != new_path);
        g.pages.retain(|(p, _, _, _, _), _| p.as_path() == new_path);
        g.in_flight
            .retain(|(p, _, _, _, _)| p.as_path() == new_path);
        g.render_queue.retain(|job| job.pdf_path == new_path);
        g.document_widths.retain(|path, _| path == new_path);
        let active_documents = g
            .render_cancellations
            .keys()
            .map(|(path, _, _, _, _)| path.clone())
            .collect::<std::collections::HashSet<_>>();
        g.document_generations
            .retain(|path, _| path == new_path || active_documents.contains(path));
        g.document_generations
            .entry(new_path.to_path_buf())
            .or_default();
        g.page_counts.retain(|(path, _), _| path == new_path);
        g.page_count_in_flight.retain(|(path, _)| path == new_path);
        drop_uploads(&mut g, |((path, _, _, _, _), _)| path.as_path() != new_path);
        g.visible_last_page = 0;
        g.scrolling_forward = true;
        let new_fp = path_fingerprint(new_path);
        if let Some((resident_fp, image_id)) = g.resident_kitty_image
            && resident_fp != new_fp
        {
            g.pending_kitty_deletes.push(image_id);
            g.resident_kitty_image = None;
        }
        g.last_crop_key = None;
        g.last_encoded = None;

        g.target_page = initial_page;
        g.target_scroll_px = 0.0;
        g.current_page = initial_page;
        g.current_scroll_px = 0.0;
        g.initial_scroll_ratio = (initial_scroll_ratio > 0.0).then_some(initial_scroll_ratio);
        g.last_update = None;
        g.active_stroke = None;
        g.last_eraser_pos = None;
    }
}

/// Discard cached raster pages after a writer replaces a PDF in place while
/// preserving the reader's page and scroll position.
pub fn invalidate_document(path: &Path) {
    let cache = get_cache();
    if let Ok(mut g) = cache.lock() {
        let generation = g
            .document_generations
            .entry(path.to_path_buf())
            .or_default();
        *generation = generation.wrapping_add(1);
        cancel_render_jobs(&mut g, |(cached, _, _, _, _)| cached.as_path() == path);
        g.pages
            .retain(|(cached, _, _, _, _), _| cached.as_path() != path);
        g.in_flight
            .retain(|(cached, _, _, _, _)| cached.as_path() != path);
        g.render_queue.retain(|job| job.pdf_path != path);
        g.document_widths.remove(path);
        g.page_counts.retain(|(cached, _), _| cached != path);
        g.page_count_in_flight.retain(|(cached, _)| cached != path);
        drop_uploads(&mut g, |((cached, _, _, _, _), _)| cached.as_path() == path);
        g.last_crop_key = None;
        g.last_encoded = None;
    }
}

/// Release raster and encoded state for a document that is no longer open.
/// Advancing the generation first prevents an already-running raster job from
/// inserting its result after the cache entries have been removed.
pub fn release_document(path: &Path) {
    let cache = get_cache();
    if let Ok(mut g) = cache.lock() {
        let generation = g
            .document_generations
            .entry(path.to_path_buf())
            .or_default();
        *generation = generation.wrapping_add(1);
        cancel_render_jobs(&mut g, |(cached, _, _, _, _)| cached.as_path() == path);
        g.pages
            .retain(|(cached, _, _, _, _), _| cached.as_path() != path);
        g.in_flight
            .retain(|(cached, _, _, _, _)| cached.as_path() != path);
        g.render_queue.retain(|job| job.pdf_path != path);
        g.document_widths.remove(path);
        g.page_counts.retain(|(cached, _), _| cached != path);
        g.page_count_in_flight.retain(|(cached, _)| cached != path);
        drop_uploads(&mut g, |((cached, _, _, _, _), _)| cached.as_path() == path);
        let mut retained_temp_files = Vec::with_capacity(g.temp_files.len());
        for (document, file) in g.temp_files.drain(..) {
            if document == path {
                let _ = std::fs::remove_file(file);
            } else {
                retained_temp_files.push((document, file));
            }
        }
        g.temp_files = retained_temp_files;
        let path_fp = path_fingerprint(path);
        if let Some((resident_fp, image_id)) = g.resident_kitty_image
            && resident_fp == path_fp
        {
            g.pending_kitty_deletes.push(image_id);
            g.resident_kitty_image = None;
        }
        if g.last_crop_key
            .as_ref()
            .is_some_and(|key| key.path_fp == path_fp)
        {
            g.last_crop_key = None;
            g.last_encoded = None;
        }
        if !g
            .render_cancellations
            .keys()
            .any(|(cached, _, _, _, _)| cached.as_path() == path)
        {
            g.document_generations.remove(path);
        }
        g.highlights
            .retain(|(cached, _), _| cached.as_path() != path);
        if g.active_stroke
            .as_ref()
            .is_some_and(|(cached, _, _)| cached.as_path() == path)
        {
            g.active_stroke = None;
        }
        if g.last_eraser_pos
            .as_ref()
            .is_some_and(|(cached, _, _)| cached.as_path() == path)
        {
            g.last_eraser_pos = None;
        }
    }
}

/// Return the known page count, starting a document-generation-scoped
/// `pdfinfo` query in the background when needed. A result from a closed or
/// replaced PDF is discarded instead of repopulating the cache.
pub fn page_count(path: &Path) -> Option<usize> {
    let cache = get_cache();
    let path = path.to_path_buf();
    let key = {
        let mut g = cache.lock().ok()?;
        let generation = *g.document_generations.entry(path.clone()).or_default();
        let key = (path.clone(), generation);
        if let Some(count) = g.page_counts.get(&key) {
            return Some(*count);
        }
        if !g.page_count_in_flight.insert(key.clone()) {
            return None;
        }
        key
    };

    thread::spawn(move || {
        let count = papr_core::get_pdf_page_count(&path).max(1);
        if let Ok(mut g) = cache.lock() {
            g.page_count_in_flight.remove(&key);
            if g.document_generations.get(&path).copied() == Some(key.1) {
                g.page_counts.insert(key, count);
            }
        }
    });
    None
}

/// Retrieve the cached page count or synchronously query it when first opening a document.
pub fn get_or_query_page_count(path: &Path) -> usize {
    if let Some(count) = page_count(path) {
        return count;
    }
    let count = papr_core::get_pdf_page_count(path).max(1);
    let cache = get_cache();
    if let Ok(mut g) = cache.lock() {
        let generation = *g
            .document_generations
            .entry(path.to_path_buf())
            .or_default();
        g.page_counts
            .insert((path.to_path_buf(), generation), count);
    }
    count
}

#[cfg(test)]
pub(crate) fn set_cached_page_count(path: &Path, count: usize) {
    let cache = get_cache();
    if let Ok(mut g) = cache.lock() {
        let generation = *g
            .document_generations
            .entry(path.to_path_buf())
            .or_default();
        g.page_counts
            .insert((path.to_path_buf(), generation), count);
    }
}

/// Emit pending Kitty image deletions as part of Ratatui's next draw.  The
/// escape sequence is prepended to an existing cell, preserving its visible
/// text and keeping graphics output synchronized with terminal updates.
pub fn render_pending_kitty_cleanup(frame: &mut Frame<'_>) {
    let deletes = {
        let cache = get_cache();
        let Ok(mut g) = cache.lock() else {
            return;
        };
        std::mem::take(&mut g.pending_kitty_deletes)
    };
    if deletes.is_empty() {
        return;
    }
    let sequence = deletes
        .into_iter()
        .map(kitty_delete_image)
        .collect::<String>();
    frame.render_widget(
        KittyCleanup {
            sequence: &sequence,
        },
        Rect::new(frame.area().x, frame.area().y, 1, 1),
    );
}

/// Write the graphics commands produced by the continuous PDF renderer.
///
/// Call this right after every Ratatui draw (ideally inside the same
/// synchronized update).  Placement commands position the cursor
/// absolutely, so they are wrapped in DECSC/DECRC to leave Ratatui's cursor
/// bookkeeping untouched.  When the continuous viewer was not drawn in the
/// frame that just finished, its placements are removed so the document
/// never lingers beneath other screens.  Image data stays resident in the
/// terminal for an instant return to the viewer.
pub fn flush_terminal_graphics(out: &mut impl IoWrite) -> std::io::Result<()> {
    let Some(arc) = CACHE.get() else {
        return Ok(());
    };
    let output = {
        let Ok(mut g) = arc.lock() else {
            return Ok(());
        };
        if !g.continuous_drawn {
            g.continuous_pending = false;
            let placed = std::mem::take(&mut g.placed);
            for id in placed {
                let _ = write!(g.graphics_output, "{}", kitty_delete_placements(id));
            }
        }
        g.continuous_drawn = false;
        std::mem::take(&mut g.graphics_output)
    };
    if output.is_empty() {
        return Ok(());
    }
    out.write_all(b"\x1b7")?;
    out.write_all(output.as_bytes())?;
    out.write_all(b"\x1b8")?;
    out.flush()
}

/// True while a page visible in the continuous viewer is still rendering or
/// uploading, so the event loop keeps redrawing until it appears.
pub fn graphics_pending() -> bool {
    CACHE
        .get()
        .and_then(|arc| arc.lock().ok().map(|g| g.continuous_pending))
        .unwrap_or(false)
}

/// Delete all temporary raster files. Call once at application exit.
pub fn cleanup_temp_files() {
    if let Some(arc) = CACHE.get()
        && let Ok(mut g) = arc.lock()
    {
        for (_, file) in g.temp_files.drain(..) {
            let _ = std::fs::remove_file(file);
        }
    }
}

// ---------------------------------------------------------------------------
// Background rendering
// ---------------------------------------------------------------------------

const DPI: u32 = 150;
/// Poppler processes run in parallel. One slot is always kept free for a
/// newly visible (priority) page; the rest serve speculative prefetch, which
/// continuous scrolling relies on to have pages ready before they appear.
const MAX_CONCURRENT_RENDERS: usize = 3;

/// Submit a background render job if the result isn't already cached or
/// in-flight.  Uses a single lock acquisition to check-and-mark atomically.
fn request_page(pdf_path: &Path, page: usize, dpi: u32, pixel_w: u32, priority: bool) {
    let cache = get_cache();
    let generation;
    let key;

    // Single lock: check presence and mark in-flight atomically.
    {
        let Ok(mut g) = cache.lock() else { return };
        generation = *g.document_generations.get(pdf_path).unwrap_or(&0);
        key = (pdf_path.to_path_buf(), generation, page, dpi, pixel_w);
        if g.pages.contains_key(&key) {
            return;
        }
        if g.in_flight.contains(&key) {
            let promoted = if priority
                && let Some(index) = g.render_queue.iter().position(|job| job.key == key)
                && let Some(mut job) = g.render_queue.remove(index)
            {
                job.priority = true;
                g.render_queue.push_front(job);
                true
            } else {
                false
            };
            drop(g);
            if promoted {
                pump_render_queue();
            }
            return;
        }
        g.in_flight.insert(key.clone());
        let cancelled = Arc::new(AtomicBool::new(false));
        g.render_cancellations
            .insert(key.clone(), cancelled.clone());
        let job = RenderJob {
            key,
            pdf_path: pdf_path.to_path_buf(),
            generation,
            page,
            dpi,
            pixel_w,
            priority,
            cancelled,
        };
        if priority {
            g.render_queue.push_front(job);
        } else {
            g.render_queue.push_back(job);
        }
    }

    pump_render_queue();
}

fn pump_render_queue() {
    loop {
        let (cache, job) = {
            let cache = get_cache();
            let Ok(mut g) = cache.lock() else { return };
            if g.active_renders >= MAX_CONCURRENT_RENDERS {
                return;
            }
            if g.active_renders + 1 >= MAX_CONCURRENT_RENDERS
                && g.render_queue.front().is_some_and(|job| !job.priority)
            {
                // Keep one renderer slot free for a newly visible page. This
                // also lets the first page use Poppler without excessive
                // prefetch CPU contention, while still allowing a priority
                // render to join already-running speculative neighbours.
                return;
            }
            let Some(job) = g.render_queue.pop_front() else {
                return;
            };
            g.active_renders += 1;
            (cache.clone(), job)
        };

        thread::spawn(move || {
            let RenderJob {
                key,
                pdf_path,
                generation,
                page,
                dpi,
                pixel_w,
                priority: _,
                cancelled,
            } = job;
            let fp = path_fingerprint(&pdf_path);
            let temp_dir = std::env::temp_dir();
            let prefix = temp_dir.join(format!(
                "papr_pdf_{}_fp{:x}_g{}_p{}_d{}_w{}",
                std::process::id(),
                fp,
                generation,
                page,
                dpi,
                pixel_w,
            ));
            let raster = prefix.with_extension("ppm");

            let result =
                render_page_blocking(&pdf_path, page, pixel_w, &prefix, &raster, &cancelled);

            if let Ok(mut g) = cache.lock() {
                g.active_renders = g.active_renders.saturating_sub(1);
                g.in_flight.remove(&key);
                g.render_cancellations.remove(&key);
                let current_generation = *g.document_generations.get(&pdf_path).unwrap_or(&0);
                let current_width = g.document_widths.get(&pdf_path).copied();
                match result {
                    _ if current_generation != generation || current_width != Some(pixel_w) => {
                        // The document was closed/replaced while Poppler ran.
                        // Do not let its disk raster outlive the document either.
                        let _ = std::fs::remove_file(&raster);
                    }
                    Ok(mut page_data) => {
                        let strokes = g
                            .highlights
                            .get(&(pdf_path.clone(), page))
                            .map_or(&[][..], Vec::as_slice);
                        let active = g
                            .active_stroke
                            .as_ref()
                            .filter(|(p, pg, _)| p == &pdf_path && *pg == page)
                            .map(|(_, _, pts)| pts.as_slice());
                        let dark_mode = g.dark_mode;
                        page_data.image = composite_page_highlights(
                            &page_data.base_image,
                            strokes,
                            active,
                            dark_mode,
                        );
                        g.pages.insert(key, page_data);
                        if raster.exists() && !g.temp_files.iter().any(|(_, file)| file == &raster)
                        {
                            g.temp_files.push((pdf_path.clone(), raster));
                        }
                    }
                    Err(_) => {
                        // A failed Poppler/decode attempt may still have created
                        // a partial raster. It has no cache owner, so remove it.
                        let _ = std::fs::remove_file(&raster);
                    }
                }
                if !g.document_widths.contains_key(&pdf_path)
                    && !g.pages.keys().any(|(path, _, _, _, _)| path == &pdf_path)
                    && !g
                        .in_flight
                        .iter()
                        .any(|(path, _, _, _, _)| path == &pdf_path)
                    && !g.render_queue.iter().any(|job| job.pdf_path == pdf_path)
                    && !g
                        .render_cancellations
                        .keys()
                        .any(|(path, _, _, _, _)| path == &pdf_path)
                {
                    g.document_generations.remove(&pdf_path);
                }
            }
            pump_render_queue();
        });
    }
}

fn render_page_blocking(
    pdf_path: &Path,
    page: usize,
    pixel_w: u32,
    prefix: &Path,
    raster_path: &Path,
    cancelled: &AtomicBool,
) -> Result<RenderedPage> {
    if cancelled.load(Ordering::Acquire) {
        anyhow::bail!("PDF render cancelled");
    }
    if !raster_path.exists() {
        let mut child = std::process::Command::new("pdftoppm")
            .arg("-singlefile")
            // Rasterize at the size Papr will display. Rendering a larger
            // 150-DPI page and immediately downscaling it needlessly holds
            // both full-size buffers at once.
            .arg("-scale-to-x")
            .arg(pixel_w.to_string())
            .arg("-scale-to-y")
            .arg("-1")
            .arg("-f")
            .arg(page.to_string())
            .arg(pdf_path)
            .arg(prefix)
            // Poppler writes recoverable parser diagnostics to stderr.  The
            // internal viewer runs while the TUI owns that terminal, so an
            // inherited stderr would briefly overwrite the first viewer frame.
            // Rendering success is determined by the exit status and output
            // image below; keep parser warnings out of the user interface.
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("failed to spawn pdftoppm")?;
        let status = loop {
            if cancelled.load(Ordering::Acquire) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(raster_path);
                anyhow::bail!("PDF render cancelled");
            }
            if let Some(status) = child.try_wait().context("failed to wait for pdftoppm")? {
                break status;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        };
        if !status.success() {
            anyhow::bail!("pdftoppm exited with {status:?}");
        }
    }

    if cancelled.load(Ordering::Acquire) {
        let _ = std::fs::remove_file(raster_path);
        anyhow::bail!("PDF render cancelled");
    }

    let img = image::open(raster_path).context("failed to decode Poppler raster")?;
    // The decoded page is the cache owner. Keeping the much larger PPM file
    // until document close would provide no reuse benefit and wastes disk.
    let _ = std::fs::remove_file(raster_path);
    let img_w = img.width();
    let img_h = img.height();
    if img_w == 0 || pixel_w == 0 {
        anyhow::bail!("zero-width image");
    }

    let scaled_h = u32::try_from(
        u64::from(img_h)
            .saturating_mul(u64::from(pixel_w))
            .div_ceil(u64::from(img_w)),
    )
    .unwrap_or(u32::MAX)
    .max(1);
    let scaled = if img_w == pixel_w {
        img
    } else {
        img.resize_exact(pixel_w, scaled_h, image::imageops::FilterType::Triangle)
    };
    let rgba = scaled.into_rgba8();
    let base_image = Arc::new(rgba);

    Ok(RenderedPage {
        pixel_h: base_image.height(),
        image: Arc::clone(&base_image),
        base_image,
    })
}

// ---------------------------------------------------------------------------
// Zero-copy viewport crop
// ---------------------------------------------------------------------------

/// Return a `DynamicImage` that is a view of the rows `[crop_y, crop_y+crop_h)`
/// of `src`, copying only the needed rows (much smaller than the full page).
fn crop_view(src: &RgbaImage, crop_y: u32, crop_h: u32) -> DynamicImage {
    let w = src.width();
    let h = src.height();
    if w == 0 || h == 0 || crop_h == 0 {
        return DynamicImage::ImageRgba8(RgbaImage::new(w.max(1), crop_h.max(1)));
    }
    let bytes_per_row = w as usize * 4;
    let start = (crop_y as usize * bytes_per_row).min(src.as_raw().len());
    let end = (start + crop_h as usize * bytes_per_row).min(src.as_raw().len());
    let slice = &src.as_raw()[start..end];

    let expected_len = (w * crop_h * 4) as usize;
    let mut data = vec![0u8; expected_len];
    let copy_len = slice.len().min(expected_len);
    data[..copy_len].copy_from_slice(&slice[..copy_len]);

    let buf = RgbaImage::from_raw(w, crop_h, data).unwrap_or_else(|| RgbaImage::new(w, crop_h));
    DynamicImage::ImageRgba8(buf)
}

// ---------------------------------------------------------------------------
// Kitty protocol encoding (bypasses ratatui-image StatefulProtocol)
// ---------------------------------------------------------------------------
// We manage the Kitty protocol directly so that we control exactly when
// pixel data is uploaded versus when only placeholder rows are re-drawn.
// This is the key fix: ratatui-image's StatefulProtocol re-encodes the
// entire image on every frame because the hash comparison fails when we
// create a new StatefulProtocol from a new DynamicImage each scroll event.

/// Streams compressed bytes into Kitty-sized base64 chunks. Only one encoded
/// chunk is staged so compression never creates a second full-image buffer.
struct KittyPayloadWriter {
    output: String,
    pending: Vec<u8>,
    staged: Option<String>,
    /// Control keys of the first chunk, e.g. `i=1,a=T,f=32,...,o=z`.
    control: String,
    first: bool,
}

impl KittyPayloadWriter {
    const BINARY_CHUNK_SIZE: usize = (4096 / 4) * 3;

    fn new(control: String) -> Self {
        Self {
            output: String::new(),
            pending: Vec::with_capacity(Self::BINARY_CHUNK_SIZE * 2),
            staged: None,
            control,
            first: true,
        }
    }

    fn stage(&mut self, bytes: &[u8]) {
        let mut encoded = String::with_capacity(4096);
        base64_encode_into(bytes, &mut encoded);
        if let Some(previous) = self.staged.replace(encoded) {
            self.emit(&previous, true);
        }
    }

    fn emit(&mut self, encoded: &str, more: bool) {
        let more = u8::from(more);
        if self.first {
            let _ = write!(self.output, "\x1b_Gq=2,{},m={more};", self.control);
            self.first = false;
        } else {
            let _ = write!(self.output, "\x1b_Gq=2,m={more};");
        }
        self.output.push_str(encoded);
        self.output.push_str("\x1b\\");
    }

    fn finish(mut self) -> String {
        if !self.pending.is_empty() {
            let final_bytes = std::mem::take(&mut self.pending);
            self.stage(&final_bytes);
        }
        if let Some(last) = self.staged.take() {
            self.emit(&last, false);
        }
        self.output
    }
}

impl IoWrite for KittyPayloadWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let available = Self::BINARY_CHUNK_SIZE - self.pending.len();
            let take = available.min(remaining.len());
            self.pending.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.pending.len() == Self::BINARY_CHUNK_SIZE {
                let mut chunk = std::mem::take(&mut self.pending);
                self.stage(&chunk);
                chunk.clear();
                self.pending = chunk;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Build a Kitty APC sequence that uploads `img` as a virtual placement with
/// the given `id`. Zlib is lossless and is streamed directly into protocol
/// chunks, reducing terminal I/O without retaining another image-sized buffer.
fn kitty_transmit(img: &DynamicImage, id: u32) -> String {
    let (width, height) = (img.width(), img.height());
    // Every Papr crop is already RGBA. Avoid cloning the entire viewport just
    // to obtain its byte slice; retain the conversion fallback for callers
    // that provide another DynamicImage variant.
    let converted;
    let bytes = if let Some(rgba) = img.as_rgba8() {
        rgba.as_raw()
    } else {
        converted = img.to_rgba8();
        converted.as_raw()
    };

    let writer =
        KittyPayloadWriter::new(format!("i={id},a=T,U=1,f=32,t=d,s={width},v={height},o=z"));
    let mut encoder = ZlibEncoder::new(writer, Compression::fast());
    if encoder.write_all(bytes).is_err() {
        return kitty_transmit_raw(bytes, id, width, height);
    }
    encoder.finish().map_or_else(
        |_| kitty_transmit_raw(bytes, id, width, height),
        KittyPayloadWriter::finish,
    )
}

/// Infallible protocol fallback used only if the zlib encoder fails.
fn kitty_transmit_raw(bytes: &[u8], id: u32, width: u32, height: u32) -> String {
    kitty_chunks_raw(
        bytes,
        &format!("i={id},a=T,U=1,f=32,t=d,s={width},v={height}"),
    )
}

/// Chunk uncompressed `bytes` into Kitty APC sequences with `control` keys on
/// the first chunk.
fn kitty_chunks_raw(bytes: &[u8], control: &str) -> String {
    const CHUNK_SIZE: usize = (4096 / 4) * 3;
    let chunk_count = bytes.len().div_ceil(CHUNK_SIZE);
    let mut output = String::with_capacity(bytes.len() * 4 / 3 + chunk_count * 16 + 64);
    for (index, chunk) in bytes.chunks(CHUNK_SIZE).enumerate() {
        let more = u8::from(index + 1 < chunk_count);
        if index == 0 {
            let _ = write!(output, "\x1b_Gq=2,{control},m={more};");
        } else {
            let _ = write!(output, "\x1b_Gq=2,m={more};");
        }
        base64_encode_into(chunk, &mut output);
        output.push_str("\x1b\\");
    }
    output
}

/// Transmit (without placing) a whole RGB page over the PTY. Used when the
/// terminal cannot read local files (SSH) or the transfer file failed.
fn kitty_upload_direct(rgb: &[u8], id: u32, width: u32, height: u32) -> String {
    let writer = KittyPayloadWriter::new(format!("i={id},a=t,f=24,t=d,s={width},v={height},o=z"));
    let mut encoder = ZlibEncoder::new(writer, Compression::fast());
    let fallback = || kitty_chunks_raw(rgb, &format!("i={id},a=t,f=24,t=d,s={width},v={height}"));
    if encoder.write_all(rgb).is_err() {
        return fallback();
    }
    encoder
        .finish()
        .map_or_else(|_| fallback(), KittyPayloadWriter::finish)
}

/// Transmit (without placing) a whole RGB page by asking the terminal to read
/// it from a temporary file. Only the path crosses the PTY; Kitty deletes
/// the file after reading because its name contains `tty-graphics-protocol`.
fn kitty_upload_file(path: &Path, id: u32, width: u32, height: u32) -> String {
    let mut encoded_path = String::new();
    base64_encode_into(path.to_string_lossy().as_bytes(), &mut encoded_path);
    format!("\x1b_Gq=2,a=t,i={id},f=24,t=t,s={width},v={height};{encoded_path}\x1b\\")
}

/// Remove an image's placements but keep its data resident in the terminal.
fn kitty_delete_placements(id: u32) -> String {
    format!("\x1b_Gq=2,a=d,d=i,i={id}\x1b\\")
}

/// Z-index below cells with a non-default background colour: Ratatui popups
/// and the status bar cover the page, while default-background cells (the
/// PDF pane itself) let it show through.
const CONTINUOUS_Z_INDEX: i64 = -1_073_741_825;

/// A pixel-exact window of one page image, positioned on the screen.
#[derive(Debug, PartialEq, Eq)]
struct PagePlacement {
    /// Screen cell row (0-based, relative to the viewport) of the top edge.
    row: u32,
    /// Pixel offset of the top edge inside that cell.
    y_offset: u32,
    /// First source row of the page image.
    src_y: u32,
    /// Number of source rows shown.
    src_h: u32,
}

/// Clip a page whose top edge is at `top` (viewport pixels, may be negative)
/// to the viewport and express the result as a Kitty placement.
fn page_placement(top: i64, height: i64, viewport_h: i64, font_h: u32) -> Option<PagePlacement> {
    let visible_top = top.max(0);
    let visible_bottom = top.saturating_add(height).min(viewport_h);
    if visible_bottom <= visible_top || font_h == 0 {
        return None;
    }
    let font_h = i64::from(font_h);
    Some(PagePlacement {
        row: u32::try_from(visible_top / font_h).ok()?,
        y_offset: u32::try_from(visible_top % font_h).ok()?,
        src_y: u32::try_from(visible_top - top).ok()?,
        src_h: u32::try_from(visible_bottom - visible_top).ok()?,
    })
}

fn kitty_place_command(area: Rect, id: u32, pixel_w: u32, placement: &PagePlacement) -> String {
    let PagePlacement {
        row,
        y_offset,
        src_y,
        src_h,
    } = placement;
    format!(
        "\x1b[{};{}H\x1b_Gq=2,a=p,i={id},p=1,x=0,y={src_y},w={pixel_w},h={src_h},Y={y_offset},C=1,z={CONTINUOUS_Z_INDEX}\x1b\\",
        u32::from(area.y) + row + 1,
        u32::from(area.x) + 1,
    )
}

/// A page slot of the continuous strip.
#[derive(Debug, PartialEq, Eq)]
struct PageSlot {
    page: usize,
    /// Top edge in viewport pixels (negative when scrolled past).
    top: i64,
    height: i64,
    rendered: bool,
}

/// Lay out the pages intersecting a viewport of `viewport_h` pixels when
/// `scroll_px` pixels of `current_page` are scrolled out at the top.
fn layout_continuous_pages(
    current_page: usize,
    scroll_px: f64,
    last_page: usize,
    viewport_h: i64,
    gap: i64,
    default_h: i64,
    height_of: impl Fn(usize) -> Option<i64>,
) -> Vec<PageSlot> {
    let mut slots = Vec::new();
    let mut top = -scroll_px.round().to_i64().unwrap_or(0);
    let mut page = current_page.max(1);
    while page <= last_page && top < viewport_h {
        let measured = height_of(page);
        let height = measured.unwrap_or(default_h).max(1);
        slots.push(PageSlot {
            page,
            top,
            height,
            rendered: measured.is_some(),
        });
        top = top.saturating_add(height).saturating_add(gap);
        page += 1;
    }
    slots
}

/// Whether the full-screen viewer should use continuous scrolling.
fn continuous_scrolling_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("PAPR_PDF_CONTINUOUS").map_or(true, |value| {
            !matches!(value.trim(), "0" | "false" | "off" | "no")
        })
    })
}

/// Whether the terminal can read page images from local temporary files.
fn kitty_file_transfer_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| match std::env::var("PAPR_KITTY_TRANSFER").as_deref() {
        Ok("direct") => false,
        Ok("file") => true,
        _ => ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .all(|name| std::env::var_os(name).is_none()),
    })
}

fn tile_geometry(page_h: u32, tile_idx: u32) -> Option<(u32, u32)> {
    let start_y = tile_idx.checked_mul(CONTINUOUS_TILE_MAX_H)?;
    if start_y >= page_h {
        return None;
    }
    let tile_h = (page_h - start_y).min(CONTINUOUS_TILE_MAX_H);
    (tile_h > 0).then_some((start_y, tile_h))
}

fn tile_count_for_height(page_h: u32) -> u32 {
    page_h.div_ceil(CONTINUOUS_TILE_MAX_H).max(1)
}

fn tile_rgba_bytes(width: u32, tile_h: u32) -> usize {
    (width as usize)
        .saturating_mul(tile_h as usize)
        .saturating_mul(4)
}

fn rgba_slice_to_rgb(image: &RgbaImage, start_y: u32, tile_h: u32) -> Vec<u8> {
    let width = image.width() as usize;
    let row_rgba = width.saturating_mul(4);
    let raw = image.as_raw();
    let start = (start_y as usize).saturating_mul(row_rgba).min(raw.len());
    let end = start
        .saturating_add((tile_h as usize).saturating_mul(row_rgba))
        .min(raw.len());
    let slice = &raw[start..end];
    let mut rgb = Vec::with_capacity(slice.len() / 4 * 3);
    for pixel in slice.as_chunks::<4>().0 {
        rgb.extend_from_slice(&pixel[..3]);
    }
    rgb
}

/// Convert one horizontal page tile to RGB and build its upload command off the
/// draw thread. The result is discarded if the tile was evicted meanwhile.
fn spawn_upload_preparation(
    cache: Arc<Mutex<PageCache>>,
    key: TileKey,
    id: u32,
    image: Arc<RgbaImage>,
    start_y: u32,
    tile_h: u32,
    use_file: bool,
) {
    thread::spawn(move || {
        let width = image.width();
        let rgba_bytes = tile_rgba_bytes(width, tile_h);
        let rgb = rgba_slice_to_rgb(&image, start_y, tile_h);
        drop(image);
        let mut file = None;
        let command = if use_file {
            let path = std::env::temp_dir().join(format!(
                "papr-tty-graphics-protocol-{}-{id}.rgb",
                std::process::id()
            ));
            if std::fs::write(&path, &rgb).is_ok() {
                let command = kitty_upload_file(&path, id, width, tile_h);
                file = Some(path);
                command
            } else {
                let _ = std::fs::remove_file(&path);
                kitty_upload_direct(&rgb, id, width, tile_h)
            }
        } else {
            kitty_upload_direct(&rgb, id, width, tile_h)
        };
        drop(rgb);

        let Ok(mut g) = cache.lock() else {
            if let Some(path) = file {
                let _ = std::fs::remove_file(path);
            }
            return;
        };
        let still_wanted = matches!(
            g.uploads.get(&key),
            Some(KittyUpload::Preparing { id: pending, .. }) if *pending == id
        );
        if still_wanted {
            if let Some(path) = &file {
                g.temp_files.push((key.0.0.clone(), path.clone()));
            }
            g.uploads.insert(
                key,
                KittyUpload::Ready {
                    id,
                    command,
                    file,
                    rgba_bytes,
                },
            );
        } else if let Some(path) = file {
            let _ = std::fs::remove_file(path);
        }
    });
}

/// Remove image data only after its replacement has been written.  `q=2`
/// suppresses the acknowledgement so it cannot enter the application's input
/// stream.
fn kitty_delete_image(id: u32) -> String {
    format!("\x1b_Gq=2,a=d,d=I,i={id}\x1b\\")
}

/// Minimal base64 encoder (standard alphabet, no padding needed by Kitty).
fn base64_encode_into(input: &[u8], out: &mut String) {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    out.reserve((input.len() * 4).div_ceil(3));
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(CHARS[((n >> 18) & 0x3F) as usize] as char);
        out.push(CHARS[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(CHARS[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(CHARS[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
}

/// Row/column diacritics for Kitty unicode placeholder rendering.
/// Source: <https://sw.kovidgoyal.net/kitty/graphics-protocol/#unicode-placeholders>
static DIACRITICS: [char; 293] = [
    '\u{305}', '\u{30D}', '\u{30E}', '\u{310}', '\u{312}', '\u{33D}', '\u{33E}', '\u{33F}',
    '\u{346}', '\u{34A}', '\u{34B}', '\u{34C}', '\u{350}', '\u{351}', '\u{352}', '\u{357}',
    '\u{35B}', '\u{363}', '\u{364}', '\u{365}', '\u{366}', '\u{367}', '\u{368}', '\u{369}',
    '\u{36A}', '\u{36B}', '\u{36C}', '\u{36D}', '\u{36E}', '\u{36F}', '\u{483}', '\u{484}',
    '\u{485}', '\u{486}', '\u{487}', '\u{592}', '\u{593}', '\u{594}', '\u{595}', '\u{597}',
    '\u{598}', '\u{599}', '\u{59C}', '\u{59D}', '\u{59E}', '\u{59F}', '\u{5A0}', '\u{5A1}',
    '\u{5A8}', '\u{5A9}', '\u{5AB}', '\u{5AC}', '\u{5AF}', '\u{5C4}', '\u{610}', '\u{611}',
    '\u{612}', '\u{613}', '\u{614}', '\u{615}', '\u{616}', '\u{617}', '\u{657}', '\u{658}',
    '\u{659}', '\u{65A}', '\u{65B}', '\u{65D}', '\u{65E}', '\u{6D6}', '\u{6D7}', '\u{6D8}',
    '\u{6D9}', '\u{6DA}', '\u{6DB}', '\u{6DC}', '\u{6DF}', '\u{6E0}', '\u{6E1}', '\u{6E2}',
    '\u{6E4}', '\u{6E7}', '\u{6E8}', '\u{6EB}', '\u{6EC}', '\u{730}', '\u{732}', '\u{733}',
    '\u{735}', '\u{736}', '\u{73A}', '\u{73D}', '\u{73F}', '\u{740}', '\u{741}', '\u{743}',
    '\u{745}', '\u{747}', '\u{749}', '\u{74A}', '\u{7EB}', '\u{7EC}', '\u{7ED}', '\u{7EE}',
    '\u{7EF}', '\u{7F0}', '\u{7F1}', '\u{7F3}', '\u{816}', '\u{817}', '\u{818}', '\u{819}',
    '\u{81B}', '\u{81C}', '\u{81D}', '\u{81E}', '\u{81F}', '\u{820}', '\u{821}', '\u{822}',
    '\u{823}', '\u{825}', '\u{826}', '\u{827}', '\u{829}', '\u{82A}', '\u{82B}', '\u{82C}',
    '\u{82D}', '\u{951}', '\u{953}', '\u{954}', '\u{F82}', '\u{F83}', '\u{F86}', '\u{F87}',
    '\u{135D}', '\u{135E}', '\u{135F}', '\u{17DD}', '\u{193A}', '\u{1A17}', '\u{1A75}', '\u{1A76}',
    '\u{1A77}', '\u{1A78}', '\u{1A79}', '\u{1A7A}', '\u{1A7B}', '\u{1A7C}', '\u{1B6B}', '\u{1B6D}',
    '\u{1B6E}', '\u{1B6F}', '\u{1B70}', '\u{1B71}', '\u{1B72}', '\u{1B73}', '\u{1CD0}', '\u{1CD1}',
    '\u{1CD2}', '\u{1CDA}', '\u{1CDB}', '\u{1CDC}', '\u{1CDD}', '\u{1CDE}', '\u{1CDF}', '\u{1CE0}',
    '\u{1CE2}', '\u{1CE3}', '\u{1CE4}', '\u{1CE5}', '\u{1CE6}', '\u{1CE7}', '\u{1CE8}', '\u{1CED}',
    '\u{1CF4}', '\u{1CF8}', '\u{1CF9}', '\u{1DC0}', '\u{1DC1}', '\u{1DC3}', '\u{1DC4}', '\u{1DC5}',
    '\u{1DC6}', '\u{1DC7}', '\u{1DC8}', '\u{1DC9}', '\u{1DCB}', '\u{1DCC}', '\u{1DD1}', '\u{1DD2}',
    '\u{1DD3}', '\u{1DD4}', '\u{1DD5}', '\u{1DD6}', '\u{1DD7}', '\u{1DD8}', '\u{1DD9}', '\u{1DDA}',
    '\u{1DDB}', '\u{1DDC}', '\u{1DDD}', '\u{1DDE}', '\u{1DDF}', '\u{1DE0}', '\u{1DE1}', '\u{1DE2}',
    '\u{1DE3}', '\u{1DE4}', '\u{1DE5}', '\u{1DE6}', '\u{1DFE}', '\u{20D0}', '\u{20D1}', '\u{20D4}',
    '\u{20D5}', '\u{20D6}', '\u{20D7}', '\u{20DB}', '\u{20DC}', '\u{20E1}', '\u{20E7}', '\u{20E9}',
    '\u{20F0}', '\u{2CEF}', '\u{2CF0}', '\u{2CF1}', '\u{2DE0}', '\u{2DE1}', '\u{2DE2}', '\u{2DE3}',
    '\u{2DE4}', '\u{2DE5}', '\u{2DE6}', '\u{2DE7}', '\u{2DE8}', '\u{2DE9}', '\u{2DEA}', '\u{2DEB}',
    '\u{2DEC}', '\u{2DED}', '\u{2DEE}', '\u{2DEF}', '\u{2DF0}', '\u{2DF1}', '\u{2DF2}', '\u{2DF3}',
    '\u{2DF4}', '\u{2DF5}', '\u{2DF6}', '\u{2DF7}', '\u{2DF8}', '\u{2DF9}', '\u{2DFA}', '\u{2DFB}',
    '\u{2DFC}', '\u{2DFD}', '\u{2DFE}', '\u{2DFF}', '\u{A66F}', '\u{A674}', '\u{A675}', '\u{A676}',
    '\u{A677}', '\u{A678}', '\u{A679}', '\u{A67A}', '\u{A67B}', '\u{A67C}', '\u{A67D}', '\u{A69E}',
    '\u{A69F}', '\u{A6F0}', '\u{A6F1}', '\u{A8E0}', '\u{A8E1}', '\u{A8E2}', '\u{A8E3}', '\u{A8E4}',
    '\u{A8E5}', '\u{A8E6}', '\u{A8E7}', '\u{A8E8}', '\u{A8E9}', '\u{A8EA}', '\u{A8EB}', '\u{A8EC}',
    '\u{A8ED}', '\u{A8EE}', '\u{A8EF}', '\u{A8F0}', '\u{A8F1}',
];

fn diacritic(idx: u16) -> char {
    DIACRITICS
        .get(idx as usize)
        .copied()
        .unwrap_or(DIACRITICS[0])
}

/// Render a cached Kitty image using unicode placeholders into the ratatui
/// buffer. `transmit_seq` is placed into the first visible segment; on
/// subsequent frames it will be an empty string (no re-upload).
fn render_kitty_placeholders(
    area: Rect,
    buf: &mut Buffer,
    encoded: &EncodedFrame,
    occlusion: Option<Rect>,
) {
    let rows = area.height.min(encoded.rows);
    let cols = area.width.min(encoded.cols);

    let [id_extra, id_r, id_g, id_b] = encoded.image_id.to_be_bytes();
    let id_color = format!("\x1b[38;2;{id_r};{id_g};{id_b}m");
    let mut upload = Some(encoded.transmit_seq.as_str());
    let mut last_anchor = None;
    for y in 0..rows {
        let row_y = area.top() + y;
        let row_left = area.left();
        let row_right = row_left.saturating_add(cols);
        let segments = if let Some(covered) = occlusion.filter(|covered| {
            row_y >= covered.top()
                && row_y < covered.bottom()
                && covered.left() < row_right
                && covered.right() > row_left
        }) {
            let covered_left = covered.left().clamp(row_left, row_right);
            let covered_right = covered.right().clamp(row_left, row_right);
            [
                (row_left, covered_left.saturating_sub(row_left)),
                (covered_right, row_right.saturating_sub(covered_right)),
            ]
        } else {
            [(row_left, cols), (row_right, 0)]
        };

        for (segment_left, segment_width) in segments {
            if segment_width == 0 {
                continue;
            }
            // A packed segment keeps combining diacritics together while
            // allowing an overlay to occlude the middle of a PDF row. The
            // first visible cell after the overlay becomes a new emitter,
            // rather than remaining a skipped continuation of a covered cell.
            let mut symbol = upload.take().unwrap_or_default().to_owned();
            symbol.reserve(3 + id_color.len() + (segment_width as usize * 4) + 19);
            let source_col = segment_left.saturating_sub(area.left());
            let _ = write!(
                symbol,
                "\x1b[s{id_color}\u{10EEEE}{}{}{}",
                diacritic(y),
                diacritic(source_col),
                diacritic(u16::from(id_extra))
            );
            symbol.extend(std::iter::repeat_n(
                '\u{10EEEE}',
                segment_width.saturating_sub(1) as usize,
            ));

            for x in 1..segment_width {
                if let Some(cell) = buf.cell_mut((segment_left + x, row_y)) {
                    cell.set_skip(true);
                }
            }

            // Restore the cursor and finish at the PDF pane's bottom-right,
            // matching ratatui-image's packed-row cursor contract.
            let right = area.right().saturating_sub(segment_left).saturating_sub(1);
            let down = area.height.saturating_sub(1);
            let _ = write!(symbol, "\x1b[u\x1b[{right}C\x1b[{down}B");

            if let Some(cell) = buf.cell_mut((segment_left, row_y)) {
                cell.set_symbol(&symbol);
            }
            last_anchor = Some((segment_left, row_y));
        }
    }

    // Retire the old image only after the final visible replacement segment.
    if let Some(id) = encoded.retire_image_id
        && let Some(anchor) = last_anchor
        && let Some(cell) = buf.cell_mut(anchor)
    {
        let mut symbol = cell.symbol().to_owned();
        symbol.push_str(&kitty_delete_image(id));
        cell.set_symbol(&symbol);
    }
}

fn fully_covered(area: Rect, occlusion: Option<Rect>) -> bool {
    if let Some(covered) = occlusion {
        let intersection = area.intersection(covered);
        intersection == area
    } else {
        false
    }
}

/// A ratatui widget that blits the pre-encoded Kitty frame.
struct KittyBlit<'a> {
    encoded: &'a EncodedFrame,
    occlusion: Option<Rect>,
}

impl Widget for KittyBlit<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        render_kitty_placeholders(area, buf, self.encoded, self.occlusion);
    }
}

struct KittyCleanup<'a> {
    sequence: &'a str,
}

impl Widget for KittyCleanup<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if let Some(cell) = buf.cell_mut((area.x, area.y)) {
            let visible_symbol = cell.symbol().to_owned();
            let symbol = format!("{}{}", self.sequence, visible_symbol);
            cell.set_symbol(&symbol);
        }
    }
}

// ---------------------------------------------------------------------------
// Draw function
// ---------------------------------------------------------------------------

pub fn draw_pdf_viewer(frame: &mut Frame<'_>, app: &mut App) {
    draw_pdf_viewer_in(frame, app, frame.area());
}

/// Draw the cached, asynchronous PDF renderer inside a workspace pane.
pub fn draw_pdf_viewer_in(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    draw_pdf_viewer_in_with_occlusion(frame, app, area, None);
}

struct ViewerFrameData {
    font_w: u16,
    font_h: u16,
    page_data: Option<RenderedPage>,
    next_page_data: Option<RenderedPage>,
    current_page: usize,
    current_scroll_px: f64,
    last_crop_key: Option<CropKey>,
    has_encoded_frame: bool,
    is_kitty: bool,
    /// Draw with whole-page images and pixel-exact placements.
    continuous: bool,
}

struct ViewerLayout {
    pdf_path: PathBuf,
    pdf_area: Rect,
    status_area: Rect,
    page_fit: bool,
}

fn prepare_viewer_layout(frame: &mut Frame<'_>, app: &mut App, area: Rect) -> Option<ViewerLayout> {
    let bg = if app.settings_modal.transparent_background {
        Color::Reset
    } else {
        Color::Rgb(20, 20, 20)
    };
    frame.render_widget(Clear, area);
    frame.render_widget(Block::default().style(Style::default().bg(bg)), area);
    let Some(pdf_path) = app.pdf_viewer_path.clone() else {
        frame.render_widget(
            Paragraph::new("No PDF file open").style(Style::default().fg(Color::Red)),
            area,
        );
        return None;
    };
    if let Some(total_pages) = page_count(&pdf_path) {
        app.pdf_viewer_total_pages = total_pages;
        app.pdf_viewer_page = app.pdf_viewer_page.min(total_pages.max(1));
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(area);
    Some(ViewerLayout {
        pdf_path,
        pdf_area: chunks[0],
        status_area: chunks[1],
        page_fit: app.page == Page::Projects
            && app.active_project.is_some()
            && app.pdf_viewer == "internal",
    })
}

fn prepare_viewer_frame(
    frame: &mut Frame<'_>,
    app: &mut App,
    area: Rect,
    pdf_area: Rect,
    pdf_path: &Path,
    page_fit: bool,
    continuous_allowed: bool,
) -> Option<ViewerFrameData> {
    let cache_arc = get_cache();
    let Ok(mut cache) = cache_arc.lock() else {
        return None;
    };
    sync_cache_dark_mode(&mut cache, app.pdf_dark_mode);
    let Some(picker) = cache.picker.as_ref() else {
        drop(cache);
        frame.render_widget(
            Paragraph::new(
                "Terminal graphics not detected (Kitty / Sixel / iTerm2 / halfblocks). \
                 Press Esc to exit.",
            )
            .style(Style::default().fg(Color::Yellow))
            .alignment(ratatui::layout::Alignment::Center),
            area,
        );
        return None;
    };
    let (font_w, font_h) = picker.font_size();
    let is_kitty = matches!(picker.protocol_type(), ProtocolType::Kitty);
    let continuous = continuous_allowed && is_kitty;
    let pixel_w = u32::from(pdf_area.width) * u32::from(font_w);
    let pixel_h = u32::from(pdf_area.height) * u32::from(font_h);
    if pixel_w == 0 || pixel_h == 0 {
        return None;
    }
    let generation = *cache.document_generations.get(pdf_path).unwrap_or(&0);
    cache
        .document_widths
        .insert(pdf_path.to_path_buf(), pixel_w);
    let selected_page = app.pdf_viewer_page;
    // Continuous mode may show several pages at once; keep two pages of
    // slack beyond the last visible one (bounded after large jumps).
    let lowest_kept = selected_page.saturating_sub(2);
    let highest_kept = if continuous {
        selected_page + 2 + cache.visible_last_page.saturating_sub(selected_page).min(4)
    } else {
        selected_page + 2
    };
    cache
        .pages
        .retain(|(path, cached_generation, page, _, cached_width), _| {
            path != pdf_path
                || (*cached_generation == generation
                    && *cached_width == pixel_w
                    && (lowest_kept..=highest_kept).contains(page))
        });
    cancel_render_jobs(&mut cache, |(path, _, _, _, cached_width)| {
        path == pdf_path && *cached_width != pixel_w
    });
    cache.last_viewport_h = pixel_h;
    cache.last_geometry = LastViewerGeometry {
        pdf_area: Some(pdf_area),
        page_fit,
        continuous,
        total_pages: app.pdf_viewer_total_pages.max(1),
    };
    cache.page_gap = if continuous {
        f64::from((font_h / 2).max(4))
    } else {
        0.0
    };
    // Pages of one document almost always share a size, so a rendered page
    // is the best estimate for those still rasterising.
    cache.default_page_h = cache
        .pages
        .iter()
        .find(|((path, cached_generation, _, _, cached_width), _)| {
            path == pdf_path && *cached_generation == generation && *cached_width == pixel_w
        })
        .map_or(f64::from(pixel_w) * 1.3, |(_, page)| {
            f64::from(page.pixel_h)
        });
    if let Some(ratio) = cache.initial_scroll_ratio.take() {
        if !page_fit {
            let scroll_px = (ratio * cache.default_page_h).max(0.0);
            cache.target_scroll_px = scroll_px;
            cache.current_scroll_px = scroll_px;
        }
    }
    update_viewer_scroll(&mut cache, app.pdf_viewer_total_pages, page_fit);
    app.pdf_viewer_page = cache.current_page;
    app.pdf_viewer_scroll_y = (cache.current_scroll_px / f64::from(font_h))
        .to_u32()
        .unwrap_or(u32::MAX);
    if cache.default_page_h > 0.0 {
        app.pdf_viewer_scroll_ratio =
            (cache.current_scroll_px / cache.default_page_h).clamp(0.0, 1.0);
    }
    let key = (
        pdf_path.to_path_buf(),
        generation,
        cache.current_page,
        DPI,
        pixel_w,
    );
    let next_key = (
        pdf_path.to_path_buf(),
        generation,
        cache.current_page + 1,
        DPI,
        pixel_w,
    );
    Some(ViewerFrameData {
        font_w,
        font_h,
        page_data: cache.pages.get(&key).cloned(),
        next_page_data: cache.pages.get(&next_key).cloned(),
        current_page: cache.current_page,
        current_scroll_px: cache.current_scroll_px,
        last_crop_key: cache.last_crop_key.clone(),
        has_encoded_frame: cache.last_encoded.is_some(),
        is_kitty,
        continuous,
    })
}

fn update_viewer_scroll(cache: &mut PageCache, total_pages: usize, page_fit: bool) {
    let now = std::time::Instant::now();
    let elapsed = cache
        .last_update
        .map_or(0.0, |previous| (now - previous).as_secs_f64());
    cache.last_update = Some(now);
    let default_height = cache.default_page_h;
    let gap = cache.page_gap;
    if page_fit {
        cache.target_scroll_px = 0.0;
        cache.current_scroll_px = 0.0;
        return;
    }
    if elapsed <= 0.0 {
        return;
    }
    let target = to_relative_px(
        cache.target_page,
        cache.target_scroll_px,
        cache.current_page,
        &cache.pages,
        default_height,
        gap,
    );
    let difference = target - cache.current_scroll_px;
    cache.current_scroll_px = if difference.abs() > 0.5 {
        cache.current_scroll_px + difference * (1.0 - (-SCROLL_SMOOTHING * elapsed).exp())
    } else {
        target
    };
    normalize_coords(
        &mut cache.current_page,
        &mut cache.current_scroll_px,
        total_pages,
        &cache.pages,
        default_height,
        gap,
    );
}

/// Exponential ease-out rate (1/s) used to chase the scroll target. A wheel
/// tick settles within ~150 ms, close to browser smooth scrolling.
const SCROLL_SMOOTHING: f64 = 20.0;

/// Draw the PDF while leaving an overlapping terminal-cell region available
/// to a later overlay widget. Kitty rows are split around that exact region.
pub fn draw_pdf_viewer_in_with_occlusion(
    frame: &mut Frame<'_>,
    app: &mut App,
    area: Rect,
    occlusion: Option<Rect>,
) {
    let Some(layout) = prepare_viewer_layout(frame, app, area) else {
        return;
    };

    let Some(view) = prepare_viewer_frame(
        frame,
        app,
        area,
        layout.pdf_area,
        &layout.pdf_path,
        layout.page_fit,
        !layout.page_fit && occlusion.is_none() && continuous_scrolling_enabled(),
    ) else {
        return;
    };

    let pixel_w = u32::from(layout.pdf_area.width) * u32::from(view.font_w);
    let pixel_h = u32::from(layout.pdf_area.height) * u32::from(view.font_h);
    if pixel_w == 0 || pixel_h == 0 {
        return;
    }

    if view.continuous {
        draw_continuous(
            frame,
            app,
            &layout.pdf_path,
            layout.pdf_area,
            layout.status_area,
            &view,
        );
    } else {
        draw_cropped(frame, app, &layout, occlusion, &view);
    }
}

fn draw_cropped(
    frame: &mut Frame<'_>,
    app: &mut App,
    layout: &ViewerLayout,
    occlusion: Option<Rect>,
    view: &ViewerFrameData,
) {
    let ViewerLayout {
        ref pdf_path,
        pdf_area,
        status_area,
        page_fit,
    } = *layout;
    let pixel_w = u32::from(pdf_area.width) * u32::from(view.font_w);
    let pixel_h = u32::from(pdf_area.height) * u32::from(view.font_h);
    request_visible_pages(
        pdf_path,
        view.current_page,
        app.pdf_viewer_total_pages,
        pixel_w,
    );

    let Some(page_data) = view.page_data.as_ref() else {
        render_pending_page(frame, pdf_area, view.current_page);
        render_status_bar(frame, status_area, pdf_path, view.current_page, app, 0, 0);
        return;
    };

    let page_h = page_data.pixel_h;
    app.pdf_viewer_page_pixel_h = page_h;
    if page_h > 0 {
        app.pdf_viewer_scroll_ratio = (view.current_scroll_px / f64::from(page_h)).clamp(0.0, 1.0);
    }
    let max_scroll_px = if page_fit {
        0
    } else {
        page_h.saturating_sub(pixel_h)
    };
    let scroll_px = if page_fit {
        0
    } else {
        view.current_scroll_px
            .to_u32()
            .unwrap_or(u32::MAX)
            .min(page_h)
    };
    let max_scroll_cells = max_scroll_px / u32::from(view.font_h);
    app.pdf_viewer_max_scroll_y = max_scroll_cells;

    // Build the crop key for this frame
    let transparent_padding = app.settings_modal.transparent_background && view.is_kitty;
    let needs_next_page =
        !page_fit && scroll_px + pixel_h > page_h && view.current_page < app.pdf_viewer_total_pages;
    let crop_key = CropKey {
        path_fp: path_fingerprint(pdf_path),
        page: view.current_page,
        dpi: DPI,
        pixel_w,
        crop_y: scroll_px,
        crop_h: pixel_h,
        page_fit,
        transparent_padding,
        dark_mode: app.pdf_dark_mode,
        has_next_page: !needs_next_page || view.next_page_data.is_some(),
    };

    let needs_encode = view.last_crop_key.as_ref() != Some(&crop_key);
    if (needs_encode || !view.has_encoded_frame)
        && encode_pdf_crop(
            frame,
            pdf_area,
            pdf_path,
            CropRenderContext {
                page_data,
                next_page_data: view.next_page_data.as_ref(),
                crop_key,
                pixel_w,
                pixel_h,
                scroll_px,
                page_fit,
                current_page: view.current_page,
                total_pages: app.pdf_viewer_total_pages,
                is_kitty: view.is_kitty,
            },
        )
    {
        render_status_bar(
            frame,
            status_area,
            pdf_path,
            view.current_page,
            app,
            app.pdf_viewer_scroll_y,
            max_scroll_cells,
        );
        return;
    }

    if view.is_kitty {
        blit_kitty_frame(frame, pdf_area, occlusion);
    }

    render_status_bar(
        frame,
        status_area,
        pdf_path,
        view.current_page,
        app,
        app.pdf_viewer_scroll_y,
        max_scroll_cells,
    );
}

fn request_visible_pages(pdf_path: &Path, current: usize, total: usize, pixel_w: u32) {
    for (candidate, priority) in [
        (Some(current), true),
        (current.checked_add(1), false),
        (current.checked_sub(1), false),
        (current.checked_add(2), false),
        (current.checked_sub(2), false),
    ] {
        if let Some(page) = candidate.filter(|page| *page <= total) {
            request_page(pdf_path, page, DPI, pixel_w, priority);
        }
    }
}

/// A candidate horizontal tile considered for terminal upload residency.
#[derive(Debug, Clone)]
struct DesiredTile {
    key: TileKey,
    start_y: u32,
    tile_h: u32,
    rgba_bytes: usize,
    visible: bool,
    /// Pixel distance from the visible `[0, viewport_h)` interval (`0` if visible).
    distance_px: i64,
    /// True if the tile lies at or below the top of the viewport (forward direction).
    forward: bool,
}

struct TilePlanContext<'a> {
    pdf_path: &'a Path,
    generation: u64,
    pixel_w: u32,
    viewport_h: i64,
    gap: i64,
    slots: &'a [PageSlot],
    last_page: usize,
    scrolling_forward: bool,
    budget_bytes: usize,
}

/// Collect and budget the horizontal tiles that should live in the terminal's
/// image cache for the current viewport. Visible tiles are always kept; nearby
/// off-screen tiles within one viewport above/below are kept up to `budget_bytes`.
fn plan_continuous_tiles(
    ctx: &TilePlanContext<'_>,
    page_height: impl Fn(usize) -> Option<u32>,
) -> Vec<DesiredTile> {
    let prefetch_px = ctx.viewport_h.max(i64::from(CONTINUOUS_TILE_MAX_H));
    let window_top = -prefetch_px;
    let window_bottom = ctx.viewport_h.saturating_add(prefetch_px);
    let mut candidates = Vec::new();

    let mut push_page_tiles = |page: usize, page_top: i64, page_h: u32| {
        if page_h == 0 {
            return;
        }
        let page_key = (
            ctx.pdf_path.to_path_buf(),
            ctx.generation,
            page,
            DPI,
            ctx.pixel_w,
        );
        let tile_count = tile_count_for_height(page_h);
        for tile_idx in 0..tile_count {
            let Some((start_y, tile_h)) = tile_geometry(page_h, tile_idx) else {
                continue;
            };
            let tile_top = page_top.saturating_add(i64::from(start_y));
            let tile_bottom = tile_top.saturating_add(i64::from(tile_h));
            if tile_bottom <= window_top || tile_top >= window_bottom {
                continue;
            }
            let visible = tile_bottom > 0 && tile_top < ctx.viewport_h;
            let distance_px = if visible {
                0
            } else if tile_bottom <= 0 {
                -tile_bottom
            } else {
                tile_top - ctx.viewport_h
            };
            candidates.push(DesiredTile {
                key: (page_key.clone(), tile_idx),
                start_y,
                tile_h,
                rgba_bytes: tile_rgba_bytes(ctx.pixel_w, tile_h),
                visible,
                distance_px,
                forward: tile_top >= 0,
            });
        }
    };

    for slot in ctx.slots {
        if slot.rendered
            && let Some(page_h) = page_height(slot.page)
        {
            push_page_tiles(slot.page, slot.top, page_h);
        }
    }

    if let Some(first) = ctx.slots.first()
        && first.page > 1
    {
        let prev_page = first.page - 1;
        if let Some(prev_h) = page_height(prev_page) {
            let prev_top = first
                .top
                .saturating_sub(ctx.gap)
                .saturating_sub(i64::from(prev_h));
            push_page_tiles(prev_page, prev_top, prev_h);
        }
    }

    if let Some(last) = ctx.slots.last()
        && last.page < ctx.last_page
    {
        let next_page = last.page + 1;
        if let Some(next_h) = page_height(next_page) {
            let next_top = last.top.saturating_add(last.height).saturating_add(ctx.gap);
            push_page_tiles(next_page, next_top, next_h);
        }
    }

    candidates.sort_by_key(|tile| {
        let dir_penalty = u8::from(tile.forward != ctx.scrolling_forward);
        (!tile.visible, tile.distance_px, dir_penalty)
    });

    let mut used_bytes = 0usize;
    let mut selected = Vec::with_capacity(candidates.len());
    for tile in candidates {
        if tile.visible || used_bytes.saturating_add(tile.rgba_bytes) <= ctx.budget_bytes {
            used_bytes = used_bytes.saturating_add(tile.rgba_bytes);
            selected.push(tile);
        }
    }
    selected
}

/// Emit Kitty placement commands for every visible resident tile in `slots` and
/// return the slots that still need a loading indicator.
fn place_continuous_slots<'a>(
    g: &mut PageCache,
    ctx: &'a TilePlanContext<'a>,
    pdf_area: Rect,
    font_h: u32,
) -> Vec<&'a PageSlot> {
    let mut output = String::new();
    let mut placed = HashSet::new();
    let mut loading = Vec::new();
    let mut any_tile_pending = false;
    for slot in ctx.slots {
        let page_key = (
            ctx.pdf_path.to_path_buf(),
            ctx.generation,
            slot.page,
            DPI,
            ctx.pixel_w,
        );
        let Some(page_h) = g
            .pages
            .get(&page_key)
            .map(|rendered| rendered.pixel_h)
            .filter(|_| slot.rendered)
        else {
            loading.push(slot);
            any_tile_pending = true;
            continue;
        };

        let tile_count = tile_count_for_height(page_h);
        let mut placed_any_for_slot = false;
        let mut missing_any_for_slot = false;
        for tile_idx in 0..tile_count {
            let Some((start_y, tile_h)) = tile_geometry(page_h, tile_idx) else {
                continue;
            };
            let tile_top = slot.top.saturating_add(i64::from(start_y));
            let Some(placement) =
                page_placement(tile_top, i64::from(tile_h), ctx.viewport_h, font_h)
            else {
                continue;
            };
            if let Some(KittyUpload::Uploaded { id, .. }) =
                g.uploads.get(&(page_key.clone(), tile_idx))
            {
                output.push_str(&kitty_place_command(pdf_area, *id, ctx.pixel_w, &placement));
                placed.insert(*id);
                placed_any_for_slot = true;
            } else {
                missing_any_for_slot = true;
            }
        }
        if missing_any_for_slot {
            any_tile_pending = true;
            if !placed_any_for_slot {
                loading.push(slot);
            }
        }
    }
    for id in g.placed.difference(&placed) {
        output.push_str(&kitty_delete_placements(*id));
    }
    g.placed = placed;
    g.graphics_output.push_str(&output);
    g.continuous_drawn = true;
    g.continuous_pending = any_tile_pending;
    loading
}

/// Draw the document as a continuous, pixel-scrolled strip of pages.
///
/// Each rendered page is uploaded to the terminal in horizontal tiles while
/// enforcing an explicit terminal VRAM budget; every frame only emits tiny
/// placement commands selecting the visible window of each resident tile.
fn draw_continuous(
    frame: &mut Frame<'_>,
    app: &mut App,
    pdf_path: &Path,
    pdf_area: Rect,
    status_area: Rect,
    view: &ViewerFrameData,
) {
    let pixel_w = u32::from(pdf_area.width) * u32::from(view.font_w);
    let pixel_h = u32::from(pdf_area.height) * u32::from(view.font_h);
    let font_h = u32::from(view.font_h);
    let viewport_h = i64::from(pixel_h);
    // Default-background cells let Kitty draw the page images beneath them.
    frame.render_widget(
        Block::default().style(Style::default().bg(Color::Reset)),
        pdf_area,
    );

    let cache_arc = get_cache();
    let Ok(mut g) = cache_arc.lock() else {
        return;
    };
    // Retire any leftover cropped-mode image so it never consumes part of the
    // terminal's image storage quota during continuous scrolling.
    if let Some((_, resident_id)) = g.resident_kitty_image.take() {
        g.graphics_output.push_str(&kitty_delete_image(resident_id));
    }
    for id in std::mem::take(&mut g.pending_kitty_deletes) {
        g.graphics_output.push_str(&kitty_delete_image(id));
    }
    g.last_crop_key = None;
    g.last_encoded = None;

    let generation = *g.document_generations.get(pdf_path).unwrap_or(&0);
    let key_for = |page: usize| (pdf_path.to_path_buf(), generation, page, DPI, pixel_w);
    let gap = g.page_gap.round().to_i64().unwrap_or(0);
    let last_page = app.pdf_viewer_total_pages.max(view.current_page).max(1);
    let slots = layout_continuous_pages(
        view.current_page,
        view.current_scroll_px,
        last_page,
        viewport_h,
        gap,
        g.default_page_h.round().to_i64().unwrap_or(1000),
        |page| {
            g.pages
                .get(&key_for(page))
                .map(|rendered| i64::from(rendered.pixel_h))
        },
    );
    let last_visible = slots.last().map_or(view.current_page, |slot| slot.page);
    g.visible_last_page = last_visible;
    let plan_ctx = TilePlanContext {
        pdf_path,
        generation,
        pixel_w,
        viewport_h,
        gap,
        slots: &slots,
        last_page,
        scrolling_forward: g.scrolling_forward,
        budget_bytes: MAX_TERMINAL_RGBA_BYTES,
    };
    sync_continuous_uploads(&mut g, &cache_arc, &plan_ctx);
    let loading = place_continuous_slots(&mut g, &plan_ctx, pdf_area, font_h);
    let current_page_h = g
        .pages
        .get(&key_for(view.current_page))
        .map(|rendered| rendered.pixel_h);
    drop(g);

    for slot in loading {
        render_loading_slot(frame, pdf_area, slot, viewport_h, font_h);
    }

    request_continuous_pages(
        pdf_path,
        view.current_page,
        last_visible,
        app.pdf_viewer_total_pages,
        pixel_w,
    );

    let page_h = current_page_h.unwrap_or(0);
    app.pdf_viewer_page_pixel_h = page_h;
    let max_scroll_cells = page_h.saturating_sub(pixel_h) / font_h.max(1);
    app.pdf_viewer_max_scroll_y = max_scroll_cells;
    render_status_bar(
        frame,
        status_area,
        pdf_path,
        view.current_page,
        app,
        app.pdf_viewer_scroll_y,
        max_scroll_cells,
    );
}

fn sync_continuous_uploads(
    g: &mut PageCache,
    cache_arc: &Arc<Mutex<PageCache>>,
    ctx: &TilePlanContext<'_>,
) {
    let desired = plan_continuous_tiles(ctx, |page| {
        g.pages
            .get(&(
                ctx.pdf_path.to_path_buf(),
                ctx.generation,
                page,
                DPI,
                ctx.pixel_w,
            ))
            .map(|rendered| rendered.pixel_h)
    });
    let wanted_keys: HashSet<TileKey> = desired.iter().map(|tile| tile.key.clone()).collect();

    // Free off-screen or over-budget terminal tiles FIRST, while keeping the
    // full rendered pages in `g.pages` RAM. Emitting `d=I` before any new `a=t`
    // guarantees the terminal's storage quota never spikes past its cap.
    drop_uploads(g, |tile_key| !wanted_keys.contains(tile_key));

    let use_file = kitty_file_transfer_enabled();
    for tile in &desired {
        if g.uploads.contains_key(&tile.key) {
            continue;
        }
        let Some(image) = g
            .pages
            .get(&tile.key.0)
            .map(|rendered| Arc::clone(&rendered.image))
        else {
            continue;
        };
        let id = g.next_kitty_id;
        g.next_kitty_id = g.next_kitty_id.wrapping_add(1).max(1);
        g.uploads.insert(
            tile.key.clone(),
            KittyUpload::Preparing {
                id,
                rgba_bytes: tile.rgba_bytes,
            },
        );
        spawn_upload_preparation(
            Arc::clone(cache_arc),
            tile.key.clone(),
            id,
            image,
            tile.start_y,
            tile.tile_h,
            use_file,
        );
    }

    // Transmit every prepared tile in priority order, checking the terminal
    // byte budget so concurrent background preparations cannot overshoot it.
    let mut resident_bytes: usize = g
        .uploads
        .values()
        .filter(|u| matches!(u, KittyUpload::Uploaded { .. }))
        .map(KittyUpload::rgba_bytes)
        .sum();
    for tile in &desired {
        let is_ready = matches!(g.uploads.get(&tile.key), Some(KittyUpload::Ready { .. }));
        if !is_ready {
            continue;
        }
        if !tile.visible && resident_bytes.saturating_add(tile.rgba_bytes) > MAX_TERMINAL_RGBA_BYTES
        {
            drop_uploads(g, |k| k == &tile.key);
            continue;
        }
        if let Some(KittyUpload::Ready {
            id,
            command,
            file,
            rgba_bytes,
        }) = g.uploads.remove(&tile.key)
        {
            g.graphics_output.push_str(&command);
            resident_bytes = resident_bytes.saturating_add(rgba_bytes);
            g.uploads.insert(
                tile.key.clone(),
                KittyUpload::Uploaded {
                    id,
                    file,
                    rgba_bytes,
                },
            );
        }
    }
}

/// Request visible pages first (highest priority), then prefetch in both
/// directions with a bias towards reading forward.
fn request_continuous_pages(
    pdf_path: &Path,
    first_visible: usize,
    last_visible: usize,
    total_pages: usize,
    pixel_w: u32,
) {
    for page in (first_visible..=last_visible).rev() {
        request_page(pdf_path, page, DPI, pixel_w, true);
    }
    for page in [
        Some(last_visible + 1),
        first_visible.checked_sub(1),
        Some(last_visible + 2),
        first_visible.checked_sub(2),
    ]
    .into_iter()
    .flatten()
    .filter(|page| (1..=total_pages).contains(page))
    {
        request_page(pdf_path, page, DPI, pixel_w, false);
    }
}

/// Show a "Rendering page N…" label centred in a page slot that has no
/// resident image yet.
fn render_loading_slot(
    frame: &mut Frame<'_>,
    area: Rect,
    slot: &PageSlot,
    viewport_h: i64,
    font_h: u32,
) {
    let font_h = i64::from(font_h.max(1));
    let top = slot.top.max(0);
    let bottom = slot.top.saturating_add(slot.height).min(viewport_h);
    if bottom <= top {
        return;
    }
    let first_row = top / font_h;
    let last_row = (bottom - 1) / font_h;
    let middle = u16::try_from(i64::midpoint(first_row, last_row)).unwrap_or(0);
    if middle >= area.height {
        return;
    }
    let label_area = Rect::new(area.x, area.y + middle, area.width, 1);
    frame.render_widget(
        Paragraph::new(format!("Rendering page {}…", slot.page))
            .style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
            .alignment(ratatui::layout::Alignment::Center),
        label_area,
    );
}

fn render_pending_page(frame: &mut Frame<'_>, area: Rect, page: usize) {
    let dots = match (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_millis()
        / 250)
        % 4
    {
        0 => "   ",
        1 => ".  ",
        2 => ".. ",
        _ => "...",
    };
    frame.render_widget(
        Paragraph::new(format!(
            "Rendering page {page}{dots}  (press Esc to cancel)"
        ))
        .style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
        .alignment(ratatui::layout::Alignment::Center),
        area,
    );
}

struct CropRenderContext<'a> {
    page_data: &'a RenderedPage,
    next_page_data: Option<&'a RenderedPage>,
    crop_key: CropKey,
    pixel_w: u32,
    pixel_h: u32,
    scroll_px: u32,
    page_fit: bool,
    current_page: usize,
    total_pages: usize,
    is_kitty: bool,
}

/// Returns true when a non-Kitty frame was rendered immediately.
fn encode_pdf_crop(
    frame: &mut Frame<'_>,
    area: Rect,
    pdf_path: &Path,
    context: CropRenderContext<'_>,
) -> bool {
    let page_height = context.page_data.pixel_h;
    let transparent_padding = context.crop_key.transparent_padding;
    let dark_mode = context.crop_key.dark_mode;
    let cropped = if context.page_fit {
        fit_page_to_viewport(
            &context.page_data.image,
            context.pixel_w,
            context.pixel_h,
            dark_mode,
        )
    } else if context.scroll_px + context.pixel_h > page_height
        && context.current_page < context.total_pages
    {
        context.next_page_data.map_or_else(
            || {
                crop_single_with_padding(
                    &context.page_data.image,
                    context.scroll_px,
                    context.pixel_h,
                    transparent_padding,
                )
            },
            |next| {
                crop_and_stitch(
                    &context.page_data.image,
                    &next.image,
                    context.scroll_px,
                    context.pixel_h,
                )
            },
        )
    } else if context
        .pixel_h
        .min(page_height.saturating_sub(context.scroll_px))
        < context.pixel_h
    {
        crop_single_with_padding(
            &context.page_data.image,
            context.scroll_px,
            context.pixel_h,
            transparent_padding,
        )
    } else {
        crop_view(&context.page_data.image, context.scroll_px, context.pixel_h)
    };
    let cache_arc = get_cache();
    let Ok(mut cache) = cache_arc.lock() else {
        return false;
    };
    cache.last_crop_key = Some(context.crop_key);
    if context.is_kitty {
        store_kitty_frame(&mut cache, &cropped, pdf_path, area);
        return false;
    }
    let Some(picker) = cache.picker.as_ref() else {
        return false;
    };
    let mut protocol = picker.new_resize_protocol(cropped);
    drop(cache);
    frame.render_stateful_widget(
        StatefulImage::new().resize(Resize::Fit(None)),
        area,
        &mut protocol,
    );
    true
}

fn store_kitty_frame(cache: &mut PageCache, image: &DynamicImage, pdf_path: &Path, area: Rect) {
    let id = cache.next_kitty_id;
    cache.next_kitty_id = cache.next_kitty_id.wrapping_add(1).max(1);
    let path_fp = path_fingerprint(pdf_path);
    let retire_image_id = cache
        .resident_kitty_image
        .filter(|(resident_fp, _)| *resident_fp == path_fp)
        .map(|(_, resident_id)| resident_id);
    let [_id_extra, id_r, id_g, id_b] = id.to_be_bytes();
    cache.last_encoded = Some(EncodedFrame {
        transmit_seq: kitty_transmit(image, id),
        image_id: id,
        cols: area.width,
        rows: area.height,
        id_color: format!("\x1b[38;2;{id_r};{id_g};{id_b}m"),
        retire_image_id,
    });
    cache.resident_kitty_image = Some((path_fp, id));
}

fn blit_kitty_frame(frame: &mut Frame<'_>, area: Rect, occlusion: Option<Rect>) {
    let cache_arc = get_cache();
    let Ok(mut cache) = cache_arc.lock() else {
        return;
    };
    let Some(encoded) = cache.last_encoded.as_mut() else {
        return;
    };
    let should_transmit = !fully_covered(area, occlusion) && !encoded.transmit_seq.is_empty();
    let blit_frame = EncodedFrame {
        transmit_seq: if should_transmit {
            std::mem::take(&mut encoded.transmit_seq)
        } else {
            String::new()
        },
        image_id: encoded.image_id,
        cols: encoded.cols,
        rows: encoded.rows,
        id_color: encoded.id_color.clone(),
        retire_image_id: should_transmit
            .then(|| encoded.retire_image_id.take())
            .flatten(),
    };
    drop(cache);
    frame.render_widget(
        KittyBlit {
            encoded: &blit_frame,
            occlusion,
        },
        area,
    );
}

/// Letterbox a page into the available pane pixels without cropping it.
/// Project Preview uses this to make each navigation step correspond to one
/// complete PDF page regardless of the page's aspect ratio.
fn fit_page_to_viewport(
    page: &RgbaImage,
    viewport_w: u32,
    viewport_h: u32,
    dark_mode: bool,
) -> DynamicImage {
    let scaled = DynamicImage::ImageRgba8(page.clone())
        .resize(
            viewport_w,
            viewport_h,
            image::imageops::FilterType::Triangle,
        )
        .into_rgba8();
    let letterbox_bg = if dark_mode {
        Rgba([
            DARK_PAPER_LEVEL_U8,
            DARK_PAPER_LEVEL_U8,
            DARK_PAPER_LEVEL_U8,
            255,
        ])
    } else {
        Rgba([255, 255, 255, 255])
    };
    let mut canvas = RgbaImage::from_pixel(viewport_w, viewport_h, letterbox_bg);
    let x = i64::from(viewport_w.saturating_sub(scaled.width()) / 2);
    let y = i64::from(viewport_h.saturating_sub(scaled.height()) / 2);
    image::imageops::overlay(&mut canvas, &scaled, x, y);
    DynamicImage::ImageRgba8(canvas)
}

// ---------------------------------------------------------------------------
// Status bar
// ---------------------------------------------------------------------------

fn render_status_bar(
    frame: &mut Frame<'_>,
    area: ratatui::layout::Rect,
    pdf_path: &Path,
    page: usize,
    app: &App,
    scroll: u32,
    max_scroll: u32,
) {
    let filename = pdf_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let embedded_project_preview =
        app.page == Page::Projects && app.active_project.is_some() && app.mode != AppMode::PdfView;
    let mut spans = vec![
        Span::styled(
            format!(" {filename} "),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" │ {}/{} ", page, app.pdf_viewer_total_pages),
            Style::default().fg(Color::White),
        ),
    ];
    if !embedded_project_preview {
        spans.push(Span::styled(
            format!(" │ {scroll}/{max_scroll} rows "),
            Style::default().fg(Color::DarkGray),
        ));
    }
    if app.pdf_dark_mode {
        spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            " DARK ",
            Style::default()
                .fg(Color::Rgb(235, 238, 245))
                .bg(Color::Rgb(58, 64, 90))
                .add_modifier(Modifier::BOLD),
        ));
    }
    match app.pdf_annotation_tool {
        PdfAnnotationTool::None => {}
        PdfAnnotationTool::Highlight => {
            spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                " HIGHLIGHT ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        PdfAnnotationTool::Eraser => {
            spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                " ERASER ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::LightRed)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }
    let hint = if embedded_project_preview {
        " │ ↑↓/PgUp/Dn:page  d:dark  Tab:build "
    } else {
        " │ Esc:exit  ↑↓/jk:scroll  PgUp/Dn:page  d:dark  p:highlight  e:eraser "
    };
    spans.push(Span::styled(hint, Style::default().fg(Color::DarkGray)));
    let status = Line::from(spans);
    let status_bg = if app.settings_modal.transparent_background {
        Color::Reset
    } else {
        Color::Rgb(28, 28, 36)
    };
    frame.render_widget(
        Paragraph::new(status).style(Style::default().bg(status_bg)),
        area,
    );
}

// ---------------------------------------------------------------------------
// Highlights & stroke eraser
// ---------------------------------------------------------------------------

const HIGHLIGHT_RADIUS_NORM: f32 = 0.009;
const ERASER_HIT_RADIUS_NORM: f32 = 0.022;
const MIN_STROKE_STEP_SQ: f32 = 0.000_004;

/// Load persisted highlights for `path` into the viewer cache and re-composite
/// any cached pages for that document.
pub fn set_document_highlights(path: &Path, highlights: PdfDocumentHighlights) {
    let cache = get_cache();
    let Ok(mut g) = cache.lock() else {
        return;
    };
    g.highlights
        .retain(|(cached_path, _), _| cached_path.as_path() != path);
    if g.active_stroke
        .as_ref()
        .is_some_and(|(cached_path, _, _)| cached_path.as_path() == path)
    {
        g.active_stroke = None;
    }
    if g.last_eraser_pos
        .as_ref()
        .is_some_and(|(cached_path, _, _)| cached_path.as_path() == path)
    {
        g.last_eraser_pos = None;
    }
    let mut touched_pages = HashSet::new();
    for (page, strokes) in highlights {
        if !strokes.is_empty() {
            touched_pages.insert(page);
            g.highlights.insert((path.to_path_buf(), page), strokes);
        }
    }
    let cached_pages = g
        .pages
        .keys()
        .filter(|(p, _, _, _, _)| p.as_path() == path)
        .map(|(_, _, pg, _, _)| *pg)
        .collect::<Vec<_>>();
    for page in cached_pages {
        touched_pages.insert(page);
    }
    for page in touched_pages {
        refresh_page_highlights(&mut g, path, page);
    }
}

/// Return the committed highlight strokes for `(path, page)`.
#[must_use]
pub fn page_highlights(path: &Path, page: usize) -> Vec<PdfHighlightStroke> {
    let cache = get_cache();
    let Ok(g) = cache.lock() else {
        return Vec::new();
    };
    g.highlights
        .get(&(path.to_path_buf(), page))
        .cloned()
        .unwrap_or_default()
}

/// Commit an in-progress highlight stroke for `path` (if any) and return the
/// affected page number so it can be persisted.
pub fn finish_active_stroke(path: &Path) -> Option<usize> {
    let cache = get_cache();
    let Ok(mut g) = cache.lock() else {
        return None;
    };
    g.last_eraser_pos = None;
    let (stroke_path, page, points) = g.active_stroke.take()?;
    if stroke_path.as_path() != path || points.is_empty() {
        return None;
    }
    g.highlights
        .entry((stroke_path.clone(), page))
        .or_default()
        .push(points);
    refresh_page_highlights(&mut g, &stroke_path, page);
    Some(page)
}

/// Process a mouse event when a PDF annotation tool (`Highlight` or `Eraser`)
/// is active. Returns `Some(page)` when committed highlights on `page` were
/// modified and should be persisted to the database.
pub fn handle_annotation_mouse(app: &App, mouse: MouseEvent) -> Option<usize> {
    let pdf_path = app.pdf_viewer_path.as_ref()?;
    match app.pdf_annotation_tool {
        PdfAnnotationTool::None => None,
        PdfAnnotationTool::Highlight => handle_highlight_mouse(pdf_path, mouse),
        PdfAnnotationTool::Eraser => handle_eraser_mouse(pdf_path, mouse),
    }
}

fn handle_highlight_mouse(pdf_path: &Path, mouse: MouseEvent) -> Option<usize> {
    let cache = get_cache();
    let Ok(mut g) = cache.lock() else {
        return None;
    };
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let (page, pt) = map_mouse_to_page(&g, pdf_path, mouse.column, mouse.row, None)?;
            g.active_stroke = Some((pdf_path.to_path_buf(), page, vec![pt]));
            refresh_page_highlights(&mut g, pdf_path, page);
            None
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            let (stroke_path, stroke_page) = g
                .active_stroke
                .as_ref()
                .map(|(p, pg, _)| (p.clone(), *pg))?;
            if stroke_path.as_path() != pdf_path {
                return None;
            }
            let (_, pt) =
                map_mouse_to_page(&g, pdf_path, mouse.column, mouse.row, Some(stroke_page))?;
            let should_refresh = if let Some((_, _, points)) = g.active_stroke.as_mut() {
                let moved = points.last().is_none_or(|prev| {
                    let dx = pt.0 - prev.0;
                    let dy = pt.1 - prev.1;
                    dx * dx + dy * dy >= MIN_STROKE_STEP_SQ
                });
                if moved {
                    points.push(pt);
                }
                moved
            } else {
                false
            };
            if should_refresh {
                refresh_page_highlights(&mut g, pdf_path, stroke_page);
            }
            None
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let (stroke_path, page, mut points) = g.active_stroke.take()?;
            if stroke_path.as_path() != pdf_path || points.is_empty() {
                return None;
            }
            if let Some((_, pt)) =
                map_mouse_to_page(&g, pdf_path, mouse.column, mouse.row, Some(page))
                && points.last().is_some_and(|prev| {
                    let dx = pt.0 - prev.0;
                    let dy = pt.1 - prev.1;
                    dx * dx + dy * dy >= MIN_STROKE_STEP_SQ
                })
            {
                points.push(pt);
            }
            g.highlights
                .entry((stroke_path.clone(), page))
                .or_default()
                .push(points);
            refresh_page_highlights(&mut g, &stroke_path, page);
            Some(page)
        }
        _ => None,
    }
}

fn handle_eraser_mouse(pdf_path: &Path, mouse: MouseEvent) -> Option<usize> {
    let cache = get_cache();
    let Ok(mut g) = cache.lock() else {
        return None;
    };
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let (page, pt) = map_mouse_to_page(&g, pdf_path, mouse.column, mouse.row, None)?;
            g.last_eraser_pos = Some((pdf_path.to_path_buf(), page, pt));
            erase_strokes_along(&mut g, pdf_path, page, pt, pt).then_some(page)
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            let (page, pt) = map_mouse_to_page(&g, pdf_path, mouse.column, mouse.row, None)?;
            let start_pt = g
                .last_eraser_pos
                .as_ref()
                .filter(|(p, pg, _)| p.as_path() == pdf_path && *pg == page)
                .map_or(pt, |(_, _, prev)| *prev);
            g.last_eraser_pos = Some((pdf_path.to_path_buf(), page, pt));
            erase_strokes_along(&mut g, pdf_path, page, start_pt, pt).then_some(page)
        }
        MouseEventKind::Up(MouseButton::Left) => {
            g.last_eraser_pos = None;
            None
        }
        _ => None,
    }
}

fn erase_strokes_along(
    g: &mut PageCache,
    pdf_path: &Path,
    page: usize,
    e0: (f32, f32),
    e1: (f32, f32),
) -> bool {
    let key = (pdf_path.to_path_buf(), page);
    let Some(strokes) = g.highlights.get_mut(&key) else {
        return false;
    };
    let radius_sq = ERASER_HIT_RADIUS_NORM * ERASER_HIT_RADIUS_NORM;
    let before = strokes.len();
    strokes.retain(|stroke| !stroke_hits_eraser_segment(stroke, e0, e1, radius_sq));
    let changed = strokes.len() != before;
    if strokes.is_empty() {
        g.highlights.remove(&key);
    }
    if changed {
        refresh_page_highlights(g, pdf_path, page);
    }
    changed
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn map_mouse_to_page(
    g: &PageCache,
    pdf_path: &Path,
    col: u16,
    row: u16,
    locked_page: Option<usize>,
) -> Option<(usize, (f32, f32))> {
    let pdf_area = g.last_geometry.pdf_area?;
    if pdf_area.width == 0 || pdf_area.height == 0 {
        return None;
    }
    if locked_page.is_none()
        && (col < pdf_area.x
            || col >= pdf_area.x.saturating_add(pdf_area.width)
            || row < pdf_area.y
            || row >= pdf_area.y.saturating_add(pdf_area.height))
    {
        return None;
    }
    let clamped_col = col.clamp(
        pdf_area.x,
        pdf_area.x.saturating_add(pdf_area.width).saturating_sub(1),
    );
    let clamped_row = row.clamp(
        pdf_area.y,
        pdf_area.y.saturating_add(pdf_area.height).saturating_sub(1),
    );
    let (font_w, font_h) = g.picker.as_ref().map_or((8, 16), Picker::font_size);
    let pixel_w = u32::from(pdf_area.width) * u32::from(font_w);
    let pixel_h = u32::from(pdf_area.height) * u32::from(font_h);
    if pixel_w == 0 || pixel_h == 0 {
        return None;
    }
    let vx = (f64::from(clamped_col - pdf_area.x) + 0.5) * f64::from(font_w);
    let vy = (f64::from(clamped_row - pdf_area.y) + 0.5) * f64::from(font_h);
    let nx = (vx / f64::from(pixel_w)).clamp(0.0, 1.0) as f32;

    if g.last_geometry.page_fit {
        let ny = (vy / f64::from(pixel_h)).clamp(0.0, 1.0) as f32;
        return Some((locked_page.unwrap_or(g.current_page), (nx, ny)));
    }

    let generation = *g.document_generations.get(pdf_path).unwrap_or(&0);
    let key_for = |page: usize| (pdf_path.to_path_buf(), generation, page, DPI, pixel_w);
    let gap = if g.last_geometry.continuous {
        g.page_gap.round().to_i64().unwrap_or(0)
    } else {
        0
    };
    let default_h = g.default_page_h.round().to_i64().unwrap_or(1000).max(1);
    let slots = layout_continuous_pages(
        g.current_page,
        g.current_scroll_px,
        g.last_geometry.total_pages.max(g.current_page).max(1),
        i64::from(pixel_h),
        gap,
        default_h,
        |page| {
            g.pages
                .get(&key_for(page))
                .map(|rendered| i64::from(rendered.pixel_h))
        },
    );

    if let Some(target_page) = locked_page {
        if let Some(slot) = slots.iter().find(|s| s.page == target_page) {
            let ny = ((vy - slot.top as f64) / (slot.height.max(1) as f64)).clamp(0.0, 1.0) as f32;
            return Some((target_page, (nx, ny)));
        }
        return None;
    }

    for slot in &slots {
        let top = slot.top as f64;
        let bottom = (slot.top + slot.height) as f64;
        if vy >= top && vy <= bottom {
            let ny = ((vy - top) / (slot.height.max(1) as f64)).clamp(0.0, 1.0) as f32;
            return Some((slot.page, (nx, ny)));
        }
    }
    None
}

fn refresh_page_highlights(g: &mut PageCache, pdf_path: &Path, page: usize) {
    let strokes = g
        .highlights
        .get(&(pdf_path.to_path_buf(), page))
        .cloned()
        .unwrap_or_default();
    let active = g
        .active_stroke
        .as_ref()
        .filter(|(p, pg, _)| p.as_path() == pdf_path && *pg == page)
        .map(|(_, _, pts)| pts.clone());

    let matching_keys = g
        .pages
        .keys()
        .filter(|(p, _, pg, _, _)| p.as_path() == pdf_path && *pg == page)
        .cloned()
        .collect::<Vec<_>>();

    let use_file = kitty_file_transfer_enabled();
    let dark_mode = g.dark_mode;
    for key in matching_keys {
        let updated_image = if let Some(rendered) = g.pages.get_mut(&key) {
            rendered.image = composite_page_highlights(
                &rendered.base_image,
                &strokes,
                active.as_deref(),
                dark_mode,
            );
            Some(Arc::clone(&rendered.image))
        } else {
            None
        };
        if let Some(image) = updated_image {
            replace_resident_page_tiles(g, &key, &image, use_file);
        }
    }
    g.last_crop_key = None;
    g.last_encoded = None;
}

/// Immediately re-stage any resident (Ready/Uploaded) tiles of `page_key` so
/// live highlight edits and dark-mode toggles swap atomically without flicker.
fn replace_resident_page_tiles(
    g: &mut PageCache,
    page_key: &PageKey,
    image: &RgbaImage,
    use_file: bool,
) {
    let resident_tiles: Vec<u32> = g
        .uploads
        .iter()
        .filter(|((k, _), upload)| {
            k == page_key && !matches!(upload, KittyUpload::Preparing { .. })
        })
        .map(|((_, tile_idx), _)| *tile_idx)
        .collect();
    let has_any = g.uploads.keys().any(|(k, _)| k == page_key);
    if !has_any {
        return;
    }
    drop_uploads(g, |(k, _)| k == page_key);
    let page_h = image.height();
    for tile_idx in resident_tiles {
        let Some((start_y, tile_h)) = tile_geometry(page_h, tile_idx) else {
            continue;
        };
        let id = g.next_kitty_id;
        g.next_kitty_id = g.next_kitty_id.wrapping_add(1).max(1);
        let upload = make_kitty_tile_upload_ready(
            &page_key.0,
            id,
            image,
            start_y,
            tile_h,
            use_file,
            &mut g.temp_files,
        );
        g.uploads.insert((page_key.clone(), tile_idx), upload);
    }
}

fn make_kitty_tile_upload_ready(
    pdf_path: &Path,
    id: u32,
    image: &RgbaImage,
    start_y: u32,
    tile_h: u32,
    use_file: bool,
    temp_files: &mut Vec<(PathBuf, PathBuf)>,
) -> KittyUpload {
    let width = image.width();
    let rgba_bytes = tile_rgba_bytes(width, tile_h);
    let rgb = rgba_slice_to_rgb(image, start_y, tile_h);
    let mut file = None;
    let command = if use_file {
        let path = std::env::temp_dir().join(format!(
            "papr-tty-graphics-protocol-{}-{id}.rgb",
            std::process::id()
        ));
        if std::fs::write(&path, &rgb).is_ok() {
            let command = kitty_upload_file(&path, id, width, tile_h);
            temp_files.push((pdf_path.to_path_buf(), path.clone()));
            file = Some(path);
            command
        } else {
            let _ = std::fs::remove_file(&path);
            kitty_upload_direct(&rgb, id, width, tile_h)
        }
    } else {
        kitty_upload_direct(&rgb, id, width, tile_h)
    };
    KittyUpload::Ready {
        id,
        command,
        file,
        rgba_bytes,
    }
}

const DARK_PAPER_LEVEL: u32 = 26;
const DARK_PAPER_LEVEL_U8: u8 = 26;
const DARK_INK_LEVEL: u32 = 238;
const DARK_LEVEL_SPAN: u32 = DARK_INK_LEVEL - DARK_PAPER_LEVEL;

fn sync_cache_dark_mode(g: &mut PageCache, dark_mode: bool) {
    if g.dark_mode == dark_mode {
        return;
    }
    g.dark_mode = dark_mode;
    let keys = g.pages.keys().cloned().collect::<Vec<_>>();
    let use_file = kitty_file_transfer_enabled();
    for key in keys {
        let (pdf_path, _, page, _, _) = &key;
        let strokes = g
            .highlights
            .get(&(pdf_path.clone(), *page))
            .cloned()
            .unwrap_or_default();
        let active = g
            .active_stroke
            .as_ref()
            .filter(|(p, pg, _)| p == pdf_path && *pg == *page)
            .map(|(_, _, pts)| pts.clone());
        let updated_image = if let Some(rendered) = g.pages.get_mut(&key) {
            rendered.image = composite_page_highlights(
                &rendered.base_image,
                &strokes,
                active.as_deref(),
                dark_mode,
            );
            Some(Arc::clone(&rendered.image))
        } else {
            None
        };
        if let Some(image) = updated_image {
            replace_resident_page_tiles(g, &key, &image, use_file);
        }
    }
    g.last_crop_key = None;
    g.last_encoded = None;
}

/// Transform a single RGBA pixel into dark mode by reflecting lightness while
/// keeping chromatic hue intact (so blue stays blue, red stays red, etc.).
#[inline]
fn dark_mode_pixel([r, g, b, a]: [u8; 4]) -> [u8; 4] {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let sum = i32::from(max) + i32::from(min);
    let mut r1 = u32::try_from(i32::from(r) + 255 - sum).unwrap_or(0);
    let mut g1 = u32::try_from(i32::from(g) + 255 - sum).unwrap_or(0);
    let mut b1 = u32::try_from(i32::from(b) + 255 - sum).unwrap_or(0);

    // Lift perceptually dark saturated colours (e.g. pure blue hyperref links
    // or dark crimson curves) so they keep strong contrast on dark paper while
    // leaving grays, pastel boxes, and bright hues untouched.
    let y_orig = (54 * u32::from(r) + 183 * u32::from(g) + 18 * u32::from(b)) / 255;
    let darkness = 255 - y_orig;
    let y_reflected = (54 * r1 + 183 * g1 + 18 * b1) / 255;
    if darkness > y_reflected {
        let lift = ((darkness - y_reflected) * 102) / 255;
        r1 += ((255 - r1) * lift + 127) / 255;
        g1 += ((255 - g1) * lift + 127) / 255;
        b1 += ((255 - b1) * lift + 127) / 255;
    }

    let map_channel = |v: u32| -> u8 {
        u8::try_from(DARK_PAPER_LEVEL + (v * DARK_LEVEL_SPAN + 127) / 255)
            .unwrap_or(DARK_PAPER_LEVEL_U8)
    };
    [map_channel(r1), map_channel(g1), map_channel(b1), a]
}

fn dark_mode_image(base: &RgbaImage) -> RgbaImage {
    let (width, height) = base.dimensions();
    let mut raw = base.as_raw().clone();
    for pixel in raw.as_chunks_mut::<4>().0 {
        *pixel = dark_mode_pixel(*pixel);
    }
    RgbaImage::from_raw(width, height, raw).unwrap_or_else(|| base.clone())
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn composite_page_highlights(
    base: &Arc<RgbaImage>,
    strokes: &[PdfHighlightStroke],
    active: Option<&[(f32, f32)]>,
    dark_mode: bool,
) -> Arc<RgbaImage> {
    let has_highlights = !strokes.is_empty() || !active.is_none_or(<[_]>::is_empty);
    if !has_highlights && !dark_mode {
        return Arc::clone(base);
    }
    let (width, height) = base.dimensions();
    if width == 0 || height == 0 {
        return Arc::clone(base);
    }
    let mut img = if dark_mode {
        dark_mode_image(base)
    } else {
        (**base).clone()
    };
    if !has_highlights {
        return Arc::new(img);
    }
    let w_f = width as f32;
    let h_f = height as f32;
    let limit_x = (w_f - 1.0).max(0.0);
    let limit_y = (h_f - 1.0).max(0.0);
    let radius_px = (h_f * HIGHLIGHT_RADIUS_NORM).max(4.0);
    let radius_sq = radius_px * radius_px;
    let mut visited = vec![false; (width as usize).saturating_mul(height as usize)];

    for stroke in strokes.iter().map(Vec::as_slice).chain(active) {
        if stroke.is_empty() {
            continue;
        }
        let to_px =
            |(nx, ny): (f32, f32)| (nx.clamp(0.0, 1.0) * limit_x, ny.clamp(0.0, 1.0) * limit_y);
        if stroke.len() == 1 {
            let p = to_px(stroke[0]);
            rasterize_highlight_segment(
                &mut img,
                &mut visited,
                p,
                p,
                radius_px,
                radius_sq,
                dark_mode,
            );
        } else {
            for pair in stroke.windows(2) {
                let a = to_px(pair[0]);
                let b = to_px(pair[1]);
                rasterize_highlight_segment(
                    &mut img,
                    &mut visited,
                    a,
                    b,
                    radius_px,
                    radius_sq,
                    dark_mode,
                );
            }
        }
    }
    Arc::new(img)
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn rasterize_highlight_segment(
    img: &mut RgbaImage,
    visited: &mut [bool],
    a: (f32, f32),
    b: (f32, f32),
    radius_px: f32,
    radius_sq: f32,
    dark_mode: bool,
) {
    let (width, height) = img.dimensions();
    let left = (a.0.min(b.0) - radius_px).floor().max(0.0) as u32;
    let right = ((a.0.max(b.0) + radius_px).ceil().max(0.0) as u32).min(width.saturating_sub(1));
    let top = (a.1.min(b.1) - radius_px).floor().max(0.0) as u32;
    let bottom = ((a.1.max(b.1) + radius_px).ceil().max(0.0) as u32).min(height.saturating_sub(1));
    let width_usize = width as usize;

    for py in top..=bottom {
        let row_offset = (py as usize) * width_usize;
        let py_f = py as f32;
        for px in left..=right {
            let idx = row_offset + (px as usize);
            if visited[idx] {
                continue;
            }
            if point_to_segment_dist_sq((px as f32, py_f), a, b) <= radius_sq {
                visited[idx] = true;
                let pixel = img.get_pixel_mut(px, py);
                if dark_mode {
                    pixel.0[0] = u8::try_from((u16::from(pixel.0[0]) * 183 + 255 * 72) / 255)
                        .unwrap_or(pixel.0[0]);
                    pixel.0[1] = u8::try_from((u16::from(pixel.0[1]) * 183 + 220 * 72) / 255)
                        .unwrap_or(pixel.0[1]);
                    pixel.0[2] = u8::try_from((u16::from(pixel.0[2]) * 183 + 40 * 72) / 255)
                        .unwrap_or(pixel.0[2]);
                } else {
                    pixel.0[1] =
                        u8::try_from((u16::from(pixel.0[1]) * 240) / 255).unwrap_or(pixel.0[1]);
                    pixel.0[2] =
                        u8::try_from((u16::from(pixel.0[2]) * 96) / 255).unwrap_or(pixel.0[2]);
                }
            }
        }
    }
}

fn point_to_segment_dist_sq(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len_sq = dx * dx + dy * dy;
    if len_sq <= f32::EPSILON {
        let px = p.0 - a.0;
        let py = p.1 - a.1;
        return px * px + py * py;
    }
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len_sq).clamp(0.0, 1.0);
    let proj_x = a.0 + t * dx;
    let proj_y = a.1 + t * dy;
    let ex = p.0 - proj_x;
    let ey = p.1 - proj_y;
    ex * ex + ey * ey
}

fn ccw(a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

fn segments_dist_sq(a0: (f32, f32), a1: (f32, f32), b0: (f32, f32), b1: (f32, f32)) -> f32 {
    let d1 = ccw(a0, a1, b0);
    let d2 = ccw(a0, a1, b1);
    let d3 = ccw(b0, b1, a0);
    let d4 = ccw(b0, b1, a1);
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
    {
        return 0.0;
    }
    point_to_segment_dist_sq(a0, b0, b1)
        .min(point_to_segment_dist_sq(a1, b0, b1))
        .min(point_to_segment_dist_sq(b0, a0, a1))
        .min(point_to_segment_dist_sq(b1, a0, a1))
}

fn stroke_hits_eraser_segment(
    stroke: &[(f32, f32)],
    e0: (f32, f32),
    e1: (f32, f32),
    radius_sq: f32,
) -> bool {
    match stroke {
        [] => false,
        [only] => point_to_segment_dist_sq(*only, e0, e1) <= radius_sq,
        points => points
            .windows(2)
            .any(|pair| segments_dist_sq(e0, e1, pair[0], pair[1]) <= radius_sq),
    }
}

// ---------------------------------------------------------------------------
// Cache check helpers
// ---------------------------------------------------------------------------

pub fn is_current_page_cached(app: &App) -> bool {
    let Some(pdf_path) = &app.pdf_viewer_path else {
        return true;
    };
    let page = app.pdf_viewer_page;
    let dpi = DPI;
    if let Some(arc) = CACHE.get()
        && let Ok(g) = arc.lock()
    {
        let generation = *g.document_generations.get(pdf_path).unwrap_or(&0);
        let has_page = |target_page: usize| {
            g.pages.keys().any(|(p, doc_generation, pg, d, _)| {
                p == pdf_path && *doc_generation == generation && *pg == target_page && *d == dpi
            })
        };
        if !has_page(page) {
            return false;
        }
        if g.last_crop_key.as_ref().is_some_and(|k| !k.has_next_page)
            && page < app.pdf_viewer_total_pages
        {
            return has_page(page + 1);
        }
        return true;
    }
    false
}

pub fn is_animating() -> bool {
    if let Some(arc) = CACHE.get()
        && let Ok(g) = arc.lock()
    {
        let target_rel = to_relative_px(
            g.target_page,
            g.target_scroll_px,
            g.current_page,
            &g.pages,
            g.default_page_h,
            g.page_gap,
        );
        return (target_rel - g.current_scroll_px).abs() > 0.5;
    }
    false
}

// ---------------------------------------------------------------------------
// Smooth scroll physics & stitching helpers
// ---------------------------------------------------------------------------

fn get_page_height_helper(
    page: usize,
    pages: &HashMap<PageKey, RenderedPage>,
    default_h: f64,
) -> f64 {
    for (key, val) in pages {
        if key.2 == page {
            return f64::from(val.pixel_h);
        }
    }
    default_h
}

/// Height of a page plus the gap that follows it in the continuous strip.
fn slot_height(
    page: usize,
    pages: &HashMap<PageKey, RenderedPage>,
    default_h: f64,
    gap: f64,
) -> f64 {
    get_page_height_helper(page, pages, default_h) + gap
}

fn normalize_coords(
    page: &mut usize,
    offset: &mut f64,
    total_pages: usize,
    pages: &HashMap<PageKey, RenderedPage>,
    default_h: f64,
    gap: f64,
) {
    loop {
        let h = slot_height(*page, pages, default_h, gap);
        if *offset >= h && *page < total_pages {
            *offset -= h;
            *page += 1;
        } else if *offset < 0.0 && *page > 1 {
            *page -= 1;
            let prev_h = slot_height(*page, pages, default_h, gap);
            *offset += prev_h;
        } else {
            break;
        }
    }
}

fn to_relative_px(
    page: usize,
    offset: f64,
    current_page: usize,
    pages: &HashMap<PageKey, RenderedPage>,
    default_h: f64,
    gap: f64,
) -> f64 {
    match page.cmp(&current_page) {
        std::cmp::Ordering::Equal => offset,
        std::cmp::Ordering::Greater => {
            let mut sum = 0.0;
            for p in current_page..page {
                sum += slot_height(p, pages, default_h, gap);
            }
            sum + offset
        }
        std::cmp::Ordering::Less => {
            let mut sum = 0.0;
            for p in page..current_page {
                sum += slot_height(p, pages, default_h, gap);
            }
            offset - sum
        }
    }
}

/// Move the scroll target by `delta_px` and clamp it to the document: the
/// top of page 1 at the top, and the bottom of the last page at the bottom
/// of the viewport.
fn move_scroll_target(g: &mut PageCache, delta_px: f64, total_pages: usize) {
    if delta_px.abs() > f64::EPSILON {
        g.scrolling_forward = delta_px >= 0.0;
    }
    let default_h = g.default_page_h;
    let gap = g.page_gap;
    let viewport_h = f64::from(g.last_viewport_h);
    let mut page = g.target_page;
    let mut offset = g.target_scroll_px + delta_px;
    normalize_coords(
        &mut page,
        &mut offset,
        total_pages,
        &g.pages,
        default_h,
        gap,
    );

    if total_pages > 0 && page <= total_pages {
        // Content remaining below the viewport top, stopping early once it
        // exceeds a viewport (the common case away from the end).
        let mut remaining = -offset;
        for p in page..=total_pages {
            remaining += get_page_height_helper(p, &g.pages, default_h);
            if p < total_pages {
                remaining += gap;
            }
            if remaining >= viewport_h {
                break;
            }
        }
        if remaining < viewport_h {
            offset -= viewport_h - remaining;
            normalize_coords(
                &mut page,
                &mut offset,
                total_pages,
                &g.pages,
                default_h,
                gap,
            );
        }
    }
    if page <= 1 && offset < 0.0 {
        page = 1;
        offset = 0.0;
    }
    g.target_page = page;
    g.target_scroll_px = offset;
}

pub fn scroll_by_rows(app: &App, delta_rows: i64) {
    let cache_arc = get_cache();
    let Ok(mut g) = cache_arc.lock() else { return };
    let font_h = f64::from(g.picker.as_ref().map_or(16, |p| p.font_size().1));
    let bounded_rows = i32::try_from(delta_rows).unwrap_or(if delta_rows.is_negative() {
        i32::MIN
    } else {
        i32::MAX
    });
    let delta_px = f64::from(bounded_rows) * font_h;
    move_scroll_target(&mut g, delta_px, app.pdf_viewer_total_pages);
}

/// Select a whole PDF page without changing renderer scale. Projects uses
/// this for deterministic pane-local navigation rather than continuous scroll.
pub fn jump_to_page(app: &mut App, page: usize) {
    let page = page.clamp(1, app.pdf_viewer_total_pages.max(1));
    let cache_arc = get_cache();
    if let Ok(mut g) = cache_arc.lock() {
        g.target_page = page;
        g.target_scroll_px = 0.0;
        g.current_page = page;
        g.current_scroll_px = 0.0;
        g.last_update = None;
        g.last_crop_key = None;
    }
    app.pdf_viewer_page = page;
    app.pdf_viewer_scroll_y = 0;
}

pub fn page_up(app: &App) {
    let cache_arc = get_cache();
    if let Ok(mut g) = cache_arc.lock() {
        let scroll_amt = f64::from(g.last_viewport_h) * 0.9;
        move_scroll_target(&mut g, -scroll_amt, app.pdf_viewer_total_pages);
    }
}

pub fn page_down(app: &App) {
    let cache_arc = get_cache();
    if let Ok(mut g) = cache_arc.lock() {
        let scroll_amt = f64::from(g.last_viewport_h) * 0.9;
        move_scroll_target(&mut g, scroll_amt, app.pdf_viewer_total_pages);
    }
}

fn crop_and_stitch(
    curr_img: &RgbaImage,
    next_img: &RgbaImage,
    scroll_y: u32,
    viewport_h: u32,
) -> DynamicImage {
    let w = curr_img.width();
    if w == 0 || viewport_h == 0 {
        return DynamicImage::ImageRgba8(RgbaImage::new(w.max(1), viewport_h.max(1)));
    }
    let curr_h = curr_img.height();
    let curr_visible = curr_h.saturating_sub(scroll_y);
    let next_visible = viewport_h.saturating_sub(curr_visible);

    let mut data = vec![0u8; (w * viewport_h * 4) as usize];
    let bytes_per_row = w as usize * 4;

    if curr_visible > 0 {
        let start = (scroll_y as usize * bytes_per_row).min(curr_img.as_raw().len());
        let end = (start + curr_visible as usize * bytes_per_row).min(curr_img.as_raw().len());
        let slice = &curr_img.as_raw()[start..end];
        let copy_len = slice.len().min(data.len());
        data[0..copy_len].copy_from_slice(&slice[0..copy_len]);
    }

    if next_visible > 0 && next_img.width() == w {
        let end = (next_visible as usize * bytes_per_row).min(next_img.as_raw().len());
        let slice = &next_img.as_raw()[0..end];
        let dest_start = (curr_visible as usize * bytes_per_row).min(data.len());
        let dest_end = (dest_start + slice.len()).min(data.len());
        let copy_len = dest_end.saturating_sub(dest_start);
        if copy_len > 0 {
            data[dest_start..dest_end].copy_from_slice(&slice[0..copy_len]);
        }
    }

    let stitched =
        RgbaImage::from_raw(w, viewport_h, data).unwrap_or_else(|| RgbaImage::new(w, viewport_h));
    DynamicImage::ImageRgba8(stitched)
}

fn crop_single_with_padding(
    curr_img: &RgbaImage,
    scroll_y: u32,
    viewport_h: u32,
    transparent_padding: bool,
) -> DynamicImage {
    let w = curr_img.width();
    if w == 0 || viewport_h == 0 {
        return DynamicImage::ImageRgba8(RgbaImage::new(w.max(1), viewport_h.max(1)));
    }
    let curr_h = curr_img.height();
    let curr_visible = curr_h.saturating_sub(scroll_y);

    let mut data = vec![0u8; (w * viewport_h * 4) as usize];
    let bytes_per_row = w as usize * 4;

    if curr_visible > 0 {
        let start = (scroll_y as usize * bytes_per_row).min(curr_img.as_raw().len());
        let end = (start + curr_visible as usize * bytes_per_row).min(curr_img.as_raw().len());
        let slice = &curr_img.as_raw()[start..end];
        let copy_len = slice.len().min(data.len());
        data[0..copy_len].copy_from_slice(&slice[0..copy_len]);
    }

    if !transparent_padding {
        let curr_len = (curr_visible as usize * bytes_per_row).min(data.len());
        let padding_slice = &mut data[curr_len..];
        padding_slice
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|pixel| {
                pixel[0] = 20;
                pixel[1] = 20;
                pixel[2] = 20;
                pixel[3] = 255;
            });
    }

    let stitched =
        RgbaImage::from_raw(w, viewport_h, data).unwrap_or_else(|| RgbaImage::new(w, viewport_h));
    DynamicImage::ImageRgba8(stitched)
}

#[cfg(test)]
mod kitty_placeholder_tests {
    use super::*;

    #[test]
    fn emits_each_kitty_placeholder_row_from_one_buffer_cell() {
        let area = Rect::new(0, 0, 3, 2);
        let mut buffer = Buffer::empty(area);
        let encoded = EncodedFrame {
            transmit_seq: "upload".to_owned(),
            image_id: 1,
            cols: 3,
            rows: 2,
            id_color: String::new(),
            retire_image_id: None,
        };

        render_kitty_placeholders(area, &mut buffer, &encoded, None);

        for y in 0..2 {
            let row = buffer[(0, y)].symbol();
            assert_eq!(row.matches('\u{10EEEE}').count(), 3);
            assert!(row.contains("\x1b[s"));
            assert!(row.contains("\x1b[u"));
            assert_eq!(buffer[(1, y)].symbol(), " ");
            assert_eq!(buffer[(2, y)].symbol(), " ");
        }
        assert!(buffer[(0, 0)].symbol().starts_with("upload"));
        assert!(!buffer[(0, 1)].symbol().contains("upload"));
    }

    #[test]
    fn retires_the_previous_image_after_the_last_new_placeholder_row() {
        let area = Rect::new(0, 0, 2, 2);
        let mut buffer = Buffer::empty(area);
        let encoded = EncodedFrame {
            transmit_seq: String::new(),
            image_id: 2,
            cols: 2,
            rows: 2,
            id_color: String::new(),
            retire_image_id: Some(1),
        };

        render_kitty_placeholders(area, &mut buffer, &encoded, None);

        assert!(!buffer[(0, 0)].symbol().contains("a=d,d=I,i=1"));
        let final_row = buffer[(0, 1)].symbol();
        let positions = (final_row.rfind('\u{10EEEE}'), final_row.find("a=d,d=I,i=1"));
        assert!(matches!(positions, (Some(placeholder), Some(delete)) if delete > placeholder));
    }

    #[test]
    fn base64_encoder_appends_without_an_intermediate_payload() {
        let mut output = "prefix:".to_owned();
        base64_encode_into(b"Papr PDF", &mut output);
        assert_eq!(output, "prefix:UGFwciBQREY=");
    }

    #[test]
    fn kitty_rows_split_at_an_overlay_and_restore_after_it_closes() {
        let area = Rect::new(0, 0, 6, 2);
        let overlay = Rect::new(0, 0, 3, 2);
        let encoded = EncodedFrame {
            transmit_seq: "upload".to_owned(),
            image_id: 7,
            cols: 6,
            rows: 2,
            id_color: String::new(),
            retire_image_id: None,
        };
        let mut covered = Buffer::empty(area);

        render_kitty_placeholders(area, &mut covered, &encoded, Some(overlay));

        for y in 0..2 {
            for x in 0..3 {
                assert!(!covered[(x, y)].skip);
                assert_eq!(covered[(x, y)].symbol(), " ");
            }
            assert!(!covered[(3, y)].skip);
            assert!(covered[(3, y)].symbol().contains('\u{10EEEE}'));
            assert!(covered[(4, y)].skip);
            assert!(covered[(5, y)].skip);
        }
        assert!(covered[(3, 0)].symbol().starts_with("upload"));

        let right_segment = covered[(3, 0)].symbol().to_owned();
        Clear.render(overlay, &mut covered);
        Paragraph::new("popup").render(overlay, &mut covered);
        assert_eq!(covered[(0, 0)].symbol(), "p");
        assert_eq!(covered[(3, 0)].symbol(), right_segment);

        Clear.render(overlay, &mut covered);
        Paragraph::new("update").render(overlay, &mut covered);
        assert_eq!(covered[(0, 0)].symbol(), "u");
        assert_eq!(covered[(3, 0)].symbol(), right_segment);

        let mut restored = Buffer::empty(area);
        render_kitty_placeholders(area, &mut restored, &encoded, None);
        let updates = covered.diff(&restored);
        assert!(updates.iter().any(|(x, y, _)| (*x, *y) == (0, 0)));
        assert!(updates.iter().any(|(x, y, _)| (*x, *y) == (0, 1)));
    }

    #[test]
    fn kitty_upload_uses_lossless_streaming_compression() {
        let image =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(320, 200, Rgba([245, 245, 245, 255])));
        let upload = kitty_transmit(&image, 42);
        let raw = kitty_transmit_raw(image.as_bytes(), 42, 320, 200);

        assert!(upload.contains("f=32,t=d,s=320,v=200,o=z,"));
        assert!(upload.ends_with("\x1b\\"));
        assert!(upload.len() < raw.len());
    }

    #[test]
    fn crop_single_with_padding_respects_transparent_flag() {
        let src = RgbaImage::from_pixel(2, 1, Rgba([255, 255, 255, 255]));
        let opaque = crop_single_with_padding(&src, 0, 2, false).to_rgba8();
        assert_eq!(*opaque.get_pixel(0, 0), Rgba([255, 255, 255, 255]));
        assert_eq!(*opaque.get_pixel(0, 1), Rgba([20, 20, 20, 255]));

        let transparent = crop_single_with_padding(&src, 0, 2, true).to_rgba8();
        assert_eq!(*transparent.get_pixel(0, 0), Rgba([255, 255, 255, 255]));
        assert_eq!(*transparent.get_pixel(0, 1), Rgba([0, 0, 0, 0]));
    }

    struct ReleaseFixture {
        cache: Arc<Mutex<PageCache>>,
        closed: PathBuf,
        other: PathBuf,
        closed_temp: PathBuf,
        other_temp: PathBuf,
        active_key: PageKey,
        active_cancelled: Arc<AtomicBool>,
    }

    fn release_fixture() -> anyhow::Result<ReleaseFixture> {
        let closed = PathBuf::from("/tmp/papr-closed-document.pdf");
        let other = PathBuf::from("/tmp/papr-other-document.pdf");
        let suffix = format!(
            "{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        );
        let closed_temp = std::env::temp_dir().join(format!("papr-closed-raster-{suffix}.png"));
        let other_temp = std::env::temp_dir().join(format!("papr-other-raster-{suffix}.png"));
        std::fs::write(&closed_temp, [])?;
        std::fs::write(&other_temp, [])?;
        let base_image = Arc::new(RgbaImage::new(1, 1));
        let page = RenderedPage {
            pixel_h: 1,
            image: Arc::clone(&base_image),
            base_image,
        };
        let active_key = (closed.clone(), 0, 2, DPI, 1);
        let active_cancelled = Arc::new(AtomicBool::new(false));
        let cache = get_cache();
        let mut state = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("PDF cache lock poisoned"))?;
        state
            .pages
            .insert((closed.clone(), 0, 1, DPI, 1), page.clone());
        state.pages.insert((other.clone(), 0, 1, DPI, 1), page);
        state.page_counts.insert((closed.clone(), 0), 3);
        state.page_counts.insert((other.clone(), 0), 4);
        state.page_count_in_flight.insert((closed.clone(), 0));
        state.page_count_in_flight.insert((other.clone(), 0));
        state.in_flight.insert(active_key.clone());
        state
            .render_cancellations
            .insert(active_key.clone(), Arc::clone(&active_cancelled));
        state.render_queue.push_back(RenderJob {
            key: (closed.clone(), 0, 3, DPI, 1),
            pdf_path: closed.clone(),
            generation: 0,
            page: 3,
            dpi: DPI,
            pixel_w: 1,
            priority: false,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        state.temp_files.push((closed.clone(), closed_temp.clone()));
        state.temp_files.push((other.clone(), other_temp.clone()));
        state.last_crop_key = Some(CropKey {
            path_fp: path_fingerprint(&closed),
            page: 1,
            dpi: DPI,
            pixel_w: 1,
            crop_y: 0,
            crop_h: 1,
            page_fit: false,
            transparent_padding: false,
            dark_mode: false,
            has_next_page: true,
        });
        state.last_encoded = Some(EncodedFrame {
            transmit_seq: String::new(),
            image_id: 77,
            cols: 1,
            rows: 1,
            id_color: String::new(),
            retire_image_id: None,
        });
        state.resident_kitty_image = Some((path_fingerprint(&closed), 77));
        drop(state);
        Ok(ReleaseFixture {
            cache,
            closed,
            other,
            closed_temp,
            other_temp,
            active_key,
            active_cancelled,
        })
    }

    fn assert_document_released(fixture: &ReleaseFixture) -> anyhow::Result<()> {
        let mut state = fixture
            .cache
            .lock()
            .map_err(|_| anyhow::anyhow!("PDF cache lock poisoned"))?;
        assert!(
            !state
                .pages
                .keys()
                .any(|(path, _, _, _, _)| path == &fixture.closed)
        );
        assert!(
            !state
                .in_flight
                .iter()
                .any(|(path, _, _, _, _)| path == &fixture.closed)
        );
        assert!(
            !state
                .render_queue
                .iter()
                .any(|job| job.pdf_path == fixture.closed)
        );
        assert!(fixture.active_cancelled.load(Ordering::Acquire));
        assert!(
            state
                .pages
                .keys()
                .any(|(path, _, _, _, _)| path == &fixture.other)
        );
        assert!(!state.page_counts.contains_key(&(fixture.closed.clone(), 0)));
        assert!(state.page_counts.contains_key(&(fixture.other.clone(), 0)));
        assert!(
            !state
                .page_count_in_flight
                .contains(&(fixture.closed.clone(), 0))
        );
        assert!(
            state
                .page_count_in_flight
                .contains(&(fixture.other.clone(), 0))
        );
        assert_eq!(state.document_generations.get(&fixture.closed), Some(&1));
        assert!(state.last_crop_key.is_none());
        assert!(state.last_encoded.is_none());
        assert!(state.pending_kitty_deletes.contains(&77));
        assert!(state.resident_kitty_image.is_none());
        assert!(!fixture.closed_temp.exists());
        assert!(fixture.other_temp.exists());
        state
            .pages
            .retain(|(path, _, _, _, _), _| path != &fixture.other);
        state
            .page_counts
            .retain(|(path, _), _| path != &fixture.other);
        state
            .page_count_in_flight
            .retain(|(path, _)| path != &fixture.other);
        state.pending_kitty_deletes.retain(|id| *id != 77);
        state.render_cancellations.remove(&fixture.active_key);
        state.document_generations.remove(&fixture.closed);
        state
            .temp_files
            .retain(|(_, file)| file != &fixture.other_temp);
        let _ = std::fs::remove_file(&fixture.other_temp);
        Ok(())
    }

    fn assert_rebuild_lifecycle(cache: &Arc<Mutex<PageCache>>) -> anyhow::Result<()> {
        let rebuilt = PathBuf::from("/tmp/papr-rebuilt-document.pdf");
        {
            let mut state = cache
                .lock()
                .map_err(|_| anyhow::anyhow!("PDF cache lock poisoned"))?;
            state.resident_kitty_image = Some((path_fingerprint(&rebuilt), 88));
            state.last_crop_key = Some(CropKey {
                path_fp: path_fingerprint(&rebuilt),
                page: 1,
                dpi: DPI,
                pixel_w: 1,
                crop_y: 0,
                crop_h: 1,
                page_fit: true,
                transparent_padding: false,
                dark_mode: false,
                has_next_page: true,
            });
            state.last_encoded = Some(EncodedFrame {
                transmit_seq: "old upload".into(),
                image_id: 88,
                cols: 1,
                rows: 1,
                id_color: String::new(),
                retire_image_id: None,
            });
        }
        invalidate_document(&rebuilt);
        {
            let state = cache
                .lock()
                .map_err(|_| anyhow::anyhow!("PDF cache lock poisoned"))?;
            assert_eq!(
                state.resident_kitty_image,
                Some((path_fingerprint(&rebuilt), 88))
            );
            assert!(!state.pending_kitty_deletes.contains(&88));
            assert!(state.last_encoded.is_none());
        }
        release_document(&rebuilt);
        let mut state = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("PDF cache lock poisoned"))?;
        assert!(state.pending_kitty_deletes.contains(&88));
        state.pending_kitty_deletes.retain(|id| *id != 88);
        Ok(())
    }

    #[test]
    fn releasing_a_document_removes_only_its_cache_and_invalidates_jobs() -> anyhow::Result<()> {
        let fixture = release_fixture()?;
        release_document(&fixture.closed);
        assert_document_released(&fixture)?;
        assert_rebuild_lifecycle(&fixture.cache)
    }

    #[test]
    fn page_placement_clips_partially_visible_pages_to_subcell_pixels() {
        // Page top scrolled 25 px above the viewport; font cell height is 20 px.
        assert_eq!(
            page_placement(-25, 300, 200, 20),
            Some(PagePlacement {
                row: 0,
                y_offset: 0,
                src_y: 25,
                src_h: 200,
            })
        );
        // Following page begins at y = 283 px (row 14, 3 px inside cell 14).
        assert_eq!(
            page_placement(283, 300, 400, 20),
            Some(PagePlacement {
                row: 14,
                y_offset: 3,
                src_y: 0,
                src_h: 117,
            })
        );
        assert_eq!(page_placement(-300, 300, 200, 20), None);
        assert_eq!(page_placement(200, 300, 200, 20), None);
    }

    #[test]
    fn continuous_layout_stacks_pages_with_gap_until_viewport_ends() {
        let slots = layout_continuous_pages(1, 50.0, 3, 250, 10, 120, |page| match page {
            1 => Some(100),
            2 => Some(120),
            _ => None,
        });
        assert_eq!(
            slots,
            vec![
                PageSlot {
                    page: 1,
                    top: -50,
                    height: 100,
                    rendered: true,
                },
                PageSlot {
                    page: 2,
                    top: 60,
                    height: 120,
                    rendered: true,
                },
                PageSlot {
                    page: 3,
                    top: 190,
                    height: 120,
                    rendered: false,
                },
            ]
        );
    }

    #[test]
    fn highlight_and_stroke_eraser_modify_and_restore_page_pixels() -> anyhow::Result<()> {
        use crossterm::event::KeyModifiers;

        let path = PathBuf::from("/tmp/papr-highlight-eraser-test.pdf");
        reset_for_new_document(&path);

        // Prepare a 100x100 white page with a black text pixel in the middle
        let mut raw = RgbaImage::from_pixel(100, 100, Rgba([255, 255, 255, 255]));
        raw.put_pixel(50, 50, Rgba([0, 0, 0, 255]));
        let base_image = Arc::new(raw);
        let cache = get_cache();
        {
            let mut g = cache
                .lock()
                .map_err(|_| anyhow::anyhow!("PDF cache lock poisoned"))?;
            let generation = *g.document_generations.entry(path.clone()).or_default();
            let font_w = g.picker.as_ref().map_or(8, |p| p.font_size().0);
            let font_h = g.picker.as_ref().map_or(16, |p| p.font_size().1);
            let area = Rect::new(0, 0, 20, 10);
            let pixel_w = u32::from(area.width) * u32::from(font_w);
            g.last_geometry = LastViewerGeometry {
                pdf_area: Some(area),
                page_fit: false,
                continuous: false,
                total_pages: 1,
            };
            g.current_page = 1;
            g.current_scroll_px = 0.0;
            g.default_page_h = f64::from(u32::from(area.height) * u32::from(font_h));
            g.pages.insert(
                (path.clone(), generation, 1, DPI, pixel_w),
                RenderedPage {
                    pixel_h: u32::from(area.height) * u32::from(font_h),
                    image: Arc::clone(&base_image),
                    base_image: Arc::clone(&base_image),
                },
            );
        }

        let mut app = App::default();
        app.pdf_viewer_path = Some(path.clone());
        app.pdf_annotation_tool = PdfAnnotationTool::Highlight;

        // Drag across row 5 from col 2 to col 18 (passes through center (50, 50))
        assert_eq!(
            handle_annotation_mouse(
                &app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 2,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                }
            ),
            None
        );
        assert_eq!(
            handle_annotation_mouse(
                &app,
                MouseEvent {
                    kind: MouseEventKind::Drag(MouseButton::Left),
                    column: 10,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                }
            ),
            None
        );
        assert_eq!(
            handle_annotation_mouse(
                &app,
                MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: 18,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                }
            ),
            Some(1)
        );

        let strokes = page_highlights(&path, 1);
        assert_eq!(strokes.len(), 1);
        {
            let g = cache
                .lock()
                .map_err(|_| anyhow::anyhow!("PDF cache lock poisoned"))?;
            let rendered = g
                .pages
                .iter()
                .find(|((p, _, pg, _, _), _)| p == &path && *pg == 1)
                .map(|(_, page)| Arc::clone(&page.image))
                .ok_or_else(|| anyhow::anyhow!("missing cached page"))?;
            // White pixel along the stroke path is now highlighter yellow
            assert_eq!(*rendered.get_pixel(40, 55), Rgba([255, 240, 96, 255]));
            // Black text pixel stays black under multiply blending
            assert_eq!(*rendered.get_pixel(50, 50), Rgba([0, 0, 0, 255]));
        }

        // Switch to stroke eraser and click on the stroke at (10, 5)
        app.pdf_annotation_tool = PdfAnnotationTool::Eraser;
        assert_eq!(
            handle_annotation_mouse(
                &app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 10,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                }
            ),
            Some(1)
        );
        assert!(page_highlights(&path, 1).is_empty());
        {
            let g = cache
                .lock()
                .map_err(|_| anyhow::anyhow!("PDF cache lock poisoned"))?;
            let rendered = g
                .pages
                .iter()
                .find(|((p, _, pg, _, _), _)| p == &path && *pg == 1)
                .map(|(_, page)| Arc::clone(&page.image))
                .ok_or_else(|| anyhow::anyhow!("missing cached page"))?;
            // Pixel is restored to white
            assert_eq!(*rendered.get_pixel(40, 55), Rgba([255, 255, 255, 255]));
        }

        release_document(&path);
        Ok(())
    }

    #[test]
    fn dark_mode_inverts_paper_and_ink_while_preserving_curve_hues() {
        // White paper becomes dark surface; black text becomes light ink.
        let paper = dark_mode_pixel([255, 255, 255, 255]);
        assert_eq!(
            paper,
            [
                DARK_PAPER_LEVEL_U8,
                DARK_PAPER_LEVEL_U8,
                DARK_PAPER_LEVEL_U8,
                255
            ]
        );

        let ink = dark_mode_pixel([0, 0, 0, 255]);
        assert_eq!(ink, [238, 238, 238, 255]);

        // Pure blue and plot-blue curves stay blue (B remains dominant, not yellow).
        let pure_blue = dark_mode_pixel([0, 0, 255, 255]);
        assert!(pure_blue[2] > pure_blue[0] + 100);
        assert_eq!(pure_blue[0], pure_blue[1]);

        let plot_blue = dark_mode_pixel([31, 119, 180, 255]);
        assert!(plot_blue[2] > plot_blue[1]);
        assert!(plot_blue[1] > plot_blue[0]);

        // Red curve stays red (R remains dominant, not cyan).
        let pure_red = dark_mode_pixel([255, 0, 0, 255]);
        assert!(pure_red[0] > pure_red[1] + 100);
        assert_eq!(pure_red[1], pure_red[2]);

        // Green curve stays green (G remains dominant, not magenta).
        let green = dark_mode_pixel([0, 180, 0, 255]);
        assert!(green[1] > green[0] + 100);
        assert_eq!(green[0], green[2]);
    }

    #[test]
    fn toggling_dark_mode_dynamically_updates_and_restores_cached_pages() -> anyhow::Result<()> {
        let path = PathBuf::from("/tmp/papr-dynamic-dark-mode-test.pdf");
        let mut raw = RgbaImage::from_pixel(4, 4, Rgba([255, 255, 255, 255]));
        raw.put_pixel(1, 1, Rgba([0, 0, 0, 255]));
        raw.put_pixel(2, 1, Rgba([31, 119, 180, 255])); // blue curve
        raw.put_pixel(3, 1, Rgba([214, 39, 40, 255])); // red curve
        let base_image = Arc::new(raw);

        let mut cache = PageCache::new(None);
        let key = (path, 0, 1, DPI, 4);
        cache.pages.insert(
            key.clone(),
            RenderedPage {
                pixel_h: 4,
                image: Arc::clone(&base_image),
                base_image: Arc::clone(&base_image),
            },
        );

        sync_cache_dark_mode(&mut cache, true);
        {
            let rendered = cache
                .pages
                .get(&key)
                .ok_or_else(|| anyhow::anyhow!("missing cached page"))?;
            assert_eq!(
                *rendered.image.get_pixel(0, 0),
                Rgba([
                    DARK_PAPER_LEVEL_U8,
                    DARK_PAPER_LEVEL_U8,
                    DARK_PAPER_LEVEL_U8,
                    255
                ])
            );
            assert_eq!(*rendered.image.get_pixel(1, 1), Rgba([238, 238, 238, 255]));
            let blue = rendered.image.get_pixel(2, 1).0;
            assert!(blue[2] > blue[1] && blue[1] > blue[0]);
            let red = rendered.image.get_pixel(3, 1).0;
            assert!(red[0] > red[1] && red[0] > red[2]);
        }

        // Toggling off restores the exact original pixels without re-rasterising.
        sync_cache_dark_mode(&mut cache, false);
        {
            let rendered = cache
                .pages
                .get(&key)
                .ok_or_else(|| anyhow::anyhow!("missing cached page"))?;
            assert_eq!(*rendered.image.get_pixel(0, 0), Rgba([255, 255, 255, 255]));
            assert_eq!(*rendered.image.get_pixel(1, 1), Rgba([0, 0, 0, 255]));
            assert_eq!(*rendered.image.get_pixel(2, 1), Rgba([31, 119, 180, 255]));
            assert_eq!(*rendered.image.get_pixel(3, 1), Rgba([214, 39, 40, 255]));
        }

        Ok(())
    }

    #[test]
    fn continuous_tiling_caps_terminal_vram_and_prefetches_nearest_seam_bands() {
        let path = PathBuf::from("/tmp/papr-retina-budget-test.pdf");
        // Simulate a 16" MacBook "More Space" Retina width (4112 px) with 6
        // rendered 5500-px-tall pages (~90 MiB RGBA per page = ~540 MiB total).
        let pixel_w = 4112u32;
        let page_h = 5500u32;
        let viewport_h = 2200i64;
        let gap = 10i64;

        // Viewport straddles the seam between page 3 (bottom 900 px visible)
        // and page 4 (top 1290 px visible).
        let slots =
            layout_continuous_pages(3, 4600.0, 6, viewport_h, gap, i64::from(page_h), |_| {
                Some(i64::from(page_h))
            });
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].page, 3);
        assert_eq!(slots[1].page, 4);

        let desired = plan_continuous_tiles(
            &TilePlanContext {
                pdf_path: &path,
                generation: 0,
                pixel_w,
                viewport_h,
                gap,
                slots: &slots,
                last_page: 6,
                scrolling_forward: true,
                budget_bytes: MAX_TERMINAL_RGBA_BYTES,
            },
            |_| Some(page_h),
        );

        let total_bytes: usize = desired.iter().map(|t| t.rgba_bytes).sum();
        assert!(
            total_bytes <= MAX_TERMINAL_RGBA_BYTES,
            "planned terminal bytes {total_bytes} exceeded budget {MAX_TERMINAL_RGBA_BYTES}"
        );

        // Every visible tile on page 3 (tile 2: 4096..5500) and page 4 (tile 0: 0..2048) must be included.
        assert!(
            desired
                .iter()
                .any(|t| t.key.0.2 == 3 && t.key.1 == 2 && t.visible)
        );
        assert!(
            desired
                .iter()
                .any(|t| t.key.0.2 == 4 && t.key.1 == 0 && t.visible)
        );
        // Distant pages 1, 2, 5, 6 outside the [-viewport_h, 2*viewport_h) window are not uploaded.
        assert!(!desired.iter().any(|t| matches!(t.key.0.2, 1 | 2 | 5 | 6)));
    }

    #[test]
    fn horizontal_tiles_cover_viewport_seamlessly_and_evict_before_new_uploads() {
        // Verify sub-cell pixel continuity across tile boundaries on a 4500 px page.
        let page_h = 4500u32;
        let page_top = -173i64;
        let viewport_h = 2400i64;
        let font_h = 20u32;

        let mut covered_ranges = Vec::new();
        for tile_idx in 0..tile_count_for_height(page_h) {
            if let Some((start_y, tile_h)) = tile_geometry(page_h, tile_idx) {
                let tile_top = page_top + i64::from(start_y);
                if let Some(p) = page_placement(tile_top, i64::from(tile_h), viewport_h, font_h) {
                    let screen_y0 = p.row * font_h + p.y_offset;
                    let screen_y1 = screen_y0 + p.src_h;
                    covered_ranges.push((screen_y0, screen_y1));
                }
            }
        }
        assert_eq!(covered_ranges.first().map(|r| r.0), Some(0));
        assert_eq!(covered_ranges.last().map(|r| r.1), Some(2400));
        for pair in covered_ranges.windows(2) {
            assert_eq!(
                pair[0].1, pair[1].0,
                "gap or overlap between adjacent tiles"
            );
        }

        // Verify `sync_continuous_uploads` emits `d=I` deletions BEFORE `a=t` uploads
        // while retaining full pages in `g.pages`.
        let path = PathBuf::from("/tmp/papr-evict-order-test.pdf");
        let mut cache = PageCache::new(None);
        let arc = Arc::new(Mutex::new(PageCache::new(None)));
        let img = Arc::new(RgbaImage::from_pixel(4, 10, Rgba([10, 20, 30, 255])));
        for pg in 1..=3 {
            cache.pages.insert(
                (path.clone(), 0, pg, DPI, 4),
                RenderedPage {
                    pixel_h: 10,
                    image: Arc::clone(&img),
                    base_image: Arc::clone(&img),
                },
            );
        }
        // Page 1 was previously uploaded (id=11); Page 3 is Ready to upload (id=22) and now visible.
        cache.uploads.insert(
            ((path.clone(), 0, 1, DPI, 4), 0),
            KittyUpload::Uploaded {
                id: 11,
                file: None,
                rgba_bytes: 160,
            },
        );
        cache.uploads.insert(
            ((path.clone(), 0, 3, DPI, 4), 0),
            KittyUpload::Ready {
                id: 22,
                command: "\x1b_Gq=2,a=t,i=22;DATA\x1b\\".into(),
                file: None,
                rgba_bytes: 160,
            },
        );

        let slots = vec![PageSlot {
            page: 3,
            top: 0,
            height: 10,
            rendered: true,
        }];
        // Use a small viewport so page 1 is outside [-prefetch, viewport + prefetch) -> wait:
        // `plan_continuous_tiles` only inspects visible slots plus `first - 1` (page 2) and `last + 1`,
        // so page 1 is immediately evicted from `uploads` while remaining in `cache.pages`!
        let plan_ctx = TilePlanContext {
            pdf_path: &path,
            generation: 0,
            pixel_w: 4,
            viewport_h: 10,
            gap: 2,
            slots: &slots,
            last_page: 3,
            scrolling_forward: true,
            budget_bytes: MAX_TERMINAL_RGBA_BYTES,
        };
        sync_continuous_uploads(&mut cache, &arc, &plan_ctx);

        assert!(cache.pages.contains_key(&(path.clone(), 0, 1, DPI, 4)));
        assert!(
            !cache
                .uploads
                .contains_key(&((path.clone(), 0, 1, DPI, 4), 0))
        );
        assert!(matches!(
            cache.uploads.get(&((path, 0, 3, DPI, 4), 0)),
            Some(KittyUpload::Uploaded { id: 22, .. })
        ));
        let del_pos = cache.graphics_output.find("a=d,d=I,i=11");
        let add_pos = cache.graphics_output.find("a=t,i=22");
        assert!(matches!((del_pos, add_pos), (Some(d), Some(a)) if d < a));
    }
}
