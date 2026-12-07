use std::cell::{Cell, OnceCell, RefCell, RefMut};
use std::collections::{HashMap, HashSet};
use std::f64::consts::{PI, TAU};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use cairo::{Context, FontSlant, FontWeight, Format, ImageSurface, Path};
use glib::subclass::prelude::ObjectSubclassIsExt;
use gtk::gdk;
use gtk::glib;
use gtk::graphene;
use gtk::gsk;
use gtk::pango;
use gtk::prelude::*;

use crate::gsk_draw;
use crate::model::{
    hex_to_cairo, Note, NoteKind, Page, PaperPattern, PaperSize, Point, Rect, ShapeKind, Stroke,
    StrokeTool, A4_RATIO, INFINITE_GRID, PAGE_WIDTH,
};
use crate::pdf::{self, PdfDoc};
use crate::spatial::{SpatialIndex, StrokeMeta};
use crate::tiles::{self, TileCache, TileKey, TileRequest};

/// How far stylus pressure may widen or narrow a pen stroke, as a fraction of
/// the chosen size. Pressure 0.5 — what a mouse or touch screen reports — keeps
/// the plain width, so pointer drawings look exactly as they did before.
const PRESSURE_RANGE: f64 = 0.45;

/// Longest miter the pressure outline allows at a sharp corner before it
/// switches to a round join.
const MITER_LIMIT: f64 = 2.5;

/// Spacing in world units the spline is sampled at before it is outlined; fine
/// enough that a curve stays smooth, coarse enough to keep the path small.
const OUTLINE_SPACING: f64 = 0.75;

/// Screen-space spacing the in-progress stroke is outlined at, in device pixels
/// per sample: rough enough to keep the pen responsive, and refined to
/// `OUTLINE_SPACING` when the stroke is committed.
const LIVE_OUTLINE_SPACING: f64 = 2.5;

/// How many undo steps are kept. Ink actions are small, but a long session
/// would otherwise grow the stack without limit.
const UNDO_LIMIT: usize = 400;

/// Corner radius of a page card. The GSK helpers in `gsk_draw` use the same
/// value, so the rounded clip the ink and the PDF bitmap are cut with lines up
/// with the paper they sit on.
const PAGE_RADIUS: f32 = 7.0;

/// Tiles that may be rasterised in one frame. A tile of a heavy page costs a
/// few milliseconds, so the sharpening pass after a zoom is spread over frames
/// instead of stalling the frame that ended the zoom.
const TILES_PER_FRAME: usize = 2;

/// Gradient stop offsets of the infinite canvas paper, innermost first.
#[allow(dead_code)]
const GRADIENT_OFFSETS: [f64; 3] = [0.0, 0.65, 1.0];

/// Bitmap scales a PDF page may be rendered at. Snapping to a ladder means a
/// small zoom step reuses the bitmaps already rendered instead of re-rendering.
const PDF_SCALE_STEPS: [f64; 8] = [0.5, 0.7, 1.0, 1.4, 2.0, 2.8, 3.6, 4.0];

/// Pages kept rendered either side of the visible ones, and the hard cap on how
/// many bitmaps stay in memory at once.
const PDF_MARGIN_PAGES: usize = 2;
const PDF_CACHE_PAGES: usize = 8;
/// Pages that may be queued for the render thread at the same time.
const PDF_MAX_PENDING: usize = 6;

/// The range of pages whose bitmaps stay in memory: the visible ones plus a
/// margin either side, narrowed down until it fits under the cache cap.
fn pdf_keep_window(first: usize, last: usize, page_count: usize) -> (usize, usize) {
    let highest = page_count.saturating_sub(1);
    let mut radius = PDF_MARGIN_PAGES;
    loop {
        let lo = first.saturating_sub(radius);
        let hi = (last + radius).min(highest);
        if (hi - lo + 1) <= PDF_CACHE_PAGES || radius == 0 {
            return (lo, hi.max(lo));
        }
        radius -= 1;
    }
}

/// The bitmap scale to render a PDF page at for a given zoom, rounded up the
/// ladder so text stays sharp after a zoom step without re-rendering often.
fn pdf_scale_for(zoom: f64) -> f64 {
    let wanted = zoom.clamp(
        PDF_SCALE_STEPS[0],
        PDF_SCALE_STEPS[PDF_SCALE_STEPS.len() - 1],
    );
    PDF_SCALE_STEPS
        .iter()
        .copied()
        .find(|step| *step >= wanted - 1e-9)
        .unwrap_or(*PDF_SCALE_STEPS.last().unwrap())
}

/// Whether a page still has to be rendered for `target`: it has no bitmap yet,
/// or only one from an older zoom step. A bitmap of the wrong scale keeps being
/// drawn, stretched, until its replacement arrives.
fn pdf_needs_render(pages: &HashMap<usize, CachedPdf>, index: usize, target: f64) -> bool {
    pages
        .get(&index)
        .map(|cached| (cached.scale - target).abs() > 1e-9)
        .unwrap_or(true)
}

/// Half-width of a pen stroke at one sample. `base` is the nominal width.
fn pressure_half_width(base: f64, p: f64) -> f64 {
    let t = ((p - 0.5) * 2.0).clamp(-1.0, 1.0);
    (base.max(0.4) * 0.5 * (1.0 + PRESSURE_RANGE * t)).max(0.2)
}

/// Whether the stroke has to be drawn as a pressure-widened outline. Shapes are
/// geometric, and a stroke whose samples all carry one pressure (mouse, touch)
/// is drawn as a plain round-capped line.
fn pressure_varies(stroke: &Stroke) -> bool {
    if stroke.shape.is_some() || stroke.tool != StrokeTool::Pen {
        return false;
    }
    let Some(first) = stroke.points.first() else {
        return false;
    };
    stroke.points.iter().any(|p| (p.p - first.p).abs() > 0.02)
}

/// Largest half-width the stroke can paint with, used for bounds and damage.
fn stroke_max_half_width(stroke: &Stroke) -> f64 {
    if pressure_varies(stroke) {
        stroke.width.max(0.4) * 0.5 * (1.0 + PRESSURE_RANGE)
    } else {
        stroke.width.max(0.4) * 0.5
    }
}

pub(crate) fn input_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("SUMI_DEBUG_INPUT").is_some())
}

/// Whether `SUMI_DEBUG_PERF=1` asked for frame and operation timings.
fn perf_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("SUMI_DEBUG_PERF").is_some())
}

/// Start timing one operation, or `None` when `SUMI_DEBUG_PERF` is unset. One
/// cached boolean, so the instrumentation costs a branch when it is off.
fn perf_start() -> Option<std::time::Instant> {
    perf_debug_enabled().then(std::time::Instant::now)
}

/// Report one measured operation on stderr when `SUMI_DEBUG_PERF=1` is set.
fn perf_log(label: &str, started: Option<std::time::Instant>, detail: impl FnOnce() -> String) {
    let Some(started) = started else {
        return;
    };
    eprintln!(
        "[sumi perf] {label}: {:.3}ms {}",
        started.elapsed().as_secs_f64() * 1000.0,
        detail()
    );
}

pub(crate) fn device_looks_like_stylus(device: &gdk::Device) -> bool {
    if device.source() == gdk::InputSource::Pen {
        return true;
    }
    // Some AES / Bluetooth pens are exposed as a generic mouse or keyboard.
    let name = device.name().to_lowercase();
    name.contains("pen") || name.contains("stylus") || name.contains("eraser")
}

pub(crate) fn input_debug_log(message: &str) {
    eprintln!("{message}");
    use std::io::Write;
    let Some(dir) = dirs::data_dir().map(|dir| dir.join("sumi")) else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("input-debug.log"))
    {
        let _ = writeln!(file, "{message}");
    }
}

pub(crate) fn log_input_event(event: &gdk::Event) {
    if !input_debug_enabled() {
        return;
    }
    let device = event.device();
    let source = device.as_ref().map(|d| d.source());
    let name = device.as_ref().map(|d| d.name().to_string());
    let tool = event.device_tool();
    let button = event.downcast_ref::<gdk::ButtonEvent>().map(|e| e.button());
    input_debug_log(&format!(
        "[sumi:input] type={:?} source={:?} device={:?} tool={:?} button={:?} mods={:?} pos={:?} pressure={:?} tilt={:?}",
        event.event_type(),
        source,
        name,
        tool.as_ref()
            .map(|t| (t.tool_type(), t.axes(), t.serial(), t.hardware_id())),
        button,
        event.modifier_state(),
        event.position(),
        event.axis(gdk::AxisUse::Pressure),
        (
            event.axis(gdk::AxisUse::Xtilt),
            event.axis(gdk::AxisUse::Ytilt),
        ),
    ));
}

static NEXT_STROKE_ID: AtomicU64 = AtomicU64::new(1);

fn next_stroke_id() -> u64 {
    NEXT_STROKE_ID.fetch_add(1, Ordering::Relaxed)
}

pub use crate::model::Tool;

#[derive(Clone, Debug)]
pub struct ViewInfo {
    pub zoom: f64,
    pub page: usize,
    pub page_count: usize,
    pub kind: Option<NoteKind>,
    pub can_undo: bool,
    pub can_redo: bool,
}

#[derive(Clone, Copy, Debug)]
struct Camera {
    tx: f64,
    ty: f64,
    zoom: f64,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            tx: 0.0,
            ty: 0.0,
            zoom: 1.0,
        }
    }
}

impl Camera {
    /// Whether the view has arrived: the difference to `other` is below what
    /// one device pixel can show, so snapping cannot be seen.
    fn is_settled_on(&self, other: &Camera) -> bool {
        (self.tx - other.tx).abs() < 0.2
            && (self.ty - other.ty).abs() < 0.2
            && (self.zoom - other.zoom).abs() < 0.0005
    }
}

/// The camera a zoom lands on: `zoom` about the screen point `(sx, sy)`, so the
/// world under the pointer stays put.
fn zoomed_camera(camera: Camera, zoom: f64, sx: f64, sy: f64) -> Camera {
    let zoom = zoom.clamp(0.15, 4.0);
    let wx = (sx - camera.tx) / camera.zoom.max(1e-6);
    let wy = (sy - camera.ty) / camera.zoom.max(1e-6);
    Camera {
        tx: sx - wx * zoom,
        ty: sy - wy * zoom,
        zoom,
    }
}

/// Where the camera is heading and what is driving it there: a VSync tick
/// callback easing toward `target`, the pan velocity left over from a drag, and
/// the one-shot debounce that re-renders the cache at full quality once a zoom
/// stops.
struct CameraAnim {
    target: Camera,
    /// Pan inertia in screen px per second.
    velocity: (f64, f64),
    tick_id: Option<gtk::TickCallbackId>,
    zoom_debounce: Option<glib::SourceId>,
    /// A zoom gesture or its interpolation is in flight: the cached frame is
    /// scaled instead of rebuilt.
    is_zooming: bool,
    /// Frame clock time of the last tick, to derive `dt`.
    last_tick: Option<i64>,
}

impl Default for CameraAnim {
    fn default() -> Self {
        Self {
            target: Camera::default(),
            velocity: (0.0, 0.0),
            tick_id: None,
            zoom_debounce: None,
            is_zooming: false,
            last_tick: None,
        }
    }
}

enum Interaction {
    None,
    Stroke {
        page: usize,
        stroke: Stroke,
    },
    Erase {
        page: usize,
        hit: Vec<usize>,
    },
    Pan {
        start: (f64, f64),
        camera: Camera,
    },
    Pinch {
        start_center: (f64, f64),
        start_zoom: f64,
        start_camera: Camera,
    },
    Select {
        page: usize,
        current: (f64, f64),
        additive: bool,
        /// The freehand path of the lasso: the area it encloses is what gets
        /// selected.
        path: Vec<(f64, f64)>,
    },
    Shape {
        page: usize,
        start: (f64, f64),
        current: (f64, f64),
    },
    MoveSelection {
        page: usize,
        start: (f64, f64),
        delta: (f64, f64),
        moved: bool,
        ids: Vec<u64>,
        originals: Vec<(usize, Stroke)>,
    },
}

/// A built cairo path for one stroke. Its world-space bounds live in the
/// spatial index ([`StrokeMeta::bounds`]), so the path cache never has to keep
/// a second copy in step.
struct CachedPath {
    path: Path,
}

/// One page's stroke positions by id, plus the widest half-width on the page.
///
/// The grid returns stroke ids; this map turns them back into positions in
/// `page.strokes` so a culled repaint still paints in exact z-order. The
/// widest half-width lets a cursor query widen its cells by just enough that a
/// wide highlighter whose centre is outside the eraser disc is still found.
#[derive(Default)]
struct PageOrder {
    positions: HashMap<u64, usize>,
    max_half_width: f64,
}

impl PageOrder {
    fn from_page(page: &Page) -> Self {
        let mut order = Self {
            positions: HashMap::with_capacity(page.strokes.len()),
            max_half_width: 0.0,
        };
        for (position, stroke) in page.strokes.iter().enumerate() {
            order.positions.insert(stroke.id, position);
            order.max_half_width = order.max_half_width.max(stroke_max_half_width(stroke));
        }
        order
    }
}

/// Buffers every spatial query reuses, so hit testing a frame or an eraser
/// motion does not allocate.
#[derive(Default)]
struct SpatialScratch {
    seen: HashSet<u64>,
    ids: Vec<u64>,
}

/// One spatial query against one page. `seen`/`ids` come from the state's
/// scratch buffer, and `page_order` resolves candidates back to stroke
/// positions. Bundled so the pointer handlers can build one while other fields
/// of `State` are borrowed.
struct PageQuery<'a> {
    index: &'a SpatialIndex,
    order: Option<&'a PageOrder>,
    scratch: RefMut<'a, SpatialScratch>,
    page: usize,
}

impl PageQuery<'_> {
    /// Candidate positions whose cached bounds cross `rect`, in drawing order.
    /// The grid answers at cell granularity, so one more bounds test trims the
    /// strokes that merely share a cell with the viewport.
    fn in_rect(&mut self, rect: Rect) -> Vec<usize> {
        let scratch = &mut *self.scratch;
        self.index
            .query_page_rect(self.page, rect, &mut scratch.seen, &mut scratch.ids);
        let Some(order) = self.order else {
            return Vec::new();
        };
        let mut positions = Vec::with_capacity(scratch.ids.len());
        for id in scratch.ids.iter() {
            let Some(position) = order.positions.get(id).copied() else {
                continue;
            };
            let visible = match self.index.get_meta(*id).and_then(|meta| meta.bounds) {
                Some(bounds) => bounds.intersects(rect.x, rect.y, rect.w, rect.h),
                None => false,
            };
            if visible {
                positions.push(position);
            }
        }
        positions.sort_unstable();
        positions
    }

    /// Candidate positions within `radius` of a point, in ascending z-order.
    fn near_point(&mut self, x: f64, y: f64, radius: f64) -> Vec<usize> {
        let scratch = &mut *self.scratch;
        self.index
            .query_page_point(self.page, x, y, radius, &mut scratch.seen, &mut scratch.ids);
        let Some(order) = self.order else {
            return Vec::new();
        };
        let mut positions: Vec<usize> = scratch
            .ids
            .iter()
            .filter_map(|id| order.positions.get(id).copied())
            .collect();
        positions.sort_unstable();
        positions.dedup();
        positions
    }

    /// Widest half-width on the page, so a point query can reach strokes whose
    /// centre lies outside the cursor radius.
    fn max_half_width(&self) -> f64 {
        self.order.map(|order| order.max_half_width).unwrap_or(0.0)
    }

    /// Strokes under the eraser, tested against their cached bounds first.
    fn erase_hits(
        &mut self,
        strokes: &[Stroke],
        at: (f64, f64),
        radius: f64,
        marker_only: bool,
    ) -> Vec<usize> {
        let mut hits = Vec::new();
        for position in self.near_point(at.0, at.1, radius + self.max_half_width()) {
            let Some(stroke) = strokes.get(position) else {
                continue;
            };
            if marker_only && stroke.tool != StrokeTool::Highlighter {
                continue;
            }
            let bounds = self.index.get_meta(stroke.id).and_then(|meta| meta.bounds);
            if stroke_hit_with_bounds(stroke, bounds, at.0, at.1, radius + stroke.width * 0.5) {
                hits.push(position);
            }
        }
        hits
    }

    /// Topmost stroke under the cursor.
    fn stroke_at(&mut self, strokes: &[Stroke], x: f64, y: f64, threshold: f64) -> Option<usize> {
        for position in self
            .near_point(x, y, threshold + self.max_half_width())
            .into_iter()
            .rev()
        {
            let Some(stroke) = strokes.get(position) else {
                continue;
            };
            let bounds = self.index.get_meta(stroke.id).and_then(|meta| meta.bounds);
            if stroke_hit_with_bounds(stroke, bounds, x, y, threshold + stroke.width * 0.5) {
                return Some(position);
            }
        }
        None
    }
}

#[derive(Clone)]
enum Action {
    AddStroke {
        page: usize,
        index: usize,
        stroke: Stroke,
    },
    Erase {
        page: usize,
        items: Vec<(usize, Stroke)>,
    },
    AddPage {
        index: usize,
    },
    /// A page put in at `index`, kept so undo can lift it out again.
    PageInsert {
        index: usize,
        page: Page,
        size: [f64; 2],
    },
    /// A page taken out of `index`, kept so undo can put it back.
    PageRemove {
        index: usize,
        page: Page,
        size: [f64; 2],
    },
    PageMove {
        from: usize,
        to: usize,
    },
    /// The paper of one page changed; both sides are kept for undo.
    PagePaper {
        index: usize,
        pattern: PaperPattern,
        size: [f64; 2],
        previous: (PaperPattern, [f64; 2]),
    },
    AddStrokes {
        page: usize,
        items: Vec<(usize, Stroke)>,
    },
    MoveStrokes {
        page: usize,
        ids: Vec<u64>,
        dx: f64,
        dy: f64,
    },
    RecolorStrokes {
        page: usize,
        color: String,
        previous: Vec<(u64, String)>,
    },
}

struct CachedPdf {
    #[allow(dead_code)]
    surface: ImageSurface,
    /// The same bitmap uploaded once as a GPU texture, which is what
    /// `WidgetImpl::snapshot` draws. `None` only when the upload failed.
    texture: Option<gdk::MemoryTexture>,
    /// Bitmap scale (see `PDF_SCALE_STEPS`) the surface was rendered at. A page
    /// rendered for an older zoom step keeps being drawn, stretched, until the
    /// bitmap for the current step arrives.
    scale: f64,
}

impl CachedPdf {
    /// Wrap a freshly rendered page bitmap, uploading it for the GSK path.
    fn new(surface: ImageSurface, scale: f64) -> Self {
        let texture = tiles::copy_surface_to_texture(&surface);
        Self {
            surface,
            texture,
            scale,
        }
    }
}

thread_local! {
    /// Main-thread handlers that repaint a canvas when a PDF page lands. The
    /// render thread only ever carries the numeric token, so nothing in here
    /// has to be `Send`; the handler holds the weak widget and state handles.
    static PDF_WAKE_HANDLERS: RefCell<HashMap<u64, Rc<dyn Fn()>>> = RefCell::new(HashMap::new());
}

/// Token of the next registered PDF wake handler.
static NEXT_PDF_WAKE_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Which pages a save has to write. `All` covers changes that are not about one
/// page's ink — a fresh note, a page added or removed — where the save cannot
/// tell which rows are stale.
#[derive(Default)]
enum Changed {
    #[default]
    All,
    Pages(HashSet<usize>),
}

struct State {
    note: Option<Note>,
    pdf: Option<PdfDoc>,
    layout: Vec<Rect>,
    camera: Camera,
    width: i32,
    height: i32,
    needs_fit: bool,

    tool: Tool,
    color: String,
    pen_size: f64,
    highlighter_size: f64,
    eraser_size: f64,
    shape_kind: ShapeKind,
    /// Whether the shape tool fills what it draws.
    shape_filled: bool,
    /// Whether the eraser only takes highlighter strokes.
    eraser_marker_only: bool,
    /// Shift held: shapes snap to squares, circles and 45 degree lines.
    shift_down: bool,

    interaction: Interaction,
    cursor: Option<(f64, f64)>,
    space_down: bool,
    pinching: bool,
    touch_suppressed: bool,
    /// One finger on the touchscreen pans instead of drawing.
    touch_pan: bool,

    /// Temporary tool selected by a stylus barrel button or the eraser tip.
    stylus_tool: Option<Tool>,
    /// Barrel buttons currently held, in press order (GDK button numbers).
    stylus_buttons: Vec<u32>,

    undo: Vec<Action>,
    redo: Vec<Action>,

    selection: Vec<u64>,
    selection_page: Option<usize>,
    clipboard: Vec<Stroke>,

    cache: Option<ImageSurface>,
    /// Second frame buffer, swapped with `cache` so a panned frame reuses the
    /// surface that was on screen instead of allocating a new one.
    #[allow(dead_code)]
    cache_spare: Option<ImageSurface>,
    cache_dirty: bool,
    /// Camera the current cache was rendered with, so a pure pan can blit the
    /// old cache shifted instead of re-rendering the whole scene.
    #[allow(dead_code)]
    cache_camera: Camera,
    /// Camera interpolation, zoom debounce and pan inertia.
    anim: CameraAnim,
    /// Scratch points for the in-progress stroke, so drawing it does not
    /// allocate a copy of the stroke on every motion event.
    live_points: RefCell<Vec<Point>>,
    /// Cached paper gradient for the infinite canvas, keyed by viewport size
    /// and theme.
    #[allow(dead_code)]
    background: Option<(bool, ImageSurface)>,
    /// Cached grid tile for the infinite canvas, keyed by theme and tile size,
    /// so a frame only builds one when the zoom step or the theme changes.
    #[allow(dead_code)]
    grid_tile: Option<GridTile>,
    /// World-space region the cache must redraw, if only part of it changed.
    /// Lets committing a stroke repaint just that stroke instead of the whole
    /// visible scene.
    damage: Option<Rect>,
    /// Pages whose ink changed since the last successful save.
    changed: Changed,
    path_cache: HashMap<u64, CachedPath>,
    /// Per-stroke metadata and a per-page spatial grid, updated incrementally
    /// as strokes are drawn, erased and moved. Answers "which strokes can this
    /// viewport / this eraser reach" without walking the page's 9,361 strokes.
    spatial: SpatialIndex,
    /// Stroke id -> position in each page's `strokes` vector, so the grid's
    /// candidates are drawn back in exact z-order.
    page_order: Vec<PageOrder>,
    /// World-space tiles of already rasterised, uploaded ink. `snapshot` draws
    /// these as GPU textures, so a pan or a zoom is a transform over bitmaps
    /// instead of a Cairo repaint of the whole viewport.
    tile_cache: TileCache,
    /// Cairo paths the tile rasteriser reuses between tiles and frames, keyed
    /// by stroke id like `path_cache`. The values are plain `cairo::Path`s
    /// because that is what `tiles::rasterize_stroke_tile` takes.
    tile_paths: HashMap<u64, Path>,
    /// Tiles a rasterisation found no ink for, so they are not attempted again
    /// on every frame until the page changes.
    empty_tiles: HashSet<TileKey>,
    /// Buffers reused by every spatial query.
    spatial_scratch: RefCell<SpatialScratch>,
    _scratch_surface: ImageSurface,
    scratch_ctx: Context,

    pdf_pages: HashMap<usize, CachedPdf>,
    pdf_scale: f64,
    /// Pages handed to the render thread, with the zoom epoch they belong to.
    pdf_pending: HashSet<(u64, usize)>,
    /// Bumped whenever the rendered bitmaps are thrown away, so late results
    /// for the previous zoom are ignored.
    pdf_generation: u64,
    /// Keeps the render thread's wake callback registered while this canvas
    /// lives; the notifier list only holds it weakly.
    pdf_wake: Option<Arc<dyn Fn() + Send + Sync>>,

    on_changed: Option<Rc<dyn Fn()>>,
    on_view: Option<Rc<dyn Fn(ViewInfo)>>,
}

impl State {
    fn new() -> Self {
        let scratch_surface = ImageSurface::create(Format::ARgb32, 4, 4).expect("scratch surface");
        let scratch_ctx = Context::new(&scratch_surface).expect("scratch context");
        Self {
            note: None,
            pdf: None,
            layout: Vec::new(),
            camera: Camera::default(),
            width: 0,
            height: 0,
            needs_fit: true,
            tool: Tool::Pen,
            color: "#23262b".into(),
            pen_size: 3.2,
            highlighter_size: 20.0,
            eraser_size: 26.0,
            shape_kind: ShapeKind::Line,
            shape_filled: false,
            eraser_marker_only: false,
            shift_down: false,
            interaction: Interaction::None,
            cursor: None,
            space_down: false,
            pinching: false,
            touch_suppressed: false,
            touch_pan: false,
            stylus_tool: None,
            stylus_buttons: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            selection: Vec::new(),
            selection_page: None,
            clipboard: Vec::new(),
            cache: None,
            cache_spare: None,
            cache_dirty: true,
            cache_camera: Camera::default(),
            anim: CameraAnim::default(),
            live_points: RefCell::new(Vec::new()),
            background: None,
            grid_tile: None,
            damage: None,
            changed: Changed::All,
            path_cache: HashMap::new(),
            spatial: SpatialIndex::new(),
            page_order: Vec::new(),
            tile_cache: TileCache::new(tiles::DEFAULT_MAX_TILES),
            tile_paths: HashMap::new(),
            empty_tiles: HashSet::new(),
            spatial_scratch: RefCell::new(SpatialScratch::default()),
            _scratch_surface: scratch_surface,
            scratch_ctx,
            pdf_pages: HashMap::new(),
            pdf_scale: 0.0,
            pdf_pending: HashSet::new(),
            pdf_generation: 0,
            pdf_wake: None,
            on_changed: None,
            on_view: None,
        }
    }

    fn active_tool(&self) -> Tool {
        self.stylus_tool.unwrap_or(self.tool)
    }

    #[allow(dead_code)]
    fn active_size(&self) -> f64 {
        match self.active_tool() {
            Tool::Pen => self.pen_size,
            Tool::Highlighter => self.highlighter_size,
            Tool::Eraser => self.eraser_size,
            Tool::Shape => self.pen_size,
            Tool::Select | Tool::Hand => self.pen_size,
        }
    }

    fn screen_to_world(&self, x: f64, y: f64) -> (f64, f64) {
        (
            (x - self.camera.tx) / self.camera.zoom,
            (y - self.camera.ty) / self.camera.zoom,
        )
    }

    fn view_info(&self) -> ViewInfo {
        let page_count = self.note.as_ref().map(|n| n.pages.len()).unwrap_or(0);
        let kind = self.note.as_ref().map(|n| n.kind);
        ViewInfo {
            zoom: self.camera.zoom,
            page: self.current_page(),
            page_count,
            kind,
            can_undo: !self.undo.is_empty(),
            can_redo: !self.redo.is_empty(),
        }
    }

    fn current_page(&self) -> usize {
        let Some(note) = &self.note else {
            return 0;
        };
        if note.kind == NoteKind::Infinite || self.layout.is_empty() {
            return 0;
        }
        let cy = (self.height as f64 / 2.0 - self.camera.ty) / self.camera.zoom;
        if let Some(i) = self
            .layout
            .iter()
            .position(|r| cy >= r.y && cy <= r.y + r.h)
        {
            return i;
        }
        self.layout
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                let da = (a.center().1 - cy).abs();
                let db = (b.center().1 - cy).abs();
                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(i, _)| i)
            .unwrap_or(0)
    }

    /// Camera that frames the whole note, leaving `camera` as it was when the
    /// canvas is too small to fit anything.
    fn fit_camera(&mut self) {
        self.compute_fit_camera();
        // Nothing is animating toward the old view any more.
        self.anim.target = self.camera;
    }

    fn compute_fit_camera(&mut self) {
        let w = self.width as f64;
        let h = self.height as f64;
        if w < 2.0 || h < 2.0 {
            return;
        }
        let Some(note) = &self.note else {
            self.camera = Camera::default();
            return;
        };
        if note.kind == NoteKind::Infinite {
            self.camera = Camera {
                tx: w * 0.5,
                ty: h * 0.5,
                zoom: 1.0,
            };
            return;
        }
        let Some(rect) = self.layout.first().copied() else {
            return;
        };
        let pad = 44.0;
        let zoom = ((w - pad * 2.0) / rect.w)
            .min((h - pad * 2.0) / rect.h)
            .clamp(0.12, 1.35);
        let tx = (w - rect.w * zoom) * 0.5 - rect.x * zoom;
        let ty = if self.layout.len() == 1 {
            (h - rect.h * zoom) * 0.5
        } else {
            pad
        } - rect.y * zoom;
        self.camera = Camera { tx, ty, zoom };
    }

    /// Camera that brings page `index` into view at the current zoom.
    fn page_camera(&self, index: usize) -> Option<Camera> {
        let rect = self.layout.get(index).copied()?;
        let w = self.width as f64;
        let h = self.height as f64;
        let zoom = self.camera.zoom;
        Some(Camera {
            tx: (w - rect.w * zoom) * 0.5 - rect.x * zoom,
            ty: (h - rect.h * zoom) * 0.5 - rect.y * zoom,
            zoom,
        })
    }

    fn go_to_page(&mut self, index: usize) {
        let Some(camera) = self.page_camera(index) else {
            return;
        };
        self.camera = camera;
        self.anim.target = camera;
        self.cache_dirty = true;
    }

    fn invalidate_ink(&mut self) {
        self.path_cache.clear();
        self.damage = None;
        self.cache_dirty = true;
    }

    /// Drop the cached tiles of `page` that overlap `rect`, so the ink of the
    /// stroke that just changed is rasterised again and nothing else is.
    fn invalidate_tiles(&mut self, page: usize, rect: Rect) {
        self.tile_cache.invalidate_rect(page, rect);
        // A tile that was empty may hold ink now.
        self.empty_tiles.clear();
    }

    /// Drop the tile of `page` that covers a stroke's bounds, padded for its
    /// width and antialiasing.
    fn invalidate_stroke_tiles(&mut self, page: usize, stroke: &Stroke) {
        let Some(bounds) = stroke_bounds(stroke) else {
            return;
        };
        let pad = stroke.width + 2.0;
        self.invalidate_tiles(
            page,
            Rect {
                x: bounds.x - pad,
                y: bounds.y - pad,
                w: bounds.w + pad * 2.0,
                h: bounds.h + pad * 2.0,
            },
        );
    }

    /// Drop the tiles of one page from their cached bounds, for a stroke that
    /// is about to be removed from it.
    fn invalidate_id_tiles(&mut self, page: usize, id: u64) {
        if let Some(meta) = self.spatial.get_meta(id) {
            if let Some(bounds) = meta.bounds {
                self.invalidate_tiles(page, bounds);
            }
        }
    }

    /// Forget every tile: page geometry moved under the ink, or the theme
    /// changed the paper colour the tiles were painted with.
    fn clear_tiles(&mut self) {
        self.tile_cache.clear();
        self.tile_paths.clear();
        self.empty_tiles.clear();
    }

    /// Rebuild the spatial index and the per-page stroke order from the note.
    /// Only a load or a page operation needs this; every stroke edit updates
    /// the index in place.
    fn rebuild_spatial(&mut self) {
        let pages = self
            .note
            .as_ref()
            .map(|note| note.pages.as_slice())
            .unwrap_or(&[]);
        self.spatial.rebuild_all(pages);
        self.page_order.clear();
        self.page_order
            .extend(pages.iter().map(PageOrder::from_page));
        // Page inserts, removals and moves shift whole sheets, so every tile
        // describes ink that has moved.
        self.clear_tiles();
    }

    /// Make sure the index still describes the note. The cost is one sum over
    /// the pages, so the draw paths can call it on every frame; a mismatch
    /// means the note was replaced or resized behind the index's back.
    fn sync_spatial(&mut self) {
        let (strokes, pages) = match &self.note {
            Some(note) => (
                note.pages
                    .iter()
                    .map(|page| page.strokes.len())
                    .sum::<usize>(),
                note.pages.len(),
            ),
            None => (0, 0),
        };
        if strokes != self.spatial.len() || pages != self.page_order.len() {
            self.rebuild_spatial();
        }
    }

    /// Register a stroke that was just inserted at `at` on `page`.
    fn note_stroke_inserted(&mut self, page: usize, at: usize, stroke: &Stroke) {
        self.spatial.add_stroke(page, stroke);
        if self.page_order.len() <= page {
            self.page_order.resize_with(page + 1, PageOrder::default);
        }
        let order = &mut self.page_order[page];
        let at = at.min(order.positions.len());
        for position in order.positions.values_mut() {
            if *position >= at {
                *position += 1;
            }
        }
        order.positions.insert(stroke.id, at);
        order.max_half_width = order.max_half_width.max(stroke_max_half_width(stroke));
        // Only the one to four tiles the new ink overlaps are dropped; the rest
        // of the page stays cached.
        self.invalidate_stroke_tiles(page, stroke);
    }

    /// Forget a stroke that was just removed from `page`, along with its built
    /// path. Removing several strokes needs no special order: each removal
    /// shifts only the positions that sat behind it.
    fn note_stroke_removed(&mut self, page: usize, id: u64) {
        // Drop the tiles the ink was painted into before the index forgets
        // where it was.
        self.invalidate_id_tiles(page, id);
        self.spatial.remove_stroke(page, id);
        self.path_cache.remove(&id);
        self.tile_paths.remove(&id);
        let Some(order) = self.page_order.get_mut(page) else {
            return;
        };
        let Some(removed) = order.positions.remove(&id) else {
            return;
        };
        for position in order.positions.values_mut() {
            if *position > removed {
                *position -= 1;
            }
        }
    }

    /// Shift strokes the way a drag or a move action moved them.
    fn note_strokes_moved(&mut self, page: usize, ids: &[u64], dx: f64, dy: f64) {
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        for id in ids {
            // Both where the ink was and where it lands have to be repainted.
            self.invalidate_id_tiles(page, *id);
            if let Some(bounds) = self.spatial.get_meta(*id).and_then(|meta| meta.bounds) {
                self.invalidate_tiles(
                    page,
                    Rect {
                        x: bounds.x + dx,
                        y: bounds.y + dy,
                        w: bounds.w,
                        h: bounds.h,
                    },
                );
            }
            self.spatial.move_stroke(page, *id, dx, dy);
            self.path_cache.remove(id);
            self.tile_paths.remove(id);
        }
    }

    /// Mirror one undone or redone action onto the index, so undo and redo cost
    /// the strokes they touched instead of rebuilding the whole note.
    fn sync_spatial_action(&mut self, action: &Action, forward: bool) {
        match action {
            Action::AddStroke {
                page,
                index,
                stroke,
            } => {
                if forward {
                    self.note_stroke_inserted(*page, *index, stroke);
                } else {
                    self.note_stroke_removed(*page, stroke.id);
                }
            }
            Action::AddStrokes { page, items } => {
                if forward {
                    for (index, stroke) in items {
                        self.note_stroke_inserted(*page, *index, stroke);
                    }
                } else {
                    for (_, stroke) in items {
                        self.note_stroke_removed(*page, stroke.id);
                    }
                }
            }
            Action::Erase { page, items } => {
                if forward {
                    for (_, stroke) in items {
                        self.note_stroke_removed(*page, stroke.id);
                    }
                } else {
                    for (index, stroke) in items {
                        self.note_stroke_inserted(*page, *index, stroke);
                    }
                }
            }
            Action::MoveStrokes { page, ids, dx, dy } => {
                let (dx, dy) = if forward { (*dx, *dy) } else { (-*dx, -*dy) };
                self.note_strokes_moved(*page, ids, dx, dy);
            }
            Action::RecolorStrokes {
                page,
                color,
                previous,
            } => {
                for (id, old) in previous {
                    let ink = if forward {
                        color.as_str()
                    } else {
                        old.as_str()
                    };
                    // The ink colour changed, so the tiles it was painted into
                    // have to be rasterised again.
                    self.invalidate_id_tiles(*page, *id);
                    self.spatial.recolor_stroke(*id, ink);
                }
            }
            // Page operations shift whole sheets, so the world positions of
            // every stroke on them change.
            Action::AddPage { .. }
            | Action::PageInsert { .. }
            | Action::PageRemove { .. }
            | Action::PageMove { .. }
            | Action::PagePaper { .. } => self.rebuild_spatial(),
        }
    }

    /// A query over one page, borrowing the grid and the shared scratch
    /// buffer.
    fn page_query(&self, page: usize) -> PageQuery<'_> {
        PageQuery {
            index: &self.spatial,
            order: self.page_order.get(page),
            scratch: self.spatial_scratch.borrow_mut(),
            page,
        }
    }

    /// Mark a world-space region as changed, so the next draw can repaint only
    /// that part of the cached scene.
    fn damage_world(&mut self, rect: Rect) {
        self.damage = Some(match self.damage {
            Some(current) => union_rect(current, rect),
            None => rect,
        });
        self.cache_dirty = true;
    }

    /// Damage for one stroke, padded for its width and antialiasing.
    fn damage_stroke(&mut self, stroke: &Stroke) {
        match stroke_damage_bounds(stroke, self.camera.zoom) {
            Some(rect) => self.damage_world(rect),
            None => self.invalidate_ink(),
        }
    }

    /// Record that the ink of `page` changed and has to be written next time.
    fn mark_page_changed(&mut self, page: usize) {
        if let Changed::Pages(pages) = &mut self.changed {
            pages.insert(page);
        }
    }

    /// Record a change the save cannot pin to one page's ink.
    fn mark_all_changed(&mut self) {
        self.changed = Changed::All;
    }

    /// Record the page an action touched, so undo and redo only dirty that one.
    fn mark_action_changed(&mut self, action: &Action) {
        match action {
            Action::AddStroke { page, .. }
            | Action::Erase { page, .. }
            | Action::AddStrokes { page, .. }
            | Action::MoveStrokes { page, .. }
            | Action::RecolorStrokes { page, .. } => self.mark_page_changed(*page),
            Action::AddPage { .. }
            | Action::PageInsert { .. }
            | Action::PageRemove { .. }
            | Action::PageMove { .. }
            | Action::PagePaper { .. } => self.mark_all_changed(),
        }
    }

    /// Pages a save has to write: `None` when it cannot tell and the whole note
    /// has to be rewritten.
    fn changed_pages(&self) -> Option<Vec<usize>> {
        let Changed::Pages(dirty) = &self.changed else {
            return None;
        };
        let mut list: Vec<usize> = dirty.iter().copied().collect();
        list.sort_unstable();
        Some(list)
    }

    /// Forget the pending changes once they are on disk.
    fn mark_saved(&mut self) {
        self.changed = Changed::Pages(HashSet::new());
    }

    /// Record an undoable action, dropping the oldest step once the stack is
    /// full.
    fn push_undo(&mut self, action: Action) {
        if self.undo.len() >= UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.undo.push(action);
    }

    /// The visible region in world coordinates.
    #[allow(dead_code)]
    fn view_bounds(&self) -> Rect {
        let z = self.camera.zoom;
        Rect {
            x: (0.0 - self.camera.tx) / z,
            y: (0.0 - self.camera.ty) / z,
            w: self.width as f64 / z,
            h: self.height as f64 / z,
        }
    }

    fn clear_selection(&mut self) {
        self.selection.clear();
        self.selection_page = None;
    }

    /// Recolor the selected strokes of one tool group.
    /// `highlighter` picks the marker strokes, otherwise the pen strokes.
    fn recolor_selection(&mut self, color: &str, highlighter: bool) -> bool {
        let Some(page) = self.selection_page else {
            return false;
        };
        let ids = self.selection.clone();
        let Some(note) = &mut self.note else {
            return false;
        };
        let Some(page_data) = note.pages.get_mut(page) else {
            return false;
        };
        let mut previous = Vec::new();
        for stroke in &mut page_data.strokes {
            if !ids.contains(&stroke.id) {
                continue;
            }
            if (stroke.tool == StrokeTool::Highlighter) != highlighter {
                continue;
            }
            if stroke.color == color {
                continue;
            }
            previous.push((stroke.id, stroke.color.clone()));
            stroke.color = color.to_string();
        }
        if previous.is_empty() {
            return false;
        }
        note.touch();
        for (id, _) in &previous {
            self.spatial.recolor_stroke(*id, color);
        }
        let action = Action::RecolorStrokes {
            page,
            color: color.to_string(),
            previous,
        };
        self.damage_action(&action);
        self.mark_page_changed(page);
        self.push_undo(action);
        self.redo.clear();
        true
    }

    /// Whether a stroke of this colour and tool group is selected, so the
    /// palette can mark the colours the selection already uses.
    fn selection_has_color(&self, color: &str, highlighter: bool) -> bool {
        let Some(page) = self.selection_page else {
            return false;
        };
        let Some(note) = &self.note else {
            return false;
        };
        let Some(page_data) = note.pages.get(page) else {
            return false;
        };
        page_data.strokes.iter().any(|stroke| {
            self.selection.contains(&stroke.id)
                && stroke.color == color
                && (stroke.tool == StrokeTool::Highlighter) == highlighter
        })
    }

    fn prune_selection(&mut self) {
        let Some(page) = self.selection_page else {
            self.selection.clear();
            return;
        };
        let Some(note) = &self.note else {
            self.clear_selection();
            return;
        };
        let Some(page_data) = note.pages.get(page) else {
            self.clear_selection();
            return;
        };
        self.selection
            .retain(|id| page_data.strokes.iter().any(|stroke| stroke.id == *id));
        if self.selection.is_empty() {
            self.selection_page = None;
        }
    }

    /// Positions of the selected strokes on `page`, in drawing order. The
    /// selection is small, so the per-page stroke order answers this without
    /// walking the page.
    fn selection_indices(&self, page: usize) -> Vec<usize> {
        let Some(page_data) = self.note.as_ref().and_then(|note| note.pages.get(page)) else {
            return Vec::new();
        };
        let Some(order) = self.page_order.get(page) else {
            return Vec::new();
        };
        let mut positions: Vec<usize> = self
            .selection
            .iter()
            .filter_map(|id| order.positions.get(id).copied())
            .filter(|position| *position < page_data.strokes.len())
            .collect();
        positions.sort_unstable();
        positions
    }

    /// Whether a stroke has to be drawn as a pressure-widened outline, taken
    /// from the cached metadata when the index knows the stroke.
    fn stroke_has_pressure(&self, stroke: &Stroke) -> bool {
        match self.spatial.get_meta(stroke.id) {
            Some(meta) => meta.has_pressure,
            None => pressure_varies(stroke),
        }
    }

    fn selection_origin(&self, page: usize) -> (f64, f64) {
        self.layout
            .get(page)
            .map(|rect| (rect.x, rect.y))
            .unwrap_or((0.0, 0.0))
    }
}

