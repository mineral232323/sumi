//! Per-stroke metadata cache and a dependency-free spatial hash for hit
//! testing and culling (Patch A, item 1 of the optimisation plan).
//!
//! Two pieces live here:
//!
//! * [`StrokeMeta`] — everything the renderer and the eraser need about a
//!   stroke without touching its point list: cached bounds, whether it has to
//!   be drawn as a pressure-widened outline, and the already parsed ink colour.
//! * [`SpatialGrid`] / [`SpatialIndex`] — a world-space uniform grid (cells of
//!   [`DEFAULT_CELL_SIZE`] world pixels) that maps a rectangle or a small
//!   cursor disc to the stroke IDs that can possibly touch it.
//!
//! The grid is intentionally hand written instead of `rstar`: Sumi strokes are
//! small and uniform, so a uniform hash gives constant-time insert/remove and
//! keeps the crate free of new dependencies.
//!
//! The semantics of `bounds`, `has_pressure` and the colour cache mirror
//! `src/canvas.rs` (`pressure_varies`, `stroke_max_half_width`,
//! `stroke_bounds`) and `src/model.rs` (`hex_to_cairo`) exactly; the helpers
//! below are the shared definition once the canvas is switched over to them.

// Not wired into the canvas yet: this module is the shared foundation that the
// rendering, eraser and selection patches consume next.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};

use crate::model::{hex_to_cairo, Page, Rect, Stroke, StrokeTool};

/// Preferred edge length of one grid cell, in world pixels. The measured mean
/// stroke is a few dozen pixels wide, so 128 keeps 1–4 candidate cells under
/// the eraser cursor on the heaviest page.
pub const DEFAULT_CELL_SIZE: f64 = 128.0;

/// Pressure amplitude of the pen outline, mirroring `PRESSURE_RANGE` in
/// `src/canvas.rs`.
const PRESSURE_RANGE: f64 = 0.45;

/// Below this pressure spread across the samples a stroke keeps a constant
/// width and is drawn as a plain round-capped line.
const PRESSURE_EPSILON: f64 = 0.02;

/// Smallest stroke width the renderer uses, in world pixels.
const MIN_STROKE_WIDTH: f64 = 0.4;

/// Whether the stroke has to be drawn as a pressure-widened outline.
///
/// Shapes are geometric, highlighters keep a constant width, and a stroke whose
/// samples all carry the same pressure (mouse, touch) is a plain line.
pub fn stroke_has_pressure(stroke: &Stroke) -> bool {
    if stroke.shape.is_some() || stroke.tool != StrokeTool::Pen {
        return false;
    }
    let Some(first) = stroke.points.first() else {
        return false;
    };
    stroke.points.iter().any(|p| (p.p - first.p).abs() > PRESSURE_EPSILON)
}

/// Largest half-width the stroke can paint with, used for bounds and damage.
pub fn stroke_max_half_width(stroke: &Stroke) -> f64 {
    if stroke_has_pressure(stroke) {
        stroke.width.max(MIN_STROKE_WIDTH) * 0.5 * (1.0 + PRESSURE_RANGE)
    } else {
        stroke.width.max(MIN_STROKE_WIDTH) * 0.5
    }
}

