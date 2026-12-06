use serde::{Deserialize, Serialize};

/// Width of every page in world units. Height follows the page aspect ratio.
pub const PAGE_WIDTH: f64 = 880.0;
pub const A4_RATIO: f64 = 297.0 / 210.0;
pub const PAGE_GAP: f64 = 56.0;
pub const INFINITE_GRID: f64 = 28.0;

/// Stroke width limits for each tool, shared by the toolbar and the canvas.
pub const PEN_SIZE_RANGE: (f64, f64) = (0.8, 14.0);
pub const HIGHLIGHTER_SIZE_RANGE: (f64, f64) = (8.0, 44.0);
pub const ERASER_SIZE_RANGE: (f64, f64) = (8.0, 60.0);

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NoteKind {
    Infinite,
    Paged,
    Pdf,
}

impl NoteKind {
    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Infinite => "無限キャンバス",
            Self::Paged => "ページノート",
            Self::Pdf => "PDFノート",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Infinite => "sumi-infinite-symbolic",
            Self::Paged => "sumi-page-symbolic",
            Self::Pdf => "sumi-pdf-symbolic",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Infinite => "infinite",
            Self::Paged => "paged",
            Self::Pdf => "pdf",
        }
    }

    pub fn from_str(value: &str) -> Self {
        match value {
            "pdf" => Self::Pdf,
            "paged" => Self::Paged,
            _ => Self::Infinite,
        }
    }
}

/// The tools the toolbar offers.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Tool {
    Pen,
    Highlighter,
    Eraser,
    Shape,
    Select,
    Hand,
}

/// How many quick pen presets the toolbar shows.
pub const PRESET_SLOTS: usize = 3;

/// One quick pen preset: a colour and the width to write with.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct PenPreset {
    pub color: String,
    pub width: f64,
}

impl Default for PenPreset {
    fn default() -> Self {
        Self {
            color: "#23262b".to_string(),
            width: 3.2,
        }
    }
}

impl PenPreset {
    fn sanitized(self) -> Self {
        Self {
            color: if is_hex_color(&self.color) {
                self.color
            } else {
                PenPreset::default().color
            },
            width: clamp_size(self.width, PEN_SIZE_RANGE, PenPreset::default().width),
        }
    }
}

/// Where a note was last left: the camera and zoom the note was viewed with.
/// Stored per note so reopening a long note lands where the writing was.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct SavedView {
    pub tx: f64,
    pub ty: f64,
    pub zoom: f64,
}

impl SavedView {
    /// Reject a view that would drop the user somewhere unusable.
    pub fn sanitized(self) -> Option<Self> {
        if !self.tx.is_finite() || !self.ty.is_finite() || !self.zoom.is_finite() {
            return None;
        }
        if !(0.15..=4.0).contains(&self.zoom) {
            return None;
        }
        Some(self)
    }
}

/// `#rrggbb`, the only colour format the palettes and the store accept.
pub fn is_hex_color(value: &str) -> bool {
    value.len() == 7 && value.starts_with('#') && value[1..].chars().all(|c| c.is_ascii_hexdigit())
}

/// User-wide tool settings. They apply to every note and every page, and are
/// stored outside the notes so a fresh note starts with the last tool, colour
/// and widths.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ToolSettings {
    pub pen_size: f64,
    pub highlighter_size: f64,
    pub eraser_size: f64,
    /// Tool the user picked last, restored on the next launch.
    pub tool: Tool,
    pub pen_color: String,
    pub highlight_color: String,
    pub shape_kind: ShapeKind,
    /// Whether the shape tool fills the shapes it draws.
    pub shape_filled: bool,
    /// Whether the eraser takes highlighter marks only.
    pub eraser_marker_only: bool,
    /// Quick pen presets the user can recall in one tap.
    pub presets: Vec<PenPreset>,
    /// One-finger touch pans the note instead of drawing, so the pen stays the
    /// only way to put ink on the page.
    pub touch_pan: bool,
}

impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            pen_size: 3.2,
            highlighter_size: 20.0,
            eraser_size: 26.0,
            tool: Tool::Pen,
            pen_color: "#23262b".to_string(),
            highlight_color: "#ffe066".to_string(),
            shape_kind: ShapeKind::Line,
            shape_filled: false,
            eraser_marker_only: false,
            touch_pan: false,
            presets: vec![
                PenPreset {
                    color: "#23262b".to_string(),
                    width: 3.2,
                },
                PenPreset {
                    color: "#e5484d".to_string(),
                    width: 4.5,
                },
                PenPreset {
                    color: "#2f6fed".to_string(),
                    width: 4.5,
                },
            ],
        }
    }
}