// ---------------------------------------------------------------------------
// SumiCanvas — the GSK widget (Patch B, item 1)
// ---------------------------------------------------------------------------

mod imp {
    use super::*;
    use glib::subclass::prelude::*;
    use gtk::subclass::widget::WidgetImpl;

    /// Private data of [`SumiCanvas`]: nothing but the canvas state, handed over
    /// right after construction so `WidgetImpl::snapshot` can render from it.
    #[derive(Default)]
    pub struct SumiCanvas {
        state: OnceCell<Rc<RefCell<State>>>,
    }

    impl SumiCanvas {
        /// Hand the canvas state over, once, before the widget can be shown.
        pub(super) fn set_state(&self, state: Rc<RefCell<State>>) {
            let _ = self.state.set(state);
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SumiCanvas {
        const NAME: &'static str = "SumiCanvas";
        type Type = super::SumiCanvas;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for SumiCanvas {
        fn constructed(&self) {
            self.parent_constructed();
            // The canvas fills its window and takes keyboard focus, exactly as
            // the `DrawingArea` it replaces did.
            let widget = self.obj();
            widget.set_hexpand(true);
            widget.set_vexpand(true);
            widget.set_focusable(true);
            widget.add_css_class("sumi-canvas");
        }
    }

    impl WidgetImpl for SumiCanvas {
        /// The canvas fills whatever size it is given, so its size request never
        /// depends on the other orientation.
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::ConstantSize
        }

        fn measure(&self, _orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            (0, -1, -1, -1)
        }

        /// Nothing is laid out inside the canvas: every page position comes from
        /// the canvas camera, so the allocation is all it needs.
        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.obj().allocate(width, height, baseline, None);
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let Some(state) = self.state.get() else {
                return;
            };
            let widget = self.obj();
            snapshot_canvas(&widget, state, snapshot);
        }
    }
}

glib::wrapper! {
    /// The drawing surface of the app: a `gtk::Widget` that renders the note as
    /// GSK render nodes — textural page cards, uploaded ink tiles and vector
    /// live strokes — instead of blitting a Cairo surface every frame.
    pub struct SumiCanvas(ObjectSubclass<imp::SumiCanvas>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl SumiCanvas {
    /// A canvas widget that renders `state`, wired up before it is ever shown.
    fn new(state: &Rc<RefCell<State>>) -> Self {
        let canvas: Self = glib::Object::new();
        canvas.imp().set_state(state.clone());
        canvas
    }
}

/// Graphene rectangle of a world rectangle, for clips and shadows.
fn graphene_rect(rect: Rect) -> graphene::Rect {
    graphene::Rect::new(
        rect.x as f32,
        rect.y as f32,
        rect.w.max(0.0) as f32,
        rect.h.max(0.0) as f32,
    )
}

/// Draw one frame of `state` into `snapshot`.
///
/// This is the whole of Patch B's rendering path: the background, the page
/// cards, the PDF bitmaps, the cached ink tiles and the live overlays all become
/// GSK nodes, so panning and zooming are a GPU transform over textures that are
/// already uploaded.
fn snapshot_canvas(area: &SumiCanvas, state: &Rc<RefCell<State>>, snapshot: &gtk::Snapshot) {
    let (w, h) = (area.width(), area.height());
    if w <= 0 || h <= 0 {
        return;
    }
    snapshot_canvas_sized(area, state, snapshot, w, h);
}

/// One frame of `state` at `w` by `h` logical pixels: what `snapshot_canvas`
/// draws once the widget knows its size.
fn snapshot_canvas_sized(
    area: &SumiCanvas,
    state: &Rc<RefCell<State>>,
    snapshot: &gtk::Snapshot,
    w: i32,
    h: i32,
) {
    let started = perf_start();
    let sf = area.scale_factor().max(1);
    let mut pending_view = false;
    let mut pending_tiles = false;
    {
        let mut s = state.borrow_mut();
        if s.width != w || s.height != h {
            s.width = w;
            s.height = h;
            s.cache = None;
            s.cache_dirty = true;
        }
        if s.needs_fit {
            s.fit_camera();
            s.needs_fit = false;
            pending_view = true;
        }
        // A note replaced or resized behind the index's back is picked up here.
        s.sync_spatial();

        let dark = style_is_dark();
        let Some(kind) = s.note.as_ref().map(|note| note.kind) else {
            gsk_draw::append_canvas_backdrop(snapshot, w as f32, h as f32, dark);
            drop(s);
            perf_log("frame", started, || format!("{w}x{h} no note"));
            if pending_view {
                emit_view(state);
            }
            return;
        };

        // The background is drawn in screen space, before the camera transform.
        let (tx, ty, zoom) = (s.camera.tx, s.camera.ty, s.camera.zoom);
        if kind == NoteKind::Infinite {
            gsk_draw::append_infinite_background(snapshot, w as f32, h as f32, tx, ty, zoom, dark);
        } else {
            gsk_draw::append_canvas_backdrop(snapshot, w as f32, h as f32, dark);
            // Ask the render thread for the sharpness this frame needs; the
            // bitmaps that are already uploaded keep being drawn until it lands.
            s.ensure_pdf(sf as f64);
        }

        let view_world = Rect {
            x: (0.0 - tx) / zoom,
            y: (0.0 - ty) / zoom,
            w: w as f64 / zoom,
            h: h as f64 / zoom,
        };
        let scale_bucket = tiles::tile_scale_bucket(zoom * sf as f64);
        let dark_canvas = dark && kind == NoteKind::Infinite;

        let visible: Vec<usize> = if kind == NoteKind::Infinite {
            Vec::new()
        } else {
            s.layout
                .iter()
                .enumerate()
                .filter(|(_, rect)| {
                    rect.intersects(view_world.x, view_world.y, view_world.w, view_world.h)
                })
                .map(|(index, _)| index)
                .collect()
        };

        snapshot.save();
        snapshot.translate(&graphene::Point::new(tx as f32, ty as f32));
        snapshot.scale(zoom as f32, zoom as f32);

        if kind == NoteKind::Infinite {
            pending_tiles = append_world_tiles(
                &mut s,
                snapshot,
                0,
                view_world,
                None,
                scale_bucket,
                dark_canvas,
            );
        } else {
            for &index in &visible {
                let rect = s.layout[index];
                let pattern = match kind {
                    NoteKind::Paged => s
                        .note
                        .as_ref()
                        .and_then(|note| note.pages.get(index))
                        .map(|page| page.pattern)
                        .unwrap_or(PaperPattern::Blank),
                    _ => PaperPattern::Blank,
                };
                gsk_draw::append_page_card_chrome(snapshot, rect, pattern, dark);

                // The imported page, drawn as the texture the render thread
                // uploaded, stretched into the sheet.
                if kind == NoteKind::Pdf {
                    let texture = s
                        .pdf_pages
                        .get(&index)
                        .and_then(|page| page.texture.clone());
                    if let Some(texture) = texture {
                        snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(
                            graphene_rect(rect),
                            PAGE_RADIUS,
                        ));
                        gsk_draw::append_gsk_page_texture(
                            snapshot,
                            texture.upcast_ref(),
                            rect,
                            true,
                        );
                        snapshot.pop();
                    }
                }

                // The ink of the page, tile by tile, clipped to the sheet.
                let clip = gsk::RoundedRect::from_rect(graphene_rect(rect), PAGE_RADIUS);
                snapshot.push_rounded_clip(&clip);
                let ink_view = intersect_rect(view_world, rect);
                if ink_view.w > 0.0
                    && ink_view.h > 0.0
                    && append_world_tiles(
                        &mut s,
                        snapshot,
                        index,
                        ink_view,
                        Some(rect),
                        scale_bucket,
                        false,
                    )
                {
                    pending_tiles = true;
                }
                snapshot.pop();

                gsk_draw::append_page_card_border(snapshot, rect, zoom, dark);
            }
        }

        // Live ink, the eraser preview, the lasso and the selection box.
        s.draw_gsk_overlay(snapshot, dark_canvas);

        snapshot.restore();

        if kind != NoteKind::Infinite {
            append_page_labels(area, snapshot, &s, &visible, dark);
        }

        let detail = format!(
            "{w}x{h} zoom {:.2} {} tile(s)",
            s.camera.zoom,
            s.tile_cache.len()
        );
        drop(s);
        perf_log("frame", started, || detail);
    }
    if pending_view {
        emit_view(state);
    }
    if pending_tiles {
        // A tile the view needs is still at a coarser bucket: ask for another
        // frame instead of rasterising the whole page in this one.
        let weak_area = area.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(area) = weak_area.upgrade() {
                area.queue_draw();
            }
        });
    }
}

/// The overlap of two world rectangles, or an empty rectangle when they do not
/// touch.
fn intersect_rect(a: Rect, b: Rect) -> Rect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = (a.x + a.w).min(b.x + b.w);
    let bottom = (a.y + a.h).min(b.y + b.h);
    Rect {
        x,
        y,
        w: (right - x).max(0.0),
        h: (bottom - y).max(0.0),
    }
}

/// One tile ready to be drawn: the texture, and whether it has to be stretched
/// because it comes from another scale bucket.
struct DrawnTile {
    texture: gdk::MemoryTexture,
    scaled: bool,
}

/// Draw the ink tiles covering `view` in world space, out of the state's
/// [`TileCache`].
///
/// A cached tile is one `append_texture`; a missing one is rasterised — up to
/// [`TILES_PER_FRAME`] per frame — and drawn immediately, so the ink is never
/// missing while the view settles. While a zoom is in flight the nearest cached
/// bucket is stretched into place instead, which is what makes a pinch zoom
/// instant. Returns whether a tile the view needs is still at another bucket,
/// so the caller requests another frame.
fn append_world_tiles(
    s: &mut State,
    snapshot: &gtk::Snapshot,
    page: usize,
    view: Rect,
    page_bounds: Option<Rect>,
    scale_bucket: f64,
    dark_canvas: bool,
) -> bool {
    let mut budget = TILES_PER_FRAME;
    let mut pending = false;
    for (tile_x, tile_y) in tiles::visible_tile_coords(view, page_bounds) {
        let (tile, waiting) =
            resolve_tile(s, page, tile_x, tile_y, scale_bucket, dark_canvas, &mut budget);
        pending |= waiting;
        let Some(tile) = tile else {
            continue;
        };
        let rect = tiles::tile_world_rect(tile_x, tile_y);
        gsk_draw::append_gsk_page_texture(snapshot, tile.texture.upcast_ref(), rect, tile.scaled);
    }
    pending
}

/// Resolve one tile for drawing: from the cache, from the nearest cached bucket
/// while a zoom is in flight, or by rasterising it.
///
/// `None` means the tile holds no ink, which is remembered so it is not looked
/// at again until the page changes. The returned flag says the tile is not at
/// `scale_bucket` yet, so another frame is due; `budget` caps how many tiles one
/// frame may rasterise.
fn resolve_tile(
    s: &mut State,
    page: usize,
    tile_x: i32,
    tile_y: i32,
    scale_bucket: f64,
    dark_canvas: bool,
    budget: &mut usize,
) -> (Option<DrawnTile>, bool) {
    let key = TileKey::new(page, tile_x, tile_y, scale_bucket);
    if let Some(texture) = s.tile_cache.get(key) {
        return (
            Some(DrawnTile {
                texture,
                scaled: false,
            }),
            false,
        );
    }
    if s.empty_tiles.contains(&key) {
        return (None, false);
    }
    // A zoom gesture only stretches what is already there: rasterising during a
    // pinch is what made it stutter.
    if s.anim.is_zooming {
        if let Some(tile) = stretch_fallback(s, page, tile_x, tile_y, scale_bucket) {
            return (Some(tile), true);
        }
    }
    if *budget == 0 {
        // Sharpening this one would cost more than this frame may spend, so the
        // nearest bucket stands in — a soft tile is better than a blank one.
        return match stretch_fallback(s, page, tile_x, tile_y, scale_bucket) {
            Some(tile) => (Some(tile), true),
            None => (None, true),
        };
    }
    *budget -= 1;
    match rasterize_tile(s, page, tile_x, tile_y, scale_bucket, dark_canvas) {
        Some(texture) => {
            s.tile_cache.insert(key, scale_bucket, texture.clone());
            (
                Some(DrawnTile {
                    texture,
                    scaled: false,
                }),
                false,
            )
        }
        None => {
            // Nothing on the page reaches this tile, so it stays clear until the
            // ink changes and the entry is forgotten.
            s.empty_tiles.insert(key);
            (None, false)
        }
    }
}

/// The nearest cached bucket of one tile, to be drawn stretched while the sharp
/// one is still to come.
fn stretch_fallback(
    s: &mut State,
    page: usize,
    tile_x: i32,
    tile_y: i32,
    scale_bucket: f64,
) -> Option<DrawnTile> {
    let (_scale, texture) = s
        .tile_cache
        .find_fallback(page, tile_x, tile_y, scale_bucket)?;
    Some(DrawnTile {
        texture,
        scaled: true,
    })
}

/// Rasterise one tile of `page` at `scale_bucket`, or `None` when no stroke can
/// reach it.
fn rasterize_tile(
    s: &mut State,
    page: usize,
    tile_x: i32,
    tile_y: i32,
    scale_bucket: f64,
    dark_canvas: bool,
) -> Option<gdk::MemoryTexture> {
    let note = s.note.as_ref()?;
    let strokes = note.pages.get(page)?.strokes.as_slice();
    if strokes.is_empty() {
        return None;
    }
    let order = s.page_order.get(page)?;
    let request = TileRequest::new(
        page,
        tile_x,
        tile_y,
        scale_bucket,
        strokes,
        &s.spatial,
        &order.positions,
    )
    .with_dark_canvas(dark_canvas);
    tiles::rasterize_stroke_tile(&request, &mut s.tile_paths)
}

/// Page numbers above the sheets, in screen space so they keep their size at
/// any zoom, as `draw_page_labels` draws them.
fn append_page_labels(
    area: &SumiCanvas,
    snapshot: &gtk::Snapshot,
    state: &State,
    visible: &[usize],
    dark: bool,
) {
    let zoom = state.camera.zoom;
    let colour = if dark {
        gdk::RGBA::new(0.8, 0.8, 0.82, 0.55)
    } else {
        gdk::RGBA::new(0.25, 0.25, 0.26, 0.45)
    };
    let context = area.pango_context();
    for &index in visible {
        let rect = state.layout[index];
        let sx = rect.x * zoom + state.camera.tx;
        let sy = rect.y * zoom + state.camera.ty - 9.0;
        if sy < 8.0 {
            continue;
        }
        let layout = pango::Layout::new(&context);
        layout.set_font_description(Some(&pango::FontDescription::from_string(
            "Adwaita Sans 11",
        )));
        layout.set_text(&format!("{}", index + 1));
        snapshot.save();
        snapshot.translate(&graphene::Point::new(sx as f32 + 2.0, sy as f32));
        snapshot.append_layout(&layout, &colour);
        snapshot.restore();
    }
}

pub struct Canvas {
    pub area: SumiCanvas,
    state: Rc<RefCell<State>>,
    /// Token of this canvas's PDF wake handler, so it can be unregistered.
    pdf_wake_token: u64,
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // Nothing is left to wake once the widget is gone.
        pdf::clear_on_rendered();
        self.state.borrow_mut().pdf_wake = None;
        PDF_WAKE_HANDLERS.with(|handlers| handlers.borrow_mut().remove(&self.pdf_wake_token));
    }
}

impl Canvas {
    pub fn new() -> Self {
        let state = Rc::new(RefCell::new(State::new()));
        // The widget renders straight out of `state` in `WidgetImpl::snapshot`,
        // so it is handed over before it can be shown.
        let area = SumiCanvas::new(&state);
        // Invisible cursor until the tool ring is drawn into the first frame's
        // cursor icon.
        let blank = glib::Bytes::from_static(&[0, 0, 0, 0]);
        let texture =
            gdk::MemoryTexture::new(1, 1, gdk::MemoryFormat::R8g8b8a8Premultiplied, &blank, 4);
        let cursor = gdk::Cursor::from_texture(&texture, 0, 0, None);
        area.set_cursor(Some(&cursor));

        // The render thread wakes this canvas when a PDF page lands, so no
        // timer has to poll for finished pages. Only a token crosses the thread
        // boundary; the handler itself stays on the main thread.
        let pdf_wake_token = NEXT_PDF_WAKE_TOKEN.fetch_add(1, Ordering::Relaxed);
        {
            let weak_state = Rc::downgrade(&state);
            let weak_area = area.downgrade();
            PDF_WAKE_HANDLERS.with(|handlers| {
                handlers.borrow_mut().insert(
                    pdf_wake_token,
                    Rc::new(move || {
                        let (Some(state), Some(area)) = (weak_state.upgrade(), weak_area.upgrade())
                        else {
                            return;
                        };
                        if collect_rendered_pages(&state) {
                            area.queue_draw();
                        }
                    }),
                );
            });
        }
        state.borrow_mut().pdf_wake = Some(pdf::set_on_rendered(move || {
            glib::MainContext::default().invoke(move || {
                // Open a new wake window: a page finishing from here on has to
                // wake us again.
                pdf::take_wake();
                let handler = PDF_WAKE_HANDLERS
                    .with(|handlers| handlers.borrow().get(&pdf_wake_token).cloned());
                if let Some(handler) = handler {
                    handler();
                }
            });
        }));

        // Hover / cursor position. The tool ring is the window cursor, so a
        // move only records where the pointer is and never repaints.
        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion({
            let state = state.clone();
            move |controller, x, y| {
                let is_touch = controller
                    .current_event_device()
                    .map(|d| d.source() == gdk::InputSource::Touchscreen)
                    .unwrap_or(false);
                let mut s = state.borrow_mut();
                s.cursor = if is_touch { None } else { Some((x, y)) };
            }
        });

        motion.connect_leave({
            let state = state.clone();
            let area_w = area.downgrade();
            move |_| {
                if let Some(area) = area_w.upgrade() {
                    state.borrow_mut().cursor = None;
                    area.queue_draw();
                }
            }
        });
        area.add_controller(motion);

        // Stylus / pen with pressure.
        let stylus = gtk::GestureStylus::new();
        stylus.set_stylus_only(true);
        stylus.set_button(1);
        stylus.connect_down({
            let state = state.clone();
            let area_w = area.downgrade();
            move |g, x, y| {
                let pressure = g
                    .axis(gdk::AxisUse::Pressure)
                    .unwrap_or(0.5)
                    .clamp(0.05, 1.0);
                let eraser_tip = g
                    .device_tool()
                    .map(|tool| tool.tool_type() == gdk::DeviceToolType::Eraser)
                    .unwrap_or(false);
                if let Some(area) = area_w.upgrade() {
                    area.grab_focus();
                    let mut s = state.borrow_mut();
                    // A barrel button held before the tip touches down takes
                    // precedence, then the eraser end of the pen.
                    if eraser_tip {
                        s.stylus_tool = Some(Tool::Eraser);
                    } else if s.stylus_tool.is_none() {
                        s.stylus_tool = stylus_tool_for_event_state(g.current_event_state());
                    }
                    s.cursor = Some((x, y));
                    let additive = g
                        .current_event_state()
                        .contains(gdk::ModifierType::SHIFT_MASK);
                    pointer_down(&mut s, x, y, pressure, additive);
                    drop(s);
                    area.queue_draw();
                }
            }
        });
        stylus.connect_motion({
            let state = state.clone();
            let area_w = area.downgrade();
            move |g, x, y| {
                let pressure = g
                    .axis(gdk::AxisUse::Pressure)
                    .unwrap_or(0.5)
                    .clamp(0.05, 1.0);
                if let Some(area) = area_w.upgrade() {
                    {
                        let mut s = state.borrow_mut();
                        s.cursor = Some((x, y));
                        pointer_move(&mut s, x, y, pressure);
                    }
                    area.queue_draw();
                }
            }
        });
        stylus.connect_up({
            let state = state.clone();
            let area_w = area.downgrade();
            move |g, x, y| {
                let pressure = g
                    .axis(gdk::AxisUse::Pressure)
                    .unwrap_or(0.5)
                    .clamp(0.05, 1.0);
                if let Some(area) = area_w.upgrade() {
                    let changed = {
                        let mut s = state.borrow_mut();
                        let changed = pointer_up(&mut s, x, y, pressure);
                        // The eraser tip override ends with the contact. If a
                        // barrel button is still held, keep its temporary tool.
                        s.stylus_tool = stylus_tool_for_buttons(&s.stylus_buttons);
                        changed
                    };
                    area.queue_draw();
                    if changed {
                        notify_changed(&state);
                    }
                    // Selection changes are not content edits, but the palette
                    // marks the colours the selection uses.
                    emit_view(&state);
                }
            }
        });
        area.add_controller(stylus);

        // Barrel buttons on the stylus. GTK only routes the tip through
        // GestureStylus, so track the extra buttons ourselves.
        let barrel = gtk::EventControllerLegacy::new();
        barrel.set_propagation_phase(gtk::PropagationPhase::Capture);
        barrel.connect_event({
            let state = state.clone();
            let area_w = area.downgrade();
            move |_, event| {
                log_input_event(event);
                // Some pens (including AES/Bluetooth pens) are exposed as a
                // generic mouse rather than GDK_SOURCE_PEN. Any event that
                // carries a device tool, or a device that looks like a pen,
                // is still treated as a stylus.
                let is_stylus = event.device_tool().is_some()
                    || event
                        .device()
                        .map(|device| device_looks_like_stylus(&device))
                        .unwrap_or(false);
                if !is_stylus {
                    return glib::Propagation::Proceed;
                }

                match event.event_type() {
                    gdk::EventType::ButtonPress => {
                        let button = event
                            .downcast_ref::<gdk::ButtonEvent>()
                            .map(|button_event| button_event.button())
                            .unwrap_or(0);
                        // Button 1 is the tip (handled by GestureStylus).
                        // Stylus barrel buttons use backend-dependent numbers,
                        // so treat any other pen button as a barrel button.
                        if button <= 1 {
                            return glib::Propagation::Proceed;
                        }
                        let Some((x, y)) = event.position() else {
                            return glib::Propagation::Stop;
                        };
                        let pressure = event
                            .axis(gdk::AxisUse::Pressure)
                            .unwrap_or(0.5)
                            .clamp(0.05, 1.0);
                        let mut committed = false;
                        if let Some(area) = area_w.upgrade() {
                            {
                                let mut s = state.borrow_mut();
                                if !s.stylus_buttons.contains(&button) {
                                    s.stylus_buttons.push(button);
                                }
                                let was_eraser = s.stylus_tool == Some(Tool::Eraser);
                                s.stylus_tool = stylus_tool_for_buttons(&s.stylus_buttons);
                                s.cursor = Some((x, y));
                                // Pressing the eraser button in the middle of a
                                // stroke switches straight to erasing.
                                if !was_eraser
                                    && s.stylus_tool == Some(Tool::Eraser)
                                    && matches!(&s.interaction, Interaction::Stroke { .. })
                                {
                                    committed = pointer_up(&mut s, x, y, pressure);
                                    let additive = event
                                        .modifier_state()
                                        .contains(gdk::ModifierType::SHIFT_MASK);
                                    pointer_down(&mut s, x, y, pressure, additive);
                                }
                            }
                            area.queue_draw();
                            if committed {
                                notify_changed(&state);
                                emit_view(&state);
                            }
                        }
                        glib::Propagation::Stop
                    }
                    gdk::EventType::ButtonRelease => {
                        let button = event
                            .downcast_ref::<gdk::ButtonEvent>()
                            .map(|button_event| button_event.button())
                            .unwrap_or(0);
                        if button <= 1 {
                            return glib::Propagation::Proceed;
                        }
                        if let Some(area) = area_w.upgrade() {
                            let mut s = state.borrow_mut();
                            s.stylus_buttons.retain(|held| *held != button);
                            // Keep the current tool while a stroke is still in
                            // progress; the stylus-up handler clears it.
                            if matches!(&s.interaction, Interaction::None) {
                                s.stylus_tool = stylus_tool_for_buttons(&s.stylus_buttons);
                            }
                            drop(s);
                            area.queue_draw();
                        }
                        glib::Propagation::Stop
                    }
                    gdk::EventType::ProximityOut => {
                        let mut s = state.borrow_mut();
                        s.stylus_buttons.clear();
                        s.stylus_tool = None;
                        glib::Propagation::Proceed
                    }
                    _ => glib::Propagation::Proceed,
                }
            }
        });
        area.add_controller(barrel);

        // Primary drag: mouse drawing / touch panning.
        let drag = gtk::GestureDrag::new();
        drag.set_button(1);
        let drag_origin = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
        drag.connect_drag_begin({
            let state = state.clone();
            let area_w = area.downgrade();
            let drag_origin = drag_origin.clone();
            move |g, x, y| {
                drag_origin.set((x, y));
                let source = g.current_event_device().map(|d| d.source());
                if let Some(area) = area_w.upgrade() {
                    area.grab_focus();
                    if source == Some(gdk::InputSource::Touchscreen) {
                        let pans = state.borrow().touch_pan;
                        if pans {
                            // A finger scrolls the page instead of drawing, so
                            // resting a hand on the screen cannot leave ink.
                            let mut s = state.borrow_mut();
                            s.interaction = Interaction::Pan {
                                start: (x, y),
                                camera: s.camera,
                            };
                            s.cursor = None;
                            drop(s);
                            area.queue_draw();
                            return;
                        }
                        // Let GestureZoom own touch sequences. Denying the drag
                        // here may synchronously emit drag-end, so the canvas
                        // state must not be borrowed yet.
                        g.set_state(gtk::EventSequenceState::Denied);
                        return;
                    }
                    let mut s = state.borrow_mut();
                    match source {
                        Some(gdk::InputSource::Pen) | Some(gdk::InputSource::TabletPad) => {
                            // The stylus gesture handles these when available.
                        }
                        _ => {
                            s.cursor = Some((x, y));
                            let additive = g
                                .current_event_state()
                                .contains(gdk::ModifierType::SHIFT_MASK);
                            pointer_down(&mut s, x, y, 0.5, additive);
                        }
                    }
                    drop(s);
                    area.queue_draw();
                }
            }
        });
        let sample_cell = Rc::new(Cell::new(DragSample::default()));
        drag.connect_drag_update({
            let state = state.clone();
            let area_w = area.downgrade();
            let drag_origin = drag_origin.clone();
            let sample = sample_cell.clone();
            move |_g, ox, oy| {
                if let Some(area) = area_w.upgrade() {
                    let start = drag_origin.get();
                    let x = start.0 + ox;
                    let y = start.1 + oy;
                    {
                        let mut s = state.borrow_mut();
                        if s.touch_suppressed || s.pinching {
                            return;
                        }
                        if matches!(&s.interaction, Interaction::None) {
                            return;
                        }
                        s.cursor = Some((x, y));
                        pointer_move(&mut s, x, y, 0.5);
                        // Space / hand-tool pans are tracked for their inertia.
                        if matches!(&s.interaction, Interaction::Pan { .. }) {
                            let mut drag = sample.get();
                            drag_sample(&mut drag, ox, oy);
                            sample.set(drag);
                        }
                    }
                    area.queue_draw();
                }
            }
        });
        drag.connect_drag_end({
            let state = state.clone();
            let area_w = area.downgrade();
            let drag_origin = drag_origin.clone();
            let sample = sample_cell.clone();
            move |_g, ox, oy| {
                let velocity = sample.get().velocity;
                sample.set(DragSample::default());
                if let Some(area) = area_w.upgrade() {
                    let start = drag_origin.get();
                    let (x, y) = (start.0 + ox, start.1 + oy);
                    let mut flung = false;
                    let changed = {
                        let mut s = state.borrow_mut();
                        if matches!(&s.interaction, Interaction::None) {
                            s.touch_suppressed = false;
                            return;
                        }
                        s.touch_suppressed = false;
                        let was_panning = matches!(&s.interaction, Interaction::Pan { .. });
                        let changed = pointer_up(&mut s, x, y, 0.5);
                        if was_panning {
                            start_pan_inertia(&mut s, velocity);
                            flung = true;
                        }
                        changed
                    };
                    if flung {
                        ensure_camera_tick(&area, &state);
                    }
                    area.queue_draw();
                    if changed {
                        notify_changed(&state);
                    }
                    emit_view(&state);
                }
            }
        });
        area.add_controller(drag);

        // Mouse clicks select without starting a drag. Pen and touch are
        // handled by the stylus/zoom gestures above.
        let click = gtk::GestureClick::new();
        click.set_button(1);
        click.connect_pressed({
            let state = state.clone();
            let area_w = area.downgrade();
            move |g, _n, x, y| {
                let source = g.current_event_device().map(|d| d.source());
                if source != Some(gdk::InputSource::Mouse) {
                    return;
                }
                let additive = g
                    .current_event_state()
                    .contains(gdk::ModifierType::SHIFT_MASK);
                {
                    let mut s = state.borrow_mut();
                    if s.active_tool() != Tool::Select
                        || !matches!(s.interaction, Interaction::None)
                    {
                        return;
                    }
                    select_click(&mut s, x, y, additive);
                }
                if let Some(area) = area_w.upgrade() {
                    area.queue_draw();
                }
                emit_view(&state);
            }
        });
        area.add_controller(click);

        // Middle-button drag pans.
        let middle = gtk::GestureDrag::new();
        middle.set_button(2);
        let middle_sample = Rc::new(Cell::new(DragSample::default()));
        middle.connect_drag_begin({
            let state = state.clone();
            let area_w = area.downgrade();
            let sample = middle_sample.clone();
            move |g, x, y| {
                // A stylus barrel button also reports as a middle click.
                let is_pen = g
                    .current_event_device()
                    .map(|device| device_looks_like_stylus(&device))
                    .unwrap_or(false);
                if is_pen {
                    // Denying may synchronously emit drag-end, so do not
                    // borrow the canvas state yet.
                    g.set_state(gtk::EventSequenceState::Denied);
                    return;
                }
                if let Some(area) = area_w.upgrade() {
                    sample.set(DragSample::default());
                    let mut s = state.borrow_mut();
                    if matches!(&s.interaction, Interaction::None | Interaction::Pan { .. }) {
                        s.interaction = Interaction::Pan {
                            start: (x, y),
                            camera: s.camera,
                        };
                        // A flick that starts here must not inherit the last one.
                        s.anim.velocity = (0.0, 0.0);
                    }
                    drop(s);
                    area.queue_draw();
                }
            }
        });
        middle.connect_drag_update({
            let state = state.clone();
            let area_w = area.downgrade();
            let sample = middle_sample.clone();
            move |_g, ox, oy| {
                if let Some(area) = area_w.upgrade() {
                    let mut drag = sample.get();
                    drag_sample(&mut drag, ox, oy);
                    sample.set(drag);
                    {
                        let mut s = state.borrow_mut();
                        let camera = if let Interaction::Pan { camera, .. } = &s.interaction {
                            Some(*camera)
                        } else {
                            None
                        };
                        if let Some(camera) = camera {
                            s.camera.tx = camera.tx + ox;
                            s.camera.ty = camera.ty + oy;
                            s.anim.target = s.camera;
                            s.cache_dirty = true;
                        }
                    }
                    area.queue_draw();
                    emit_view(&state);
                }
            }
        });
        middle.connect_drag_end({
            let state = state.clone();
            let area_w = area.downgrade();
            let sample = middle_sample.clone();
            move |_g, _, _| {
                let velocity = sample.get().velocity;
                if let Some(area) = area_w.upgrade() {
                    let panning = {
                        let mut s = state.borrow_mut();
                        let panning = matches!(&s.interaction, Interaction::Pan { .. });
                        if panning {
                            s.interaction = Interaction::None;
                            start_pan_inertia(&mut s, velocity);
                        }
                        panning
                    };
                    if panning {
                        ensure_camera_tick(&area, &state);
                    }
                    area.queue_draw();
                }
            }
        });
        area.add_controller(middle);

        // Two-finger pinch zoom (and two-finger pan using the gesture center).
        let zoom = gtk::GestureZoom::new();
        zoom.set_propagation_phase(gtk::PropagationPhase::Capture);
        zoom.connect_begin({
            let state = state.clone();
            move |g, _seq| {
                let center = g.bounding_box_center().unwrap_or((0.0, 0.0));
                let mut s = state.borrow_mut();
                if matches!(
                    &s.interaction,
                    Interaction::Stroke { .. } | Interaction::Erase { .. }
                ) {
                    return;
                }
                s.pinching = true;
                s.touch_suppressed = true;
                s.interaction = Interaction::Pinch {
                    start_center: center,
                    start_zoom: s.camera.zoom,
                    start_camera: s.camera,
                };
            }
        });
        zoom.connect_scale_changed({
            let state = state.clone();
            let area_w = area.downgrade();
            move |g, scale| {
                let center = g.bounding_box_center().unwrap_or((0.0, 0.0));
                if let Some(area) = area_w.upgrade() {
                    {
                        let mut s = state.borrow_mut();
                        if let Interaction::Pinch {
                            start_center,
                            start_zoom,
                            start_camera,
                        } = &s.interaction
                        {
                            let (start_center, start_zoom, start_camera) =
                                (*start_center, *start_zoom, *start_camera);
                            let new_zoom = (start_zoom * scale).clamp(0.15, 4.0);
                            let wx = (start_center.0 - start_camera.tx) / start_camera.zoom;
                            let wy = (start_center.1 - start_camera.ty) / start_camera.zoom;
                            s.camera.zoom = new_zoom;
                            s.camera.tx = center.0 - wx * new_zoom;
                            s.camera.ty = center.1 - wy * new_zoom;
                            // The fingers move the camera 1:1; the cached frame
                            // is scaled under them and rebuilt once they stop.
                            s.anim.target = s.camera;
                            s.cache_dirty = true;
                        }
                    }
                    arm_zoom_debounce(&area, &state);
                    area.queue_draw();
                    emit_view(&state);
                }
            }
        });
        zoom.connect_end({
            let state = state.clone();
            let area_w = area.downgrade();
            move |_g, _seq| {
                if let Some(area) = area_w.upgrade() {
                    {
                        let mut s = state.borrow_mut();
                        s.pinching = false;
                        if matches!(&s.interaction, Interaction::Pinch { .. }) {
                            s.interaction = Interaction::None;
                        }
                    }
                    area.queue_draw();
                    emit_view(&state);
                }
            }
        });
        area.add_controller(zoom);

        // Trackpad / wheel.
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        scroll.connect_scroll({
            let state = state.clone();
            let area_w = area.downgrade();
            move |controller, dx, dy| {
                let mods = controller.current_event_state();
                if let Some(area) = area_w.upgrade() {
                    let (sx, sy) = {
                        let s = state.borrow();
                        s.cursor
                            .unwrap_or((s.width as f64 / 2.0, s.height as f64 / 2.0))
                    };
                    let zooming = mods
                        .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::META_MASK);
                    {
                        let mut s = state.borrow_mut();
                        // A wheel event only moves the camera target; the tick
                        // callback eases the view there on the next frames.
                        if s.anim.tick_id.is_none() {
                            s.anim.target = s.camera;
                        }
                        s.anim.velocity = (0.0, 0.0);
                        if zooming {
                            let factor = (-dy * 0.12).exp();
                            s.anim.target =
                                zoomed_camera(s.anim.target, s.anim.target.zoom * factor, sx, sy);
                        } else {
                            let k = if dy.abs() < 4.0 { 26.0 } else { 1.0 };
                            s.anim.target.tx -= dx * k;
                            s.anim.target.ty -= dy * k;
                        }
                        s.anim.last_tick = None;
                    }
                    if zooming {
                        arm_zoom_debounce(&area, &state);
                    }
                    ensure_camera_tick(&area, &state);
                    area.queue_draw();
                    emit_view(&state);
                }
                glib::Propagation::Stop
            }
        });
        area.add_controller(scroll);