/// World-space bounds of a stroke padded by its widest half-width, or `None`
/// for a stroke without samples. Identical to `stroke_bounds` in
/// `src/canvas.rs`.
pub fn compute_stroke_bounds(stroke: &Stroke) -> Option<Rect> {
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

/// Cached, per-stroke data the hot drawing paths reuse instead of rescanning
/// the point list and re-parsing the colour string on every repaint.
#[derive(Clone, Debug)]
pub struct StrokeMeta {
    /// Padded world bounds, or `None` when the stroke has no samples.
    pub bounds: Option<Rect>,
    /// Whether the stroke needs the pressure outline path.
    pub has_pressure: bool,
    /// Ink colour parsed once from `stroke.color`.
    pub rgb: (f64, f64, f64),
}

impl StrokeMeta {
    /// Builds the cache entry for `stroke`. Callers that already know the
    /// bounds and pressure flag (for example a rebuild over a loaded page) pass
    /// them in to avoid scanning the points twice.
    pub fn from_stroke(stroke: &Stroke, bounds: Option<Rect>, has_pressure: bool) -> Self {
        Self {
            bounds,
            has_pressure,
            rgb: hex_to_cairo(&stroke.color),
        }
    }

    /// Convenience constructor that computes bounds and pressure from the
    /// stroke itself.
    pub fn new(stroke: &Stroke) -> Self {
        Self::from_stroke(
            stroke,
            compute_stroke_bounds(stroke),
            stroke_has_pressure(stroke),
        )
    }
}

/// Cell index of one world coordinate. `NaN` falls back to cell 0 so the hash
/// never panics on malformed geometry.
fn cell_of(value: f64, cell_size: f64) -> i32 {
    if value.is_nan() {
        return 0;
    }
    let cell = (value / cell_size).floor();
    cell.clamp(i32::MIN as f64, i32::MAX as f64) as i32
}

/// A world-space uniform grid of stroke IDs, holding the strokes of one page.
///
/// A stroke whose bounds span several cells is registered in every covered
/// cell, so queries must de-duplicate; [`SpatialGrid::query_rect_into`] does
/// that through the caller-supplied `HashSet`.
#[derive(Clone, Debug)]
pub struct SpatialGrid {
    cell_size: f64,
    cells: HashMap<(i32, i32), Vec<u64>>,
}

impl Default for SpatialGrid {
    fn default() -> Self {
        Self::new(DEFAULT_CELL_SIZE)
    }
}

impl SpatialGrid {
    /// Creates an empty grid. A non-positive or non-finite `cell_size` falls
    /// back to [`DEFAULT_CELL_SIZE`].
    pub fn new(cell_size: f64) -> Self {
        let cell_size = if cell_size.is_finite() && cell_size > 0.0 {
            cell_size
        } else {
            DEFAULT_CELL_SIZE
        };
        Self {
            cell_size,
            cells: HashMap::new(),
        }
    }

    /// Cell edge length in world pixels.
    pub fn cell_size(&self) -> f64 {
        self.cell_size
    }

    /// Drops every entry, keeping the cell size.
    pub fn clear(&mut self) {
        self.cells.clear();
    }

    /// Inclusive cell index range `(min_x, min_y, max_x, max_y)` covered by
    /// `rect`.
    pub fn cell_range(&self, rect: Rect) -> (i32, i32, i32, i32) {
        let min_x = cell_of(rect.x, self.cell_size);
        let min_y = cell_of(rect.y, self.cell_size);
        let max_x = cell_of(rect.x + rect.w, self.cell_size);
        let max_y = cell_of(rect.y + rect.h, self.cell_size);
        (min_x, min_y, max_x.max(min_x), max_y.max(min_y))
    }

    /// Number of occupied cells; used by tests and diagnostics.
    pub fn occupied_cells(&self) -> usize {
        self.cells.len()
    }

    /// Registers `id` in every cell its `bounds` overlap. A stroke without
    /// bounds (no samples) is not indexed; it can never be hit or drawn.
    pub fn insert(&mut self, id: u64, bounds: Option<Rect>) {
        let Some(bounds) = bounds else {
            return;
        };
        let (min_x, min_y, max_x, max_y) = self.cell_range(bounds);
        for cx in min_x..=max_x {
            for cy in min_y..=max_y {
                self.cells.entry((cx, cy)).or_default().push(id);
            }
        }
    }

    /// Removes `id` from the cells its `bounds` cover, pruning cells that end
    /// up empty. `swap_remove` keeps the removal constant time per cell.
    pub fn remove(&mut self, id: u64, bounds: Option<Rect>) {
        let Some(bounds) = bounds else {
            return;
        };
        let (min_x, min_y, max_x, max_y) = self.cell_range(bounds);
        for cx in min_x..=max_x {
            for cy in min_y..=max_y {
                let key = (cx, cy);
                let empty = match self.cells.get_mut(&key) {
                    Some(ids) => {
                        if let Some(pos) = ids.iter().position(|other| *other == id) {
                            ids.swap_remove(pos);
                        }
                        ids.is_empty()
                    }
                    None => false,
                };
                if empty {
                    self.cells.remove(&key);
                }
            }
        }
    }

    /// Moves an entry after its stroke was translated: the old cells are
    /// released and the new ones taken.
    pub fn move_stroke(&mut self, id: u64, old_bounds: Option<Rect>, new_bounds: Option<Rect>) {
        self.remove(id, old_bounds);
        self.insert(id, new_bounds);
    }

    /// Collects the unique IDs registered in the cells `rect` overlaps.
    ///
    /// `seen` and `out` are cleared first and reused across frames, which is
    /// what makes repeated eraser and culling queries allocation free.
    pub fn query_rect_into(&self, rect: Rect, seen: &mut HashSet<u64>, out: &mut Vec<u64>) {
        seen.clear();
        out.clear();
        let (min_x, min_y, max_x, max_y) = self.cell_range(rect);
        for cx in min_x..=max_x {
            for cy in min_y..=max_y {
                let Some(ids) = self.cells.get(&(cx, cy)) else {
                    continue;
                };
                for id in ids {
                    if seen.insert(*id) {
                        out.push(*id);
                    }
                }
            }
        }
    }

    /// Collects the unique IDs in the cells covered by the square of half-side
    /// `radius` around `(x, y)` — the eraser cursor query.
    pub fn query_point_radius_into(
        &self,
        x: f64,
        y: f64,
        radius: f64,
        seen: &mut HashSet<u64>,
        out: &mut Vec<u64>,
    ) {
        let radius = radius.abs().max(0.0);
        self.query_rect_into(
            Rect {
                x: x - radius,
                y: y - radius,
                w: radius * 2.0,
                h: radius * 2.0,
            },
            seen,
            out,
        );
    }

    /// Replaces the whole index with `items`, typically one page of strokes.
    // The explicit lifetime is part of the planned call-site signature.
    #[allow(unused_lifetimes, clippy::extra_unused_lifetimes, clippy::needless_lifetimes)]
    pub fn rebuild<'a>(&mut self, items: impl Iterator<Item = (u64, Option<Rect>)>) {
        self.clear();
        for (id, bounds) in items {
            self.insert(id, bounds);
        }
    }
}