impl ToolSettings {
    /// Clamp stored values into the ranges the toolbar offers.
    pub fn sanitized(self) -> Self {
        let defaults = Self::default();
        let mut presets: Vec<PenPreset> = self
            .presets
            .into_iter()
            .take(PRESET_SLOTS)
            .map(PenPreset::sanitized)
            .collect();
        while presets.len() < PRESET_SLOTS {
            presets.push(defaults.presets[presets.len()].clone());
        }
        Self {
            pen_color: if is_hex_color(&self.pen_color) {
                self.pen_color
            } else {
                defaults.pen_color.clone()
            },
            highlight_color: if is_hex_color(&self.highlight_color) {
                self.highlight_color
            } else {
                defaults.highlight_color.clone()
            },
            tool: self.tool,
            shape_kind: self.shape_kind,
            shape_filled: self.shape_filled,
            eraser_marker_only: self.eraser_marker_only,
            touch_pan: self.touch_pan,
            presets,
            pen_size: clamp_size(self.pen_size, PEN_SIZE_RANGE, Self::default().pen_size),
            highlighter_size: clamp_size(
                self.highlighter_size,
                HIGHLIGHTER_SIZE_RANGE,
                Self::default().highlighter_size,
            ),
            eraser_size: clamp_size(
                self.eraser_size,
                ERASER_SIZE_RANGE,
                Self::default().eraser_size,
            ),
        }
    }
}

fn clamp_size(value: f64, range: (f64, f64), fallback: f64) -> f64 {
    if !value.is_finite() {
        return fallback;
    }
    value.clamp(range.0, range.1)
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StrokeTool {
    Pen,
    Highlighter,
}

/// Geometric shapes drawn by the shape tool. A shape stroke stores the gesture
/// start and end in `points`, and the shape its outline is built from.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ShapeKind {
    Line,
    Rect,
    Ellipse,
    Triangle,
    Arrow,
}

impl ShapeKind {
    pub const ALL: [ShapeKind; 5] = [
        ShapeKind::Line,
        ShapeKind::Rect,
        ShapeKind::Ellipse,
        ShapeKind::Triangle,
        ShapeKind::Arrow,
    ];

    pub fn icon(self) -> &'static str {
        match self {
            Self::Line => "sumi-line-symbolic",
            Self::Rect => "sumi-rect-symbolic",
            Self::Ellipse => "sumi-ellipse-symbolic",
            Self::Triangle => "sumi-triangle-symbolic",
            Self::Arrow => "sumi-arrow-symbolic",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Line => "直線",
            Self::Rect => "四角形",
            Self::Ellipse => "円",
            Self::Triangle => "三角形",
            Self::Arrow => "矢印",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
    #[serde(default = "half_pressure")]
    pub p: f64,
}

fn half_pressure() -> f64 {
    0.5
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Stroke {
    #[serde(default)]
    pub id: u64,
    pub tool: StrokeTool,
    pub color: String,
    pub width: f64,
    pub points: Vec<Point>,
    /// Set when the stroke is a geometric shape instead of handwriting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<ShapeKind>,
    /// Shapes drawn with their inside filled in a wash of the ink colour.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub filled: bool,
}

/// The printed paper a page imitates.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PaperPattern {
    #[default]
    Blank,
    Ruled,
    Grid,
    Dots,
}

impl PaperPattern {
    pub const ALL: [Self; 4] = [Self::Blank, Self::Ruled, Self::Grid, Self::Dots];

    pub fn label(self) -> &'static str {
        match self {
            Self::Blank => "白紙",
            Self::Ruled => "罫線",
            Self::Grid => "方眼",
            Self::Dots => "ドット",
        }
    }
}

/// The shape of a page. Sizes are proportion only: every page is
/// `PAGE_WIDTH` world units wide, so the paper scales with the zoom.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PaperSize {
    #[default]
    A4Portrait,
    A4Landscape,
    B5Portrait,
    Wide16x9,
}