        // Refresh cache when the system theme changes.
        let style = libadwaita::StyleManager::default();
        style.connect_dark_notify({
            let state = state.clone();
            let area_w = area.downgrade();
            move |_| {
                if let Some(area) = area_w.upgrade() {
                    let mut s = state.borrow_mut();
                    s.cache_dirty = true;
                    // Ink on the dark infinite canvas is painted inverted, so
                    // every tile was rasterised with the wrong colours.
                    s.clear_tiles();
                    drop(s);
                    area.queue_draw();
                }
            }
        });

        {
            let s = state.borrow();
            s.update_cursor_icon(&area);
        }
        Self {
            area,
            state,
            pdf_wake_token,
        }
    }

    pub fn set_callbacks<F, V>(&self, on_changed: F, on_view: V)
    where
        F: Fn() + 'static,
        V: Fn(ViewInfo) + 'static,
    {
        let mut s = self.state.borrow_mut();
        s.on_changed = Some(Rc::new(on_changed));
        s.on_view = Some(Rc::new(on_view));
    }

    pub fn set_note(&self, note: Option<Note>, pdf: Option<PdfDoc>) {
        {
            let mut s = self.state.borrow_mut();
            let mut note = note;
            if let Some(note) = &mut note {
                // Keep new ids above anything already persisted in the note.
                // The process-local counter restarts at 1 on every launch.
                let max_id = note
                    .pages
                    .iter()
                    .flat_map(|page| page.strokes.iter())
                    .map(|stroke| stroke.id)
                    .max()
                    .unwrap_or(0);
                NEXT_STROKE_ID.fetch_max(max_id.saturating_add(1), Ordering::Relaxed);

                // Older notes may contain duplicate or missing stroke ids.
                // Assign stable ids so selection and undo can address strokes.
                let mut seen = HashSet::new();
                for page in &mut note.pages {
                    for stroke in &mut page.strokes {
                        if stroke.id == 0 || !seen.insert(stroke.id) {
                            stroke.id = next_stroke_id();
                            seen.insert(stroke.id);
                        }
                    }
                }
            }
            s.layout = note.as_ref().map(|n| n.layout()).unwrap_or_default();
            s.note = note;
            s.pdf = pdf;
            s.mark_all_changed();
            s.undo.clear();
            s.redo.clear();
            s.clear_selection();
            s.interaction = Interaction::None;
            s.cursor = None;
            s.pinching = false;
            s.touch_suppressed = false;
            s.stylus_tool = None;
            s.stylus_buttons.clear();
            s.path_cache.clear();
            s.rebuild_spatial();
            s.damage = None;
            s.pdf_pages.clear();
            s.pdf_scale = 0.0;
            s.pdf_pending.clear();
            s.pdf_generation = s.pdf_generation.wrapping_add(1);
            s.cache_dirty = true;
            s.needs_fit = true;
            s.fit_camera();
            if s.width > 0 {
                s.needs_fit = false;
            }
        }
        self.refresh_cursor();
        self.area.queue_draw();
        emit_view(&self.state);
    }

    /// Borrow the open note without cloning it, for callers that only need to
    /// read (e.g. taking a save snapshot).
    pub fn with_note<R>(&self, f: impl FnOnce(&Note) -> R) -> Option<R> {
        let state = self.state.borrow();
        state.note.as_ref().map(f)
    }

    pub fn note(&self) -> Option<Note> {
        self.state.borrow().note.clone()
    }

    pub fn has_note(&self) -> bool {
        self.state.borrow().note.is_some()
    }

    /// Id of the open note, without cloning the note itself.
    pub fn note_id(&self) -> Option<String> {
        self.state
            .borrow()
            .note
            .as_ref()
            .map(|note| note.id.clone())
    }

    /// Write the open note through `save`, touching only the pages whose ink
    /// changed since the last successful save. `None` when no note is open.
    pub fn save_note<F>(&self, save: F) -> Option<Result<(), String>>
    where
        F: FnOnce(&Note, &[usize]) -> Result<(), String>,
    {
        let mut s = self.state.borrow_mut();
        let note = s.note.as_ref()?;
        let pages: Vec<usize> = match s.changed_pages() {
            Some(list) => list,
            None => (0..note.pages.len()).collect(),
        };
        let result = save(note, &pages);
        if result.is_ok() {
            s.mark_saved();
        }
        Some(result)
    }

    pub fn set_title(&self, title: &str) {
        let mut s = self.state.borrow_mut();
        if let Some(note) = &mut s.note {
            note.title = title.to_string();
        }
    }

    pub fn add_page(&self) -> Option<usize> {
        let (index, changed) = {
            let mut s = self.state.borrow_mut();
            let Some(note) = &mut s.note else {
                return None;
            };
            if note.kind != NoteKind::Paged {
                return None;
            }
            note.add_page();
            note.touch();
            let index = note.pages.len() - 1;
            s.layout = note.layout();
            s.push_undo(Action::AddPage { index });
            s.redo.clear();
            s.cache_dirty = true;
            s.go_to_page(index);
            (index, true)
        };
        if changed {
            self.area.queue_draw();
            emit_view(&self.state);
            notify_changed(&self.state);
        }
        Some(index)
    }

    /// Jump to a page by index, used by the page list.
    pub fn goto_page(&self, index: usize) {
        let target = {
            let s = self.state.borrow();
            if index >= s.layout.len() {
                return;
            }
            s.page_camera(index)
        };
        let Some(target) = target else {
            return;
        };
        self.glide_to(target);
    }

    /// Put a blank page next to the one on screen.
    pub fn insert_page(&self, before: bool) -> Option<usize> {
        let index = {
            let mut s = self.state.borrow_mut();
            if s.note.as_ref().map(|n| n.kind) != Some(NoteKind::Paged) {
                return None;
            }
            let current = s.current_page();
            let at = if before { current } else { current + 1 };
            let Some(note) = &mut s.note else {
                return None;
            };
            let (pattern, size) = note
                .pages
                .get(current)
                .map(|page| (page.pattern, note.page_size(current)))
                .unwrap_or((PaperPattern::Blank, (PAGE_WIDTH, PAGE_WIDTH * A4_RATIO)));
            let page = Page {
                strokes: Vec::new(),
                pattern,
            };
            let size = [size.0, size.1];
            note.insert_page(at, page.clone(), size);
            s.layout = note.layout();
            s.push_undo(Action::PageInsert {
                index: at,
                page,
                size,
            });
            s.redo.clear();
            s.mark_all_changed();
            s.invalidate_ink();
            s.rebuild_spatial();
            s.go_to_page(at);
            at
        };
        self.area.queue_draw();
        emit_view(&self.state);
        notify_changed(&self.state);
        Some(index)
    }

    /// Copy the page on screen, with fresh stroke ids so the copy can be
    /// selected and erased on its own.
    pub fn duplicate_page(&self) -> Option<usize> {
        let index = {
            let mut s = self.state.borrow_mut();
            if s.note.as_ref().map(|n| n.kind) != Some(NoteKind::Paged) {
                return None;
            }
            let current = s.current_page();
            let at = current + 1;
            let Some(note) = &mut s.note else {
                return None;
            };
            let source = note.pages.get(current)?;
            let mut copy = source.clone();
            for stroke in &mut copy.strokes {
                stroke.id = next_stroke_id();
            }
            let size = note.page_size(current);
            let size = [size.0, size.1];
            let source_top = note.page_tops().get(current).copied().unwrap_or(0.0);
            note.insert_page(at, copy.clone(), size);
            // The copy sits on its own sheet, so its ink moves with it.
            let copy_top = note.page_tops().get(at).copied().unwrap_or(source_top);
            note.shift_page_ink(at, copy_top - source_top);
            let copy = note.pages[at].clone();
            s.layout = note.layout();
            s.push_undo(Action::PageInsert {
                index: at,
                page: copy,
                size,
            });
            s.redo.clear();
            s.mark_all_changed();
            s.invalidate_ink();
            s.rebuild_spatial();
            s.go_to_page(at);
            at
        };
        self.area.queue_draw();
        emit_view(&self.state);
        notify_changed(&self.state);
        Some(index)
    }

    /// Remove the page on screen. The last page of a note cannot be removed.
    pub fn delete_page(&self) -> bool {
        {
            let mut s = self.state.borrow_mut();
            if s.note.as_ref().map(|n| n.kind) != Some(NoteKind::Paged) {
                return false;
            }
            let current = s.current_page();
            let Some(note) = &mut s.note else {
                return false;
            };
            let Some((page, size)) = note.remove_page(current) else {
                return false;
            };
            s.layout = note.layout();
            s.push_undo(Action::PageRemove {
                index: current,
                page,
                size,
            });
            s.redo.clear();
            s.mark_all_changed();
            s.invalidate_ink();
            s.rebuild_spatial();
            let next = current.min(s.layout.len().saturating_sub(1));
            s.go_to_page(next);
        };
        self.area.queue_draw();
        emit_view(&self.state);
        notify_changed(&self.state);
        true
    }

    /// Shift the page on screen up or down in the note.
    pub fn move_page(&self, delta: isize) -> bool {
        let moved = {
            let mut s = self.state.borrow_mut();
            if s.note.as_ref().map(|n| n.kind) != Some(NoteKind::Paged) {
                return false;
            }
            let current = s.current_page() as isize;
            let to = current + delta;
            let Some(note) = &mut s.note else {
                return false;
            };
            if to < 0 || to as usize >= note.pages.len() {
                return false;
            }
            let (from, to) = (current as usize, to as usize);
            if !note.move_page(from, to) {
                return false;
            }
            s.layout = note.layout();
            s.push_undo(Action::PageMove { from, to });
            s.redo.clear();
            s.mark_all_changed();
            s.invalidate_ink();
            s.rebuild_spatial();
            s.go_to_page(to);
            true
        };
        self.area.queue_draw();
        emit_view(&self.state);
        notify_changed(&self.state);
        moved
    }

    /// Change the paper of the page on screen, keeping the old one for undo.
    pub fn set_page_paper(&self, pattern: PaperPattern, size: PaperSize) -> bool {
        let changed = {
            let mut s = self.state.borrow_mut();
            if s.note.as_ref().map(|n| n.kind) != Some(NoteKind::Paged) {
                return false;
            }
            let current = s.current_page();
            let Some(note) = &mut s.note else {
                return false;
            };
            let Some(pattern_before) = note.pages.get(current).map(|page| page.pattern) else {
                return false;
            };
            let (w, h) = note.page_size(current);
            let previous = (pattern_before, [w, h]);
            let world = size.world();
            if pattern_before == pattern && (h - world[1]).abs() < 0.5 {
                return false;
            }
            note.pages[current].pattern = pattern;
            note.set_page_size(current, world);
            s.layout = note.layout();
            s.push_undo(Action::PagePaper {
                index: current,
                pattern,
                size: world,
                previous,
            });
            s.redo.clear();
            s.mark_all_changed();
            s.invalidate_ink();
            s.rebuild_spatial();
            true
        };
        self.area.queue_draw();
        emit_view(&self.state);
        notify_changed(&self.state);
        changed
    }

    /// The paper of the page on screen, for showing the current choice.
    pub fn page_paper(&self) -> Option<(usize, PaperPattern, PaperSize, usize)> {
        let s = self.state.borrow();
        let note = s.note.as_ref()?;
        if note.kind != NoteKind::Paged {
            return None;
        }
        let index = s.current_page();
        let page = note.pages.get(index)?;
        let size = note.page_size(index);
        Some((
            index,
            page.pattern,
            PaperSize::nearest([size.0, size.1]),
            note.pages.len(),
        ))
    }

    pub fn undo(&self) -> bool {
        let changed = {
            let mut s = self.state.borrow_mut();
            let action = match s.undo.pop() {
                Some(a) => a,
                None => return false,
            };
            let ok = s.apply_action(&action, false);
            if ok {
                s.sync_spatial_action(&action, false);
                s.damage_action(&action);
                s.mark_action_changed(&action);
                s.redo.push(action);
                if let Some(note) = &mut s.note {
                    note.touch();
                }
                s.layout = s.note.as_ref().map(|n| n.layout()).unwrap_or_default();
                s.prune_selection();
            }
            ok
        };
        if changed {
            self.area.queue_draw();
            emit_view(&self.state);
            notify_changed(&self.state);
        }
        changed
    }

    pub fn redo(&self) -> bool {
        let changed = {
            let mut s = self.state.borrow_mut();
            let action = match s.redo.pop() {
                Some(a) => a,
                None => return false,
            };
            let ok = s.apply_action(&action, true);
            if ok {
                s.sync_spatial_action(&action, true);
                s.damage_action(&action);
                s.mark_action_changed(&action);
                s.push_undo(action);
                if let Some(note) = &mut s.note {
                    note.touch();
                }
                s.layout = s.note.as_ref().map(|n| n.layout()).unwrap_or_default();
                s.prune_selection();
            }
            ok
        };
        if changed {
            self.area.queue_draw();
            emit_view(&self.state);
            notify_changed(&self.state);
        }
        changed
    }

    /// Whether one-finger touch pans the note instead of drawing.
    pub fn set_touch_pan(&self, on: bool) {
        self.state.borrow_mut().touch_pan = on;
    }

    /// The camera and zoom the note is viewed with, for remembering the spot.
    pub fn view_camera(&self) -> (f64, f64, f64) {
        let s = self.state.borrow();
        (s.camera.tx, s.camera.ty, s.camera.zoom)
    }

    /// Put the camera back where it was, without re-fitting the note.
    pub fn set_view_camera(&self, tx: f64, ty: f64, zoom: f64) {
        let mut s = self.state.borrow_mut();
        s.camera = Camera { tx, ty, zoom };
        s.needs_fit = false;
        s.damage = None;
        s.cache_dirty = true;
    }

    pub fn set_tool(&self, tool: Tool) {
        {
            let mut s = self.state.borrow_mut();
            s.tool = tool;
            if tool != Tool::Select {
                s.clear_selection();
            }
        }
        self.refresh_cursor();
        self.area.queue_draw();
    }

    /// Redraw the tool ring the window cursor shows.
    fn refresh_cursor(&self) {
        let s = self.state.borrow();
        s.update_cursor_icon(&self.area);
    }

    pub fn clear_selection(&self) {
        self.state.borrow_mut().clear_selection();
        self.area.queue_draw();
        emit_view(&self.state);
    }

    pub fn select_all(&self) {
        {
            let mut s = self.state.borrow_mut();
            let page = s.current_page();
            let Some(note) = &s.note else { return };
            let Some(page_data) = note.pages.get(page) else {
                return;
            };
            s.selection = page_data.strokes.iter().map(|stroke| stroke.id).collect();
            s.selection_page = if s.selection.is_empty() {
                None
            } else {
                Some(page)
            };
        }
        self.area.queue_draw();
        // The palette rings the colours the selection uses, so it has to hear
        // about a selection made without any pointer event.
        emit_view(&self.state);
    }

    pub fn copy_selection(&self) -> bool {
        let mut s = self.state.borrow_mut();
        let Some(page) = s.selection_page else {
            return false;
        };
        let Some(note) = &s.note else {
            return false;
        };
        let Some(page_data) = note.pages.get(page) else {
            return false;
        };
        let (ox, oy) = s.selection_origin(page);
        let strokes: Vec<Stroke> = page_data
            .strokes
            .iter()
            .filter(|stroke| s.selection.contains(&stroke.id))
            .map(|stroke| {
                let mut stroke = stroke.clone();
                for point in &mut stroke.points {
                    point.x -= ox;
                    point.y -= oy;
                }
                stroke
            })
            .collect();
        if strokes.is_empty() {
            return false;
        }
        s.clipboard = strokes;
        true
    }

    pub fn paste_clipboard(&self) -> bool {
        let changed = {
            let mut s = self.state.borrow_mut();
            if s.clipboard.is_empty() {
                return false;
            }
            let Some(note_ref) = &s.note else {
                return false;
            };
            let (sx, sy) = s
                .cursor
                .unwrap_or((s.width as f64 * 0.5, s.height as f64 * 0.5));
            let (wx, wy) = s.screen_to_world(sx, sy);
            let pointer_page = note_ref.page_at(&s.layout, wx, wy);
            let page = pointer_page.unwrap_or_else(|| s.current_page());
            let (ox, oy) = s.selection_origin(page);
            let Some(bounds) = clipboard_bounds(&s.clipboard) else {
                return false;
            };
            let target = s.layout.get(page).copied();
            let mut dx = if pointer_page == Some(page) {
                wx - (ox + bounds.x + bounds.w * 0.5)
            } else {
                24.0
            };
            let mut dy = if pointer_page == Some(page) {
                wy - (oy + bounds.y + bounds.h * 0.5)
            } else {
                24.0
            };
            if let Some(rect) = target {
                let world_bounds = Rect {
                    x: ox + bounds.x,
                    y: oy + bounds.y,
                    ..bounds
                };
                (dx, dy) = clamp_translation(world_bounds, rect, dx, dy);
            }
            let clipboard = s.clipboard.clone();
            let Some(note) = &mut s.note else {
                return false;
            };
            let Some(page_data) = note.pages.get_mut(page) else {
                return false;
            };
            let start = page_data.strokes.len();
            let mut items = Vec::with_capacity(clipboard.len());
            let mut ids = Vec::with_capacity(clipboard.len());
            for (offset, original) in clipboard.iter().enumerate() {
                let mut stroke = original.clone();
                stroke.id = next_stroke_id();
                for point in &mut stroke.points {
                    point.x += ox + dx;
                    point.y += oy + dy;
                }
                ids.push(stroke.id);
                items.push((start + offset, stroke.clone()));
                page_data.strokes.push(stroke);
            }
            note.touch();
            s.mark_page_changed(page);
            for (index, stroke) in &items {
                s.note_stroke_inserted(page, *index, stroke);
            }
            s.push_undo(Action::AddStrokes { page, items });
            s.redo.clear();
            s.selection = ids;
            s.selection_page = Some(page);
            s.invalidate_ink();
            true
        };
        if changed {
            self.area.queue_draw();
            emit_view(&self.state);
            notify_changed(&self.state);
        }
        changed
    }

    pub fn delete_selection(&self) -> bool {
        let changed = {
            let mut s = self.state.borrow_mut();
            let Some(page) = s.selection_page else {
                return false;
            };
            let ids = s.selection.clone();
            let Some(note) = &mut s.note else {
                return false;
            };
            let Some(page_data) = note.pages.get_mut(page) else {
                return false;
            };
            let mut items = Vec::new();
            for (index, stroke) in page_data.strokes.iter().enumerate() {
                if ids.contains(&stroke.id) {
                    items.push((index, stroke.clone()));
                }
            }
            if items.is_empty() {
                return false;
            }
            page_data.strokes.retain(|stroke| !ids.contains(&stroke.id));
            note.touch();
            s.mark_page_changed(page);
            for (_, stroke) in &items {
                s.note_stroke_removed(page, stroke.id);
            }
            s.push_undo(Action::Erase { page, items });
            s.redo.clear();
            s.clear_selection();
            s.invalidate_ink();
            true
        };
        if changed {
            self.area.queue_draw();
            emit_view(&self.state);
            notify_changed(&self.state);
        }
        changed
    }

    pub fn cut_selection(&self) -> bool {
        if !self.copy_selection() {
            return false;
        }
        self.delete_selection()
    }

    pub fn set_color(&self, color: &str) {
        self.state.borrow_mut().color = color.to_string();
    }

    /// Give the selected strokes a new color. Returns false when nothing changed.
    pub fn recolor_selection(&self, color: &str, highlighter: bool) -> bool {
        let changed = self
            .state
            .borrow_mut()
            .recolor_selection(color, highlighter);
        if changed {
            self.area.queue_draw();
            emit_view(&self.state);
            notify_changed(&self.state);
        }
        changed
    }

    /// Whether the selection holds a stroke in this colour and tool group.
    pub fn selection_has_color(&self, color: &str, highlighter: bool) -> bool {
        self.state.borrow().selection_has_color(color, highlighter)
    }

    pub fn set_pen_size(&self, size: f64) {
        self.state.borrow_mut().pen_size = size;
        self.refresh_cursor();
    }

    pub fn set_highlighter_size(&self, size: f64) {
        self.state.borrow_mut().highlighter_size = size;
        self.refresh_cursor();
    }

    pub fn set_eraser_size(&self, size: f64) {
        self.state.borrow_mut().eraser_size = size;
        self.refresh_cursor();
    }

    pub fn set_shape_kind(&self, kind: ShapeKind) {
        self.state.borrow_mut().shape_kind = kind;
    }

    pub fn set_shape_filled(&self, on: bool) {
        self.state.borrow_mut().shape_filled = on;
    }

    /// Make the eraser leave pen ink alone and only take highlighter marks.
    pub fn set_eraser_marker_only(&self, on: bool) {
        let mut s = self.state.borrow_mut();
        s.eraser_marker_only = on;
    }

    pub fn set_shift_down(&self, down: bool) {
        self.state.borrow_mut().shift_down = down;
    }

    pub fn set_space_down(&self, down: bool) {
        self.state.borrow_mut().space_down = down;
        self.refresh_cursor();
    }

    /// Handle a button that a Bluetooth pen reports as a keyboard key.
    pub fn stylus_key_down(&self, key: u32) {
        self.stylus_aux_button(synthetic_button(key), true);
    }

    pub fn stylus_key_up(&self, key: u32) {
        self.stylus_aux_button(synthetic_button(key), false);
    }

    pub fn stylus_key_held(&self, key: u32) -> bool {
        self.state
            .borrow()
            .stylus_buttons
            .contains(&synthetic_button(key))
    }

    /// Handle a barrel button reported by a separate Bluetooth pen device.
    pub fn stylus_mouse_button(&self, button: u32, pressed: bool) {
        self.stylus_aux_button(button, pressed);
    }

    fn stylus_aux_button(&self, button: u32, pressed: bool) {
        {
            let mut s = self.state.borrow_mut();
            if pressed {
                if !s.stylus_buttons.contains(&button) {
                    s.stylus_buttons.push(button);
                }
            } else {
                s.stylus_buttons.retain(|held| *held != button);
            }
            s.stylus_tool = stylus_tool_for_buttons(&s.stylus_buttons);
        }
        self.area.queue_draw();
    }

    pub fn zoom_in(&self) {
        self.zoom_by(1.2);
    }

    pub fn zoom_out(&self) {
        self.zoom_by(1.0 / 1.2);
    }

    pub fn zoom_reset(&self) {
        let (sx, sy) = self.view_center();
        self.zoom_target(|base| zoomed_camera(base, 1.0, sx, sy));
    }

    /// Set the zoom the view is heading for and let the tick callback ease the
    /// camera there, so a button press never costs a full re-render.
    fn zoom_by(&self, factor: f64) {
        let (sx, sy) = self.view_center();
        self.zoom_target(|base| zoomed_camera(base, base.zoom * factor, sx, sy));
    }

    fn zoom_target(&self, next: impl FnOnce(Camera) -> Camera) {
        {
            let mut s = self.state.borrow_mut();
            // Repeated clicks compound on the target, not on the frame the
            // interpolation has reached so far.
            let base = if s.anim.is_zooming {
                s.anim.target
            } else {
                s.camera
            };
            s.anim.target = next(base);
            s.anim.velocity = (0.0, 0.0);
            s.anim.last_tick = None;
        }
        arm_zoom_debounce(&self.area, &self.state);
        ensure_camera_tick(&self.area, &self.state);
        self.area.queue_draw();
        emit_view(&self.state);
    }

    pub fn fit(&self) {
        {
            let mut s = self.state.borrow_mut();
            s.fit_camera();
            s.cache_dirty = true;
        }
        self.refresh_cursor();
        self.area.queue_draw();
        emit_view(&self.state);
    }

    pub fn step_page(&self, delta: isize) {
        let target = {
            let s = self.state.borrow();
            let current = s.current_page() as isize;
            let count = s.layout.len() as isize;
            if count == 0 {
                return;
            }
            let next = (current + delta).clamp(0, count - 1) as usize;
            s.page_camera(next)
        };
        let Some(target) = target else {
            return;
        };
        self.glide_to(target);
    }

    /// Move the view toward `target` on the next frames instead of jumping.
    fn glide_to(&self, target: Camera) {
        {
            let mut s = self.state.borrow_mut();
            s.anim.target = target;
            s.anim.velocity = (0.0, 0.0);
            s.anim.last_tick = None;
        }
        ensure_camera_tick(&self.area, &self.state);
        self.area.queue_draw();
        emit_view(&self.state);
    }

    pub fn view_info(&self) -> ViewInfo {
        self.state.borrow().view_info()
    }

    /// Last pointer position in canvas coordinates (or the view center).
    pub fn pointer_position(&self) -> (f64, f64) {
        let s = self.state.borrow();
        s.cursor
            .unwrap_or((s.width as f64 / 2.0, s.height as f64 / 2.0))
    }

    fn view_center(&self) -> (f64, f64) {
        let s = self.state.borrow();
        (s.width as f64 / 2.0, s.height as f64 / 2.0)
    }
}

/// The page an action touched, when the action is about one page's ink.
fn action_page(action: &Action) -> Option<usize> {
    match action {
        Action::AddStroke { page, .. }
        | Action::Erase { page, .. }
        | Action::AddStrokes { page, .. }
        | Action::MoveStrokes { page, .. }
        | Action::RecolorStrokes { page, .. } => Some(*page),
        Action::AddPage { .. }
        | Action::PageInsert { .. }
        | Action::PageRemove { .. }
        | Action::PageMove { .. }
        | Action::PagePaper { .. } => None,
    }
}

impl State {
    /// Cancel a damage region by overlaying the freshly rendered scene: used
    /// when only a few strokes changed and the whole frame should not be redone.
    /// The camera looks the current strokes up by id, so it works for undo and
    /// redo alike.
    fn damage_action(&mut self, action: &Action) {
        let Some(note) = &self.note else {
            self.invalidate_ink();
            return;
        };
        let mut rects: Vec<Rect> = Vec::new();
        let pad_zoom = self.camera.zoom;
        let mut moved: Vec<Rect> = Vec::new();
        let mut add = |stroke: &Stroke| {
            if let Some(bounds) = stroke_bounds(stroke) {
                let pad = stroke.width + 2.0 / pad_zoom;
                rects.push(Rect {
                    x: bounds.x - pad,
                    y: bounds.y - pad,
                    w: bounds.w + pad * 2.0,
                    h: bounds.h + pad * 2.0,
                });
            }
        };
        match action {
            Action::AddStroke {
                page,
                index,
                stroke,
            } => {
                add(stroke);
                // The restored stroke sits where it was removed from.
                if let Some(p) = note.pages.get(*page) {
                    if let Some(s) = p.strokes.get(*index) {
                        add(s);
                    }
                }
            }
            Action::Erase { page, items } | Action::AddStrokes { page, items } => {
                for (index, stroke) in items {
                    add(stroke);
                    if let Some(p) = note.pages.get(*page) {
                        if let Some(s) = p.strokes.get(*index) {
                            add(s);
                        }
                    }
                }
            }
            Action::MoveStrokes { page, ids, dx, dy } => {
                if let Some(p) = note.pages.get(*page) {
                    for stroke in p.strokes.iter().filter(|s| ids.contains(&s.id)) {
                        add(stroke);
                        let pad = stroke.width + 2.0 / pad_zoom;
                        let (ax, ay) = (-*dx, -*dy);
                        if let Some(bounds) = stroke_bounds(stroke) {
                            // Cover both the before and after positions.
                            let other = Rect {
                                x: bounds.x - pad + ax,
                                y: bounds.y - pad + ay,
                                w: bounds.w + pad * 2.0,
                                h: bounds.h + pad * 2.0,
                            };
                            moved.push(other);
                        }
                    }
                }
            }
            Action::RecolorStrokes { page, previous, .. } => {
                if let Some(p) = note.pages.get(*page) {
                    for stroke in p
                        .strokes
                        .iter()
                        .filter(|s| previous.iter().any(|(id, _)| *id == s.id))
                    {
                        add(stroke);
                    }
                }
            }
            Action::AddPage { .. }
            | Action::PageInsert { .. }
            | Action::PageRemove { .. }
            | Action::PageMove { .. }
            | Action::PagePaper { .. } => {
                // Whole-sheet changes move the layout, so the frame is rebuilt
                // instead of patching a region.
                self.invalidate_ink();
                return;
            }
        }
        rects.extend(moved);
        // The tiles the action's ink overlaps are the only ones that have to be
        // rasterised again, in either direction of the undo.
        if let Some(page) = action_page(action) {
            for rect in &rects {
                self.invalidate_tiles(page, *rect);
            }
        }
        match rects.into_iter().reduce(union_rect) {
            Some(rect) => self.damage_world(rect),
            None => self.invalidate_ink(),
        }
    }