/// Stroke metadata for a whole note plus one [`SpatialGrid`] per page.
///
/// This is the structure the canvas keeps in its `State`: metadata is keyed by
/// the globally unique stroke ID, while the grids are per page so inserting or
/// removing a page only rebuilds that page.
#[derive(Clone, Debug)]
pub struct SpatialIndex {
    meta: HashMap<u64, StrokeMeta>,
    pages: Vec<SpatialGrid>,
    cell_size: f64,
}

impl Default for SpatialIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl SpatialIndex {
    /// Creates an empty index using [`DEFAULT_CELL_SIZE`] cells.
    pub fn new() -> Self {
        Self {
            meta: HashMap::new(),
            pages: Vec::new(),
            cell_size: DEFAULT_CELL_SIZE,
        }
    }

    /// Creates an empty index with a custom cell size.
    pub fn with_cell_size(cell_size: f64) -> Self {
        let mut index = Self::new();
        index.cell_size = if cell_size.is_finite() && cell_size > 0.0 {
            cell_size
        } else {
            DEFAULT_CELL_SIZE
        };
        index
    }

    /// Grows the page list to `page_count` grids, keeping existing ones.
    pub fn ensure_pages(&mut self, page_count: usize) {
        while self.pages.len() < page_count {
            self.pages.push(SpatialGrid::new(self.cell_size));
        }
    }

    /// Number of indexed pages.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Number of cached stroke metadata entries.
    pub fn len(&self) -> usize {
        self.meta.len()
    }

    /// Whether nothing is indexed.
    pub fn is_empty(&self) -> bool {
        self.meta.is_empty()
    }

    /// Registers one newly added stroke (pointer up, paste, redo).
    pub fn add_stroke(&mut self, page: usize, stroke: &Stroke) {
        self.ensure_pages(page + 1);
        let bounds = compute_stroke_bounds(stroke);
        let meta = StrokeMeta::from_stroke(stroke, bounds, stroke_has_pressure(stroke));
        self.pages[page].insert(stroke.id, bounds);
        self.meta.insert(stroke.id, meta);
    }

    /// Forgets one deleted stroke (erase, delete selection).
    pub fn remove_stroke(&mut self, page: usize, id: u64) {
        let bounds = self.meta.remove(&id).and_then(|meta| meta.bounds);
        if let Some(grid) = self.pages.get_mut(page) {
            grid.remove(id, bounds);
        }
    }

    /// Applies a translation of `(dx, dy)` to one stroke: its cached bounds
    /// move and the grid entry is re-registered.
    pub fn move_stroke(&mut self, page: usize, id: u64, dx: f64, dy: f64) {
        let Some(meta) = self.meta.get_mut(&id) else {
            return;
        };
        let old_bounds = meta.bounds;
        let new_bounds = old_bounds.map(|b| Rect {
            x: b.x + dx,
            y: b.y + dy,
            w: b.w,
            h: b.h,
        });
        meta.bounds = new_bounds;
        if let Some(grid) = self.pages.get_mut(page) {
            grid.move_stroke(id, old_bounds, new_bounds);
        }
    }

    /// Updates the cached ink colour after a recolour.
    pub fn recolor_stroke(&mut self, id: u64, color: &str) {
        if let Some(meta) = self.meta.get_mut(&id) {
            meta.rgb = hex_to_cairo(color);
        }
    }

    /// Rebuilds one page from its strokes (page insert, delete, move, load).
    pub fn rebuild_page(&mut self, page: usize, strokes: &[Stroke]) {
        self.ensure_pages(page + 1);
        for stroke in strokes {
            let bounds = compute_stroke_bounds(stroke);
            let meta = StrokeMeta::from_stroke(stroke, bounds, stroke_has_pressure(stroke));
            self.meta.insert(stroke.id, meta);
        }
        self.pages[page].rebuild(
            strokes
                .iter()
                .map(|stroke| (stroke.id, compute_stroke_bounds(stroke))),
        );
    }