impl PaperSize {
    pub const ALL: [Self; 4] = [
        Self::A4Portrait,
        Self::A4Landscape,
        Self::B5Portrait,
        Self::Wide16x9,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::A4Portrait => "A4 縦",
            Self::A4Landscape => "A4 横",
            Self::B5Portrait => "B5 縦",
            Self::Wide16x9 => "16:9",
        }
    }

    /// World-space size of the sheet.
    pub fn world(self) -> [f64; 2] {
        let height = match self {
            Self::A4Portrait => PAGE_WIDTH * A4_RATIO,
            Self::A4Landscape => PAGE_WIDTH * 210.0 / 297.0,
            Self::B5Portrait => PAGE_WIDTH * 250.0 / 176.0,
            Self::Wide16x9 => PAGE_WIDTH * 9.0 / 16.0,
        };
        [PAGE_WIDTH, height]
    }

    /// The size matching a world-space page size, for showing which one a page
    /// is on. Falls back to A4 portrait for sizes nothing matches.
    pub fn nearest(size: [f64; 2]) -> Self {
        Self::ALL
            .into_iter()
            .min_by(|a, b| {
                let da = (a.world()[1] - size[1]).abs();
                let db = (b.world()[1] - size[1]).abs();
                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
            })
            .unwrap_or(Self::A4Portrait)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Page {
    #[serde(default)]
    pub strokes: Vec<Stroke>,
    /// Paper the page is drawn on; older notes come back as blank.
    #[serde(default)]
    pub pattern: PaperPattern,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Note {
    pub id: String,
    pub title: String,
    pub kind: NoteKind,
    pub created_at: i64,
    pub updated_at: i64,
    /// World-space size of each page (width, height).
    #[serde(default)]
    pub page_sizes: Vec<[f64; 2]>,
    pub pages: Vec<Page>,
    /// File name (inside the pdf data directory) for imported PDF notes.
    #[serde(default)]
    pub pdf_file: Option<String>,
}

#[derive(Clone, Debug)]
pub struct NoteMeta {
    pub id: String,
    pub title: String,
    pub kind: NoteKind,
    #[allow(dead_code)]
    pub created_at: i64,
    pub updated_at: i64,
    pub page_count: usize,
}

impl Note {
    pub fn new(kind: NoteKind, title: impl Into<String>) -> Self {
        let now = now_secs();
        let mut note = Self {
            id: uuid::Uuid::new_v4().to_string(),
            title: title.into(),
            kind,
            created_at: now,
            updated_at: now,
            page_sizes: Vec::new(),
            pages: Vec::new(),
            pdf_file: None,
        };
        match kind {
            NoteKind::Infinite => {
                note.page_sizes.push([PAGE_WIDTH, PAGE_WIDTH * A4_RATIO]);
                note.pages.push(Page::default());
            }
            NoteKind::Paged => {
                note.page_sizes.push([PAGE_WIDTH, PAGE_WIDTH * A4_RATIO]);
                note.pages.push(Page::default());
            }
            NoteKind::Pdf => {}
        }
        note
    }

    pub fn from_pdf(title: impl Into<String>, sizes: Vec<[f64; 2]>) -> Self {
        let now = now_secs();
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            title: title.into(),
            kind: NoteKind::Pdf,
            created_at: now,
            updated_at: now,
            pages: sizes.iter().map(|_| Page::default()).collect(),
            page_sizes: sizes,
            pdf_file: None,
        }
    }

    pub fn meta(&self) -> NoteMeta {
        NoteMeta {
            id: self.id.clone(),
            title: self.title.clone(),
            kind: self.kind,
            created_at: self.created_at,
            updated_at: self.updated_at,
            page_count: self.pages.len(),
        }
    }

    pub fn page_size(&self, index: usize) -> (f64, f64) {
        self.page_sizes
            .get(index)
            .map(|s| (s[0], s[1]))
            .unwrap_or((PAGE_WIDTH, PAGE_WIDTH * A4_RATIO))
    }

    /// Vertical page layout. Infinite notes have no page cards.
    pub fn layout(&self) -> Vec<Rect> {
        if self.kind == NoteKind::Infinite {
            return Vec::new();
        }
        let mut rects = Vec::with_capacity(self.pages.len());
        let mut y = 0.0;
        for index in 0..self.pages.len() {
            if index > 0 {
                y += PAGE_GAP;
            }
            let (w, h) = self.page_size(index);
            rects.push(Rect { x: 0.0, y, w, h });
            y += h;
        }
        rects
    }

    pub fn add_page(&mut self) {
        if self.kind != NoteKind::Paged {
            return;
        }
        // A new sheet continues the paper the writer is already using.
        let (pattern, size) = self
            .pages
            .last()
            .map(|page| (page.pattern, self.page_size(self.pages.len() - 1)))
            .unwrap_or((PaperPattern::Blank, (PAGE_WIDTH, PAGE_WIDTH * A4_RATIO)));
        self.pages.push(Page {
            strokes: Vec::new(),
            pattern,
        });
        self.page_sizes.push([size.0, size.1]);
        self.updated_at = now_secs();
    }

    /// World-space top edge of every page, in layout order.
    pub fn page_tops(&self) -> Vec<f64> {
        self.layout().iter().map(|rect| rect.y).collect()
    }

    /// Put `page` in at `index`, moving the ink of the pages below it down so
    /// every stroke stays on the sheet it was written on.
    pub fn insert_page(&mut self, index: usize, page: Page, size: [f64; 2]) {
        let at = index.min(self.pages.len());
        let before = self.page_tops();
        self.pages.insert(at, page);
        self.page_sizes.insert(at, size);
        let after = self.page_tops();
        for old in at..before.len() {
            if let (Some(&was), Some(&now)) = (before.get(old), after.get(old + 1)) {
                self.shift_page_ink(old + 1, now - was);
            }
        }
        self.updated_at = now_secs();
    }

    /// Take the page at `index` out, returning it so undo can put it back.
    pub fn remove_page(&mut self, index: usize) -> Option<(Page, [f64; 2])> {
        if index >= self.pages.len() || self.pages.len() <= 1 {
            return None;
        }
        let before = self.page_tops();
        let page = self.pages.remove(index);
        let size = if index < self.page_sizes.len() {
            self.page_sizes.remove(index)
        } else {
            [PAGE_WIDTH, PAGE_WIDTH * A4_RATIO]
        };
        let after = self.page_tops();
        for now_index in index..after.len() {
            if let (Some(&now), Some(&was)) = (after.get(now_index), before.get(now_index + 1)) {
                self.shift_page_ink(now_index, now - was);
            }
        }
        self.updated_at = now_secs();
        Some((page, size))
    }

    /// Move the page at `from` so it sits at `to`, dragging its ink along.
    pub fn move_page(&mut self, from: usize, to: usize) -> bool {
        if from >= self.pages.len() || to >= self.pages.len() || from == to {
            return false;
        }
        let before = self.page_tops();
        let page = self.pages.remove(from);
        self.pages.insert(to, page);
        if from < self.page_sizes.len() && to < self.page_sizes.len() {
            let size = self.page_sizes.remove(from);
            self.page_sizes.insert(to, size);
        }
        let after = self.page_tops();
        for index in 0..after.len() {
            // Which page sat at this index before the move.
            let old = if index == to {
                from
            } else if from < to && index >= from && index < to {
                index + 1
            } else if from > to && index > to && index <= from {
                index - 1
            } else {
                index
            };
            if let (Some(&now), Some(&was)) = (after.get(index), before.get(old)) {
                self.shift_page_ink(index, now - was);
            }
        }
        self.updated_at = now_secs();
        true
    }

    /// Change one page's size, moving the ink of the pages below it so they
    /// stay on their own sheets.
    pub fn set_page_size(&mut self, index: usize, size: [f64; 2]) {
        if index >= self.page_sizes.len() {
            return;
        }
        let before = self.page_tops();
        self.page_sizes[index] = size;
        let after = self.page_tops();
        for later in index + 1..after.len() {
            if let (Some(&now), Some(&was)) = (after.get(later), before.get(later)) {
                self.shift_page_ink(later, now - was);
            }
        }
        self.updated_at = now_secs();
    }

    /// Offset every point on one page, so its ink follows its sheet.
    pub fn shift_page_ink(&mut self, index: usize, dy: f64) {
        if dy.abs() < 1e-9 {
            return;
        }
        if let Some(page) = self.pages.get_mut(index) {
            for stroke in &mut page.strokes {
                for point in &mut stroke.points {
                    point.y += dy;
                }
            }
        }
    }

    /// Page index containing a world point. Infinite notes always map to page 0.
    pub fn page_at(&self, layout: &[Rect], x: f64, y: f64) -> Option<usize> {
        if self.kind == NoteKind::Infinite {
            return Some(0);
        }
        layout.iter().position(|r| r.contains(x, y))
    }

    /// Clamp a point to a page, used while drawing inside paged notes.
    pub fn clamp_to_page(&self, layout: &[Rect], page: usize, x: f64, y: f64) -> (f64, f64) {
        if self.kind == NoteKind::Infinite {
            return (x, y);
        }
        let Some(rect) = layout.get(page) else {
            return (x, y);
        };
        (
            x.clamp(rect.x + 1.0, rect.x + rect.w - 1.0),
            y.clamp(rect.y + 1.0, rect.y + rect.h - 1.0),
        )
    }

    pub fn touch(&mut self) {
        self.updated_at = now_secs();
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x <= self.x + self.w && y >= self.y && y <= self.y + self.h
    }

    pub fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn intersects(&self, x: f64, y: f64, w: f64, h: f64) -> bool {
        self.x < x + w && self.x + self.w > x && self.y < y + h && self.y + self.h > y
    }
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn parse_hex(color: &str) -> (f64, f64, f64) {
    let hex = color.trim_start_matches('#');
    if hex.len() < 6 {
        return (0.1, 0.1, 0.12);
    }
    let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(30) as f64 / 255.0;
    let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(32) as f64 / 255.0;
    let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(38) as f64 / 255.0;
    (r, g, b)
}

pub fn hex_to_cairo(color: &str) -> (f64, f64, f64) {
    parse_hex(color)
}