    fn apply_action(&mut self, action: &Action, forward: bool) -> bool {
        let Some(note) = &mut self.note else {
            return false;
        };
        match action {
            Action::AddStroke {
                page,
                index,
                stroke,
            } => {
                let Some(p) = note.pages.get_mut(*page) else {
                    return false;
                };
                if forward {
                    let at = (*index).min(p.strokes.len());
                    p.strokes.insert(at, stroke.clone());
                } else {
                    if let Some(pos) = p.strokes.iter().position(|s| s.id == stroke.id) {
                        p.strokes.remove(pos);
                    } else {
                        return false;
                    }
                }
                true
            }
            Action::Erase { page, items } => {
                let Some(p) = note.pages.get_mut(*page) else {
                    return false;
                };
                if forward {
                    for (_, stroke) in items.iter().rev() {
                        if let Some(pos) = p.strokes.iter().position(|s| s.id == stroke.id) {
                            p.strokes.remove(pos);
                        }
                    }
                } else {
                    for (index, stroke) in items {
                        let at = (*index).min(p.strokes.len());
                        p.strokes.insert(at, stroke.clone());
                    }
                }
                true
            }
            Action::AddPage { index } => {
                if forward {
                    if note.kind != NoteKind::Paged {
                        return false;
                    }
                    while note.pages.len() <= *index {
                        note.pages.push(Page::default());
                        note.page_sizes.push([PAGE_WIDTH, PAGE_WIDTH * A4_RATIO]);
                    }
                } else {
                    if *index + 1 != note.pages.len() {
                        return false;
                    }
                    note.pages.pop();
                    note.page_sizes.pop();
                }
                true
            }
            Action::PageInsert { index, page, size } => {
                if forward {
                    note.insert_page(*index, page.clone(), *size);
                } else if note.pages.get(*index).map(|p| p.strokes.is_empty()) == Some(true) {
                    note.pages.remove(*index);
                    if *index < note.page_sizes.len() {
                        note.page_sizes.remove(*index);
                    }
                } else {
                    return false;
                }
                true
            }
            Action::PageRemove { index, page, size } => {
                if forward {
                    if note.remove_page(*index).is_none() {
                        return false;
                    }
                } else {
                    note.insert_page(*index, page.clone(), *size);
                }
                true
            }
            Action::PageMove { from, to } => {
                let (from, to) = if forward { (*from, *to) } else { (*to, *from) };
                note.move_page(from, to)
            }
            Action::PagePaper {
                index,
                pattern,
                size,
                previous,
            } => {
                let (pattern, size) = if forward {
                    (*pattern, *size)
                } else {
                    *previous
                };
                let Some(page) = note.pages.get_mut(*index) else {
                    return false;
                };
                page.pattern = pattern;
                note.set_page_size(*index, size);
                true
            }
            Action::AddStrokes { page, items } => {
                let Some(p) = note.pages.get_mut(*page) else {
                    return false;
                };
                if forward {
                    for (index, stroke) in items {
                        let at = (*index).min(p.strokes.len());
                        p.strokes.insert(at, stroke.clone());
                    }
                } else {
                    for (_, stroke) in items {
                        if let Some(pos) = p.strokes.iter().position(|s| s.id == stroke.id) {
                            p.strokes.remove(pos);
                        } else {
                            return false;
                        }
                    }
                }
                true
            }
            Action::MoveStrokes { page, ids, dx, dy } => {
                let Some(p) = note.pages.get_mut(*page) else {
                    return false;
                };
                let (dx, dy) = if forward { (*dx, *dy) } else { (-*dx, -*dy) };
                let mut found = false;
                for stroke in &mut p.strokes {
                    if !ids.contains(&stroke.id) {
                        continue;
                    }
                    found = true;
                    for point in &mut stroke.points {
                        point.x += dx;
                        point.y += dy;
                    }
                }
                found
            }
            Action::RecolorStrokes {
                page,
                color,
                previous,
            } => {
                let Some(p) = note.pages.get_mut(*page) else {
                    return false;
                };
                let mut found = false;
                for stroke in &mut p.strokes {
                    let Some((_, old)) = previous.iter().find(|(id, _)| *id == stroke.id) else {
                        continue;
                    };
                    found = true;
                    stroke.color = if forward { color.clone() } else { old.clone() };
                }
                found
            }
        }
    }
}

fn notify_changed(state: &Rc<RefCell<State>>) {
    let cb = state.borrow().on_changed.clone();
    if let Some(cb) = cb {
        cb();
    }
}

fn emit_view(state: &Rc<RefCell<State>>) {
    let (cb, info) = {
        let s = state.borrow();
        (s.on_view.clone(), s.view_info())
    };
    if let Some(cb) = cb {
        cb(info);
    }
}

/// Maps currently held stylus barrel buttons to a temporary tool.
/// GDK reports the main barrel button as middle (2) and the second one as
/// secondary (3); a third button is reported as 8. Unknown buttons erase.
fn synthetic_button(key: u32) -> u32 {
    0x8000_0000 | key
}

fn stylus_tool_for_buttons(buttons: &[u32]) -> Option<Tool> {
    if buttons.contains(&2) {
        Some(Tool::Eraser)
    } else if buttons.contains(&3) || buttons.contains(&8) || buttons.len() >= 2 {
        Some(Tool::Hand)
    } else if !buttons.is_empty() {
        Some(Tool::Eraser)
    } else {
        None
    }
}

fn stylus_tool_for_event_state(state: gdk::ModifierType) -> Option<Tool> {
    if state.contains(gdk::ModifierType::BUTTON2_MASK) {
        Some(Tool::Eraser)
    } else if state.contains(gdk::ModifierType::BUTTON3_MASK) {
        Some(Tool::Hand)
    } else {
        None
    }
}

fn select_click(s: &mut State, x: f64, y: f64, additive: bool) {
    let (wx, wy) = s.screen_to_world(x, y);
    let Some(note) = &s.note else {
        return;
    };
    let Some(page) = note.page_at(&s.layout, wx, wy) else {
        if !additive {
            s.selection.clear();
            s.selection_page = None;
        }
        return;
    };
    if s.selection_page != Some(page) {
        s.selection.clear();
        s.selection_page = None;
    }
    let bounds = selection_bounds(note, page, &s.selection);
    let zoom = s.camera.zoom;
    let hit = s.stroke_at(page, wx, wy, zoom);
    if let Some(id) = hit.map(|index| note.pages[page].strokes[index].id) {
        if additive {
            if let Some(position) = s.selection.iter().position(|selected| *selected == id) {
                s.selection.remove(position);
            } else {
                s.selection.push(id);
            }
        } else if !s.selection.contains(&id) {
            s.selection = vec![id];
        }
        s.selection_page = if s.selection.is_empty() {
            None
        } else {
            Some(page)
        };
    } else {
        let inside = bounds
            .map(|bounds| expanded_contains(bounds, wx, wy, 6.0 / s.camera.zoom))
            .unwrap_or(false);
        if !additive && !inside {
            s.selection.clear();
            s.selection_page = None;
        }
    }
}

fn pointer_down(s: &mut State, x: f64, y: f64, pressure: f64, additive: bool) {
    if s.note.is_none() || !matches!(&s.interaction, Interaction::None) {
        return;
    }
    s.sync_spatial();
    let tool = s.active_tool();
    if s.space_down || tool == Tool::Hand {
        s.interaction = Interaction::Pan {
            start: (x, y),
            camera: s.camera,
        };
        // A new gesture takes over from whatever the view was easing toward.
        s.anim.velocity = (0.0, 0.0);
        s.anim.target = s.camera;
        return;
    }
    if tool == Tool::Eraser {
        s.clear_selection();
    }
    let (wx, wy) = s.screen_to_world(x, y);
    let Some(note) = &s.note else {
        return;
    };
    let Some(page) = note.page_at(&s.layout, wx, wy) else {
        if tool == Tool::Select {
            s.clear_selection();
        }
        return;
    };
    let (cx, cy) = note.clamp_to_page(&s.layout, page, wx, wy);
    match tool {
        Tool::Pen | Tool::Highlighter => {
            let tool = if tool == Tool::Pen {
                StrokeTool::Pen
            } else {
                StrokeTool::Highlighter
            };
            let width = if tool == StrokeTool::Pen {
                s.pen_size
            } else {
                s.highlighter_size
            };
            let stroke = Stroke {
                id: next_stroke_id(),
                tool,
                color: s.color.clone(),
                width,
                points: vec![Point {
                    x: cx,
                    y: cy,
                    p: pressure,
                }],
                shape: None,
                filled: false,
            };
            s.interaction = Interaction::Stroke { page, stroke };
        }
        Tool::Eraser => {
            let radius = s.eraser_size / 2.0 / s.camera.zoom;
            let hit = s.erase_hits(page, wx, wy, radius);
            s.interaction = Interaction::Erase { page, hit };
        }
        Tool::Shape => {
            s.interaction = Interaction::Shape {
                page,
                start: (cx, cy),
                current: (cx, cy),
            };
        }
        Tool::Select => {
            if s.selection_page != Some(page) {
                s.selection.clear();
                s.selection_page = None;
            }
            let bounds = selection_bounds(note, page, &s.selection);
            let zoom = s.camera.zoom;
            let hit = s
                .stroke_at(page, wx, wy, zoom)
                .map(|index| note.pages[page].strokes[index].id);
            if let Some(id) = hit {
                let was_selected = s.selection.contains(&id);
                if additive {
                    if was_selected {
                        s.selection.retain(|selected| *selected != id);
                        if s.selection.is_empty() {
                            s.selection_page = None;
                        }
                        return;
                    }
                    s.selection.push(id);
                } else if !was_selected {
                    s.selection = vec![id];
                }
                s.selection_page = Some(page);
                let ids = s.selection.clone();
                let originals: Vec<(usize, Stroke)> = note.pages[page]
                    .strokes
                    .iter()
                    .enumerate()
                    .filter(|(_, stroke)| ids.contains(&stroke.id))
                    .map(|(index, stroke)| (index, stroke.clone()))
                    .collect();
                s.interaction = Interaction::MoveSelection {
                    page,
                    start: (wx, wy),
                    delta: (0.0, 0.0),
                    moved: false,
                    ids,
                    originals,
                };
            } else {
                let inside_selection = !additive
                    && bounds
                        .map(|bounds| expanded_contains(bounds, wx, wy, 6.0 / s.camera.zoom))
                        .unwrap_or(false);
                if inside_selection {
                    let ids = s.selection.clone();
                    let originals: Vec<(usize, Stroke)> = note.pages[page]
                        .strokes
                        .iter()
                        .enumerate()
                        .filter(|(_, stroke)| ids.contains(&stroke.id))
                        .map(|(index, stroke)| (index, stroke.clone()))
                        .collect();
                    s.interaction = Interaction::MoveSelection {
                        page,
                        start: (wx, wy),
                        delta: (0.0, 0.0),
                        moved: false,
                        ids,
                        originals,
                    };
                } else {
                    if !additive {
                        s.clear_selection();
                    }
                    s.interaction = Interaction::Select {
                        page,
                        current: (wx, wy),
                        additive,
                        path: vec![(wx, wy)],
                    };
                }
            }
        }
        Tool::Hand => {}
    }
}

fn pointer_move(s: &mut State, x: f64, y: f64, pressure: f64) {
    let (wx, wy) = s.screen_to_world(x, y);
    s.sync_spatial();
    match &mut s.interaction {
        Interaction::Stroke { page, stroke } => {
            let Some(note) = &s.note else {
                return;
            };
            let (cx, cy) = note.clamp_to_page(&s.layout, *page, wx, wy);
            let last = stroke.points.last().copied();
            let add = match last {
                None => true,
                Some(p) => {
                    let dx = cx - p.x;
                    let dy = cy - p.y;
                    dx * dx + dy * dy > 0.35 * 0.35 || (pressure - p.p).abs() > 0.03
                }
            };
            if add {
                stroke.points.push(Point {
                    x: cx,
                    y: cy,
                    p: pressure,
                });
            }
        }
        Interaction::Erase { page, hit } => {
            let radius = s.eraser_size / 2.0 / s.camera.zoom;
            let page = *page;
            // Only the few cells under the eraser are inspected: the grid
            // already discarded the rest of the page.
            let strokes = s
                .note
                .as_ref()
                .and_then(|note| note.pages.get(page))
                .map(|page_data| page_data.strokes.as_slice());
            if let Some(strokes) = strokes {
                let mut query = PageQuery {
                    index: &s.spatial,
                    order: s.page_order.get(page),
                    scratch: s.spatial_scratch.borrow_mut(),
                    page,
                };
                for index in query.erase_hits(strokes, (wx, wy), radius, s.eraser_marker_only) {
                    if !hit.contains(&index) {
                        hit.push(index);
                    }
                }
            }
        }
        Interaction::Select { current, path, .. } => {
            *current = (wx, wy);
            // Only keep points that add shape to the lasso, so a slow drag does
            // not fill it with thousands of near-identical vertices.
            let coarse = 2.0 / s.camera.zoom;
            let far = path
                .last()
                .map(|last| (wx - last.0).hypot(wy - last.1) > coarse)
                .unwrap_or(true);
            if far {
                path.push((wx, wy));
            }
        }
        Interaction::Shape {
            page,
            start,
            current,
        } => {
            let Some(note) = &s.note else {
                return;
            };
            // The preview lives in the overlay, so the cached scene stays valid
            // and the whole canvas does not have to be redrawn per motion event.
            let (cx, cy) = note.clamp_to_page(&s.layout, *page, wx, wy);
            *current = if s.shift_down {
                snap_shape_point(s.shape_kind, *start, (cx, cy))
            } else {
                (cx, cy)
            };
        }
        Interaction::MoveSelection {
            page,
            start,
            delta,
            moved,
            ids: _,
            originals,
        } => {
            let page_index = *page;
            let mut dx = wx - start.0;
            let mut dy = wy - start.1;
            let threshold = 2.5 / s.camera.zoom;
            if !*moved && dx * dx + dy * dy < threshold * threshold {
                return;
            }
            *moved = true;
            if let Some(rect) = s.layout.get(page_index).copied() {
                if let Some(bounds) = originals
                    .iter()
                    .filter_map(|(_, stroke)| stroke_bounds(stroke))
                    .reduce(union_rect)
                {
                    (dx, dy) = clamp_translation(bounds, rect, dx, dy);
                }
            }
            // The strokes are placed at the absolute offset from where the
            // drag started, so the index only has to move by the step since
            // the previous motion event.
            let (step_x, step_y) = (dx - delta.0, dy - delta.1);
            *delta = (dx, dy);
            let zoom = s.camera.zoom;
            if let Some(note) = &mut s.note {
                if let Some(page_data) = note.pages.get_mut(page_index) {
                    let mut moved = Vec::with_capacity(originals.len());
                    // Both the position the stroke has in the cache and the one
                    // it is about to take have to be repainted. Only damaging
                    // the drag origin would leave the previous frame's position
                    // behind whenever the drag doubles back.
                    let mut damage: Vec<Rect> = Vec::with_capacity(originals.len() * 2);
                    for (index, original) in originals.iter() {
                        if let Some(stroke) = page_data.strokes.get_mut(*index) {
                            if let Some(rect) = stroke_damage_bounds(stroke, zoom) {
                                damage.push(rect);
                            }
                            stroke.points = original
                                .points
                                .iter()
                                .map(|point| Point {
                                    x: point.x + dx,
                                    y: point.y + dy,
                                    p: point.p,
                                })
                                .collect();
                            if let Some(rect) = stroke_damage_bounds(stroke, zoom) {
                                damage.push(rect);
                            }
                            moved.push(stroke.clone());
                        }
                    }
                    // Only the moved strokes lost their path; leave the rest of
                    // the page cached.
                    for stroke in &moved {
                        s.path_cache.remove(&stroke.id);
                        s.spatial.move_stroke(page_index, stroke.id, step_x, step_y);
                    }
                    for rect in damage {
                        // The tile the stroke left and the one it arrived in
                        // are the only bitmaps that have to be redrawn.
                        s.invalidate_tiles(page_index, rect);
                        s.damage_world(rect);
                    }
                    s.mark_page_changed(page_index);
                }
            } else {
                s.cache_dirty = true;
            }
        }
        Interaction::Pan { start, camera } => {
            s.camera.tx = camera.tx + (x - start.0);
            s.camera.ty = camera.ty + (y - start.1);
            s.anim.target = s.camera;
            s.cache_dirty = true;
        }
        Interaction::Pinch { .. } | Interaction::None => {}
    }
}

fn pointer_up(s: &mut State, x: f64, y: f64, _pressure: f64) -> bool {
    let interaction = std::mem::replace(&mut s.interaction, Interaction::None);
    match interaction {
        Interaction::Stroke { page, mut stroke } => {
            if stroke.points.len() == 1 {
                let p = stroke.points[0].clone();
                stroke.points.push(Point {
                    x: p.x + 0.01,
                    y: p.y + 0.01,
                    p: p.p,
                });
            }
            let Some(note) = &mut s.note else {
                return false;
            };
            let Some(page_data) = note.pages.get_mut(page) else {
                return false;
            };
            let index = page_data.strokes.len();
            page_data.strokes.push(stroke.clone());
            note.touch();
            let added = stroke.clone();
            s.mark_page_changed(page);
            s.note_stroke_inserted(page, index, &added);
            s.push_undo(Action::AddStroke {
                page,
                index,
                stroke,
            });
            s.redo.clear();
            s.damage_stroke(&added);
            true
        }
        Interaction::Erase { page, mut hit } => {
            let (wx, wy) = s.screen_to_world(x, y);
            let radius = s.eraser_size / 2.0 / s.camera.zoom;
            let new_hits = s.erase_hits(page, wx, wy, radius);
            for index in new_hits {
                if !hit.contains(&index) {
                    hit.push(index);
                }
            }
            if hit.is_empty() {
                s.cache_dirty = true;
                return false;
            }
            let Some(note) = &mut s.note else {
                return false;
            };
            let Some(page_data) = note.pages.get_mut(page) else {
                return false;
            };
            hit.sort_unstable();
            hit.dedup();
            let mut items = Vec::new();
            for index in hit.iter().rev() {
                if *index < page_data.strokes.len() {
                    items.push((*index, page_data.strokes.remove(*index)));
                }
            }
            items.sort_by_key(|(i, _)| *i);
            if items.is_empty() {
                return false;
            }
            note.touch();
            let mut damage: Option<Rect> = None;
            for (_, stroke) in &items {
                if let Some(bounds) = stroke_bounds(stroke) {
                    let pad = stroke.width + 2.0 / s.camera.zoom;
                    let d = Rect {
                        x: bounds.x - pad,
                        y: bounds.y - pad,
                        w: bounds.w + pad * 2.0,
                        h: bounds.h + pad * 2.0,
                    };
                    damage = Some(match damage {
                        Some(current) => union_rect(current, d),
                        None => d,
                    });
                }
            }
            for (_, stroke) in &items {
                s.note_stroke_removed(page, stroke.id);
            }
            s.mark_page_changed(page);
            s.push_undo(Action::Erase { page, items });
            s.redo.clear();
            match damage {
                Some(d) => s.damage_world(d),
                None => s.invalidate_ink(),
            }
            true
        }
        Interaction::Shape {
            page,
            start,
            current,
        } => {
            let scale = s.camera.zoom.max(0.01);
            let dx = current.0 - start.0;
            let dy = current.1 - start.1;
            if (dx * dx + dy * dy).sqrt() * scale < 3.0 {
                s.cache_dirty = true;
                return false;
            }
            let stroke = Stroke {
                id: next_stroke_id(),
                tool: StrokeTool::Pen,
                color: s.color.clone(),
                width: s.pen_size,
                points: vec![
                    Point {
                        x: start.0,
                        y: start.1,
                        p: 0.5,
                    },
                    Point {
                        x: current.0,
                        y: current.1,
                        p: 0.5,
                    },
                ],
                shape: Some(s.shape_kind),
                filled: s.shape_filled,
            };
            let Some(note) = &mut s.note else {
                return false;
            };
            let Some(page_data) = note.pages.get_mut(page) else {
                return false;
            };
            let index = page_data.strokes.len();
            page_data.strokes.push(stroke.clone());
            note.touch();
            let added = stroke.clone();
            s.mark_page_changed(page);
            s.note_stroke_inserted(page, index, &added);
            s.push_undo(Action::AddStroke {
                page,
                index,
                stroke,
            });
            s.redo.clear();
            s.damage_stroke(&added);
            true
        }
        Interaction::Select {
            page,
            additive,
            path,
            ..
        } => {
            let path = path.clone();
            let threshold = 3.0 / s.camera.zoom;
            let rect = lasso_bounds(&path);
            if rect.w >= threshold || rect.h >= threshold {
                // Only the strokes whose cells the lasso box covers are
                // considered, then each candidate is lasso tested exactly.
                let candidates = s.page_query(page).in_rect(rect);
                let ids: Vec<u64> = {
                    let Some(note) = &s.note else {
                        return false;
                    };
                    let Some(page_data) = note.pages.get(page) else {
                        return false;
                    };
                    candidates
                        .iter()
                        .filter_map(|position| page_data.strokes.get(*position))
                        .filter(|stroke| lasso_hits(stroke, &path))
                        .map(|stroke| stroke.id)
                        .collect()
                };
                if additive {
                    for id in ids {
                        if !s.selection.contains(&id) {
                            s.selection.push(id);
                        }
                    }
                } else {
                    s.selection = ids;
                }
                s.selection_page = if s.selection.is_empty() {
                    None
                } else {
                    Some(page)
                };
            }
            false
        }
        Interaction::MoveSelection {
            page,
            moved,
            delta,
            ids,
            ..
        } => {
            if !moved {
                return false;
            }
            if let Some(note) = &mut s.note {
                note.touch();
            }
            s.mark_page_changed(page);
            s.push_undo(Action::MoveStrokes {
                page,
                ids,
                dx: delta.0,
                dy: delta.1,
            });
            s.redo.clear();
            s.invalidate_ink();
            true
        }
        Interaction::Pan { .. } => {
            s.cache_dirty = true;
            false
        }
        Interaction::Pinch { .. } | Interaction::None => false,
    }
}

fn stroke_hit(stroke: &Stroke, x: f64, y: f64, threshold: f64) -> bool {
    let t2 = threshold * threshold;
    if stroke.points.is_empty() {
        return false;
    }
    if let Some(kind) = stroke.shape {
        if shape_contains(kind, &stroke.points, x, y) {
            return true;
        }
        return shape_segments(kind, &stroke.points)
            .iter()
            .any(|seg| segment_dist2(seg.0 .0, seg.0 .1, seg.1 .0, seg.1 .1, x, y) <= t2);
    }
    if stroke.points.len() == 1 {
        let p = &stroke.points[0];
        return (p.x - x).powi(2) + (p.y - y).powi(2) <= t2;
    }
    for pair in stroke.points.windows(2) {
        if segment_dist2(pair[0].x, pair[0].y, pair[1].x, pair[1].y, x, y) <= t2 {
            return true;
        }
    }
    false
}

fn segment_dist2(x1: f64, y1: f64, x2: f64, y2: f64, x: f64, y: f64) -> f64 {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-12 {
        return (x - x1).powi(2) + (y - y1).powi(2);
    }
    let t = (((x - x1) * dx + (y - y1) * dy) / len2).clamp(0.0, 1.0);
    let px = x1 + t * dx;
    let py = y1 + t * dy;
    (x - px).powi(2) + (y - py).powi(2)
}

fn stroke_bounds(stroke: &Stroke) -> Option<Rect> {
    let first = stroke.points.first()?;
    let margin = stroke_max_half_width(stroke);
    let mut min_x = first.x - margin;
    let mut max_x = first.x + margin;
    let mut min_y = first.y - margin;
    let mut max_y = first.y + margin;
    for point in &stroke.points[1..] {
        min_x = min_x.min(point.x - margin);
        max_x = max_x.max(point.x + margin);
        min_y = min_y.min(point.y - margin);
        max_y = max_y.max(point.y + margin);
    }
    Some(Rect {
        x: min_x,
        y: min_y,
        w: max_x - min_x,
        h: max_y - min_y,
    })
}

/// Bounds of a stroke padded for its width and the antialiasing fringe, which
/// is the region a repaint has to cover.
fn stroke_damage_bounds(stroke: &Stroke, zoom: f64) -> Option<Rect> {
    let bounds = stroke_bounds(stroke)?;
    let pad = stroke.width + 2.0 / zoom;
    Some(Rect {
        x: bounds.x - pad,
        y: bounds.y - pad,
        w: bounds.w + pad * 2.0,
        h: bounds.h + pad * 2.0,
    })
}

fn stroke_intersects_rect(stroke: &Stroke, rect: Rect) -> bool {
    let Some(bounds) = stroke_bounds(stroke) else {
        return false;
    };
    if !bounds.intersects(rect.x, rect.y, rect.w, rect.h) {
        return false;
    }
    if let Some(kind) = stroke.shape {
        // A marquee inside the shape, or around the whole shape, still selects it.
        if shape_contains(
            kind,
            &stroke.points,
            rect.x + rect.w * 0.5,
            rect.y + rect.h * 0.5,
        ) {
            return true;
        }
        if rect.x <= bounds.x
            && rect.y <= bounds.y
            && rect.x + rect.w >= bounds.x + bounds.w
            && rect.y + rect.h >= bounds.y + bounds.h
        {
            return true;
        }
        return shape_segments(kind, &stroke.points)
            .iter()
            .any(|seg| segment_rect_intersects(seg.0 .0, seg.0 .1, seg.1 .0, seg.1 .1, rect));
    }
    if stroke.points.len() == 1 {
        let p = &stroke.points[0];
        return rect.contains(p.x, p.y);
    }
    for pair in stroke.points.windows(2) {
        if segment_rect_intersects(pair[0].x, pair[0].y, pair[1].x, pair[1].y, rect) {
            return true;
        }
    }
    false
}

/// Liang-Barsky segment/rectangle clipping test.
fn segment_rect_intersects(x1: f64, y1: f64, x2: f64, y2: f64, rect: Rect) -> bool {
    if rect.contains(x1, y1) || rect.contains(x2, y2) {
        return true;
    }
    let dx = x2 - x1;
    let dy = y2 - y1;
    let p = [-dx, dx, -dy, dy];
    let q = [
        x1 - rect.x,
        rect.x + rect.w - x1,
        y1 - rect.y,
        rect.y + rect.h - y1,
    ];
    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    for i in 0..4 {
        if p[i].abs() < 1e-12 {
            if q[i] < 0.0 {
                return false;
            }
        } else {
            let t = q[i] / p[i];
            if p[i] < 0.0 {
                t0 = t0.max(t);
            } else {
                t1 = t1.min(t);
            }
            if t0 > t1 {
                return false;
            }
        }
    }
    true
}

/// Snap `rect` outwards to device pixel boundaries. Clipping a redraw to a
/// fractional rectangle makes Cairo antialias the clip edge, which leaves a
/// half-covered column where the background bleeds into the paper, so every
/// partial repaint is aligned to whole device pixels instead.
#[allow(dead_code)]
fn snap_outward(rect: Rect, dpr: f64, max_w: f64, max_h: f64) -> Rect {
    let left = (rect.x * dpr).floor() / dpr;
    let top = (rect.y * dpr).floor() / dpr;
    let right = ((rect.x + rect.w) * dpr).ceil() / dpr;
    let bottom = ((rect.y + rect.h) * dpr).ceil() / dpr;
    let left = left.max(0.0);
    let top = top.max(0.0);
    let right = right.min(max_w).max(left);
    let bottom = bottom.min(max_h).max(top);
    Rect {
        x: left,
        y: top,
        w: right - left,
        h: bottom - top,
    }
}

/// Paper gradient stops and grid dot of the infinite canvas, in light and dark
/// mode. Page notes already follow the theme; the infinite canvas used to stay
/// cream, which is glaring in dark mode.
#[allow(dead_code)]
struct InfinitePalette {
    stops: [(f64, f64, f64); 3],
    dot: (f64, f64, f64, f64),
}

/// The repeating grid tile of the infinite canvas, with the theme and pixel
/// size it was built for.
#[allow(dead_code)]
struct GridTile {
    dark: bool,
    size: i32,
    surface: ImageSurface,
}

#[allow(dead_code)]
fn infinite_palette(dark: bool) -> InfinitePalette {
    if dark {
        InfinitePalette {
            stops: [
                (0.122, 0.126, 0.137),
                (0.102, 0.106, 0.118),
                (0.075, 0.079, 0.090),
            ],
            dot: (0.85, 0.87, 0.92, 0.20),
        }
    } else {
        InfinitePalette {
            stops: [
                (0.988, 0.984, 0.969),
                (0.973, 0.967, 0.949),
                (0.949, 0.942, 0.922),
            ],
            dot: (0.10, 0.10, 0.11, 0.13),
        }
    }
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = (a.x + a.w).max(b.x + b.w);
    let bottom = (a.y + a.h).max(b.y + b.h);
    Rect {
        x,
        y,
        w: right - x,
        h: bottom - y,
    }
}

fn clipboard_bounds(strokes: &[Stroke]) -> Option<Rect> {
    strokes.iter().filter_map(stroke_bounds).reduce(union_rect)
}

fn selection_bounds(note: &Note, page: usize, ids: &[u64]) -> Option<Rect> {
    note.pages
        .get(page)?
        .strokes
        .iter()
        .filter(|stroke| ids.contains(&stroke.id))
        .filter_map(stroke_bounds)
        .reduce(union_rect)
}

fn expanded_contains(bounds: Rect, x: f64, y: f64, pad: f64) -> bool {
    x >= bounds.x - pad
        && x <= bounds.x + bounds.w + pad
        && y >= bounds.y - pad
        && y <= bounds.y + bounds.h + pad
}

fn clamp_translation(bounds: Rect, target: Rect, dx: f64, dy: f64) -> (f64, f64) {
    let min_dx = target.x + 1.0 - bounds.x;
    let max_dx = target.x + target.w - 1.0 - (bounds.x + bounds.w);
    let min_dy = target.y + 1.0 - bounds.y;
    let max_dy = target.y + target.h - 1.0 - (bounds.y + bounds.h);
    let clamp_axis = |value: f64, min: f64, max: f64| {
        if min > max {
            (min + max) * 0.5
        } else {
            value.clamp(min, max)
        }
    };
    (
        clamp_axis(dx, min_dx, max_dx),
        clamp_axis(dy, min_dy, max_dy),
    )
}

/// Mark the view as zooming and restart the one-shot timer that rebuilds the
/// cache at full quality once the zoom stops. Until it fires the frame is
/// scaled instead of re-rendered.
fn arm_zoom_debounce(area: &SumiCanvas, state: &Rc<RefCell<State>>) {
    let weak = Rc::downgrade(state);
    let area = area.downgrade();
    let mut s = state.borrow_mut();
    s.anim.is_zooming = true;
    if let Some(timer) = s.anim.zoom_debounce.take() {
        timer.remove();
    }
    s.anim.zoom_debounce = Some(glib::timeout_add_local_once(
        std::time::Duration::from_millis(100),
        move || {
            let Some(state) = weak.upgrade() else {
                return;
            };
            {
                let mut s = state.borrow_mut();
                s.anim.zoom_debounce = None;
                s.anim.is_zooming = false;
                s.cache_dirty = true;
            }
            if let Some(area) = area.upgrade() {
                let s = state.borrow();
                s.update_cursor_icon(&area);
                drop(s);
                area.queue_draw();
            }
        },
    ));
}

/// Start easing the camera toward `anim.target` on the next frame, unless a
/// tick callback is already running.
fn ensure_camera_tick(area: &SumiCanvas, state: &Rc<RefCell<State>>) {
    if state.borrow().anim.tick_id.is_some() {
        return;
    }
    let weak = Rc::downgrade(state);
    let id = area.add_tick_callback(move |area, clock| {
        let Some(state) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        camera_tick(area, &state, clock.frame_time())
    });
    state.borrow_mut().anim.tick_id = Some(id);
}

/// One frame of camera interpolation: coast out the pan velocity, ease the
/// camera toward its target with an exponential decay, and snap once the
/// remaining distance is below what a pixel can show.
fn camera_tick(
    area: &SumiCanvas,
    state: &Rc<RefCell<State>>,
    frame_time: i64,
) -> glib::ControlFlow {
    let mut settled = false;
    {
        let mut s = state.borrow_mut();
        let dt = match s.anim.last_tick {
            Some(last) if frame_time > last => ((frame_time - last) as f64 / 1e6).clamp(0.001, 0.05),
            _ => 1.0 / 60.0,
        };
        s.anim.last_tick = Some(frame_time);

        let mut target = s.anim.target;
        let mut velocity = s.anim.velocity;
        if velocity.0 != 0.0 || velocity.1 != 0.0 {
            target.tx += velocity.0 * dt;
            target.ty += velocity.1 * dt;
            // Friction, so a flick coasts for about a second and then stops.
            let decay = (-dt * 3.5).exp();
            velocity = (velocity.0 * decay, velocity.1 * decay);
            if velocity.0.hypot(velocity.1) < 20.0 {
                velocity = (0.0, 0.0);
            }
        }
        s.anim.target = target;
        s.anim.velocity = velocity;

        let alpha = 1.0 - (-dt * 20.0).exp();
        let mut camera = s.camera;
        camera.tx += (target.tx - camera.tx) * alpha;
        camera.ty += (target.ty - camera.ty) * alpha;
        camera.zoom += (target.zoom - camera.zoom) * alpha;
        s.camera = camera;
        s.cache_dirty = true;

        if camera.is_settled_on(&target) && velocity == (0.0, 0.0) {
            s.camera = target;
            // The last frame of a zoom interpolation is drawn at full quality.
            s.anim.is_zooming = false;
            s.anim.last_tick = None;
            s.anim.tick_id = None;
            settled = true;
        }
    }
    if settled {
        let s = state.borrow();
        s.update_cursor_icon(area);
        drop(s);
    }
    area.queue_draw();
    emit_view(state);
    if settled {
        glib::ControlFlow::Break
    } else {
        glib::ControlFlow::Continue
    }
}