    /// Rebuilds the whole index from a note's pages, discarding everything that
    /// was cached before.
    pub fn rebuild_all(&mut self, pages: &[Page]) {
        self.meta.clear();
        self.pages.clear();
        self.ensure_pages(pages.len());
        for (index, page) in pages.iter().enumerate() {
            for stroke in &page.strokes {
                let bounds = compute_stroke_bounds(stroke);
                let meta =
                    StrokeMeta::from_stroke(stroke, bounds, stroke_has_pressure(stroke));
                self.pages[index].insert(stroke.id, bounds);
                self.meta.insert(stroke.id, meta);
            }
        }
    }

    /// Cached metadata for one stroke.
    pub fn get_meta(&self, id: u64) -> Option<&StrokeMeta> {
        self.meta.get(&id)
    }

    /// Collects the unique stroke IDs on `page` whose cells `rect` overlaps.
    pub fn query_page_rect(
        &self,
        page: usize,
        rect: Rect,
        seen: &mut HashSet<u64>,
        out: &mut Vec<u64>,
    ) {
        seen.clear();
        out.clear();
        if let Some(grid) = self.pages.get(page) {
            grid.query_rect_into(rect, seen, out);
        }
    }

    /// Collects the unique stroke IDs on `page` near the eraser cursor.
    pub fn query_page_point(
        &self,
        page: usize,
        x: f64,
        y: f64,
        radius: f64,
        seen: &mut HashSet<u64>,
        out: &mut Vec<u64>,
    ) {
        seen.clear();
        out.clear();
        if let Some(grid) = self.pages.get(page) {
            grid.query_point_radius_into(x, y, radius, seen, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PaperPattern, Point, ShapeKind};

    fn point(x: f64, y: f64, p: f64) -> Point {
        Point { x, y, p }
    }

    fn stroke(id: u64, points: Vec<Point>) -> Stroke {
        Stroke {
            id,
            tool: StrokeTool::Pen,
            color: "#112233".to_string(),
            width: 2.0,
            points,
            shape: None,
            filled: false,
        }
    }

    fn line(id: u64, from: (f64, f64), to: (f64, f64), samples: usize) -> Stroke {
        let mut points = Vec::with_capacity(samples);
        for i in 0..samples {
            let t = if samples <= 1 {
                0.0
            } else {
                i as f64 / (samples - 1) as f64
            };
            points.push(point(
                from.0 + (to.0 - from.0) * t,
                from.1 + (to.1 - from.1) * t,
                0.5,
            ));
        }
        stroke(id, points)
    }

    fn ids(grid: &SpatialGrid, rect: Rect) -> Vec<u64> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        grid.query_rect_into(rect, &mut seen, &mut out);
        out.sort_unstable();
        out
    }

    fn page_ids(index: &SpatialIndex, page: usize, rect: Rect) -> Vec<u64> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        index.query_page_rect(page, rect, &mut seen, &mut out);
        out.sort_unstable();
        out
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect { x, y, w, h }
    }

    // ---- metadata semantics ------------------------------------------------

    #[test]
    fn uniform_pressure_stroke_is_not_an_outline() {
        let s = line(1, (0.0, 0.0), (10.0, 0.0), 5);
        assert!(!stroke_has_pressure(&s));
        // width 2.0 without pressure variation -> half width 1.0
        let bounds = compute_stroke_bounds(&s).expect("bounds");
        assert!((bounds.x - -1.0).abs() < 1e-9);
        assert!((bounds.y - -1.0).abs() < 1e-9);
        assert!((bounds.w - 12.0).abs() < 1e-9);
        assert!((bounds.h - 2.0).abs() < 1e-9);
    }

    #[test]
    fn varying_pressure_widens_bounds_by_the_amplitude() {
        let mut s = line(1, (0.0, 0.0), (10.0, 0.0), 3);
        s.width = 4.0;
        s.points[1].p = 0.9;
        assert!(stroke_has_pressure(&s));
        // 4.0 * 0.5 * (1 + 0.45) = 2.9
        let bounds = compute_stroke_bounds(&s).expect("bounds");
        assert!((bounds.x - -2.9).abs() < 1e-9);
        assert!((bounds.y - -2.9).abs() < 1e-9);
        assert!((bounds.h - 5.8).abs() < 1e-9);
        assert!((bounds.w - 15.8).abs() < 1e-9);
    }