/// Last drag sample, kept so the pan velocity left over at drag end can be
/// turned into inertia.
#[derive(Clone, Copy, Default)]
struct DragSample {
    last: (f64, f64),
    time: f64,
    velocity: (f64, f64),
}

/// Record one drag sample and return the velocity it implies, in px per second.
fn drag_sample(sample: &mut DragSample, ox: f64, oy: f64) -> (f64, f64) {
    let now = glib::monotonic_time() as f64 / 1e6;
    let dt = (now - sample.time).max(1e-3);
    sample.velocity = ((ox - sample.last.0) / dt, (oy - sample.last.1) / dt);
    sample.last = (ox, oy);
    sample.time = now;
    sample.velocity
}

/// Hand the pan velocity of a finished drag to the camera as inertia. Slow
/// movements stop where they are instead of drifting on.
fn start_pan_inertia(state: &mut State, velocity: (f64, f64)) {
    state.anim.target = state.camera;
    state.anim.last_tick = None;
    state.anim.velocity = if velocity.0.hypot(velocity.1) >= 60.0 {
        velocity
    } else {
        (0.0, 0.0)
    };
}

/// Take every PDF page the render thread has finished and swap it into the
/// cache, replacing the stretched bitmap of the previous zoom step. Returns
/// whether a page landed, so the caller repaints once for the whole batch.
///
/// This runs on the main thread, woken by the render thread through
/// `pdf::set_on_rendered`, so no timer has to poll for finished pages.
fn collect_rendered_pages(state: &Rc<RefCell<State>>) -> bool {
    let mut arrived = false;
    while let Some(done) = pdf::next_rendered() {
        let mut s = state.borrow_mut();
        if done.generation != s.pdf_generation {
            // Rendered for a zoom or note that has already been replaced.
            continue;
        }
        s.pdf_pending.remove(&(done.generation, done.index));
        if let Some(page) = done.page {
            s.pdf_pages.insert(
                done.index,
                CachedPdf::new(page.into_inner(), done.scale),
            );
            s.cache_dirty = true;
            arrived = true;
        }
    }
    arrived
}

/// Space between the printed lines of a ruled, grid or dotted sheet.
const PAPER_LINE_SPACING: f64 = 44.0;

/// Draw a page's printed paper: the ruled lines, squares or dots that sit
/// under the ink. `rect` is the sheet in world coordinates.
pub fn draw_paper_pattern(ctx: &Context, rect: Rect, pattern: PaperPattern) {
    // A soft grey that reads as printed paper on white without competing with
    // the ink, and stays visible when the sheet is exported on white.
    ctx.set_source_rgba(0.62, 0.66, 0.74, 0.55);
    ctx.set_line_width(1.4);
    let spacing = PAPER_LINE_SPACING;
    // Start a little below the top edge so the first line is not on the border.
    let first = spacing * 0.9;
    match pattern {
        PaperPattern::Blank => {}
        PaperPattern::Ruled => {
            let mut y = rect.y + first;
            while y < rect.y + rect.h - 2.0 {
                ctx.move_to(rect.x + 2.0, y);
                ctx.line_to(rect.x + rect.w - 2.0, y);
                y += spacing;
            }
        }
        PaperPattern::Grid => {
            let mut y = rect.y + first;
            while y < rect.y + rect.h - 2.0 {
                ctx.move_to(rect.x + 2.0, y);
                ctx.line_to(rect.x + rect.w - 2.0, y);
                y += spacing;
            }
            let mut x = rect.x + spacing;
            while x < rect.x + rect.w - 2.0 {
                ctx.move_to(x, rect.y + 2.0);
                ctx.line_to(x, rect.y + rect.h - 2.0);
                x += spacing;
            }
        }
        PaperPattern::Dots => {
            let radius = 1.7;
            let mut y = rect.y + first;
            while y < rect.y + rect.h - 2.0 {
                let mut x = rect.x + spacing;
                while x < rect.x + rect.w - 2.0 {
                    ctx.move_to(x + radius, y);
                    ctx.arc(x, y, radius, 0.0, TAU);
                    x += spacing;
                }
                y += spacing;
            }
            let _ = ctx.fill();
            return;
        }
    }
    let _ = ctx.stroke();
}

/// Whether the app is in dark mode. Rendering is also exercised by tests,
/// where GTK is not initialised.
fn style_is_dark() -> bool {
    gtk::is_initialized() && libadwaita::StyleManager::default().is_dark()
}

impl State {
    /// Filter quality for a cache repaint: the sharp one when the view is
    /// settled, a cheaper one while the camera moves or ink is being drawn,
    /// where the difference cannot be seen and the frame budget is tight.
    #[allow(dead_code)]
    fn repaint_quality(&self) -> cairo::Antialias {
        if self.anim.is_zooming || !matches!(self.interaction, Interaction::None) {
            cairo::Antialias::Good
        } else {
            cairo::Antialias::Best
        }
    }

    /// Surface to repaint the cache into. The spare one is reused whenever it
    /// is already the right pixel size, so panning swaps two surfaces instead
    /// of allocating a new frame every time.
    #[allow(dead_code)]
    fn take_cache_surface(&mut self, pw: i32, ph: i32) -> Option<ImageSurface> {
        match self.cache_spare.take() {
            Some(spare) if spare.width() == pw && spare.height() == ph => Some(spare),
            _ => ImageSurface::create(Format::ARgb32, pw, ph).ok(),
        }
    }

    /// Render the tool ring into a small texture and hand it to GTK as the
    /// window cursor, so moving the pointer never repaints the canvas.
    fn update_cursor_icon(&self, area: &SumiCanvas) {
        if !gtk::is_initialized() {
            return;
        }
        let tool = self.active_tool();
        let hand = self.space_down || tool == Tool::Hand;
        let zoom = self.camera.zoom;
        let radius = if hand {
            7.0
        } else {
            match tool {
                Tool::Pen => (self.pen_size * zoom * 0.5).max(2.0),
                Tool::Highlighter => (self.highlighter_size * zoom * 0.5).max(4.0),
                Tool::Eraser => self.eraser_size * 0.5,
                Tool::Shape => (self.pen_size * zoom * 0.5).max(2.0),
                Tool::Select => 4.0,
                Tool::Hand => 7.0,
            }
        };
        let size = ((radius + 2.0).ceil() * 2.0).max(4.0) as i32;
        let Ok(surface) = ImageSurface::create(Format::ARgb32, size, size) else {
            return;
        };
        let Ok(ctx) = Context::new(&surface) else {
            return;
        };
        let center = size as f64 * 0.5;
        ctx.set_line_width(1.4);
        ctx.arc(center, center, radius, 0.0, TAU);
        ctx.set_source_rgba(1.0, 1.0, 1.0, 0.85);
        let _ = ctx.stroke_preserve();
        ctx.set_source_rgba(0.0, 0.0, 0.0, 0.32);
        let _ = ctx.stroke();
        if !hand && radius > 6.0 {
            ctx.arc(center, center, 1.1, 0.0, TAU);
            ctx.set_source_rgba(0.0, 0.0, 0.0, 0.4);
            let _ = ctx.fill();
        }
        let (width, height, stride) = (surface.width(), surface.height(), surface.stride());
        let Ok(data) = surface.take_data() else {
            return;
        };
        let bytes = glib::Bytes::from(data.as_ref());
        let texture = gdk::MemoryTexture::new(
            width,
            height,
            gdk::MemoryFormat::R8g8b8a8Premultiplied,
            &bytes,
            stride as usize,
        );
        let hotspot = (center.round() as i32).clamp(0, width.max(1) - 1);
        let cursor = gdk::Cursor::from_texture(&texture, hotspot, hotspot, None);
        area.set_cursor(Some(&cursor));
    }

    /// Render the scene into `surface`. When `previous` is the frame from the
    /// same zoom and size, a pure camera pan is cheaper: blit it shifted and
    /// redraw only the strips the shift uncovered.
    #[allow(unused_must_use)]
    #[allow(dead_code)]
    fn repaint_cache(
        &mut self,
        surface: &ImageSurface,
        w: i32,
        h: i32,
        dpr: f64,
        previous: Option<ImageSurface>,
    ) {
        // The frame that was just on screen becomes the spare buffer.
        self.cache_spare = self.repaint_cache_from(surface, w, h, dpr, previous);
    }

    /// Repaint `surface` and hand back the frame it replaced, so the next
    /// repaint can reuse it.
    #[allow(unused_must_use)]
    #[allow(dead_code)]
    fn repaint_cache_from(
        &mut self,
        surface: &ImageSurface,
        w: i32,
        h: i32,
        dpr: f64,
        previous: Option<ImageSurface>,
    ) -> Option<ImageSurface> {
        let Ok(cache_ctx) = Context::new(surface) else {
            return previous;
        };
        self.sync_spatial();
        cache_ctx.set_antialias(self.repaint_quality());
        cache_ctx.scale(dpr, dpr);

        // Blit on whole device pixels. A fractional blit resamples the frame,
        // and an animated pan blits one every frame, so the ink would fade a
        // little with each step and never come back.
        let dx_px = ((self.camera.tx - self.cache_camera.tx) * dpr).round();
        let dy_px = ((self.camera.ty - self.cache_camera.ty) * dpr).round();
        let dx = dx_px / dpr;
        let dy = dy_px / dpr;
        let same_zoom = (self.camera.zoom - self.cache_camera.zoom).abs() < 1e-9;
        let damage = self.damage.take();
        let panning = dx_px != 0.0 || dy_px != 0.0;
        let old = previous.as_ref().filter(|_| same_zoom);
        let Some(old) = old else {
            // Nothing to shift: the frame is rendered where the camera is.
            self.cache_camera = self.camera;
            self.draw_scene_culled(&cache_ctx, w as f64, h as f64, dpr, None);
            return previous;
        };

        // The frame this paint produces is the previous one shifted by the
        // whole-pixel part of the move, so it stands for that camera. The
        // sub-pixel remainder is carried in `cache_camera` and picked up by a
        // later frame, which keeps the error under half a pixel for good.
        let shifted = Camera {
            tx: self.cache_camera.tx + dx,
            ty: self.cache_camera.ty + dy,
            zoom: self.camera.zoom,
        };
        self.cache_camera = shifted;

        if !panning {
            // The camera moved less than a device pixel, or only the ink
            // changed: copy the previous frame over and repaint what is damaged.
            let _ = cache_ctx.set_source_surface(old, 0.0, 0.0);
            let _ = cache_ctx.paint();
            if let Some(region) = damage {
                self.repaint_region(&cache_ctx, w, h, dpr, region);
            }
            return previous;
        }

        let _ = cache_ctx.set_source_surface(old, dx, dy);
        let _ = cache_ctx.paint();

        let pw = w as f64;
        let ph = h as f64;
        let mut strips: Vec<Rect> = Vec::new();
        if dx > 0.0 {
            strips.push(Rect {
                x: 0.0,
                y: 0.0,
                w: dx.min(pw),
                h: ph,
            });
        } else if dx < 0.0 {
            let wdt = (-dx).min(pw);
            strips.push(Rect {
                x: pw - wdt,
                y: 0.0,
                w: wdt,
                h: ph,
            });
        }
        if dy > 0.0 {
            strips.push(Rect {
                x: 0.0,
                y: 0.0,
                w: pw,
                h: dy.min(ph),
            });
        } else if dy < 0.0 {
            let hgt = (-dy).min(ph);
            strips.push(Rect {
                x: 0.0,
                y: ph - hgt,
                w: pw,
                h: hgt,
            });
        }

        let z = self.camera.zoom;
        for strip in strips {
            let strip = snap_outward(strip, dpr, pw, ph);
            if strip.w <= 0.0 || strip.h <= 0.0 {
                continue;
            }
            let cull = Rect {
                x: (strip.x - self.camera.tx) / z,
                y: (strip.y - self.camera.ty) / z,
                w: strip.w / z,
                h: strip.h / z,
            };
            cache_ctx.save();
            cache_ctx.rectangle(strip.x, strip.y, strip.w, strip.h);
            cache_ctx.clip();
            cache_ctx.new_path();
            self.draw_scene_culled(&cache_ctx, w as f64, h as f64, dpr, Some(cull));
            cache_ctx.restore();
        }
        previous
    }

    /// Repaint `region` (world coordinates) over whatever `ctx`'s surface
    /// already holds, without touching the rest of it.
    #[allow(unused_must_use)]
    #[allow(dead_code)]
    fn repaint_region(&mut self, ctx: &Context, w: i32, h: i32, dpr: f64, region: Rect) {
        let started = perf_start();
        self.repaint_region_inner(ctx, w, h, dpr, region);
        perf_log("damaged repaint", started, || {
            format!("{:.0}x{:.0} world units", region.w, region.h)
        });
    }

    #[allow(unused_must_use)]
    #[allow(dead_code)]
    fn repaint_region_inner(&mut self, ctx: &Context, w: i32, h: i32, dpr: f64, region: Rect) {
        self.sync_spatial();
        let z = self.camera.zoom;
        let sx = region.x * z + self.camera.tx;
        let sy = region.y * z + self.camera.ty;
        let sw = region.w * z;
        let sh = region.h * z;
        if sw <= 0.0 || sh <= 0.0 {
            return;
        }
        let screen = snap_outward(
            Rect {
                x: sx,
                y: sy,
                w: sw,
                h: sh,
            },
            dpr,
            w as f64,
            h as f64,
        );
        if screen.w <= 0.0 || screen.h <= 0.0 {
            return;
        }
        // Cull with the snapped range too, so the strokes drawn here cover the
        // whole clipped area and nothing is left at the old positions.
        let cull = Rect {
            x: (screen.x - self.camera.tx) / z,
            y: (screen.y - self.camera.ty) / z,
            w: screen.w / z,
            h: screen.h / z,
        };
        ctx.save();
        ctx.rectangle(screen.x, screen.y, screen.w, screen.h);
        ctx.clip();
        ctx.new_path();
        self.draw_scene_culled(ctx, w as f64, h as f64, dpr, Some(cull));
        ctx.restore();
    }

    #[allow(unused_must_use)]
    #[allow(dead_code)]
    fn draw_scene(&mut self, ctx: &Context, w: f64, h: f64, sf: f64) {
        self.draw_scene_culled(ctx, w, h, sf, None);
    }

    /// Draw the scene, restricted to `cull` (world coordinates) when given.
    /// During a pan only the newly exposed strips are redrawn, so this also
    /// limits the stroke rebuild to what those strips actually show.
    #[allow(unused_must_use)]
    #[allow(dead_code)]
    fn draw_scene_culled(&mut self, ctx: &Context, w: f64, h: f64, sf: f64, cull: Option<Rect>) {
        let dark = style_is_dark();
        let Some(kind) = self.note.as_ref().map(|n| n.kind) else {
            if dark {
                ctx.set_source_rgb(0.075, 0.08, 0.09);
            } else {
                ctx.set_source_rgb(0.92, 0.915, 0.895);
            }
            let _ = ctx.paint();
            return;
        };

        let view = match cull {
            Some(cull) => cull,
            None => self.view_bounds(),
        };

        if kind == NoteKind::Infinite {
            self.draw_infinite_background(ctx, w, h, dark);
            ctx.save();
            ctx.translate(self.camera.tx, self.camera.ty);
            ctx.scale(self.camera.zoom, self.camera.zoom);
            self.draw_page_strokes(ctx, 0, Some(view), dark);
            ctx.restore();
        } else {
            if dark {
                ctx.set_source_rgb(0.075, 0.08, 0.09);
            } else {
                ctx.set_source_rgb(0.918, 0.914, 0.894);
            }
            let _ = ctx.paint();

            self.ensure_pdf(sf);
            ctx.save();
            ctx.translate(self.camera.tx, self.camera.ty);
            ctx.scale(self.camera.zoom, self.camera.zoom);

            let visible: Vec<usize> = self
                .layout
                .iter()
                .enumerate()
                .filter(|(_, r)| r.intersects(view.x, view.y, view.w, view.h))
                .map(|(i, _)| i)
                .collect();
            for &index in &visible {
                let rect = self.layout[index];
                self.draw_page_card(ctx, index, rect, dark, view);
            }
            ctx.restore();
            self.draw_page_labels(ctx, &visible, dark);
        }
    }

    #[allow(dead_code)]
    fn draw_infinite_background(&mut self, ctx: &Context, w: f64, h: f64, dark: bool) {
        let palette = infinite_palette(dark);
        // The paper gradient only depends on the viewport size and the theme,
        // and painting a full-window radial gradient costs several
        // milliseconds, so render it once and blit it afterwards.
        let needs_gradient = self
            .background
            .as_ref()
            .map(|(theme, surface)| {
                *theme != dark || surface.width() != w as i32 || surface.height() != h as i32
            })
            .unwrap_or(true);
        if needs_gradient {
            if let Ok(surface) = ImageSurface::create(Format::ARgb32, w as i32, h as i32) {
                if let Ok(temp) = Context::new(&surface) {
                    let gradient = cairo::RadialGradient::new(
                        w * 0.5,
                        h * 0.42,
                        0.0,
                        w * 0.5,
                        h * 0.42,
                        w.max(h) * 0.85,
                    );
                    for (index, stop) in palette.stops.iter().enumerate() {
                        gradient.add_color_stop_rgb(
                            GRADIENT_OFFSETS[index],
                            stop.0,
                            stop.1,
                            stop.2,
                        );
                    }
                    let _ = temp.set_source(&gradient);
                    let _ = temp.paint();
                }
                self.background = Some((dark, surface));
            }
        }
        match &self.background {
            Some((_, surface)) => {
                let _ = ctx.set_source_surface(surface, 0.0, 0.0);
                let _ = ctx.paint();
            }
            None => {
                let stop = palette.stops[2];
                ctx.set_source_rgb(stop.0, stop.1, stop.2);
                let _ = ctx.paint();
            }
        }

        let mut step = INFINITE_GRID * self.camera.zoom;
        while step < 13.0 {
            step *= 2.0;
        }
        let ox = self.camera.tx.rem_euclid(step);
        let oy = self.camera.ty.rem_euclid(step);
        // One dot per cell is the whole pattern, so fill a single tile once and
        // repeat it instead of building thousands of arcs every frame.
        let size = step.ceil().max(1.0);
        let scale = step / size;
        let tile = self.grid_tile(size, scale, palette.dot, dark);
        let pattern = cairo::SurfacePattern::create(&tile);
        pattern.set_extend(cairo::Extend::Repeat);
        pattern.set_filter(cairo::Filter::Good);
        pattern.set_matrix(cairo::Matrix::new(scale, 0.0, 0.0, scale, ox, oy));
        let _ = ctx.set_source(&pattern);
        let _ = ctx.paint();
    }

    /// A `size`×`size` tile holding one grid dot, scaled by `scale` so the
    /// repeating period is exactly the requested step. Building it every frame
    /// was pure waste: it only changes with the zoom step or the theme.
    #[allow(dead_code)]
    fn grid_tile(
        &mut self,
        size: f64,
        scale: f64,
        dot: (f64, f64, f64, f64),
        dark: bool,
    ) -> ImageSurface {
        let px = size as i32;
        if let Some(cached) = &self.grid_tile {
            if cached.dark == dark && cached.size == px {
                return cached.surface.clone();
            }
        }
        let surface = ImageSurface::create(Format::ARgb32, px.max(1), px.max(1))
            .unwrap_or_else(|_| ImageSurface::create(Format::ARgb32, 1, 1).unwrap());
        if let Ok(ctx) = Context::new(&surface) {
            ctx.set_source_rgba(dot.0, dot.1, dot.2, dot.3);
            ctx.new_sub_path();
            ctx.arc(0.0, 0.0, 1.05 / scale.max(1e-6), 0.0, TAU);
            let _ = ctx.fill();
        }
        self.grid_tile = Some(GridTile {
            dark,
            size: px,
            surface: surface.clone(),
        });
        surface
    }

    #[allow(unused_must_use)]
    #[allow(dead_code)]
    fn draw_page_card(&mut self, ctx: &Context, index: usize, rect: Rect, dark: bool, view: Rect) {
        let radius = 7.0;
        // Soft shadow.
        ctx.set_source_rgba(0.0, 0.0, 0.0, if dark { 0.42 } else { 0.075 });
        rounded_rect(ctx, rect.x + 1.0, rect.y + 6.0, rect.w, rect.h, radius);
        let _ = ctx.fill();
        ctx.set_source_rgba(0.0, 0.0, 0.0, if dark { 0.18 } else { 0.035 });
        rounded_rect(
            ctx,
            rect.x - 4.0,
            rect.y + 10.0,
            rect.w + 8.0,
            rect.h,
            radius + 6.0,
        );
        let _ = ctx.fill();

        // Paper.
        ctx.set_source_rgb(0.998, 0.997, 0.991);
        rounded_rect(ctx, rect.x, rect.y, rect.w, rect.h, radius);
        let _ = ctx.fill();

        let kind = self.note.as_ref().map(|n| n.kind);
        if kind == Some(NoteKind::Paged) {
            if let Some(page) = self.note.as_ref().and_then(|n| n.pages.get(index)) {
                if page.pattern != PaperPattern::Blank {
                    ctx.save();
                    rounded_rect(ctx, rect.x, rect.y, rect.w, rect.h, radius);
                    ctx.clip();
                    ctx.new_path();
                    draw_paper_pattern(ctx, rect, page.pattern);
                    ctx.restore();
                }
            }
        }

        if kind == Some(NoteKind::Pdf) {
            if let Some(page) = self.pdf_pages.get(&index) {
                let sw = page.surface.width() as f64;
                let sh = page.surface.height() as f64;
                if sw > 0.0 && sh > 0.0 {
                    ctx.save();
                    rounded_rect(ctx, rect.x, rect.y, rect.w, rect.h, radius);
                    ctx.clip();
                    ctx.new_path();
                    ctx.translate(rect.x, rect.y);
                    ctx.scale(rect.w / sw, rect.h / sh);
                    let _ = ctx.set_source_surface(&page.surface, 0.0, 0.0);
                    let _ = ctx.paint();
                    ctx.restore();
                }
            } else {
                // Keep the page blank while the PDF surface is prepared.
                let _ = index;
            }
        }

        // Ink, clipped to the sheet.
        ctx.save();
        rounded_rect(ctx, rect.x, rect.y, rect.w, rect.h, radius);
        ctx.clip();
        ctx.new_path();
        let ink_view = Rect {
            x: view.x.max(rect.x),
            y: view.y.max(rect.y),
            w: (view.x + view.w).min(rect.x + rect.w) - view.x.max(rect.x),
            h: (view.y + view.h).min(rect.y + rect.h) - view.y.max(rect.y),
        };
        self.draw_page_strokes(ctx, index, Some(ink_view), false);
        ctx.restore();

        // Hairline border.
        ctx.set_source_rgba(0.0, 0.0, 0.0, if dark { 0.25 } else { 0.05 });
        ctx.set_line_width(1.0 / self.camera.zoom);
        rounded_rect(
            ctx,
            rect.x + 0.5,
            rect.y + 0.5,
            rect.w - 1.0,
            rect.h - 1.0,
            radius,
        );
        let _ = ctx.stroke();
    }

    #[allow(dead_code)]
    fn draw_page_labels(&self, ctx: &Context, visible: &[usize], dark: bool) {
        let z = self.camera.zoom;
        for &index in visible {
            let rect = self.layout[index];
            let sx = rect.x * z + self.camera.tx;
            let sy = rect.y * z + self.camera.ty - 9.0;
            if sy < 8.0 {
                continue;
            }
            ctx.select_font_face("Adwaita Sans", FontSlant::Normal, FontWeight::Normal);
            ctx.set_font_size(11.0);
            if dark {
                ctx.set_source_rgba(0.8, 0.8, 0.82, 0.55);
            } else {
                ctx.set_source_rgba(0.25, 0.25, 0.26, 0.45);
            }
            ctx.move_to(sx + 2.0, sy);
            let _ = ctx.show_text(&format!("{}", index + 1));
        }
    }

    fn ensure_pdf(&mut self, sf: f64) {
        if self.note.as_ref().map(|n| n.kind) != Some(NoteKind::Pdf) {
            return;
        }
        let Some(path) = self.pdf.as_ref().map(|pdf| pdf.path().to_path_buf()) else {
            return;
        };
        let target = pdf_scale_for(self.camera.zoom * sf);
        if self.pdf_scale <= 0.0 || (target - self.pdf_scale).abs() > 1e-9 {
            self.begin_pdf_scale_step(target);
        }
        let z = self.camera.zoom;
        let x0 = (0.0 - self.camera.tx) / z;
        let y0 = (0.0 - self.camera.ty) / z;
        let w = self.width as f64;
        let h = self.height as f64;
        let x1 = (w - self.camera.tx) / z;
        let y1 = (h - self.camera.ty) / z;
        let visible: Vec<usize> = self
            .layout
            .iter()
            .enumerate()
            .filter(|(_, r)| r.intersects(x0, y0, x1 - x0, y1 - y0))
            .map(|(i, _)| i)
            .collect();
        let (Some(&first), Some(&last)) = (visible.first(), visible.last()) else {
            return;
        };

        let (lo, hi) = pdf_keep_window(first, last, self.layout.len());
        self.pdf_pages.retain(|index, _| (lo..=hi).contains(index));
        self.pdf_pending
            .retain(|(_, index)| (lo..=hi).contains(index));

        for &index in &visible {
            if !pdf_needs_render(&self.pdf_pages, index, target)
                || self.pdf_pending.len() >= PDF_MAX_PENDING
            {
                continue;
            }
            let key = (self.pdf_generation, index);
            if !self.pdf_pending.insert(key) {
                continue;
            }
            pdf::request_render(pdf::RenderJob {
                path: path.clone(),
                index,
                generation: self.pdf_generation,
                width_px: PAGE_WIDTH * target,
                scale: target,
            });
        }
    }

    /// Start rendering for a new zoom step. The bitmaps already on screen are
    /// kept — `draw_page_card` stretches them to the page rect — so zooming
    /// shows the previous sharpness instead of blank paper until the render
    /// thread replaces each page with its sharper version.
    fn begin_pdf_scale_step(&mut self, target: f64) {
        self.pdf_pending.clear();
        self.pdf_generation = self.pdf_generation.wrapping_add(1);
        self.pdf_scale = target;
    }

    fn ensure_path(&mut self, page: usize, index: usize) -> Option<&CachedPath> {
        let stroke = self
            .note
            .as_ref()
            .and_then(|n| n.pages.get(page))
            .and_then(|p| p.strokes.get(index))?;
        // Keyed by stroke id: inserting or erasing a stroke shifts indices but
        // not the ids, so untouched strokes keep their built path.
        if let std::collections::hash_map::Entry::Vacant(e) = self.path_cache.entry(stroke.id) {
            let stroke = stroke.clone();
            self.scratch_ctx.new_path();
            build_stroke_path(&self.scratch_ctx, &stroke);
            if let Ok(path) = self.scratch_ctx.copy_path() {
                e.insert(CachedPath { path });
            }
        }
        self.path_cache.get(&stroke.id)
    }

    /// Strokes under the eraser. The grid narrows the page to the cells around
    /// the cursor, so only a handful of strokes are tested.
    fn erase_hits(&self, page: usize, x: f64, y: f64, radius: f64) -> Vec<usize> {
        let started = perf_start();
        let Some(strokes) = self
            .note
            .as_ref()
            .and_then(|note| note.pages.get(page))
            .map(|page_data| page_data.strokes.as_slice())
        else {
            return Vec::new();
        };
        let mut query = self.page_query(page);
        let hits = query.erase_hits(strokes, (x, y), radius, self.eraser_marker_only);
        perf_log("eraser hit test", started, || {
            format!("{} hit(s) of {} strokes", hits.len(), strokes.len())
        });
        hits
    }

    /// Topmost stroke under the cursor, tested against cached bounds first.
    fn stroke_at(&self, page: usize, x: f64, y: f64, zoom: f64) -> Option<usize> {
        let strokes = self
            .note
            .as_ref()
            .and_then(|note| note.pages.get(page))
            .map(|page_data| page_data.strokes.as_slice())?;
        let mut query = self.page_query(page);
        query.stroke_at(strokes, x, y, 7.0 / zoom)
    }

    /// Build the path of every stroke the viewport can show, and return their
    /// positions in drawing order. The grid answers which strokes the view can
    /// reach, so a frame of the heaviest page touches the few hundred under the
    /// viewport instead of all 9,361 strokes.
    #[allow(dead_code)]
    fn ensure_page_paths(&mut self, page: usize, view: Option<Rect>) -> Vec<usize> {
        self.sync_spatial();
        let Some(stroke_count) = self
            .note
            .as_ref()
            .and_then(|note| note.pages.get(page))
            .map(|page_data| page_data.strokes.len())
        else {
            return Vec::new();
        };
        let positions = match view {
            Some(rect) => self.page_query(page).in_rect(rect),
            None => (0..stroke_count).collect(),
        };
        for &position in &positions {
            self.ensure_path(page, position);
        }
        positions
    }

    #[allow(unused_must_use)]
    #[allow(dead_code)]
    fn draw_page_strokes(
        &mut self,
        ctx: &Context,
        page: usize,
        view: Option<Rect>,
        dark_canvas: bool,
    ) {
        let started = perf_start();
        let positions = self.ensure_page_paths(page, view);
        let drawn = positions.len();
        let total = self
            .note
            .as_ref()
            .and_then(|note| note.pages.get(page))
            .map(|page_data| page_data.strokes.len())
            .unwrap_or(0);
        let Some(note) = &self.note else {
            return;
        };
        let Some(page_data) = note.pages.get(page) else {
            return;
        };
        for position in positions {
            let Some(stroke) = page_data.strokes.get(position) else {
                continue;
            };
            let Some(cached) = self.path_cache.get(&stroke.id) else {
                continue;
            };
            // The cached metadata carries the parsed colour and whether the
            // stroke needs the pressure outline, so painting never re-walks the
            // points or re-parses the hex colour.
            let meta = self.spatial.get_meta(stroke.id);
            paint_stroke(ctx, stroke, meta, &cached.path, 1.0, dark_canvas);
        }
        perf_log("page strokes", started, || {
            format!("{drawn} of {total} strokes")
        });
    }

    /// The Cairo twin of `draw_gsk_overlay`, kept with the offscreen frame
    /// helpers so the widget-free render path stays complete.
    #[allow(dead_code, unused_must_use)]
    fn draw_overlay(&mut self, ctx: &Context) {
        if self.note.is_none() {
            return;
        }
        // The in-progress stroke is borrowed, never cloned: a fast stroke holds
        // thousands of points and copying them on every motion event is what
        // made the pen lag. The eraser preview only needs its few stroke
        // indices, so that one is copied.
        let live_page = match &self.interaction {
            Interaction::Stroke { page, .. }
            | Interaction::Shape { page, .. }
            | Interaction::Erase { page, .. } => Some(*page),
            _ => None,
        };
        let erase_hit = match &self.interaction {
            Interaction::Erase { hit, .. } => Some(hit.clone()),
            _ => None,
        };
        // Live stroke / eraser feedback in world space.
        let (tx, ty, zoom) = (self.camera.tx, self.camera.ty, self.camera.zoom);
        ctx.save();
        ctx.translate(tx, ty);
        ctx.scale(zoom, zoom);
        if let Some(page) = live_page {
            let infinite = self
                .note
                .as_ref()
                .map(|n| n.kind == NoteKind::Infinite)
                .unwrap_or(false);
            let clip = if infinite {
                None
            } else {
                self.layout.get(page).copied()
            };
            if let Some(rect) = clip {
                ctx.save();
                rounded_rect(ctx, rect.x, rect.y, rect.w, rect.h, 7.0);
                ctx.clip();
                ctx.new_path();
            }
            if let Interaction::Stroke { stroke, .. } = &self.interaction {
                draw_live_stroke(
                    ctx,
                    &self.scratch_ctx,
                    stroke,
                    zoom,
                    &mut self.live_points.borrow_mut(),
                    infinite && style_is_dark(),
                );
            } else if let Interaction::Shape { start, current, .. } = &self.interaction {
                let preview = Stroke {
                    id: 0,
                    tool: StrokeTool::Pen,
                    color: self.color.clone(),
                    width: self.pen_size,
                    points: vec![
                        Point {
                            x: start.0,
                            y: start.1,
                            p: 0.5,
                        },
                        Point {
                            x: current.0,
                            y: current.1,
                            p: 0.5,
                        },
                    ],
                    shape: Some(self.shape_kind),
                    filled: self.shape_filled,
                };
                draw_live_stroke(
                    ctx,
                    &self.scratch_ctx,
                    &preview,
                    zoom,
                    &mut self.live_points.borrow_mut(),
                    infinite && style_is_dark(),
                );
            } else if let Some(hit) = erase_hit {
                self.draw_erase_preview(ctx, page, &hit, zoom);
            }
            if clip.is_some() {
                ctx.restore();
            }
        }

        let mut selected_bounds: Option<Rect> = None;
        if let Some(page) = self.selection_page {
            let indices = self.selection_indices(page);
            if !indices.is_empty() {
                let infinite = self
                    .note
                    .as_ref()
                    .map(|n| n.kind == NoteKind::Infinite)
                    .unwrap_or(false);
                let clip = if infinite {
                    None
                } else {
                    self.layout.get(page).copied()
                };
                if let Some(rect) = clip {
                    ctx.save();
                    rounded_rect(ctx, rect.x, rect.y, rect.w, rect.h, 7.0);
                    ctx.clip();
                    ctx.new_path();
                }
                for index in &indices {
                    self.ensure_path(page, *index);
                }
                if let Some(note) = &self.note {
                    if let Some(page_data) = note.pages.get(page) {
                        let mut bounds: Option<Rect> = None;
                        for index in &indices {
                            if let Some(stroke) = page_data.strokes.get(*index) {
                                if let Some(stroke_bounds) = stroke_bounds(stroke) {
                                    bounds = Some(match bounds {
                                        None => stroke_bounds,
                                        Some(current) => union_rect(current, stroke_bounds),
                                    });
                                }
                                if let Some(path) = page_data
                                    .strokes
                                    .get(*index)
                                    .and_then(|st| self.path_cache.get(&st.id))
                                {
                                    ctx.new_path();
                                    ctx.append_path(&path.path);
                                    ctx.set_source_rgba(0.20, 0.48, 0.95, 0.28);
                                    if self.stroke_has_pressure(stroke) {
                                        // Same as the eraser preview: the cached
                                        // path is an outline, so fill it and
                                        // trace the edge to keep the halo visible.
                                        ctx.fill_preserve();
                                        ctx.set_line_width(1.0 / zoom);
                                        let _ = ctx.stroke();
                                    } else {
                                        ctx.set_line_width((stroke.width + 5.0 / zoom).max(1.0));
                                        ctx.set_line_cap(cairo::LineCap::Round);
                                        ctx.set_line_join(cairo::LineJoin::Round);
                                        let _ = ctx.stroke();
                                    }
                                }
                            }
                        }
                        selected_bounds = bounds;
                    }
                }
                if clip.is_some() {
                    ctx.restore();
                }
            }
        }
        ctx.restore();

        if let Some(bounds) = selected_bounds {
            let rect = Rect {
                x: bounds.x * zoom + tx - 4.0,
                y: bounds.y * zoom + ty - 4.0,
                w: bounds.w * zoom + 8.0,
                h: bounds.h * zoom + 8.0,
            };
            ctx.set_source_rgba(0.20, 0.48, 0.95, 0.07);
            rounded_rect(ctx, rect.x, rect.y, rect.w, rect.h, 5.0);
            let _ = ctx.fill();
            ctx.set_source_rgba(0.20, 0.48, 0.95, 0.9);
            ctx.set_line_width(1.2);
            ctx.set_dash(&[5.0, 4.0], 0.0);
            rounded_rect(ctx, rect.x, rect.y, rect.w, rect.h, 5.0);
            let _ = ctx.stroke();
            ctx.set_dash(&[], 0.0);
        }

        if let Interaction::Select { path, .. } = &self.interaction {
            if path.len() > 1 {
                ctx.set_source_rgba(0.20, 0.48, 0.95, 0.09);
                append_lasso_path(ctx, path, zoom, tx, ty);
                let _ = ctx.fill();
                ctx.set_source_rgba(0.20, 0.48, 0.95, 0.9);
                ctx.set_line_width(1.2);
                ctx.set_dash(&[5.0, 4.0], 0.0);
                append_lasso_path(ctx, path, zoom, tx, ty);
                let _ = ctx.stroke();
                ctx.set_dash(&[], 0.0);
            }
        }

        // The tool ring is the window cursor (`update_cursor_icon`), so it is
        // not drawn here: a pointer move must not repaint the canvas.
    }

    /// Grey out the strokes an eraser drag is about to take.
    #[allow(dead_code, unused_must_use)]
    fn draw_erase_preview(&mut self, ctx: &Context, page: usize, hit: &[usize], zoom: f64) {
        for index in hit {
            self.ensure_path(page, *index);
        }
        let Some(note) = &self.note else {
            return;
        };
        let Some(page_data) = note.pages.get(page) else {
            return;
        };
        for index in hit {
            let Some(stroke) = page_data.strokes.get(*index) else {
                continue;
            };
            let Some(path) = self.path_cache.get(&stroke.id) else {
                continue;
            };
            ctx.new_path();
            ctx.append_path(&path.path);
            ctx.set_source_rgba(0.58, 0.60, 0.63, 1.0);
            if pressure_varies(stroke) {
                // A pressure stroke caches its filled outline: fill it, then
                // trace the edge so the ink's antialiased fringe does not show
                // through the preview.
                ctx.fill_preserve();
                ctx.set_line_width(1.0 / zoom);
                let _ = ctx.stroke();
            } else {
                ctx.set_line_width((stroke.width + 0.5).max(0.4));
                ctx.set_line_cap(cairo::LineCap::Round);
                ctx.set_line_join(cairo::LineJoin::Round);
                let _ = ctx.stroke();
            }
        }
    }

    /// The in-progress gesture, drawn in world space as GSK render nodes.
    ///
    /// The live stroke is borrowed and smoothed into a reused buffer, so a fast
    /// stroke costs one path build per frame instead of a copy of thousands of
    /// points. `dark_canvas` inverts the ink the way the Cairo overlay does on
    /// the dark infinite canvas.
    fn draw_gsk_overlay(&mut self, snapshot: &gtk::Snapshot, dark_canvas: bool) {
        if self.note.is_none() {
            return;
        }
        let zoom = self.camera.zoom;
        let infinite = self
            .note
            .as_ref()
            .map(|note| note.kind == NoteKind::Infinite)
            .unwrap_or(false);
        let live_page = match &self.interaction {
            Interaction::Stroke { page, .. }
            | Interaction::Shape { page, .. }
            | Interaction::Erase { page, .. } => Some(*page),
            _ => None,
        };

        if let Some(page) = live_page {
            let clip = if infinite {
                None
            } else {
                self.layout.get(page).copied()
            };
            if let Some(rect) = clip {
                snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(
                    graphene_rect(rect),
                    PAGE_RADIUS,
                ));
            }
            match &self.interaction {
                Interaction::Stroke { stroke, .. } => {
                    let mut scratch = self.live_points.borrow_mut();
                    gsk_draw::append_gsk_live_stroke(
                        snapshot,
                        stroke,
                        zoom,
                        &mut scratch,
                        dark_canvas,
                    );
                }
                Interaction::Shape { start, current, .. } => {
                    // The gesture only previews what it would commit, so the
                    // shape tool's colour and width are the preview's own.
                    let preview = Stroke {
                        id: 0,
                        tool: StrokeTool::Pen,
                        color: self.color.clone(),
                        width: self.pen_size,
                        points: vec![
                            Point {
                                x: start.0,
                                y: start.1,
                                p: 0.5,
                            },
                            Point {
                                x: current.0,
                                y: current.1,
                                p: 0.5,
                            },
                        ],
                        shape: Some(self.shape_kind),
                        filled: self.shape_filled,
                    };
                    let mut scratch = self.live_points.borrow_mut();
                    gsk_draw::append_gsk_live_stroke(
                        snapshot,
                        &preview,
                        zoom,
                        &mut scratch,
                        dark_canvas,
                    );
                }
                Interaction::Erase { hit, .. } => {
                    // Copy of the few strokes under the eraser, not of the page.
                    let hit = hit.clone();
                    let mut doomed: Vec<Stroke> = Vec::with_capacity(hit.len());
                    if let Some(page_data) = self
                        .note
                        .as_ref()
                        .and_then(|note| note.pages.get(page))
                    {
                        for index in &hit {
                            if let Some(stroke) = page_data.strokes.get(*index) {
                                doomed.push(stroke.clone());
                            }
                        }
                    }
                    for stroke in &doomed {
                        let mut scratch = self.live_points.borrow_mut();
                        gsk_draw::append_gsk_erase_preview(snapshot, stroke, zoom, &mut scratch);
                    }
                }
                _ => {}
            }
            if clip.is_some() {
                snapshot.pop();
            }
        }

        // The box around the selected ink.
        if let Some(page) = self.selection_page {
            let ids = self.selection.clone();
            let bounds = self
                .note
                .as_ref()
                .and_then(|note| selection_bounds(note, page, &ids));
            if let Some(bounds) = bounds {
                gsk_draw::append_gsk_selection_box(snapshot, bounds, zoom);
            }
        }

        // The lasso gesture, in world coordinates.
        if let Interaction::Select { path, .. } = &self.interaction {
            gsk_draw::append_gsk_lasso(snapshot, path, zoom);
        }
    }
}

/// Ink for the dark infinite canvas. A near-black pen would disappear into the
/// dark paper, so dark ink is drawn light there. Only the rendering changes: the
/// stored colour stays as it is, so light mode, page notes and the PDF export
/// (which prints on white paper) are unaffected.
fn ink_on_dark_canvas(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if luma > 0.35 {
        (r, g, b)
    } else {
        (1.0 - r, 1.0 - g, 1.0 - b)
    }
}

fn set_stroke_style(
    ctx: &Context,
    stroke: &Stroke,
    rgb: (f64, f64, f64),
    alpha: f64,
    dark_canvas: bool,
) {
    let (r, g, b) = rgb;
    let (r, g, b) = if dark_canvas {
        ink_on_dark_canvas(r, g, b)
    } else {
        (r, g, b)
    };
    if stroke.tool == StrokeTool::Highlighter {
        ctx.set_source_rgba(r, g, b, 0.30 * alpha);
    } else {
        ctx.set_source_rgba(r, g, b, alpha);
    }
    ctx.set_line_width(stroke.width.max(0.4));
    ctx.set_line_cap(cairo::LineCap::Round);
    ctx.set_line_join(cairo::LineJoin::Round);
}

/// Paint the inside of a filled shape with a wash of its own colour, leaving
/// the outline to be drawn on top by the caller.
fn fill_shape_wash(
    ctx: &Context,
    stroke: &Stroke,
    rgb: (f64, f64, f64),
    alpha: f64,
    dark_canvas: bool,
) -> bool {
    if stroke.shape.is_none() || !stroke.filled {
        return false;
    }
    let (r, g, b) = rgb;
    let (r, g, b) = if dark_canvas {
        ink_on_dark_canvas(r, g, b)
    } else {
        (r, g, b)
    };
    ctx.set_source_rgba(r, g, b, 0.22 * alpha);
    let _ = ctx.fill_preserve();
    true
}

/// Paint a built path. A pressure-varying stroke stores its filled outline, so
/// it is filled rather than stroked. The cached `meta` supplies the parsed
/// colour and the pressure flag, so a repaint never touches the point list; a
/// stroke the index does not know yet (a live stroke) falls back to reading it.
fn paint_stroke(
    ctx: &Context,
    stroke: &Stroke,
    meta: Option<&StrokeMeta>,
    path: &Path,
    alpha: f64,
    dark_canvas: bool,
) {
    let rgb = match meta {
        Some(meta) => meta.rgb,
        None => hex_to_cairo(&stroke.color),
    };
    let has_pressure = match meta {
        Some(meta) => meta.has_pressure,
        None => pressure_varies(stroke),
    };
    set_stroke_style(ctx, stroke, rgb, alpha, dark_canvas);
    ctx.new_path();
    ctx.append_path(path);
    if has_pressure {
        let _ = ctx.fill();
        return;
    }
    if fill_shape_wash(ctx, stroke, rgb, alpha, dark_canvas) {
        // The wash kept the path, so the stroke draws its outline over it.
        let _ = ctx.stroke_preserve();
        ctx.new_path();
        return;
    }
    let _ = ctx.stroke();
}

/// Draw a stroke directly in the context's current user space. Used by the PDF
/// export, which builds the page transform instead of a cache path.
pub(crate) fn draw_stroke(ctx: &Context, stroke: &Stroke, alpha: f64) {
    // Exports always land on white paper.
    let rgb = hex_to_cairo(&stroke.color);
    set_stroke_style(ctx, stroke, rgb, alpha, false);
    ctx.new_path();
    build_stroke_path(ctx, stroke);
    if pressure_varies(stroke) {
        let _ = ctx.fill();
        return;
    }
    if fill_shape_wash(ctx, stroke, rgb, alpha, false) {
        let _ = ctx.stroke_preserve();
        ctx.new_path();
        return;
    }
    let _ = ctx.stroke();
}

/// Hit test against a stroke, using an already-computed bounding box.
fn stroke_hit_with_bounds(
    stroke: &Stroke,
    bounds: Option<Rect>,
    x: f64,
    y: f64,
    threshold: f64,
) -> bool {
    if let Some(b) = bounds {
        if x < b.x - threshold
            || x > b.x + b.w + threshold
            || y < b.y - threshold
            || y > b.y + b.h + threshold
        {
            return false;
        }
    }
    stroke_hit(stroke, x, y, threshold)
}

/// Bounding box of every stroke on a page, in world coordinates.
pub(crate) fn page_content_bounds(page: &Page) -> Option<Rect> {
    page.strokes
        .iter()
        .filter_map(stroke_bounds)
        .reduce(union_rect)
}

fn rounded_rect(ctx: &Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    ctx.new_sub_path();
    ctx.arc(x + w - r, y + r, r, -PI * 0.5, 0.0);
    ctx.arc(x + w - r, y + h - r, r, 0.0, PI * 0.5);
    ctx.arc(x + r, y + h - r, r, PI * 0.5, PI);
    ctx.arc(x + r, y + r, r, PI, PI * 1.5);
    ctx.close_path();
}

/// Snap the end of a shape gesture while Shift is held: lines land on
/// horizontals, verticals and 45 degree diagonals, and boxes become squares or
/// circles so a rectangle or an ellipse comes out regular.
fn snap_shape_point(kind: ShapeKind, start: (f64, f64), current: (f64, f64)) -> (f64, f64) {
    let dx = current.0 - start.0;
    let dy = current.1 - start.1;
    match kind {
        ShapeKind::Line | ShapeKind::Arrow => {
            let length = dx.hypot(dy);
            if length < 1e-6 {
                return current;
            }
            let step = PI / 4.0;
            let angle = (dy.atan2(dx) / step).round() * step;
            (
                start.0 + length * angle.cos(),
                start.1 + length * angle.sin(),
            )
        }
        _ => {
            let side = dx.abs().max(dy.abs());
            let sign_x = if dx < 0.0 { -1.0 } else { 1.0 };
            let sign_y = if dy < 0.0 { -1.0 } else { 1.0 };
            (start.0 + side * sign_x, start.1 + side * sign_y)
        }
    }
}

/// Normalized bounding box of a shape gesture: (left, top, right, bottom).
fn shape_box(points: &[Point]) -> Option<(f64, f64, f64, f64)> {
    let a = points.first()?;
    let b = points.get(1).unwrap_or(a);
    Some((a.x.min(b.x), a.y.min(b.y), a.x.max(b.x), a.y.max(b.y)))
}

fn append_shape_path(ctx: &Context, kind: ShapeKind, points: &[Point]) {
    let Some((x0, y0, x1, y1)) = shape_box(points) else {
        return;
    };
    match kind {
        ShapeKind::Line => {
            let a = points[0];
            let b = points.get(1).copied().unwrap_or(a);
            ctx.move_to(a.x, a.y);
            ctx.line_to(b.x, b.y);
        }
        ShapeKind::Rect => {
            ctx.move_to(x0, y0);
            ctx.line_to(x1, y0);
            ctx.line_to(x1, y1);
            ctx.line_to(x0, y1);
            ctx.close_path();
        }
        ShapeKind::Ellipse => {
            let cx = (x0 + x1) * 0.5;
            let cy = (y0 + y1) * 0.5;
            let rx = ((x1 - x0) * 0.5).max(0.01);
            let ry = ((y1 - y0) * 0.5).max(0.01);
            let _ = ctx.save();
            let _ = ctx.translate(cx, cy);
            let _ = ctx.scale(rx, ry);
            ctx.arc(0.0, 0.0, 1.0, 0.0, TAU);
            let _ = ctx.restore();
            ctx.close_path();
        }
        ShapeKind::Triangle => {
            let cx = (x0 + x1) * 0.5;
            ctx.move_to(cx, y0);
            ctx.line_to(x1, y1);
            ctx.line_to(x0, y1);
            ctx.close_path();
        }
        ShapeKind::Arrow => {
            // A shaft from the start point to the end point, with a head whose
            // size follows the shaft so short arrows keep a readable tip.
            let a = points[0];
            let b = points.get(1).copied().unwrap_or(a);
            let (dx, dy) = (b.x - a.x, b.y - a.y);
            let length = (dx * dx + dy * dy).sqrt();
            if length < 1e-6 {
                return;
            }
            let (ux, uy) = (dx / length, dy / length);
            let head = (length * 0.28).clamp(6.0, 46.0);
            let half = head * 0.42;
            ctx.move_to(a.x, a.y);
            ctx.line_to(b.x - ux * head * 0.85, b.y - uy * head * 0.85);
            // Head: two barbs off the tip.
            ctx.move_to(b.x - ux * head - uy * half, b.y - uy * head + ux * half);
            ctx.line_to(b.x, b.y);
            ctx.line_to(b.x - ux * head + uy * half, b.y - uy * head - ux * half);
        }
    }
}

/// Trace a lasso in screen space, closed back to where it started.
fn append_lasso_path(ctx: &Context, path: &[(f64, f64)], zoom: f64, tx: f64, ty: f64) {
    let Some(first) = path.first() else {
        return;
    };
    ctx.move_to(first.0 * zoom + tx, first.1 * zoom + ty);
    for point in &path[1..] {
        ctx.line_to(point.0 * zoom + tx, point.1 * zoom + ty);
    }
    ctx.close_path();
}

/// Bounding box of a lasso, in world coordinates.
fn lasso_bounds(path: &[(f64, f64)]) -> Rect {
    let mut rect = Rect {
        x: f64::INFINITY,
        y: f64::INFINITY,
        w: 0.0,
        h: 0.0,
    };
    let mut right = f64::NEG_INFINITY;
    let mut bottom = f64::NEG_INFINITY;
    for (x, y) in path {
        rect.x = rect.x.min(*x);
        rect.y = rect.y.min(*y);
        right = right.max(*x);
        bottom = bottom.max(*y);
    }
    if !rect.x.is_finite() || !rect.y.is_finite() {
        return Rect {
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
        };
    }
    rect.w = (right - rect.x).max(0.0);
    rect.h = (bottom - rect.y).max(0.0);
    rect
}

/// Whether the lasso takes a stroke. A drag too short to have drawn a loop
/// still selects everything inside the box it covered, so a quick flick keeps
/// behaving like a marquee.
fn lasso_hits(stroke: &Stroke, path: &[(f64, f64)]) -> bool {
    if path.len() < 3 {
        return stroke_intersects_rect(stroke, lasso_bounds(path));
    }
    stroke_touches_lasso(stroke, path)
}

/// Whether a stroke has any of its points inside the lasso.
fn stroke_touches_lasso(stroke: &Stroke, path: &[(f64, f64)]) -> bool {
    if path.len() < 3 {
        return false;
    }
    if let Some(bounds) = stroke_bounds(stroke) {
        if !lasso_bounds(path).intersects(bounds.x, bounds.y, bounds.w, bounds.h) {
            return false;
        }
    }
    stroke
        .points
        .iter()
        .any(|point| point_in_polygon(point.x, point.y, path))
}

/// Even-odd ray cast: whether `(x, y)` falls inside a closed polygon.
fn point_in_polygon(x: f64, y: f64, polygon: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let mut previous = polygon.len() - 1;
    for current in 0..polygon.len() {
        let (xi, yi) = polygon[current];
        let (xj, yj) = polygon[previous];
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        previous = current;
    }
    inside
}

/// Outline of a shape as a closed polyline, used for hit testing.
fn shape_polygon(kind: ShapeKind, points: &[Point]) -> Vec<(f64, f64)> {
    let Some((x0, y0, x1, y1)) = shape_box(points) else {
        return Vec::new();
    };
    match kind {
        ShapeKind::Line => {
            let a = points[0];
            let b = points.get(1).copied().unwrap_or(a);
            vec![(a.x, a.y), (b.x, b.y)]
        }
        ShapeKind::Rect => vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1), (x0, y0)],
        ShapeKind::Ellipse => {
            let cx = (x0 + x1) * 0.5;
            let cy = (y0 + y1) * 0.5;
            let rx = (x1 - x0) * 0.5;
            let ry = (y1 - y0) * 0.5;
            const STEPS: usize = 64;
            (0..=STEPS)
                .map(|step| {
                    let angle = TAU * step as f64 / STEPS as f64;
                    (cx + rx * angle.cos(), cy + ry * angle.sin())
                })
                .collect()
        }
        ShapeKind::Triangle => {
            let cx = (x0 + x1) * 0.5;
            vec![(cx, y0), (x1, y1), (x0, y1), (cx, y0)]
        }
        ShapeKind::Arrow => {
            let a = points[0];
            let b = points.get(1).copied().unwrap_or(a);
            vec![(a.x, a.y), (b.x, b.y)]
        }
    }
}

fn shape_segments(kind: ShapeKind, points: &[Point]) -> Vec<((f64, f64), (f64, f64))> {
    shape_polygon(kind, points)
        .windows(2)
        .map(|pair| (pair[0], pair[1]))
        .collect()
}

/// Whether a point falls inside the area a shape encloses (tapping a rectangle
/// selects it, tapping a line does not).
fn shape_contains(kind: ShapeKind, points: &[Point], x: f64, y: f64) -> bool {
    let Some((x0, y0, x1, y1)) = shape_box(points) else {
        return false;
    };
    match kind {
        ShapeKind::Line => false,
        ShapeKind::Rect => x >= x0 && x <= x1 && y >= y0 && y <= y1,
        ShapeKind::Ellipse => {
            let cx = (x0 + x1) * 0.5;
            let cy = (y0 + y1) * 0.5;
            let rx = (x1 - x0) * 0.5;
            let ry = (y1 - y0) * 0.5;
            if rx < 1e-6 || ry < 1e-6 {
                return false;
            }
            let nx = (x - cx) / rx;
            let ny = (y - cy) / ry;
            nx * nx + ny * ny <= 1.0
        }
        ShapeKind::Triangle => polygon_contains(&shape_polygon(kind, points), x, y),
        // The arrow is a line for the purposes of tapping it.
        ShapeKind::Arrow => false,
    }
}

fn polygon_contains(polygon: &[(f64, f64)], x: f64, y: f64) -> bool {
    let mut inside = false;
    for pair in polygon.windows(2) {
        let (x1, y1) = pair[0];
        let (x2, y2) = pair[1];
        if (y1 > y) != (y2 > y) {
            let t = (y - y1) / (y2 - y1);
            if x < x1 + t * (x2 - x1) {
                inside = !inside;
            }
        }
    }
    inside
}

/// Draw the in-progress stroke straight onto `ctx`. The stroke is borrowed, and
/// `scratch` carries its smoothed points between frames, so a motion event
/// neither copies the stroke nor allocates.
fn draw_live_stroke(
    ctx: &Context,
    scratch_ctx: &Context,
    stroke: &Stroke,
    zoom: f64,
    scratch: &mut Vec<Point>,
    dark_canvas: bool,
) {
    scratch_ctx.new_path();
    build_live_stroke_path(scratch_ctx, stroke, zoom, scratch);
    if let Ok(path) = scratch_ctx.copy_path() {
        paint_stroke(ctx, stroke, None, &path, 1.0, dark_canvas);
    }
}

/// Cheap path for the in-progress stroke: one cubic per input point instead of
/// resampling the whole line at sub-pixel intervals on every motion event.
/// The committed stroke is rebuilt at full quality when the pen is lifted.
fn build_live_stroke_path(ctx: &Context, stroke: &Stroke, zoom: f64, scratch: &mut Vec<Point>) {
    if let Some(kind) = stroke.shape {
        append_shape_path(ctx, kind, &stroke.points);
        return;
    }
    smooth_points_into(&stroke.points, scratch);
    if scratch.is_empty() {
        return;
    }
    if pressure_varies(stroke) {
        // Coarser outline than a committed stroke: while the pen is down the
        // curve only has to look right, and the final quality arrives on lift.
        let spacing = (LIVE_OUTLINE_SPACING / zoom).max(OUTLINE_SPACING);
        append_pressure_outline_with_spacing(ctx, scratch, stroke.width, spacing);
        return;
    }
    if scratch.len() == 1 {
        let (x, y) = (scratch[0].x, scratch[0].y);
        ctx.move_to(x, y);
        ctx.line_to(x + 0.01, y);
        return;
    }
    append_centripetal_spline(ctx, scratch);
}

pub(crate) fn build_stroke_path(ctx: &Context, stroke: &Stroke) {
    if let Some(kind) = stroke.shape {
        append_shape_path(ctx, kind, &stroke.points);
        return;
    }
    let points = smooth_points(&stroke.points);
    if points.is_empty() {
        return;
    }
    if pressure_varies(stroke) {
        append_pressure_outline(ctx, &points, stroke.width);
        return;
    }
    if points.len() == 1 {
        let (x, y) = (points[0].x, points[0].y);
        // A tiny segment plus round caps renders as a dot.
        ctx.move_to(x, y);
        ctx.line_to(x + 0.01, y);
        return;
    }
    append_centripetal_spline(ctx, &points);
}

/// Closed outline of a pen stroke whose width follows the pressure at each
/// sample, so it can be filled. Offsetting the centre line both ways and
/// filling the result gives the tapered line a real pen leaves behind; the
/// segments of the resulting path are winding-filled as one shape, so the
/// overlaps between the body, the caps and the sharp joins leave no seams.
fn append_pressure_outline(ctx: &Context, points: &[Point], base: f64) {
    append_pressure_outline_with_spacing(ctx, points, base, OUTLINE_SPACING);
}

/// The same outline, sampled at `spacing` world units: the live stroke trades
/// some smoothness for speed, the committed one is drawn at full quality.
fn append_pressure_outline_with_spacing(ctx: &Context, points: &[Point], base: f64, spacing: f64) {
    // Outline the same smooth curve a fixed-width stroke is drawn with, rather
    // than the raw samples: a fast curve would otherwise come out faceted.
    let points = resample_spline(points, spacing);
    let points = points.as_slice();
    // Repeated samples carry no direction, and a zero-length segment would make
    // the offset normal undefined.
    let mut samples: Vec<(f64, f64, f64)> = Vec::with_capacity(points.len());
    for point in points {
        let radius = pressure_half_width(base, point.p);
        match samples.last() {
            Some(last) if (last.0 - point.x).abs() < 1e-6 && (last.1 - point.y).abs() < 1e-6 => {
                // Keep the narrower half-width of the coincident samples.
                if let Some(last) = samples.last_mut() {
                    if radius < last.2 {
                        last.2 = radius;
                    }
                }
            }
            _ => samples.push((point.x, point.y, radius)),
        }
    }
    match samples.len() {
        0 => return,
        1 => {
            let (x, y, r) = samples[0];
            ctx.arc(x, y, r, 0.0, TAU);
            return;
        }
        _ => {}
    }

    let n = samples.len();
    let dir = |a: (f64, f64, f64), b: (f64, f64, f64)| {
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        let len = (dx * dx + dy * dy).sqrt();
        (dx / len, dy / len)
    };
    let mut left: Vec<(f64, f64)> = Vec::with_capacity(n);
    let mut right: Vec<(f64, f64)> = Vec::with_capacity(n);
    let mut joins: Vec<(f64, f64, f64)> = Vec::new();
    for i in 0..n {
        let (x, y, r) = samples[i];
        let (mut nx, mut ny, mut miter) = (0.0, 0.0, 1.0);
        match (i > 0, i + 1 < n) {
            (true, true) => {
                let into = dir(samples[i - 1], samples[i]);
                let out = dir(samples[i], samples[i + 1]);
                // Bisector of the two directions, so the offset edges meet.
                let (mut bx, mut by) = (into.0 + out.0, into.1 + out.1);
                let len = (bx * bx + by * by).sqrt();
                if len < 1e-6 {
                    (bx, by) = into;
                } else {
                    bx /= len;
                    by /= len;
                }
                nx = -by;
                ny = bx;
                // `cos` is the cosine of the turn; a miter has to be
                // 1 / sin(half the interior angle) long, and the interior angle
                // is PI minus the turn, so sin(theta / 2) = sqrt((1 + cos) / 2).
                let cos = (into.0 * out.0 + into.1 * out.1).clamp(-1.0, 1.0);
                let sin_half = (((1.0 + cos) * 0.5).max(0.0)).sqrt().max(1e-6);
                let needed = 1.0 / sin_half;
                if needed <= MITER_LIMIT {
                    miter = needed;
                } else {
                    // Too sharp for a miter: cap the offset and round the join.
                    joins.push((x, y, r));
                }
            }
            (false, true) => {
                let out = dir(samples[i], samples[i + 1]);
                nx = -out.1;
                ny = out.0;
            }
            (true, false) => {
                let into = dir(samples[i - 1], samples[i]);
                nx = -into.1;
                ny = into.0;
            }
            _ => {}
        }
        left.push((x + nx * r * miter, y + ny * r * miter));
        right.push((x - nx * r * miter, y - ny * r * miter));
    }

    ctx.move_to(left[0].0, left[0].1);
    for point in &left[1..] {
        ctx.line_to(point.0, point.1);
    }
    for point in right.iter().rev() {
        ctx.line_to(point.0, point.1);
    }
    ctx.close_path();

    // Round caps and rounded joins, as extra subpaths. In Cairo's y-down space
    // these wind the same way as the body outline, so the nonzero fill rule adds
    // them to it instead of punching holes where they overlap.
    for &(x, y, r) in [samples[0], samples[n - 1]].iter() {
        ctx.new_sub_path();
        ctx.arc_negative(x, y, r, 0.0, -TAU);
    }
    for &(x, y, r) in &joins {
        ctx.new_sub_path();
        ctx.arc_negative(x, y, r, 0.0, -TAU);
    }
}

/// Sample the centripetal spline the strokes are drawn with, so a pressure
/// outline follows a smooth curve instead of the raw pointer samples.
fn resample_spline(points: &[Point], spacing: f64) -> Vec<Point> {
    let n = points.len();
    if n < 3 || spacing <= 0.0 {
        return points.to_vec();
    }
    let mut out: Vec<Point> = Vec::with_capacity(n * 2);
    out.push(points[0]);
    for i in 0..n - 1 {
        let p0 = points[i.saturating_sub(1)];
        let p1 = points[i];
        let p2 = points[i + 1];
        let p3 = points[(i + 2).min(n - 1)];
        let (c1, c2) = centripetal_controls(p0, p1, p2, p3);
        // The control polygon bounds the arc length well enough to pick a step.
        let rough = (c1.0 - p1.x).hypot(c1.1 - p1.y)
            + (c2.0 - c1.0).hypot(c2.1 - c1.1)
            + (p2.x - c2.0).hypot(p2.y - c2.1);
        let steps = ((rough / spacing).ceil() as usize).clamp(1, 24);
        for step in 1..=steps {
            let t = step as f64 / steps as f64;
            let (x, y) = cubic_point(p1.x, p1.y, c1, c2, p2.x, p2.y, t);
            out.push(Point {
                x,
                y,
                p: p1.p + (p2.p - p1.p) * t,
            });
        }
    }
    out
}

/// Point at `t` on one cubic Bezier segment.
fn cubic_point(
    x0: f64,
    y0: f64,
    c1: (f64, f64),
    c2: (f64, f64),
    x1: f64,
    y1: f64,
    t: f64,
) -> (f64, f64) {
    let u = 1.0 - t;
    let a = u * u * u;
    let b = 3.0 * u * u * t;
    let c = 3.0 * u * t * t;
    let d = t * t * t;
    (
        a * x0 + b * c1.0 + c * c2.0 + d * x1,
        a * y0 + b * c1.1 + c * c2.1 + d * y1,
    )
}

/// Append a centripetal Catmull-Rom spline as cubic Beziers, one curve per
/// input segment. This is the same curve the old dense 0.8 px sampler
/// approximated, but with one cubic per sample instead of one per 0.8 px of
/// travel, which shrinks the path (and the cost of `stroke()`) several-fold.
fn append_centripetal_spline(ctx: &Context, points: &[Point]) {
    let n = points.len();
    ctx.move_to(points[0].x, points[0].y);
    for i in 0..n - 1 {
        let p0 = points[i.saturating_sub(1)];
        let p1 = points[i];
        let p2 = points[i + 1];
        let p3 = points[(i + 2).min(n - 1)];
        let (c1, c2) = centripetal_controls(p0, p1, p2, p3);
        ctx.curve_to(c1.0, c1.1, c2.0, c2.1, p2.x, p2.y);
    }
}

/// Centripetal knot spacing (square root of the chord length).
fn knot(a: Point, b: Point) -> f64 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    (dx * dx + dy * dy).sqrt().sqrt().max(1e-4)
}

/// Cubic Bezier control points of the centripetal Catmull-Rom segment
/// `p1 -> p2`. For non-uniform knots `t0..t3` this is exactly
/// `p1 + (p2 - p0) * (t2 - t1) / (3 (t2 - t0))` and
/// `p2 - (p3 - p1) * (t2 - t1) / (3 (t3 - t1))`.
fn centripetal_controls(p0: Point, p1: Point, p2: Point, p3: Point) -> ((f64, f64), (f64, f64)) {
    let k0 = knot(p0, p1);
    let k1 = knot(p1, p2);
    let k2 = knot(p2, p3);
    let a = k1 / (3.0 * (k0 + k1).max(1e-6));
    let b = k1 / (3.0 * (k1 + k2).max(1e-6));
    (
        (p1.x + (p2.x - p0.x) * a, p1.y + (p2.y - p0.y) * a),
        (p2.x - (p3.x - p1.x) * b, p2.y - (p3.y - p1.y) * b),
    )
}

/// Smooth sparse, uneven pen samples before interpolation. Fast strokes
/// produce fewer points per distance, so a light moving average removes the
/// angular kinks that would otherwise survive the spline.
fn smooth_points(points: &[Point]) -> Vec<Point> {
    let mut out = Vec::new();
    smooth_points_into(points, &mut out);
    out
}