    #[test]
    fn shapes_highlighters_and_empty_strokes_never_have_pressure() {
        let mut shape = line(1, (0.0, 0.0), (10.0, 10.0), 3);
        shape.points[1].p = 0.9;
        shape.shape = Some(ShapeKind::Line);
        assert!(!stroke_has_pressure(&shape));

        let mut highlighter = line(2, (0.0, 0.0), (10.0, 10.0), 3);
        highlighter.points[1].p = 0.9;
        highlighter.tool = StrokeTool::Highlighter;
        assert!(!stroke_has_pressure(&highlighter));

        let empty = stroke(3, Vec::new());
        assert!(!stroke_has_pressure(&empty));
        assert!(compute_stroke_bounds(&empty).is_none());
    }

    #[test]
    fn narrow_pressure_spread_stays_a_plain_line() {
        let mut s = line(1, (0.0, 0.0), (10.0, 0.0), 3);
        s.points[1].p = 0.51;
        // Spread below the 0.02 epsilon.
        assert!(!stroke_has_pressure(&s));
    }

    #[test]
    fn meta_parses_the_colour_once() {
        let mut s = line(1, (0.0, 0.0), (10.0, 0.0), 2);
        s.color = "#ff0000".to_string();
        let meta = StrokeMeta::new(&s);
        assert!((meta.rgb.0 - 1.0).abs() < 1e-9);
        assert!((meta.rgb.1 - 0.0).abs() < 1e-9);
        assert!((meta.rgb.2 - 0.0).abs() < 1e-9);
        assert!(!meta.has_pressure);
        assert!(meta.bounds.is_some());
    }

    // ---- grid --------------------------------------------------------------

    #[test]
    fn cell_range_covers_negative_and_positive_world_space() {
        let grid = SpatialGrid::new(128.0);
        assert_eq!(grid.cell_range(rect(0.0, 0.0, 10.0, 10.0)), (0, 0, 0, 0));
        assert_eq!(grid.cell_range(rect(120.0, 120.0, 20.0, 20.0)), (0, 0, 1, 1));
        assert_eq!(
            grid.cell_range(rect(-130.0, -130.0, 10.0, 10.0)),
            (-2, -2, -1, -1)
        );
    }

    #[test]
    fn default_grid_uses_the_documented_cell_size() {
        assert!((SpatialGrid::default().cell_size() - DEFAULT_CELL_SIZE).abs() < 1e-9);
        assert!((DEFAULT_CELL_SIZE - 128.0).abs() < 1e-9);
        // Invalid sizes fall back instead of dividing by zero.
        assert!((SpatialGrid::new(0.0).cell_size() - DEFAULT_CELL_SIZE).abs() < 1e-9);
        assert!((SpatialGrid::new(-5.0).cell_size() - DEFAULT_CELL_SIZE).abs() < 1e-9);
    }

    #[test]
    fn insert_registers_every_covered_cell_and_remove_prunes_them() {
        let mut grid = SpatialGrid::new(128.0);
        let bounds = rect(10.0, 10.0, 500.0, 300.0); // 4 x 3 cells
        grid.insert(7, Some(bounds));
        assert_eq!(grid.occupied_cells(), 12);
        assert_eq!(ids(&grid, rect(400.0, 250.0, 1.0, 1.0)), vec![7]);

        grid.remove(7, Some(bounds));
        assert_eq!(grid.occupied_cells(), 0);
        assert!(ids(&grid, rect(0.0, 0.0, 1000.0, 1000.0)).is_empty());

        // Removing an unknown ID is a no-op, not a panic.
        grid.remove(9, Some(bounds));
        assert_eq!(grid.occupied_cells(), 0);
    }

    #[test]
    fn strokes_without_bounds_are_not_indexed() {
        let mut grid = SpatialGrid::new(128.0);
        grid.insert(1, None);
        grid.remove(1, None);
        assert_eq!(grid.occupied_cells(), 0);
        assert!(ids(&grid, rect(0.0, 0.0, 1000.0, 1000.0)).is_empty());
    }

    #[test]
    fn query_rect_deduplicates_multi_cell_strokes() {
        let mut grid = SpatialGrid::new(128.0);
        let long = rect(0.0, 0.0, 600.0, 600.0);
        grid.insert(1, Some(long));
        grid.insert(2, Some(rect(0.0, 0.0, 4.0, 4.0)));

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        grid.query_rect_into(rect(0.0, 0.0, 700.0, 700.0), &mut seen, &mut out);
        out.sort_unstable();
        assert_eq!(out, vec![1, 2]);
        assert_eq!(out.len(), seen.len());

        // The buffers are reused, so stale contents must not survive.
        grid.query_rect_into(rect(0.0, 0.0, 4.0, 4.0), &mut seen, &mut out);
        out.sort_unstable();
        assert_eq!(out, vec![1, 2]);
        grid.query_rect_into(rect(2000.0, 2000.0, 4.0, 4.0), &mut seen, &mut out);
        assert!(out.is_empty());
        assert!(seen.is_empty());
    }

    #[test]
    fn query_point_radius_finds_only_nearby_strokes() {
        let mut grid = SpatialGrid::new(128.0);
        grid.insert(1, Some(rect(100.0, 100.0, 10.0, 10.0)));
        grid.insert(2, Some(rect(900.0, 900.0, 10.0, 10.0)));

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        grid.query_point_radius_into(105.0, 105.0, 8.0, &mut seen, &mut out);
        out.sort_unstable();
        assert_eq!(out, vec![1]);

        grid.query_point_radius_into(500.0, 500.0, 8.0, &mut seen, &mut out);
        assert!(out.is_empty());

        // A huge radius reaches everything.
        grid.query_point_radius_into(500.0, 500.0, 1000.0, &mut seen, &mut out);
        out.sort_unstable();
        assert_eq!(out, vec![1, 2]);

        // A zero radius still hits the cell the point falls into.
        grid.query_point_radius_into(105.0, 105.0, 0.0, &mut seen, &mut out);
        out.sort_unstable();
        assert_eq!(out, vec![1]);
    }

    #[test]
    fn move_stroke_moves_the_grid_entry() {
        let mut grid = SpatialGrid::new(128.0);
        let old = rect(0.0, 0.0, 40.0, 40.0);
        let new = rect(1000.0, 1000.0, 40.0, 40.0);
        grid.insert(5, Some(old));
        assert_eq!(ids(&grid, rect(0.0, 0.0, 10.0, 10.0)), vec![5]);

        grid.move_stroke(5, Some(old), Some(new));
        assert!(ids(&grid, rect(0.0, 0.0, 10.0, 10.0)).is_empty());
        assert_eq!(ids(&grid, rect(1000.0, 1000.0, 10.0, 10.0)), vec![5]);
    }

    #[test]
    fn rebuild_replaces_the_previous_contents() {
        let mut grid = SpatialGrid::new(128.0);
        grid.insert(1, Some(rect(0.0, 0.0, 10.0, 10.0)));
        grid.rebuild(
            [(2u64, Some(rect(300.0, 300.0, 10.0, 10.0))), (3, None)].into_iter(),
        );
        assert_eq!(ids(&grid, rect(0.0, 0.0, 10.0, 10.0)), Vec::<u64>::new());
        assert_eq!(ids(&grid, rect(300.0, 300.0, 10.0, 10.0)), vec![2]);
        assert_eq!(grid.occupied_cells(), 1);
    }

    // ---- index -------------------------------------------------------------

    #[test]
    fn index_tracks_add_remove_move_and_recolor() {
        let mut index = SpatialIndex::new();
        let mut s = line(1, (0.0, 0.0), (100.0, 0.0), 5);
        s.color = "#00ff00".to_string();
        index.add_stroke(0, &s);

        assert_eq!(index.page_count(), 1);
        assert_eq!(index.len(), 1);
        let meta = index.get_meta(1).expect("meta");
        assert!((meta.rgb.1 - 1.0).abs() < 1e-9);
        assert_eq!(page_ids(&index, 0, rect(0.0, -2.0, 10.0, 4.0)), vec![1]);

        index.recolor_stroke(1, "#0000ff");
        let meta = index.get_meta(1).expect("meta");
        assert!((meta.rgb.2 - 1.0).abs() < 1e-9);
        assert!((meta.rgb.1 - 0.0).abs() < 1e-9);
        // Unknown IDs are ignored.
        index.recolor_stroke(999, "#ffffff");

        let old_bounds = index.get_meta(1).and_then(|m| m.bounds).expect("bounds");
        index.move_stroke(0, 1, 500.0, 500.0);
        let new_bounds = index.get_meta(1).and_then(|m| m.bounds).expect("bounds");
        assert!((new_bounds.x - (old_bounds.x + 500.0)).abs() < 1e-9);
        assert!((new_bounds.y - (old_bounds.y + 500.0)).abs() < 1e-9);
        assert!((new_bounds.w - old_bounds.w).abs() < 1e-9);
        assert!(page_ids(&index, 0, rect(1500.0, 1500.0, 1.0, 1.0)).is_empty());
        assert_eq!(
            page_ids(&index, 0, rect(500.0, 499.0, 5.0, 5.0)),
            vec![1]
        );

        index.remove_stroke(0, 1);
        assert!(index.get_meta(1).is_none());
        assert!(index.is_empty());
        assert!(page_ids(&index, 0, rect(0.0, 0.0, 2000.0, 2000.0)).is_empty());

        // Unknown page or stroke: no panic, no result.
        index.remove_stroke(9, 1);
        index.move_stroke(9, 1, 1.0, 1.0);
        index.query_page_point(9, 0.0, 0.0, 10.0, &mut HashSet::new(), &mut Vec::new());
    }