/// `smooth_points` into a buffer that is reused between frames, so drawing the
/// live stroke does not allocate a fresh `Vec` on every motion event. The three
/// tap average is done in place: each step keeps the untouched previous sample
/// before overwriting it.
fn smooth_points_into(points: &[Point], out: &mut Vec<Point>) {
    out.clear();
    out.extend_from_slice(points);
    if points.len() <= 2 {
        return;
    }

    let mut spacing = 0.0;
    for pair in points.windows(2) {
        let dx = pair[1].x - pair[0].x;
        let dy = pair[1].y - pair[0].y;
        spacing += (dx * dx + dy * dy).sqrt();
    }
    spacing /= (points.len() - 1) as f64;
    let passes = if spacing > 6.0 { 2 } else { 1 };

    for _ in 0..passes {
        let mut previous = out[0];
        let mut current = out[1];
        for i in 1..out.len() - 1 {
            let next = out[i + 1];
            out[i].x = previous.x * 0.25 + current.x * 0.5 + next.x * 0.25;
            out[i].y = previous.y * 0.25 + current.y * 0.5 + next.y * 0.25;
            previous = current;
            current = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_pages_either_side_of_the_visible_ones_stay_cached() {
        // A single visible page keeps its neighbours, so paging back and forth
        // does not re-render.
        assert_eq!(pdf_keep_window(4, 4, 20), (2, 6));
        // At either end the window clamps instead of wrapping.
        assert_eq!(pdf_keep_window(0, 0, 20), (0, 2));
        assert_eq!(pdf_keep_window(19, 19, 20), (17, 19));
        // A window wider than the cap shrinks to the pages that are on screen.
        assert_eq!(pdf_keep_window(5, 15, 40), (5, 15));
        // The whole document fits when it is small enough.
        assert_eq!(pdf_keep_window(1, 2, 4), (0, 3));
    }

    #[test]
    fn pdf_scale_snaps_to_the_sharpest_step_that_covers_the_zoom() {
        assert_eq!(pdf_scale_for(0.9), 1.0);
        assert_eq!(pdf_scale_for(1.0), 1.0);
        assert_eq!(pdf_scale_for(1.01), 1.4);
        // Beyond the ladder the pages still render at the top step rather than
        // shrinking back, which keeps text readable when zoomed far in.
        assert_eq!(pdf_scale_for(6.0), 4.0);
        assert_eq!(pdf_scale_for(0.1), 0.5);
    }

    #[test]
    fn a_zoom_step_keeps_the_bitmaps_already_on_screen() {
        let mut state = State::new();
        state.note = Some(Note::new(NoteKind::Pdf, "test"));
        state.pdf_pages.insert(
            0,
            CachedPdf::new(ImageSurface::create(Format::ARgb32, 8, 8).unwrap(), 1.0),
        );
        state.pdf_scale = 1.0;
        state.pdf_pending.insert((0, 0));
        let generation = state.pdf_generation;

        // Zooming to a sharper step asks for a new render but keeps the softer
        // bitmap, so no page blanks out while the render thread works.
        state.begin_pdf_scale_step(1.4);
        assert_eq!(state.pdf_scale, 1.4);
        assert_ne!(state.pdf_generation, generation);
        assert!(state.pdf_pending.is_empty());
        assert_eq!(state.pdf_pages.len(), 1);
        assert_eq!(state.pdf_pages[&0].scale, 1.0);
        assert!(pdf_needs_render(&state.pdf_pages, 0, 1.4));
        // A page rendered at the current step is not queued again, and a page
        // that was never cached always is.
        assert!(!pdf_needs_render(&state.pdf_pages, 0, 1.0));
        assert!(pdf_needs_render(&state.pdf_pages, 1, 1.0));
    }

    /// Render page 0 with the camera origin at `view`'s corner, optionally
    /// without culling, and return the pixels.
    fn render_page(
        state: &mut State,
        view: Rect,
        cull: Option<Rect>,
        (w, h): (i32, i32),
    ) -> Vec<u8> {
        let mut surface = ImageSurface::create(Format::ARgb32, w, h).unwrap();
        {
            let ctx = Context::new(&surface).unwrap();
            ctx.set_antialias(cairo::Antialias::Best);
            ctx.translate(-view.x, -view.y);
            state.draw_page_strokes(&ctx, 0, cull, false);
        }
        pixels(&mut surface)
    }

    #[test]
    fn a_culled_page_paints_the_same_pixels_in_the_same_z_order() {
        // Overlapping pen and highlighter strokes, so a wrong z-order or a
        // missed candidate would show up in the pixels.
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Infinite, "z-order");
        for i in 0..60u64 {
            let x = 40.0 + (i % 10) as f64 * 55.0;
            let y = 40.0 + (i / 10) as f64 * 40.0;
            note.pages[0].strokes.push(Stroke {
                id: i + 1,
                tool: if i % 5 == 0 {
                    StrokeTool::Highlighter
                } else {
                    StrokeTool::Pen
                },
                color: if i % 3 == 0 { "#c0392b" } else { "#23262b" }.into(),
                width: 6.0,
                points: vec![
                    Point { x, y, p: 0.5 },
                    Point {
                        x: x + 90.0,
                        y: y + 30.0,
                        p: 0.9,
                    },
                    Point {
                        x: x + 150.0,
                        y: y + 10.0,
                        p: 0.5,
                    },
                ],
                shape: None,
                filled: false,
            });
        }
        state.note = Some(note);
        state.rebuild_spatial();

        let view = Rect {
            x: 60.0,
            y: 50.0,
            w: 300.0,
            h: 200.0,
        };
        // The surface shows exactly the view, so a stroke from outside it has
        // nowhere to leak into.
        let culled = render_page(&mut state, view, Some(view), (300, 200));
        let whole = render_page(&mut state, view, None, (300, 200));
        assert_eq!(
            pixel_diff(&culled, &whole),
            0,
            "the culled draw must match an unculled one"
        );

        // And the candidate set really is a subset, not the whole page.
        let visible = state.page_query(0).in_rect(view);
        assert!(
            visible.len() < 60,
            "culling found {} strokes",
            visible.len()
        );
        assert!(!visible.is_empty());
    }

    #[test]
    fn moving_strokes_moves_their_grid_bounds() {
        let mut state = state_with_stroke();
        state.rebuild_spatial();
        let before = state
            .spatial
            .get_meta(1)
            .expect("meta")
            .bounds
            .expect("bounds");
        let near_origin = Rect {
            x: 0.0,
            y: 0.0,
            w: 40.0,
            h: 40.0,
        };
        let after_move = Rect {
            x: 90.0,
            y: 0.0,
            w: 40.0,
            h: 40.0,
        };
        assert_eq!(state.page_query(0).in_rect(near_origin), vec![0]);

        // The drag moves the points and the index entry by the same step.
        state.note_strokes_moved(0, &[1], 100.0, 0.0);
        for stroke in state.note.as_mut().unwrap().pages[0].strokes.iter_mut() {
            for point in &mut stroke.points {
                point.x += 100.0;
            }
        }
        let after = state
            .spatial
            .get_meta(1)
            .expect("meta")
            .bounds
            .expect("bounds");
        assert!(
            (after.x - (before.x + 100.0)).abs() < 1e-9,
            "bounds did not follow the move: {after:?}"
        );
        assert!(
            state.page_query(0).in_rect(near_origin).is_empty(),
            "the stroke must leave the old viewport"
        );
        assert_eq!(state.page_query(0).in_rect(after_move), vec![0]);
    }

    #[test]
    fn the_grid_follows_erases_and_their_undo() {
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Infinite, "erase");
        for i in 0..5u64 {
            note.pages[0].strokes.push(Stroke {
                id: i + 1,
                tool: StrokeTool::Pen,
                color: "#000000".into(),
                width: 4.0,
                points: vec![
                    Point {
                        x: 20.0 + i as f64 * 40.0,
                        y: 20.0,
                        p: 0.5,
                    },
                    Point {
                        x: 40.0 + i as f64 * 40.0,
                        y: 40.0,
                        p: 0.5,
                    },
                ],
                shape: None,
                filled: false,
            });
        }
        state.note = Some(note);
        state.rebuild_spatial();

        // Erase the stroke in the middle exactly as `pointer_up` does.
        let removed = state.note.as_mut().unwrap().pages[0].strokes.remove(2);
        state.note_stroke_removed(0, removed.id);
        let action = Action::Erase {
            page: 0,
            items: vec![(2, removed.clone())],
        };
        assert!(state.erase_hits(0, 120.0, 30.0, 6.0).is_empty());
        // The strokes behind it shifted down one position.
        assert_eq!(
            state.note.as_ref().unwrap().pages[0].strokes[2].id,
            removed.id + 1
        );
        let whole_page = Rect {
            x: 0.0,
            y: 0.0,
            w: 260.0,
            h: 100.0,
        };
        assert_eq!(state.page_query(0).in_rect(whole_page), vec![0, 1, 2, 3]);

        // Undo puts it back at its old position and the grid finds it again.
        assert!(state.apply_action(&action, false));
        state.sync_spatial_action(&action, false);
        assert_eq!(
            state.note.as_ref().unwrap().pages[0].strokes[2].id,
            removed.id
        );
        assert_eq!(state.erase_hits(0, 120.0, 30.0, 6.0), vec![2]);
        assert_eq!(state.page_query(0).in_rect(whole_page), vec![0, 1, 2, 3, 4]);
    }

    fn state_with_stroke() -> State {
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Infinite, "test");
        note.pages[0].strokes.push(Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 4.0,
            points: vec![
                Point {
                    x: 10.0,
                    y: 10.0,
                    p: 0.5,
                },
                Point {
                    x: 20.0,
                    y: 20.0,
                    p: 0.5,
                },
            ],
            shape: None,
            filled: false,
        });
        state.layout = note.layout();
        state.note = Some(note);
        state.tool = Tool::Select;
        state
    }

    fn paged_state(pages: usize) -> State {
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Paged, "test");
        while note.pages.len() < pages {
            note.add_page();
        }
        state.layout = note.layout();
        state.note = Some(note);
        state
    }

    fn ink_at(x: f64, y: f64) -> Stroke {
        Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 4.0,
            points: vec![Point { x, y, p: 0.5 }],
            shape: None,
            filled: false,
        }
    }

    #[test]
    fn ink_stays_on_its_sheet_when_pages_move_around_it() {
        let mut note = Note::new(NoteKind::Paged, "test");
        note.add_page();
        note.add_page();
        // A dot 10 units below the top of the third sheet.
        let top = note.page_tops()[2];
        note.pages[2].strokes.push(ink_at(40.0, top + 10.0));

        // A page inserted above pushes the sheet down, and its ink with it.
        note.insert_page(0, Page::default(), PaperSize::A4Portrait.world());
        let top = note.page_tops()[3];
        assert_eq!(note.pages[3].strokes[0].points[0].y, top + 10.0);

        // Removing a page above pulls it back up.
        note.remove_page(0).unwrap();
        let top = note.page_tops()[2];
        assert_eq!(note.pages[2].strokes[0].points[0].y, top + 10.0);

        // Growing a page above pushes everything below it down.
        note.set_page_size(0, PaperSize::Wide16x9.world());
        let top = note.page_tops()[2];
        assert_eq!(note.pages[2].strokes[0].points[0].y, top + 10.0);

        // Reordering carries the ink with its own sheet.
        note.move_page(2, 0);
        assert_eq!(
            note.pages[0].strokes[0].points[0].y,
            note.page_tops()[0] + 10.0
        );
    }

    #[test]
    fn shift_snaps_shapes_to_regular_forms() {
        // A nearly horizontal line becomes exactly horizontal, keeping its
        // length so the gesture still reaches where the pen went.
        let (x, y) = snap_shape_point(ShapeKind::Line, (10.0, 10.0), (110.0, 18.0));
        assert!((y - 10.0).abs() < 1e-9, "y {y}");
        assert!((x - 10.0 - (100.0f64 * 100.0 + 64.0).sqrt()).abs() < 1e-9);

        // Diagonal gestures land on 45 degrees.
        let (x, y) = snap_shape_point(ShapeKind::Line, (0.0, 0.0), (100.0, 80.0));
        assert!((x - y).abs() < 1e-9, "x {x} y {y}");

        // Boxes become squares, in the direction the pen went.
        let (x, y) = snap_shape_point(ShapeKind::Rect, (0.0, 0.0), (120.0, -40.0));
        assert_eq!((x, y), (120.0, -120.0));
        let (x, y) = snap_shape_point(ShapeKind::Ellipse, (50.0, 50.0), (20.0, 90.0));
        assert_eq!((x, y), (10.0, 90.0));
    }

    #[test]
    fn a_lasso_selects_the_strokes_it_encloses() {
        let inside = ink_at(50.0, 50.0);
        let outside = ink_at(200.0, 200.0);
        let crossing = Stroke {
            points: vec![
                Point {
                    x: 40.0,
                    y: 60.0,
                    p: 0.5,
                },
                Point {
                    x: 300.0,
                    y: 60.0,
                    p: 0.5,
                },
            ],
            ..ink_at(0.0, 0.0)
        };
        let lasso = [(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)];

        assert!(stroke_touches_lasso(&inside, &lasso));
        assert!(!stroke_touches_lasso(&outside, &lasso));
        // Only part of the stroke has to be inside.
        assert!(stroke_touches_lasso(&crossing, &lasso));
        // A stray click is not a lasso.
        assert!(!stroke_touches_lasso(&inside, &lasso[..2]));
    }

    #[test]
    fn the_eraser_can_be_limited_to_highlighter_marks() {
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Infinite, "test");
        let pen = ink_at(50.0, 50.0);
        let mut marker = ink_at(50.0, 50.0);
        marker.id = 2;
        marker.tool = StrokeTool::Highlighter;
        note.pages[0].strokes = vec![pen, marker];
        state.note = Some(note);
        state.rebuild_spatial();

        let every = state.erase_hits(0, 50.0, 50.0, 10.0);
        assert_eq!(every.len(), 2);

        state.eraser_marker_only = true;
        let markers = state.erase_hits(0, 50.0, 50.0, 10.0);
        assert_eq!(markers, vec![1], "only the highlighter should be hit");
    }

    #[test]
    fn an_arrow_is_a_line_for_tapping_but_draws_a_head() {
        let points = vec![
            Point {
                x: 10.0,
                y: 10.0,
                p: 0.5,
            },
            Point {
                x: 90.0,
                y: 50.0,
                p: 0.5,
            },
        ];
        assert_eq!(
            shape_polygon(ShapeKind::Arrow, &points),
            vec![(10.0, 10.0), (90.0, 50.0)]
        );
        assert!(!shape_contains(ShapeKind::Arrow, &points, 50.0, 30.0));
    }

    #[test]
    fn new_pages_continue_the_paper_of_the_page_before_them() {
        let mut note = Note::new(NoteKind::Paged, "test");
        note.pages[0].pattern = PaperPattern::Grid;
        note.page_sizes[0] = PaperSize::Wide16x9.world();
        note.add_page();
        assert_eq!(note.pages[1].pattern, PaperPattern::Grid);
        assert_eq!(note.page_sizes[1], PaperSize::Wide16x9.world());
    }

    #[test]
    fn page_removal_and_moving_carry_their_paper_along() {
        let mut note = Note::new(NoteKind::Paged, "test");
        note.add_page();
        note.pages[0].pattern = PaperPattern::Ruled;
        note.page_sizes[0] = PaperSize::A4Landscape.world();
        note.pages[1].pattern = PaperPattern::Dots;

        assert!(note.move_page(0, 1));
        assert_eq!(note.pages[0].pattern, PaperPattern::Dots);
        assert_eq!(note.pages[1].pattern, PaperPattern::Ruled);
        assert_eq!(note.page_sizes[1], PaperSize::A4Landscape.world());

        let (removed, size) = note.remove_page(1).unwrap();
        assert_eq!(removed.pattern, PaperPattern::Ruled);
        assert_eq!(size, PaperSize::A4Landscape.world());
        assert_eq!(note.pages.len(), 1);

        // The last sheet of a note stays, so a note cannot lose all its pages.
        assert!(note.remove_page(0).is_none());
    }

    #[test]
    fn undo_restores_removed_pages_and_their_paper() {
        let mut state = paged_state(3);
        state.note.as_mut().unwrap().pages[1].pattern = PaperPattern::Dots;
        state.note.as_mut().unwrap().page_sizes[1] = PaperSize::B5Portrait.world();
        let page = state.note.as_ref().unwrap().pages[1].clone();
        let action = Action::PageRemove {
            index: 1,
            page,
            size: PaperSize::B5Portrait.world(),
        };

        assert!(state.apply_action(&action, true));
        assert_eq!(state.note.as_ref().unwrap().pages.len(), 2);

        assert!(state.apply_action(&action, false));
        let note = state.note.as_ref().unwrap();
        assert_eq!(note.pages.len(), 3);
        assert_eq!(note.pages[1].pattern, PaperPattern::Dots);
        assert_eq!(note.page_sizes[1], PaperSize::B5Portrait.world());
    }

    #[test]
    fn undo_lifts_an_inserted_page_out_again() {
        let mut state = paged_state(2);
        let page = Page {
            strokes: Vec::new(),
            pattern: PaperPattern::Ruled,
        };
        let action = Action::PageInsert {
            index: 1,
            page: page.clone(),
            size: PaperSize::A4Landscape.world(),
        };

        assert!(state.apply_action(&action, true));
        assert_eq!(
            state.note.as_ref().unwrap().pages[1].pattern,
            PaperPattern::Ruled
        );

        assert!(state.apply_action(&action, false));
        let note = state.note.as_ref().unwrap();
        assert_eq!(note.pages.len(), 2);
        assert_eq!(note.pages[1].pattern, PaperPattern::Blank);
    }

    #[test]
    fn page_moves_undo_in_both_directions() {
        let mut state = paged_state(3);
        state.note.as_mut().unwrap().pages[0].pattern = PaperPattern::Grid;
        let action = Action::PageMove { from: 0, to: 2 };

        assert!(state.apply_action(&action, true));
        assert_eq!(
            state.note.as_ref().unwrap().pages[2].pattern,
            PaperPattern::Grid
        );

        assert!(state.apply_action(&action, false));
        assert_eq!(
            state.note.as_ref().unwrap().pages[0].pattern,
            PaperPattern::Grid
        );
    }

    // ---- Patch A verification and benchmark ---------------------------------

    /// Deterministic generator so the heavy-page benchmark needs no `rand`.
    struct Lcg(u64);

    impl Lcg {
        fn next_f64(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// The heaviest page of the measured `sumi.db`: 9,361 strokes, 123,360
    /// sample points, 99.7% of the strokes pressure aware, spread over the
    /// 7,800 x 7,800 world units of a page at full zoom out.
    fn heavy_page_state() -> State {
        const STROKES: usize = 9_361;
        const WIDE_STROKES: usize = 1_667; // gives exactly 123,360 points
        const WITH_PRESSURE: usize = 9_333; // 99.7% of 9,361
        const SPAN: f64 = 7_800.0;

        let mut rng = Lcg(0x5eed_1234);
        let mut strokes = Vec::with_capacity(STROKES);
        for i in 0..STROKES {
            // 1,667 long strokes give exactly the 123,360 points of the note.
            let sample_count = 13 + usize::from(i < WIDE_STROKES);
            let x = rng.next_f64() * SPAN;
            let y = rng.next_f64() * SPAN;
            let angle = rng.next_f64() * TAU;
            let length = 8.0 + rng.next_f64() * 60.0;
            let pressure = i < WITH_PRESSURE;
            let mut points = Vec::with_capacity(sample_count);
            for sample in 0..sample_count {
                let t = sample as f64 / (sample_count - 1) as f64;
                let p = if pressure {
                    0.5 + 0.45 * (t * PI).sin()
                } else {
                    0.5
                };
                points.push(Point {
                    x: x + angle.cos() * length * t,
                    y: y + angle.sin() * length * t,
                    p,
                });
            }
            strokes.push(Stroke {
                id: i as u64 + 1,
                tool: if !pressure && i % 4 == 0 {
                    StrokeTool::Highlighter
                } else {
                    StrokeTool::Pen
                },
                color: if i % 7 == 0 { "#c0392b" } else { "#23262b" }.into(),
                width: 1.0 + rng.next_f64() * 5.0,
                points,
                shape: None,
                filled: false,
            });
        }
        assert_eq!(strokes.len(), STROKES);

        let mut note = Note::new(NoteKind::Infinite, "heavy");
        note.pages[0].strokes = strokes;
        let mut state = State::new();
        state.note = Some(note);
        state.rebuild_spatial();
        assert_eq!(state.spatial.len(), STROKES);
        state
    }

    /// Patch A verification: the three numbers the optimisation plan targets,
    /// measured on a page as heavy as the real note, plus the proof that the
    /// culled paths still cover the ink.
    ///
    /// Debug builds run everything several times slower, so the assertion
    /// ceilings are widened there; the measured timings are always printed.
    #[test]
    fn heavy_page_stays_within_the_patch_a_budgets() {
        let (w, h) = (1280, 800);
        let mut state = heavy_page_state();
        state.width = w;
        state.height = h;
        state.camera = Camera {
            tx: -320.0,
            ty: -260.0,
            zoom: 1.0,
        };
        state.cache_dirty = true;

        // ---- 1. Repaint after one committed stroke ---------------------------
        let mut cache = ImageSurface::create(Format::ARgb32, w, h).unwrap();
        state.repaint_cache(&cache, w, h, 1.0, None);
        state.cache_camera = state.camera;
        assert!(
            ink_pixels(&mut cache) > 0,
            "the culled draw has to paint the ink"
        );
        let view = state.view_bounds();
        let visible = state.ensure_page_paths(0, Some(view));
        assert!(
            visible.len() < 2_000,
            "the viewport should only reach a fraction of the 9,361 strokes, got {}",
            visible.len()
        );
        let ctx = Context::new(&cache).unwrap();
        // A stroke-sized damaged region, as `pointer_up` damages one.
        let region = Rect {
            x: 340.0,
            y: 280.0,
            w: 180.0,
            h: 90.0,
        };
        state.repaint_region(&ctx, w, h, 1.0, region);
        let reps = 30;
        let started = std::time::Instant::now();
        for _ in 0..reps {
            state.repaint_region(&ctx, w, h, 1.0, region);
        }
        let repaint = started.elapsed() / reps;

        // ---- 2. Eraser hit test on the same page ----------------------------
        let target = state.note.as_ref().unwrap().pages[0].strokes[4_000].clone();
        let (ex, ey) = (target.points[6].x, target.points[6].y);
        let hits = state.erase_hits(0, ex, ey, 13.0);
        assert!(
            !hits.is_empty(),
            "the eraser should find the stroke under it"
        );
        let queries = 2_000;
        let started = std::time::Instant::now();
        for _ in 0..queries {
            std::hint::black_box(state.erase_hits(0, ex, ey, 13.0));
        }
        let eraser = started.elapsed() / queries;

        // ---- 3. A continuous zoom frame ------------------------------------
        // While zooming, the frame paints the cached surface with a cheap
        // transform instead of rebuilding the scene.
        let screen = ImageSurface::create(Format::ARgb32, w, h).unwrap();
        let frame_ctx = Context::new(&screen).unwrap();
        let frames = 120;
        let started = std::time::Instant::now();
        for step in 0..frames {
            let ratio = 1.0 + (step as f64) * 0.001;
            let _ = frame_ctx.save();
            frame_ctx.translate(640.0 - 640.0 * ratio, 400.0 - 400.0 * ratio);
            frame_ctx.scale(ratio, ratio);
            let _ = frame_ctx.set_source_surface(&cache, 0.0, 0.0);
            let _ = frame_ctx.paint();
            let _ = frame_ctx.restore();
        }
        let zoom_frame = started.elapsed() / frames;

        // Reference: what a full viewport rebuild of the same page costs.
        let started = std::time::Instant::now();
        state.repaint_cache(&screen, w, h, 1.0, None);
        let full_frame = started.elapsed();

        // ---- Report --------------------------------------------------------
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        println!(
            "heavy page: 9,361 strokes / 123,360 points\n  \
             damaged repaint ({}x{} world units, {} strokes in view): {:.3}ms\n  \
             eraser hit test ({} hits): {:.3}us\n  \
             zoom frame (cached surface blit): {:.3}ms\n  \
             full viewport rebuild (reference): {:.3}ms",
            region.w as i32,
            region.h as i32,
            visible.len(),
            ms(repaint),
            hits.len(),
            eraser.as_secs_f64() * 1e6,
            ms(zoom_frame),
            ms(full_frame),
        );

        // The plan's budgets: < 3ms per stroke repaint, < 0.5ms per eraser hit
        // test, < 2ms per zoom frame. A debug build is roughly an order of
        // magnitude slower, so it gets a widened ceiling instead of a false
        // failure; `cargo test --release` checks the real numbers.
        let slack = if cfg!(debug_assertions) { 20.0 } else { 1.0 };
        assert!(
            ms(repaint) < 3.0 * slack,
            "stroke repaint took {:.3}ms",
            ms(repaint)
        );
        assert!(
            ms(eraser) < 0.5 * slack,
            "eraser hit test took {:.3}ms",
            ms(eraser)
        );
        assert!(
            ms(zoom_frame) < 2.0 * slack,
            "zoom frame took {:.3}ms",
            ms(zoom_frame)
        );
    }

    /// Number of non-transparent pixels in a surface, used to prove the culled
    /// draw still paints the ink.
    fn ink_pixels(surface: &mut ImageSurface) -> usize {
        let stride = surface.stride() as usize;
        let height = surface.height() as usize;
        let data = surface.data().unwrap();
        (0..height)
            .flat_map(|row| (0..stride / 4).map(move |col| row * stride + col * 4))
            .filter(|offset| data[offset + 3] > 0)
            .count()
    }

    fn render_state(
        state: &mut State,
        w: i32,
        h: i32,
        previous: Option<ImageSurface>,
    ) -> ImageSurface {
        let surface = ImageSurface::create(Format::ARgb32, w, h).unwrap();
        state.repaint_cache(&surface, w, h, 1.0, previous);
        surface
    }

    fn pixels(surface: &mut ImageSurface) -> Vec<u8> {
        let stride = surface.stride() as usize;
        let height = surface.height() as usize;
        let mut data = surface.data().unwrap();
        data.as_mut()
            .to_vec()
            .chunks(4)
            .take(stride * height / 4)
            .flatten()
            .copied()
            .collect()
    }

    fn pixel_diff(a: &[u8], b: &[u8]) -> usize {
        a.iter().zip(b.iter()).filter(|(x, y)| x != y).count()
    }

    fn assert_close(mut a: ImageSurface, mut b: ImageSurface, what: &str) {
        let pa = pixels(&mut a);
        let pb = pixels(&mut b);
        let differing = pixel_diff(&pa, &pb);
        assert!(
            differing < pa.len() / 200,
            "{what} differs from a full render: {differing} of {} bytes",
            pa.len()
        );
    }

    #[test]
    fn panned_cache_matches_a_full_render() {
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Paged, "pan");
        note.add_page();
        note.pages[1].strokes.push(Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 6.0,
            points: vec![
                Point {
                    x: 120.0,
                    y: 300.0,
                    p: 0.5,
                },
                Point {
                    x: 400.0,
                    y: 500.0,
                    p: 0.5,
                },
                Point {
                    x: 700.0,
                    y: 320.0,
                    p: 0.5,
                },
            ],
            shape: None,
            filled: false,
        });
        state.layout = note.layout();
        state.note = Some(note);
        state.width = 800;
        state.height = 700;
        state.camera = Camera {
            tx: -40.0,
            ty: -220.0,
            zoom: 0.7,
        };

        // First frame fills the cache from scratch.
        state.cache_dirty = true;
        let first = render_state(&mut state, 800, 700, None);
        state.cache = Some(first);
        state.cache_camera = state.camera;

        // Pan by a non-integer offset, as a trackpad drag would.
        state.camera.tx += 37.0;
        state.camera.ty -= 23.0;
        let previous = state.cache.take();
        let panned = render_state(&mut state, 800, 700, previous);

        // The same camera, rendered from scratch.
        state.cache = None;
        state.cache_camera = state.camera;
        let fresh = render_state(&mut state, 800, 700, None);

        let mut panned = panned;
        let mut fresh = fresh;
        let a = pixels(&mut panned);
        let b = pixels(&mut fresh);
        let differing = pixel_diff(&a, &b);
        assert!(
            differing < a.len() / 200,
            "strip redraw differs from a full render: {differing} of {} bytes",
            a.len()
        );
    }

    #[test]
    fn panning_ping_pongs_between_two_cache_surfaces() {
        // A panned frame must hand the frame it replaced back as the spare
        // buffer, so the next pan reuses that surface instead of allocating.
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Infinite, "pingpong");
        note.pages[0].strokes.push(Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 4.0,
            points: vec![
                Point {
                    x: 40.0,
                    y: 40.0,
                    p: 0.5,
                },
                Point {
                    x: 260.0,
                    y: 200.0,
                    p: 0.5,
                },
            ],
            shape: None,
            filled: false,
        });
        state.note = Some(note);
        state.width = 400;
        state.height = 300;

        state.cache_dirty = true;
        let first = render_state(&mut state, 400, 300, None);
        state.cache = Some(first);
        state.cache_camera = state.camera;
        assert!(state.cache_spare.is_none());

        state.camera.tx += 12.0;
        state.camera.ty -= 7.0;
        let previous = state.cache.take();
        state.cache = Some(render_state(&mut state, 400, 300, previous));
        let spare = state
            .cache_spare
            .as_ref()
            .expect("the replaced frame becomes the spare buffer");
        assert_eq!((spare.width(), spare.height()), (400, 300));

        // The spare is taken for the next repaint, at no allocation cost.
        let surface = state
            .take_cache_surface(400, 300)
            .expect("the spare surface is reused");
        assert!(state.cache_spare.is_none());
        assert_eq!((surface.width(), surface.height()), (400, 300));
    }

    #[test]
    fn smoothing_into_a_reused_buffer_matches_the_allocating_version() {
        let points: Vec<Point> = (0..40)
            .map(|i| Point {
                x: 10.0 + (i as f64) * 9.0 + ((i % 3) as f64) * 0.5,
                y: 20.0 + (((i * i) % 17) as f64) * 1.5,
                p: 0.5,
            })
            .collect();
        let expected = smooth_points(&points);
        // Start from a dirty buffer: the smoothed points replace all of it.
        let mut buffer = vec![
            Point {
                x: -1.0,
                y: -1.0,
                p: 0.0,
            };
            7
        ];
        smooth_points_into(&points, &mut buffer);
        assert_eq!(buffer.len(), expected.len());
        for (got, want) in buffer.iter().zip(expected.iter()) {
            assert!((got.x - want.x).abs() < 1e-12 && (got.y - want.y).abs() < 1e-12);
        }
    }

    #[test]
    fn the_live_stroke_outline_is_coarser_than_the_committed_one() {
        // While the pen is down the outline is sampled in screen space, so it
        // costs less per motion event; the committed stroke is rebuilt fine.
        let stroke = Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 8.0,
            points: (0..60)
                .map(|i| Point {
                    x: 20.0 + (i as f64) * 6.0,
                    y: 100.0 + ((i as f64) * 0.7).sin() * 30.0,
                    p: 0.3 + ((i % 5) as f64) * 0.15,
                })
                .collect(),
            shape: None,
            filled: false,
        };
        let surface = ImageSurface::create(Format::ARgb32, 16, 16).unwrap();
        let ctx = Context::new(&surface).unwrap();
        let mut scratch = Vec::new();
        build_live_stroke_path(&ctx, &stroke, 1.0, &mut scratch);
        let live = ctx.copy_path().expect("live path").iter().count();
        ctx.new_path();
        build_stroke_path(&ctx, &stroke);
        let committed = ctx.copy_path().expect("committed path").iter().count();
        assert!(live > 0, "the live stroke draws nothing");
        assert!(
            live < committed,
            "live outline ({live}) should be coarser than the committed one ({committed})"
        );
    }

    #[test]
    fn damaged_repaint_matches_a_full_render() {
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Infinite, "damage");
        for s_i in 0..300u64 {
            note.pages[0].strokes.push(Stroke {
                id: s_i + 1,
                tool: StrokeTool::Pen,
                color: "#000000".into(),
                width: 4.0,
                points: (0..40)
                    .map(|i| Point {
                        x: 20.0 + (i as f64) * 8.0,
                        y: 30.0 + (s_i as f64) * 2.0 + ((i * 5) % 9) as f64,
                        p: 0.5,
                    })
                    .collect(),
                shape: None,
                filled: false,
            });
        }
        state.note = Some(note);
        state.width = 640;
        state.height = 480;
        state.camera = Camera {
            tx: 10.0,
            ty: 10.0,
            zoom: 1.0,
        };

        state.cache_dirty = true;
        let first = render_state(&mut state, 640, 480, None);
        state.cache = Some(first);
        state.cache_camera = state.camera;

        // A new stroke appears mid-canvas; only its area may be repainted.
        let added = Stroke {
            id: 9999,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 5.0,
            points: vec![
                Point {
                    x: 100.0,
                    y: 120.0,
                    p: 0.5,
                },
                Point {
                    x: 200.0,
                    y: 160.0,
                    p: 0.5,
                },
                Point {
                    x: 260.0,
                    y: 120.0,
                    p: 0.5,
                },
            ],
            shape: None,
            filled: false,
        };
        state.note.as_mut().unwrap().pages[0]
            .strokes
            .push(added.clone());
        state.sync_spatial();
        state.damage_stroke(&added);
        let previous = state.cache.take();
        let damaged = render_state(&mut state, 640, 480, previous);

        state.cache = None;
        state.cache_camera = state.camera;
        let fresh = render_state(&mut state, 640, 480, None);

        let mut damaged = damaged;
        let mut fresh = fresh;
        let a = pixels(&mut damaged);
        let b = pixels(&mut fresh);
        let differing = pixel_diff(&a, &b);
        assert!(
            differing < a.len() / 200,
            "damage repaint differs from a full render: {differing} of {} bytes",
            a.len()
        );
    }

    #[test]
    fn undo_damage_covers_the_restored_stroke() {
        let mut state = state_with_stroke();
        // Erase the one stroke, then undo: the damage must cover where the
        // stroke comes back, not just where it was measured.
        let action = Action::Erase {
            page: 0,
            items: vec![(0, state.note.as_ref().unwrap().pages[0].strokes[0].clone())],
        };
        assert!(state.apply_action(&action, true));
        state.damage = None;
        assert!(state.apply_action(&action, false));
        state.damage_action(&action);
        let damage = state
            .damage
            .expect("undo should damage the restored stroke");
        assert!(damage.w > 0.0 && damage.h > 0.0);
        assert!(
            damage.x <= 10.0 && damage.y <= 10.0,
            "damage {damage:?} misses the stroke at 10,10"
        );
    }

    #[test]
    fn erase_and_undo_damage_match_a_full_render() {
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Infinite, "undo");
        for s_i in 0..200u64 {
            note.pages[0].strokes.push(Stroke {
                id: s_i + 1,
                tool: StrokeTool::Pen,
                color: "#000000".into(),
                width: 4.0,
                points: (0..20)
                    .map(|i| Point {
                        x: 20.0 + (s_i % 20) as f64 * 28.0 + (i as f64) * 1.0,
                        y: 20.0 + (s_i / 20) as f64 * 30.0 + ((i * 5) % 7) as f64,
                        p: 0.5,
                    })
                    .collect(),
                shape: None,
                filled: false,
            });
        }
        state.note = Some(note);
        state.width = 640;
        state.height = 480;

        state.cache_dirty = true;
        let first = render_state(&mut state, 640, 480, None);
        state.cache = Some(first);
        state.cache_camera = state.camera;

        // Erase one stroke exactly as pointer_up does.
        let removed = state.note.as_mut().unwrap().pages[0].strokes.remove(37);
        let action = Action::Erase {
            page: 0,
            items: vec![(37, removed.clone())],
        };
        state.sync_spatial();
        state.damage_stroke(&removed);
        let previous = state.cache.take();
        let damaged = render_state(&mut state, 640, 480, previous);

        state.cache = None;
        state.cache_camera = state.camera;
        let fresh = render_state(&mut state, 640, 480, None);
        assert_close(damaged, fresh, "erase damage");

        // Undo it back, then damage via the action.
        state.cache = Some(render_state(&mut state, 640, 480, None));
        state.cache_camera = state.camera;
        assert!(state.apply_action(&action, false));
        state.sync_spatial();
        state.damage_action(&action);
        let previous = state.cache.take();
        let damaged = render_state(&mut state, 640, 480, previous);

        state.cache = None;
        state.cache_camera = state.camera;
        let fresh = render_state(&mut state, 640, 480, None);
        assert_close(damaged, fresh, "undo damage");
    }

    #[test]
    fn dark_ink_is_drawn_light_on_the_dark_canvas() {
        // `#23262b` is the default pen colour; against the dark infinite canvas
        // it used to be invisible.
        let (r, g, b) = hex_to_cairo("#23262b");
        let (r, g, b) = ink_on_dark_canvas(r, g, b);
        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        assert!(luma > 0.8, "dark ink only reached {luma}");

        // A colour that already reads on dark paper is left alone.
        let (r, g, b) = hex_to_cairo("#f2c94c");
        assert_eq!(ink_on_dark_canvas(r, g, b), (r, g, b));
    }

    #[test]
    fn a_default_black_stroke_stays_visible_on_the_dark_canvas() {
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Infinite, "dark ink");
        note.pages[0].strokes.push(Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#23262b".into(),
            width: 6.0,
            points: vec![
                Point {
                    x: 10.0,
                    y: 50.0,
                    p: 0.5,
                },
                Point {
                    x: 90.0,
                    y: 50.0,
                    p: 0.5,
                },
            ],
            shape: None,
            filled: false,
        });
        state.note = Some(note);
        let background = infinite_palette(true).stops[2];

        let mut on_dark = ImageSurface::create(Format::ARgb32, 100, 100).unwrap();
        {
            let ctx = Context::new(&on_dark).unwrap();
            ctx.set_source_rgb(background.0, background.1, background.2);
            ctx.paint().unwrap();
            state.draw_page_strokes(&ctx, 0, None, true);
        }
        let mut on_light = ImageSurface::create(Format::ARgb32, 100, 100).unwrap();
        {
            let ctx = Context::new(&on_light).unwrap();
            ctx.set_source_rgb(1.0, 1.0, 1.0);
            ctx.paint().unwrap();
            state.draw_page_strokes(&ctx, 0, None, false);
        }
        let ink_on_dark = luminance(&mut on_dark, 50, 50);
        let ink_on_light = luminance(&mut on_light, 50, 50);
        assert!(
            ink_on_dark > 180,
            "the stroke reads {ink_on_dark} against dark paper"
        );
        assert!(
            ink_on_light < 80,
            "the same stroke should still be dark on light paper, got {ink_on_light}"
        );
    }

    #[test]
    fn infinite_canvas_follows_the_theme() {
        // Dark mode used to leave the infinite canvas cream, which is glaring.
        let mut light_state = State::new();
        let mut light = ImageSurface::create(Format::ARgb32, 200, 200).unwrap();
        {
            let ctx = Context::new(&light).unwrap();
            light_state.draw_infinite_background(&ctx, 200.0, 200.0, false);
        }
        let mut dark_state = State::new();
        let mut dark = ImageSurface::create(Format::ARgb32, 200, 200).unwrap();
        {
            let ctx = Context::new(&dark).unwrap();
            dark_state.draw_infinite_background(&ctx, 200.0, 200.0, true);
        }
        let light_middle = luminance(&mut light, 100, 100);
        let dark_middle = luminance(&mut dark, 100, 100);
        assert!(
            light_middle > 200 && dark_middle < 60,
            "light {light_middle} and dark {dark_middle} backgrounds should differ"
        );
    }

    /// Identity of a surface, to tell a cached tile from a freshly built one.
    fn surface_ptr(surface: &ImageSurface) -> usize {
        use glib::translate::ToGlibPtr;
        let surface: &cairo::Surface = surface;
        surface.to_glib_none().0 as usize
    }

    /// Green channel of one pixel of an `ARgb32` surface.
    fn luminance(surface: &mut ImageSurface, x: usize, y: usize) -> u8 {
        let stride = surface.stride() as usize;
        let data = surface.data().unwrap();
        data[y * stride + x * 4 + 1]
    }

    #[test]
    fn grid_tile_is_reused_for_the_same_step_and_theme() {
        let mut state = State::new();
        let dot = infinite_palette(false).dot;
        let first = state.grid_tile(28.0, 1.0, dot, false);
        let again = state.grid_tile(28.0, 1.0, dot, false);
        assert_eq!(
            surface_ptr(&first),
            surface_ptr(&again),
            "the grid tile should not be rebuilt for the same step"
        );
        // A different step, or the other theme, needs a fresh tile.
        let bigger = state.grid_tile(56.0, 0.875, dot, false);
        assert_ne!(surface_ptr(&first), surface_ptr(&bigger));
        let dark = state.grid_tile(56.0, 0.875, infinite_palette(true).dot, true);
        assert_ne!(surface_ptr(&bigger), surface_ptr(&dark));
    }

    #[test]
    fn pressure_widens_the_line_where_the_pen_presses_harder() {
        let mut points = Vec::new();
        for i in 0..=40 {
            let t = i as f64 / 40.0;
            points.push(Point {
                x: 10.0 + t * 80.0,
                y: 50.0,
                p: 0.1 + t * 0.8,
            });
        }
        let stroke = Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 6.0,
            points,
            shape: None,
            filled: false,
        };
        assert!(pressure_varies(&stroke));
        let mut surface = rasterize_stroke(&stroke, 100);
        let light = ink_column(&mut surface, 16);
        let heavy = ink_column(&mut surface, 84);
        assert!(
            heavy > light + 2,
            "pressure should widen the line: {light} rows at the light end, {heavy} at the heavy end"
        );
        // The outline still covers the whole centre line.
        for x in (12..=88).step_by(4) {
            assert!(ink_column(&mut surface, x) > 0, "gap at x={x}");
        }
    }

    #[test]
    fn uniform_pressure_keeps_the_plain_line() {
        let stroke = Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 6.0,
            points: (0..=20)
                .map(|i| Point {
                    x: 10.0 + i as f64 * 4.0,
                    y: 50.0,
                    p: 0.5,
                })
                .collect(),
            shape: None,
            filled: false,
        };
        assert!(!pressure_varies(&stroke));
        let mut surface = rasterize_stroke(&stroke, 100);
        for x in [20usize, 50, 80] {
            let rows = ink_column(&mut surface, x);
            assert!((5..=7).contains(&rows), "width at x={x} is {rows} rows");
        }
    }

    /// Number of inked rows in column `x` of an `A8` surface.
    fn ink_column(surface: &mut ImageSurface, x: usize) -> usize {
        let stride = surface.stride() as usize;
        let height = surface.height() as usize;
        let data = surface.data().unwrap();
        (0..height)
            .filter(|row| data[row * stride + x] > 96)
            .count()
    }

    fn rasterize_stroke(stroke: &Stroke, size: i32) -> ImageSurface {
        let surface = ImageSurface::create(Format::A8, size, size).unwrap();
        {
            let ctx = Context::new(&surface).unwrap();
            set_stroke_style(&ctx, stroke, hex_to_cairo(&stroke.color), 1.0, false);
            ctx.new_path();
            build_stroke_path(&ctx, stroke);
            if pressure_varies(stroke) {
                ctx.fill().unwrap();
            } else {
                ctx.stroke().unwrap();
            }
        }
        surface
    }

    fn three_page_note() -> State {
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Paged, "dirty pages");
        note.add_page();
        note.add_page();
        state.layout = note.layout();
        state.note = Some(note);
        state
    }

    #[test]
    fn drawing_marks_only_the_page_it_touched() {
        let mut state = three_page_note();
        // A note that was just saved has nothing to write.
        state.mark_saved();
        assert_eq!(state.changed_pages(), Some(Vec::new()));

        let rect = state.layout[1];
        pointer_down(&mut state, rect.x + 20.0, rect.y + 20.0, 0.5, false);
        pointer_move(&mut state, rect.x + 60.0, rect.y + 40.0, 0.5);
        assert!(pointer_up(&mut state, rect.x + 60.0, rect.y + 40.0, 0.5));

        assert_eq!(
            state.changed_pages(),
            Some(vec![1]),
            "only the page that got ink should be written"
        );
    }

    #[test]
    fn undo_and_page_changes_ask_for_more_than_one_page() {
        let mut state = three_page_note();
        state.mark_saved();
        // Undo of a stroke only needs the page it belongs to.
        state.mark_action_changed(&Action::Erase {
            page: 2,
            items: Vec::new(),
        });
        assert_eq!(state.changed_pages(), Some(vec![2]));

        // A new page shifts the rows a save has to write.
        state.mark_action_changed(&Action::AddPage { index: 3 });
        assert_eq!(state.changed_pages(), None, "adding a page rewrites all");
    }

    #[test]
    fn a_loaded_note_rewrites_every_page() {
        let state = three_page_note();
        assert_eq!(state.changed_pages(), None);
    }

    #[test]
    fn undo_stack_stops_growing_at_its_limit() {
        let mut state = State::new();
        for index in 0..UNDO_LIMIT + 25 {
            state.push_undo(Action::AddPage { index });
        }
        assert_eq!(state.undo.len(), UNDO_LIMIT);
        // The oldest steps are the ones that go.
        match state.undo.first() {
            Some(Action::AddPage { index }) => assert_eq!(*index, 25),
            _ => panic!("unexpected action at the bottom of the stack"),
        }
    }

    #[test]
    fn dragging_a_shape_preview_keeps_the_cache() {
        let mut state = state_for_shapes();
        pointer_down(&mut state, 100.0, 100.0, 0.5, false);
        // The preview is drawn in the overlay, so a motion event must not force
        // the whole cached scene to be rebuilt.
        state.cache_dirty = false;
        pointer_move(&mut state, 160.0, 140.0, 0.5);
        assert!(!state.cache_dirty, "shape preview dirtied the cache");
        pointer_move(&mut state, 220.0, 180.0, 0.5);
        assert!(!state.cache_dirty, "shape preview dirtied the cache");
    }

    #[test]
    fn moving_a_selection_damages_both_positions() {
        let mut state = state_with_stroke();
        state.selection = vec![1];
        state.selection_page = Some(0);
        pointer_down(&mut state, 15.0, 15.0, 0.5, false);
        state.damage = None;
        // A long jump in one event: the old spot has to be repainted as well as
        // the new one, or the selection leaves a ghost behind.
        pointer_move(&mut state, 215.0, 215.0, 0.5);
        let damage = state.damage.expect("a move should damage the canvas");
        assert!(
            damage.x <= 10.0 && damage.y <= 10.0,
            "damage {damage:?} misses the stroke's old position at 10,10"
        );
        assert!(
            damage.x + damage.w >= 210.0 && damage.y + damage.h >= 210.0,
            "damage {damage:?} misses the stroke's new position at 210,210"
        );

        // Dragging back the other way must repaint the position of the previous
        // frame, not just the drag origin: otherwise the stroke stays painted
        // at 210,210 for good.
        state.damage = None;
        pointer_move(&mut state, 25.0, 25.0, 0.5);
        let damage = state.damage.expect("a move should damage the canvas");
        assert!(
            damage.x + damage.w >= 210.0 && damage.y + damage.h >= 210.0,
            "damage {damage:?} misses the previous frame's position at 210,210"
        );
        let stroke = &state.note.as_ref().unwrap().pages[0].strokes[0];
        assert!((stroke.points[0].x - 20.0).abs() < 1e-9);
        assert!(
            stroke.points[0].x + 5.0 >= damage.x && stroke.points[0].x <= damage.x + damage.w,
            "damage {damage:?} misses where the stroke went"
        );
    }

    #[test]
    fn fractional_damage_leaves_no_seam_on_a_paged_note() {
        // A partially repainted region must land on whole device pixels, or the
        // antialiased clip edge shows up as a 1px frame around the stroke.
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Paged, "seam");
        note.add_page();
        state.layout = note.layout();
        state.note = Some(note);
        state.width = 700;
        state.height = 620;
        state.camera = Camera {
            tx: -40.3,
            ty: -220.7,
            zoom: 0.73,
        };

        state.cache_dirty = true;
        let first = render_state(&mut state, 700, 620, None);
        state.cache = Some(first);
        state.cache_camera = state.camera;

        let added = Stroke {
            id: 7,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 4.0,
            points: vec![
                Point {
                    x: 120.4,
                    y: 260.6,
                    p: 0.5,
                },
                Point {
                    x: 300.7,
                    y: 400.2,
                    p: 0.5,
                },
            ],
            shape: None,
            filled: false,
        };
        state.note.as_mut().unwrap().pages[0]
            .strokes
            .push(added.clone());
        state.sync_spatial();
        state.damage_stroke(&added);
        let previous = state.cache.take();
        let damaged = render_state(&mut state, 700, 620, previous);

        state.cache = None;
        state.cache_camera = state.camera;
        let fresh = render_state(&mut state, 700, 620, None);

        let mut damaged = damaged;
        let mut fresh = fresh;
        let a = pixels(&mut damaged);
        let b = pixels(&mut fresh);
        let differing = pixel_diff(&a, &b);
        // A fractional clip leaves a half-covered edge column, which shows up
        // as a seam of a few hundred bytes, so this has to be exact.
        assert_eq!(
            differing,
            0,
            "fractional damage repaint left {differing} of {} bytes off a full render",
            a.len()
        );
    }

    #[test]
    fn grid_dots_repeat_at_the_grid_step() {
        // The tiled pattern must place a dot at every lattice point, not just
        // once per screen.
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Infinite, "grid");
        note.pages[0].strokes.push(Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 2.0,
            points: vec![Point {
                x: 500.0,
                y: 500.0,
                p: 0.5,
            }],
            shape: None,
            filled: false,
        });
        state.note = Some(note);
        state.layout = Vec::new();
        state.width = 400;
        state.height = 400;
        // zoom 1.0 -> step 28 px.
        let surface = ImageSurface::create(Format::ARgb32, 400, 400).unwrap();
        {
            let ctx = Context::new(&surface).unwrap();
            state.draw_infinite_background(&ctx, 400.0, 400.0, false);
        }
        let mut surface = surface;
        let stride = surface.stride() as usize;
        let (w, h) = (surface.width() as usize, surface.height() as usize);
        let data = surface.data().unwrap();
        let dark = |x: usize, y: usize| -> bool {
            let i = y * stride + x * 4;
            // ARGB32 little-endian is BGRA; any dot darkens all channels.
            data[i] < 235 && data[i + 1] < 235
        };
        let near = |x: usize, y: usize| (0..3).any(|dx| (0..3).any(|dy| dark(x + dx, y + dy)));
        // Dots should appear at multiples of the 28 px step, at least twice in
        // each direction across the frame.
        let mut columns = 0;
        for x in [0usize, 28, 56, 84, 112] {
            if near(x, 0) || near(x, 28) || near(x, 56) {
                columns += 1;
            }
        }
        assert!(
            columns >= 3,
            "expected dots at multiples of the step, got {columns}"
        );
        let _ = (w, h);
    }

    #[test]
    fn tap_selects_a_stroke() {
        let mut state = state_with_stroke();
        pointer_down(&mut state, 15.0, 15.0, 0.5, false);
        pointer_up(&mut state, 15.0, 15.0, 0.5);
        assert_eq!(state.selection, vec![1]);
        assert_eq!(state.selection_page, Some(0));
    }

    #[test]
    fn marquee_selects_intersecting_strokes() {
        let mut state = state_with_stroke();
        pointer_down(&mut state, 0.0, 0.0, 0.5, false);
        pointer_move(&mut state, 30.0, 30.0, 0.5);
        pointer_up(&mut state, 30.0, 30.0, 0.5);
        assert_eq!(state.selection, vec![1]);
    }

    #[test]
    fn dragging_selection_moves_and_undoes() {
        let mut state = state_with_stroke();
        pointer_down(&mut state, 15.0, 15.0, 0.5, false);
        pointer_move(&mut state, 35.0, 25.0, 0.5);
        assert!(pointer_up(&mut state, 35.0, 25.0, 0.5));
        let stroke = &state.note.as_ref().unwrap().pages[0].strokes[0];
        assert!((stroke.points[0].x - 30.0).abs() < 1e-9);
        assert!((stroke.points[0].y - 20.0).abs() < 1e-9);
        let action = state.undo.pop().unwrap();
        assert!(state.apply_action(&action, false));
        let stroke = &state.note.as_ref().unwrap().pages[0].strokes[0];
        assert!((stroke.points[0].x - 10.0).abs() < 1e-9);
        assert!((stroke.points[0].y - 10.0).abs() < 1e-9);
    }

    #[test]
    fn clicking_a_selected_stroke_keeps_the_group() {
        let mut state = state_with_stroke();
        state.selection = vec![1, 2];
        state.selection_page = Some(0);
        select_click(&mut state, 15.0, 15.0, false);
        assert_eq!(state.selection, vec![1, 2]);
    }

    #[test]
    fn dragging_inside_selection_bounds_moves_the_whole_group() {
        let mut state = state_with_stroke();
        state.note.as_mut().unwrap().pages[0].strokes.push(Stroke {
            id: 2,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 4.0,
            points: vec![
                Point {
                    x: 50.0,
                    y: 50.0,
                    p: 0.5,
                },
                Point {
                    x: 60.0,
                    y: 60.0,
                    p: 0.5,
                },
            ],
            shape: None,
            filled: false,
        });
        state.selection = vec![1, 2];
        state.selection_page = Some(0);
        // Empty space between the two strokes, but inside the group bounds.
        pointer_down(&mut state, 40.0, 40.0, 0.5, false);
        pointer_move(&mut state, 50.0, 50.0, 0.5);
        assert!(pointer_up(&mut state, 50.0, 50.0, 0.5));
        let strokes = &state.note.as_ref().unwrap().pages[0].strokes;
        assert!((strokes[0].points[0].x - 20.0).abs() < 1e-9);
        assert!((strokes[1].points[0].x - 60.0).abs() < 1e-9);
    }

    #[test]
    fn recolor_selection_changes_and_undoes() {
        let mut state = state_with_stroke();
        state.selection = vec![1];
        state.selection_page = Some(0);
        assert!(state.recolor_selection("#ff0000", false));
        let stroke = &state.note.as_ref().unwrap().pages[0].strokes[0];
        assert_eq!(stroke.color, "#ff0000");
        // Same color again is a no-op, so undo never records empty steps.
        assert!(!state.recolor_selection("#ff0000", false));

        let action = state.undo.pop().unwrap();
        assert!(state.apply_action(&action, false));
        let stroke = &state.note.as_ref().unwrap().pages[0].strokes[0];
        assert_eq!(stroke.color, "#000000");
        assert!(state.apply_action(&action, true));
        let stroke = &state.note.as_ref().unwrap().pages[0].strokes[0];
        assert_eq!(stroke.color, "#ff0000");
    }

    #[test]
    fn recolor_only_touches_the_selected_tool_group() {
        let mut state = state_with_stroke();
        state.selection = vec![1];
        state.selection_page = Some(0);
        assert!(!state.recolor_selection("#ffe066", true));
        assert_eq!(
            state.note.as_ref().unwrap().pages[0].strokes[0].color,
            "#000000"
        );
        assert!(state.recolor_selection("#2f6fed", false));
    }

    #[test]
    fn selection_reports_only_the_colours_it_uses() {
        let mut state = state_with_stroke();
        state.selection = vec![1];
        state.selection_page = Some(0);
        assert!(state.selection_has_color("#000000", false));
        assert!(!state.selection_has_color("#000000", true));
        assert!(!state.selection_has_color("#2f6fed", false));

        state.clear_selection();
        assert!(!state.selection_has_color("#000000", false));
    }

    #[test]
    fn segment_rect_intersection_handles_crossing() {
        let rect = Rect {
            x: 5.0,
            y: 5.0,
            w: 10.0,
            h: 10.0,
        };
        assert!(segment_rect_intersects(0.0, 0.0, 20.0, 20.0, rect));
        assert!(!segment_rect_intersects(0.0, 20.0, 20.0, 20.0, rect));
    }

    fn state_for_shapes() -> State {
        let mut state = State::new();
        let note = Note::new(NoteKind::Paged, "shapes");
        state.layout = note.layout();
        state.note = Some(note);
        state.tool = Tool::Shape;
        state
    }

    fn draw_shape(state: &mut State, kind: ShapeKind, from: (f64, f64), to: (f64, f64)) -> bool {
        state.shape_kind = kind;
        pointer_down(state, from.0, from.1, 0.5, false);
        pointer_move(state, to.0, to.1, 0.5);
        pointer_up(state, to.0, to.1, 0.5)
    }

    #[test]
    fn shape_tool_draws_and_undoes_each_shape() {
        for kind in ShapeKind::ALL {
            let mut state = state_for_shapes();
            assert!(draw_shape(&mut state, kind, (100.0, 100.0), (240.0, 180.0)));
            let color = state.color.clone();
            let strokes = &state.note.as_ref().unwrap().pages[0].strokes;
            assert_eq!(strokes.len(), 1, "{kind:?}");
            assert_eq!(strokes[0].shape, Some(kind));
            assert_eq!(strokes[0].points.len(), 2);
            assert_eq!(strokes[0].color, color);

            let action = state.undo.pop().unwrap();
            assert!(state.apply_action(&action, false));
            assert!(state.note.as_ref().unwrap().pages[0].strokes.is_empty());
        }
    }

    #[test]
    fn tiny_shape_gestures_are_ignored() {
        let mut state = state_for_shapes();
        assert!(!draw_shape(
            &mut state,
            ShapeKind::Line,
            (100.0, 100.0),
            (100.5, 100.5)
        ));
        assert!(state.note.as_ref().unwrap().pages[0].strokes.is_empty());
        assert!(state.undo.is_empty());
    }

    #[test]
    fn shapes_can_be_hit_tested_and_selected() {
        let mut state = state_for_shapes();
        assert!(draw_shape(
            &mut state,
            ShapeKind::Rect,
            (10.0, 10.0),
            (110.0, 60.0)
        ));
        assert!(draw_shape(
            &mut state,
            ShapeKind::Ellipse,
            (200.0, 10.0),
            (280.0, 70.0)
        ));
        let strokes = &state.note.as_ref().unwrap().pages[0].strokes;
        let (rect, ellipse) = (&strokes[0], &strokes[1]);
        let rect_id = rect.id;

        // The outline is a hit, and so is the enclosed area.
        assert!(stroke_hit(rect, 10.0, 35.0, 2.0));
        assert!(stroke_hit(rect, 60.0, 35.0, 2.0));
        assert!(!stroke_hit(rect, 160.0, 35.0, 2.0));
        assert!(stroke_hit(ellipse, 240.0, 40.0, 2.0));
        assert!(!stroke_hit(ellipse, 202.0, 12.0, 2.0));

        let marquee = Rect {
            x: 0.0,
            y: 0.0,
            w: 130.0,
            h: 80.0,
        };
        assert!(stroke_intersects_rect(rect, marquee));
        assert!(!stroke_intersects_rect(ellipse, marquee));

        state.tool = Tool::Select;
        select_click(&mut state, 60.0, 35.0, false);
        assert_eq!(state.selection, vec![rect_id]);
    }

    /// Draws one shape outline into a 100x100 surface, so the rendered pixels
    /// can be probed without a window.
    fn rasterize(kind: ShapeKind, from: (f64, f64), to: (f64, f64)) -> ImageSurface {
        let surface = ImageSurface::create(Format::A8, 100, 100).unwrap();
        let ctx = Context::new(&surface).unwrap();
        ctx.set_line_width(1.0);
        let points = [
            Point {
                x: from.0,
                y: from.1,
                p: 0.5,
            },
            Point {
                x: to.0,
                y: to.1,
                p: 0.5,
            },
        ];
        append_shape_path(&ctx, kind, &points);
        ctx.stroke().unwrap();
        drop(ctx);
        surface.flush();
        surface
    }

    /// Whether any ink landed within two pixels of the point.
    fn ink_near(surface: &mut ImageSurface, x: usize, y: usize) -> bool {
        let stride = surface.stride() as usize;
        let data = surface.data().unwrap();
        let (x0, x1) = (x.saturating_sub(2), (x + 2).min(99));
        let (y0, y1) = (y.saturating_sub(2), (y + 2).min(99));
        (y0..=y1).any(|row| (x0..=x1).any(|col| data[row * stride + col] > 96))
    }

    #[test]
    fn each_shape_kind_is_drawn_where_expected() {
        let mut line = rasterize(ShapeKind::Line, (10.0, 10.0), (90.0, 90.0));
        assert!(ink_near(&mut line, 50, 50));
        assert!(ink_near(&mut line, 90, 90));
        assert!(!ink_near(&mut line, 50, 20));

        let mut rect = rasterize(ShapeKind::Rect, (10.0, 10.0), (90.0, 90.0));
        for (x, y) in [(50, 10), (90, 50), (50, 90), (10, 50)] {
            assert!(ink_near(&mut rect, x, y), "rect edge at {x},{y}");
        }
        assert!(!ink_near(&mut rect, 50, 50));

        let mut ellipse = rasterize(ShapeKind::Ellipse, (10.0, 10.0), (90.0, 90.0));
        for (x, y) in [(50, 10), (90, 50), (50, 90), (10, 50)] {
            assert!(ink_near(&mut ellipse, x, y), "ellipse rim at {x},{y}");
        }
        // The corners of the bounding box stay empty, unlike a rectangle.
        assert!(!ink_near(&mut ellipse, 12, 12));
        assert!(!ink_near(&mut ellipse, 50, 50));

        let mut triangle = rasterize(ShapeKind::Triangle, (10.0, 10.0), (90.0, 90.0));
        for (x, y) in [(50, 10), (90, 90), (10, 90), (30, 50), (70, 50)] {
            assert!(ink_near(&mut triangle, x, y), "triangle edge at {x},{y}");
        }
        assert!(!ink_near(&mut triangle, 50, 75));
        assert!(!ink_near(&mut triangle, 12, 12));
    }

    // ---- Patch B: tile invalidation, tile cache and the widget -------------

    /// A 1x1 opaque texture: enough to say a tile is cached, and a plain CPU
    /// object that needs no display.
    fn tile_texture() -> gdk::MemoryTexture {
        let bytes = glib::Bytes::from_static(&[0xff, 0xff, 0xff, 0xff]);
        gdk::MemoryTexture::new(1, 1, gdk::MemoryFormat::A8r8g8b8, &bytes, 4)
    }

    /// A pen stroke from `(x, y)` to `(x + dx, y + dy)`.
    fn pen_line(id: u64, x: f64, y: f64, dx: f64, dy: f64) -> Stroke {
        Stroke {
            id,
            tool: StrokeTool::Pen,
            color: "#23262b".into(),
            width: 3.0,
            points: vec![
                Point { x, y, p: 0.5 },
                Point {
                    x: x + dx,
                    y: y + dy,
                    p: 0.5,
                },
            ],
            shape: None,
            filled: false,
        }
    }

    /// A one-page infinite note holding one small stroke near the origin, with a
    /// five by five block of tiles already uploaded and on screen.
    fn tiled_state() -> State {
        let mut state = State::new();
        let mut note = Note::new(NoteKind::Infinite, "tiles");
        note.pages[0].strokes.push(pen_line(1, 100.0, 120.0, 40.0, 10.0));
        state.note = Some(note);
        state.rebuild_spatial();
        for tile_x in 0..5 {
            for tile_y in 0..5 {
                state
                    .tile_cache
                    .insert(TileKey::new(0, tile_x, tile_y, 1.0), 1.0, tile_texture());
            }
        }
        assert_eq!(state.tile_cache.len(), 25);
        state
    }

    #[test]
    fn a_committed_stroke_only_invalidates_the_tiles_it_covers() {
        let mut state = tiled_state();
        // A stroke crossing the border between tile (0, 0) and tile (1, 0) can
        // only dirty those two bitmaps.
        let span = pen_line(2, 500.0, 120.0, 200.0, 10.0);
        let index = {
            let page = &mut state.note.as_mut().unwrap().pages[0];
            page.strokes.push(span.clone());
            page.strokes.len() - 1
        };
        state.note_stroke_inserted(0, index, &span);
        assert_eq!(
            state.tile_cache.len(),
            23,
            "only the two tiles the new stroke spans are dropped"
        );
        assert!(!state.tile_cache.contains(TileKey::new(0, 0, 0, 1.0)));
        assert!(!state.tile_cache.contains(TileKey::new(0, 1, 0, 1.0)));
        // Everything else on screen stays cached, including the tiles beside the
        // ones that were dropped.
        for (tile_x, tile_y) in [(2, 0), (0, 1), (1, 1), (4, 4)] {
            assert!(
                state.tile_cache.contains(TileKey::new(0, tile_x, tile_y, 1.0)),
                "tile ({tile_x}, {tile_y}) is nowhere near the edit and must stay"
            );
        }
    }

    #[test]
    fn erasing_a_stroke_invalidates_only_its_own_tile() {
        let mut state = tiled_state();
        state.note_stroke_removed(0, 1);
        assert_eq!(
            state.tile_cache.len(),
            24,
            "one stroke of one tile costs exactly one tile"
        );
        assert!(!state.tile_cache.contains(TileKey::new(0, 0, 0, 1.0)));
        assert!(state.tile_cache.contains(TileKey::new(0, 1, 0, 1.0)));
    }

    #[test]
    fn moving_a_stroke_invalidates_where_it_was_and_where_it_landed() {
        let mut state = tiled_state();
        // Far enough to land in the next tile across.
        state.note_strokes_moved(0, &[1], 600.0, 0.0);
        assert_eq!(
            state.tile_cache.len(),
            23,
            "the old tile and the new one are the only ones dropped"
        );
        assert!(!state.tile_cache.contains(TileKey::new(0, 0, 0, 1.0)));
        assert!(!state.tile_cache.contains(TileKey::new(0, 1, 0, 1.0)));
        assert!(state.tile_cache.contains(TileKey::new(0, 2, 0, 1.0)));
    }

    #[test]
    fn recoloring_and_page_shuffles_only_drop_what_they_have_to() {
        let mut state = tiled_state();
        // Recoloring one stroke only costs the tile that stroke is in.
        state.damage_action(&Action::RecolorStrokes {
            page: 0,
            color: "#c0392b".into(),
            previous: vec![(1, "#23262b".into())],
        });
        assert_eq!(state.tile_cache.len(), 24);
        assert!(!state.tile_cache.contains(TileKey::new(0, 0, 0, 1.0)));

        // Inserting a page moves every sheet, so no tile describes the note any
        // more and the cache is emptied outright.
        state.rebuild_spatial();
        assert!(state.tile_cache.is_empty());
        assert!(state.empty_tiles.is_empty());
        assert!(state.tile_paths.is_empty());
    }

    #[test]
    fn a_zoom_reuses_the_coarser_tile_until_the_sharp_one_arrives() {
        let mut state = tiled_state();
        // Nothing cached yet, so a fresh tile is rasterised and uploaded.
        let sharp = tiles::tile_scale_bucket(2.0);
        let mut budget = 2;
        let (tile, pending) = resolve_tile(&mut state, 0, 0, 0, sharp, false, &mut budget);
        assert!(tile.is_some(), "a tile with ink is rasterised on demand");
        assert!(!pending);

        // A zoom in flight reuses the coarser bitmap instead of waiting.
        state.anim.is_zooming = true;
        let sharper = tiles::tile_scale_bucket(4.0);
        let mut budget = 0;
        let (tile, pending) = resolve_tile(&mut state, 0, 0, 0, sharper, false, &mut budget);
        let tile = tile.expect("the cached bucket stands in while zooming");
        assert!(tile.scaled, "a bucket from another zoom step is stretched");
        assert!(pending, "the sharp tile is still due");
    }

    #[test]
    fn heavy_page_tiles_rasterise_once_and_are_drawn_from_the_cache() {
        let mut state = heavy_page_state();
        state.width = 1280;
        state.height = 800;
        state.camera = Camera {
            tx: -320.0,
            ty: -260.0,
            zoom: 1.0,
        };
        let view = state.view_bounds();
        let bucket = tiles::tile_scale_bucket(state.camera.zoom);
        let coords = tiles::visible_tile_coords(view, None);
        assert!(
            coords.len() >= 4,
            "the viewport should span several 512 unit tiles, got {}",
            coords.len()
        );

        // Cold frame: every visible tile is rasterised from the spatial index
        // and uploaded once.
        let mut budget = usize::MAX;
        let started = std::time::Instant::now();
        let mut rasterised = 0usize;
        for (tile_x, tile_y) in &coords {
            let (tile, pending) =
                resolve_tile(&mut state, 0, *tile_x, *tile_y, bucket, false, &mut budget);
            assert!(!pending, "an unlimited budget leaves nothing pending");
            if tile.is_some() {
                rasterised += 1;
            }
        }
        let cold = started.elapsed();
        assert!(rasterised > 0, "the view is full of ink");
        assert_eq!(
            state.tile_cache.len(),
            rasterised,
            "every rasterised tile is uploaded"
        );

        // Warm frames: a budget of zero proves no tile has to be rasterised
        // again, so a settled frame only touches the cache.
        let frames = 20u32;
        let started = std::time::Instant::now();
        for _ in 0..frames {
            let mut budget = 0;
            for (tile_x, tile_y) in &coords {
                let (tile, pending) = resolve_tile(
                    &mut state, 0, *tile_x, *tile_y, bucket, false, &mut budget,
                );
                assert!(
                    tile.is_some(),
                    "tile ({tile_x}, {tile_y}) should come from the cache"
                );
                assert!(!pending, "the cached tile is already at the target bucket");
            }
        }
        let warm = started.elapsed() / frames;

        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        println!(
            "heavy page tiles: 9,361 strokes / 123,360 points\n  \
             cold frame ({} tiles rasterised and uploaded): {:.3}ms\n  \
             cached frame ({} tiles from the cache): {:.3}ms",
            coords.len(),
            ms(cold),
            coords.len(),
            ms(warm),
        );
        // A cached frame is a lookup per tile: microseconds, not milliseconds.
        let slack = if cfg!(debug_assertions) { 20.0 } else { 1.0 };
        assert!(
            ms(warm) < 2.0 * slack,
            "a cached frame took {:.3}ms",
            ms(warm)
        );
    }

    /// Set in the child process that owns the GTK drawing.
    const CANVAS_SNAPSHOT_ENV: &str = "SUMI_CANVAS_SNAPSHOT_CHILD";
    /// Printed by the child once two frames have been drawn.
    const CANVAS_SNAPSHOT_DRAWN: &str = "sumi-canvas-snapshot: drawn";
    /// Printed by the child when this machine cannot initialise GTK.
    const CANVAS_SNAPSHOT_SKIPPED: &str = "sumi-canvas-snapshot: skipped";
    /// The exact name of the child test, for the harness filter.
    const CANVAS_SNAPSHOT_CHILD_TEST: &str = "canvas::tests::canvas_snapshot_child_draws_a_frame";

    /// Draw `SumiCanvas`'s own frames in a process of its own.
    ///
    /// Initialising GTK inside the test process would flip the crate-wide
    /// "initialised" flag and make the canvas tests beside this one reach
    /// libadwaita from a thread that is not GTK's main thread, so the drawing
    /// happens in a child, filtered to the single child test.
    #[test]
    fn every_sumi_canvas_frame_draws_without_panicking() {
        let exe = std::env::current_exe().expect("the test binary has a path");
        let child = std::process::Command::new(exe)
            .args(["--exact", CANVAS_SNAPSHOT_CHILD_TEST, "--nocapture"])
            .env(CANVAS_SNAPSHOT_ENV, "1")
            .output()
            .expect("the test binary can be re-run");
        let stdout = String::from_utf8_lossy(&child.stdout);
        let stderr = String::from_utf8_lossy(&child.stderr);
        assert!(
            child.status.success(),
            "drawing a SumiCanvas frame failed:\n{stdout}\n{stderr}"
        );
        assert!(
            stdout.contains(CANVAS_SNAPSHOT_DRAWN) || stdout.contains(CANVAS_SNAPSHOT_SKIPPED),
            "the canvas snapshot child did not run:\n{stdout}\n{stderr}"
        );
    }

    #[test]
    fn canvas_snapshot_child_draws_a_frame() {
        if std::env::var_os(CANVAS_SNAPSHOT_ENV).is_none() {
            // Only the child above owns the GTK drawing.
            return;
        }
        let ready = std::panic::catch_unwind(|| {
            if !gtk::is_initialized() {
                let _ = gtk::init();
            }
            gtk::is_initialized()
        })
        .unwrap_or(false);
        if !ready {
            println!("{CANVAS_SNAPSHOT_SKIPPED}");
            return;
        }

        let canvas = Canvas::new();
        // The subclass has to give the app the widget it always had: an
        // expanding, focusable canvas with the CSS class the theme styles.
        assert!(canvas.area.hexpands() && canvas.area.vexpands());
        assert!(canvas.area.is_focusable());
        assert!(canvas.area.has_css_class("sumi-canvas"));

        let mut note = Note::new(NoteKind::Paged, "gsk");
        note.pages[0].pattern = PaperPattern::Ruled;
        note.pages[0]
            .strokes
            .push(pen_line(1, 60.0, 80.0, 220.0, 90.0));
        canvas.set_note(Some(note), None);

        // The first frame rasterises the tiles, the second draws them straight
        // from the cache, and both have to produce a render node. The size is
        // passed in so the frame can be drawn without a mapped window.
        for _ in 0..2 {
            let snapshot = gtk::Snapshot::new();
            snapshot_canvas_sized(&canvas.area, &canvas.state, &snapshot, 640, 480);
            assert!(
                snapshot.to_node().is_some(),
                "every canvas frame appends at least the backdrop"
            );
        }
        // The view was fitted to the page and the tiles of the frame are cached.
        let state = canvas.state.borrow();
        assert!(state.width > 0 && state.height > 0);
        assert!(
            !state.tile_cache.is_empty(),
            "the frame rasterises the ink it shows"
        );
        drop(state);
        println!("{CANVAS_SNAPSHOT_DRAWN}");
    }
}