    #[test]
    fn index_pages_grow_on_demand_and_are_queried_separately() {
        let mut index = SpatialIndex::new();
        index.ensure_pages(3);
        assert_eq!(index.page_count(), 3);
        index.ensure_pages(1);
        assert_eq!(index.page_count(), 3);

        index.add_stroke(2, &line(10, (0.0, 0.0), (10.0, 0.0), 3));
        assert_eq!(index.page_count(), 3);
        assert!(page_ids(&index, 0, rect(0.0, 0.0, 50.0, 50.0)).is_empty());
        assert_eq!(page_ids(&index, 2, rect(0.0, 0.0, 50.0, 50.0)), vec![10]);

        // Adding on a page past the end grows the list.
        index.add_stroke(4, &line(11, (0.0, 0.0), (10.0, 0.0), 3));
        assert_eq!(index.page_count(), 5);
        assert_eq!(page_ids(&index, 4, rect(0.0, 0.0, 50.0, 50.0)), vec![11]);
    }

    #[test]
    fn rebuild_page_replaces_only_that_page() {
        let mut index = SpatialIndex::new();
        let first = vec![line(1, (0.0, 0.0), (10.0, 0.0), 3)];
        index.rebuild_page(0, &first);
        index.rebuild_page(1, &[line(2, (200.0, 200.0), (210.0, 200.0), 3)]);
        assert_eq!(index.page_count(), 2);
        assert_eq!(page_ids(&index, 0, rect(0.0, 0.0, 50.0, 50.0)), vec![1]);
        assert_eq!(page_ids(&index, 1, rect(200.0, 200.0, 50.0, 50.0)), vec![2]);

        // Replacing page 1 drops its previous strokes from the grid.
        index.rebuild_page(1, &[line(2, (900.0, 900.0), (910.0, 900.0), 3)]);
        assert!(page_ids(&index, 1, rect(200.0, 200.0, 50.0, 50.0)).is_empty());
        assert_eq!(page_ids(&index, 1, rect(900.0, 900.0, 50.0, 50.0)), vec![2]);
        // Page 0 is untouched.
        assert_eq!(page_ids(&index, 0, rect(0.0, 0.0, 50.0, 50.0)), vec![1]);
    }

    #[test]
    fn rebuild_all_resets_pages_and_metadata() {
        let mut index = SpatialIndex::new();
        index.add_stroke(0, &line(99, (0.0, 0.0), (10.0, 0.0), 3));

        let pages = vec![
            Page {
                strokes: vec![
                    line(1, (0.0, 0.0), (10.0, 0.0), 3),
                    line(2, (60.0, 60.0), (70.0, 60.0), 3),
                ],
                pattern: PaperPattern::Blank,
            },
            Page {
                strokes: vec![line(3, (300.0, 300.0), (310.0, 300.0), 3)],
                pattern: PaperPattern::Ruled,
            },
        ];
        index.rebuild_all(&pages);

        assert_eq!(index.page_count(), 2);
        assert_eq!(index.len(), 3);
        assert!(index.get_meta(99).is_none());
        assert_eq!(page_ids(&index, 0, rect(0.0, 0.0, 200.0, 200.0)), vec![1, 2]);
        assert_eq!(page_ids(&index, 1, rect(300.0, 300.0, 200.0, 200.0)), vec![3]);
        assert!(index.get_meta(3).expect("meta").bounds.is_some());
    }

    #[test]
    fn query_page_point_deduplicates_and_reuses_buffers() {
        let mut index = SpatialIndex::new();
        // A long stroke crossing many cells near the query point.
        index.rebuild_page(0, &[line(1, (0.0, 0.0), (400.0, 400.0), 40)]);
        index.rebuild_page(
            0,
            &[
                line(1, (0.0, 0.0), (400.0, 400.0), 40),
                line(2, (0.0, 0.0), (400.0, 400.0), 40),
            ],
        );

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        index.query_page_point(0, 200.0, 200.0, 6.0, &mut seen, &mut out);
        out.sort_unstable();
        assert_eq!(out, vec![1, 2]);
        assert_eq!(out.len(), seen.len());

        index.query_page_point(0, 5000.0, 5000.0, 6.0, &mut seen, &mut out);
        assert!(out.is_empty());
        assert!(seen.is_empty());
    }

    // ---- heavy page benchmark ---------------------------------------------

    /// Deterministic little generator so the benchmark needs no `rand`.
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

    /// Builds a page comparable to the heaviest page of the real `sumi.db`:
    /// 9,361 strokes / 123,360 sample points, 99.7% of them pressure aware.
    fn heavy_page() -> (Vec<Stroke>, usize) {
        const STROKES: usize = 9_361;
        const WIDE_STROKES: usize = 1_667; // gives exactly 123,360 points
        const WITH_PRESSURE: usize = 9_333; // 99.7% of 9,361
        // ~7,800 x 7,800 world units, the scale of a note page at full zoom out.
        const SPAN: f64 = 7_800.0;

        let mut rng = Lcg(0x5eed_1234);
        let mut strokes = Vec::with_capacity(STROKES);
        let mut total_points = 0usize;
        for i in 0..STROKES {
            let sample_count = 13 + usize::from(i < WIDE_STROKES);
            total_points += sample_count;
            let x = rng.next_f64() * SPAN;
            let y = rng.next_f64() * SPAN;
            let angle = rng.next_f64() * std::f64::consts::TAU;
            let length = 8.0 + rng.next_f64() * 60.0;
            let pressure = i < WITH_PRESSURE;
            let mut points = Vec::with_capacity(sample_count);
            for s in 0..sample_count {
                let t = s as f64 / (sample_count - 1) as f64;
                let p = if pressure {
                    0.5 + 0.45 * (t * std::f64::consts::PI).sin()
                } else {
                    0.5
                };
                points.push(point(
                    x + angle.cos() * length * t,
                    y + angle.sin() * length * t,
                    p,
                ));
            }
            let mut s = stroke(i as u64 + 1, points);
            s.width = 1.0 + rng.next_f64() * 5.0;
            s.tool = if !pressure && i % 4 == 0 {
                StrokeTool::Highlighter
            } else {
                StrokeTool::Pen
            };
            strokes.push(s);
        }
        (strokes, total_points)
    }

    #[test]
    fn heavy_page_index_stays_fast() {
        let (strokes, total_points) = heavy_page();
        assert_eq!(strokes.len(), 9_361);
        assert_eq!(total_points, 123_360);

        // Index build over the whole page.
        let start = std::time::Instant::now();
        let mut index = SpatialIndex::new();
        index.rebuild_page(0, &strokes);
        let build = start.elapsed();

        assert_eq!(index.len(), 9_361);
        let pressure_count = strokes.iter().filter(|s| stroke_has_pressure(s)).count();
        assert_eq!(pressure_count, 9_333);
        assert!(index.get_meta(1).expect("meta").has_pressure);

        // Incremental add / move / remove, as on every gesture.
        let extra: Vec<Stroke> = (0..200u64)
            .map(|i| line(100_000 + i, (100.0, 100.0), (160.0, 140.0), 12))
            .collect();
        let start = std::time::Instant::now();
        for s in &extra {
            index.add_stroke(0, s);
        }
        for s in &extra {
            index.move_stroke(0, s.id, 12.0, 7.0);
        }
        for s in &extra {
            index.remove_stroke(0, s.id);
        }
        let incremental = start.elapsed();
        assert_eq!(index.len(), 9_361);

        // Eraser style point queries against the dense page.
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut rng = Lcg(42);
        let mut candidates = 0usize;
        let queries = 10_000usize;
        let start = std::time::Instant::now();
        for _ in 0..queries {
            let x = rng.next_f64() * 7_800.0;
            let y = rng.next_f64() * 7_800.0;
            index.query_page_point(0, x, y, 8.0, &mut seen, &mut out);
            candidates += out.len();
        }
        let point_queries = start.elapsed();

        // Viewport culling over the whole page.
        let mut culled = 0usize;
        let start = std::time::Instant::now();
        for step in 0..1_000 {
            let x = (step % 40) as f64 * 190.0;
            let y = (step / 40) as f64 * 300.0;
            index.query_page_rect(0, rect(x, y, 300.0, 400.0), &mut seen, &mut out);
            culled += out.len();
        }
        let rect_queries = start.elapsed();

        println!(
            "heavy page: 9,361 strokes / {total_points} points | build {build:?} | \
             600 incremental ops {incremental:?} | {queries} point queries {point_queries:?} | \
             1,000 rect queries {rect_queries:?} | avg {:.1} candidates/point query, \
             {:.1}/rect query",
            candidates as f64 / queries as f64,
            culled as f64 / 1_000.0
        );

        // The grid must stay selective: a few strokes per cursor cell, not the
        // whole page. Cells hold ~2.4 strokes on average.
        assert!(
            (candidates as f64 / queries as f64) < 60.0,
            "point query returned too many candidates: {candidates}"
        );

        // Generous ceilings: these catch accidental O(n) regressions without
        // flaking on a busy debug build.
        assert!(build.as_millis() < 3_000, "index build took {build:?}");
        assert!(
            incremental.as_millis() < 3_000,
            "incremental updates took {incremental:?}"
        );
        assert!(
            point_queries.as_millis() < 3_000,
            "point queries took {point_queries:?}"
        );
        assert!(
            rect_queries.as_millis() < 3_000,
            "rect queries took {rect_queries:?}"
        );
    }
}
