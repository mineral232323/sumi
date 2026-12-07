//! World-space GPU tile cache (Patch B, item 2 of the optimisation plan).
//!
//! Instead of pushing one CPU `ImageSurface` of the whole view to the GPU on
//! every frame, the canvas rasterises the page once per 512 world-pixel tile and
//! keeps the result as a [`gdk::MemoryTexture`] that `Widget::snapshot` can
//! `append_texture`. Panning and zooming then become a GPU transform over
//! already uploaded tiles, and an edit only re-rasterises the 1–4 tiles the
//! changed stroke bounds overlap.
//!
//! Three pieces live here:
//!
//! * Tile geometry — [`TILE_WORLD`], [`TileKey`], [`tile_world_rect`] and
//!   [`visible_tile_coords`], the world-space grid the canvas and the cache
//!   have to agree on.
//! * Scale bucketing — [`tile_scale_bucket`] / [`scale_bits`]. A tile is
//!   rasterised at a clean step of the zoom ladder, so a continuous pinch zoom
//!   reuses the same handful of bitmaps instead of producing a new one per
//!   frame. Zooming shows the nearest cached bucket until the new one is ready
//!   ([`TileCache::find_fallback`]).
//! * [`TileCache`] — an LRU of uploaded textures plus
//!   [`rasterize_stroke_tile`], the one-shot Cairo → texture rasteriser that
//!   uses [`SpatialIndex`] to touch only the strokes a tile needs.

#![allow(dead_code)]

use std::collections::HashMap;

use cairo::{Context, Format, ImageSurface};
use gtk::gdk;
use gtk::glib;

use crate::model::{hex_to_cairo, Rect, Stroke, StrokeTool};
use crate::spatial::{stroke_has_pressure, SpatialIndex, StrokeMeta};

/// Edge length of one tile in world pixels.
pub const TILE_WORLD: f64 = 512.0;

/// Default LRU capacity in tiles. At 4 bytes per texel and the sharpest bucket
/// (4.0) one tile is 2048² texels, so 192 tiles stay inside a few hundred MiB
/// of GPU memory while covering a full view at every cached zoom step.
pub const DEFAULT_MAX_TILES: usize = 192;

/// Extra world-space margin added to a tile rectangle when querying the spatial
/// index, so a stroke whose centre line runs just outside the tile but whose
/// ink reaches into it is still rasterised.
pub const TILE_OVERDRAW_PAD: f64 = 24.0;

/// Zoom steps a tile may be rasterised at: a power-of-two-ish ladder
/// (1, √2, 2, 2√2, 4 and one step below 1) so consecutive buckets differ by at
/// most one blur/match step when a zoom is still settling.
pub const SCALE_BUCKETS: [f64; 7] = [0.5, 0.75, 1.0, 1.4, 2.0, 2.8, 4.0];

/// Coarsest bucket of [`SCALE_BUCKETS`].
pub const MIN_SCALE_BUCKET: f64 = SCALE_BUCKETS[0];

/// Sharpest bucket of [`SCALE_BUCKETS`].
pub const MAX_SCALE_BUCKET: f64 = SCALE_BUCKETS[SCALE_BUCKETS.len() - 1];

/// Smallest stroke width the renderer paints with, mirroring
/// `MIN_STROKE_WIDTH` in `src/canvas.rs`.
const MIN_STROKE_WIDTH: f64 = 0.4;

/// Alpha a highlighter paints its ink with, mirroring `set_stroke_style`.
const HIGHLIGHTER_ALPHA: f64 = 0.30;

/// Alpha of the wash inside a filled shape, mirroring `fill_shape_wash`.
const SHAPE_WASH_ALPHA: f64 = 0.22;

/// A view wider than this many tiles is treated as invalid instead of trying to
/// allocate the request: the canvas never asks for anything close to it.
const MAX_VISIBLE_TILES: i64 = 4096;

/// Shrink applied to the far edge of a view rectangle so a view that ends
/// exactly on a tile boundary does not also claim the empty tile beyond it.
const TILE_EDGE_EPSILON: f64 = 1e-6;

// ---------------------------------------------------------------------------
// Tile geometry
// ---------------------------------------------------------------------------

/// Identifies one rasterised tile: the page, the tile coordinate in the
/// world-space grid, and the [`scale_bits`] of the bucket it was rendered at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub page_index: usize,
    pub tile_x: i32,
    pub tile_y: i32,
    pub scale_key: u64,
}

impl TileKey {
    /// Key for a tile at `scale`, snapped to its bucket.
    pub fn new(page_index: usize, tile_x: i32, tile_y: i32, scale: f64) -> Self {
        Self {
            page_index,
            tile_x,
            tile_y,
            scale_key: scale_bits(scale),
        }
    }

    /// The bucket this tile was rasterised at.
    pub fn scale(&self) -> f64 {
        f64::from_bits(self.scale_key)
    }
}

/// The world rectangle covered by the tile at `(tile_x, tile_y)`.
pub fn tile_world_rect(tile_x: i32, tile_y: i32) -> Rect {
    Rect {
        x: tile_x as f64 * TILE_WORLD,
        y: tile_y as f64 * TILE_WORLD,
        w: TILE_WORLD,
        h: TILE_WORLD,
    }
}

/// Tile index of a world coordinate. `NaN` maps to tile 0 and infinities clamp
/// to the `i32` range, so a malformed camera can never panic the grid maths.
fn tile_of(world: f64) -> i32 {
    if world.is_nan() {
        return 0;
    }
    (world / TILE_WORLD)
        .floor()
        .clamp(i32::MIN as f64, i32::MAX as f64) as i32
}

/// The tile coordinates a view rectangle covers, clipped to `page_bounds` when
/// the page is known: columns then rows, so the result is stable and easy to
/// compare in tests.
pub fn visible_tile_coords(view_world: Rect, page_bounds: Option<Rect>) -> Vec<(i32, i32)> {
    let mut view = view_world;
    if !(view.w.is_finite() && view.h.is_finite() && view.x.is_finite() && view.y.is_finite()) {
        return Vec::new();
    }
    // A negative extent means the caller built the rectangle backwards.
    if view.w < 0.0 {
        view.x += view.w;
        view.w = -view.w;
    }
    if view.h < 0.0 {
        view.y += view.h;
        view.h = -view.h;
    }
    if let Some(bounds) = page_bounds {
        let right = (view.x + view.w).min(bounds.x + bounds.w);
        let bottom = (view.y + view.h).min(bounds.y + bounds.h);
        let left = view.x.max(bounds.x);
        let top = view.y.max(bounds.y);
        view = Rect {
            x: left,
            y: top,
            w: right - left,
            h: bottom - top,
        };
        if view.w < 0.0 || view.h < 0.0 {
            return Vec::new();
        }
    }

    let min_tx = tile_of(view.x);
    let min_ty = tile_of(view.y);
    let max_tx = if view.w <= 0.0 {
        min_tx
    } else {
        tile_of(view.x + view.w - TILE_EDGE_EPSILON).max(min_tx)
    };
    let max_ty = if view.h <= 0.0 {
        min_ty
    } else {
        tile_of(view.y + view.h - TILE_EDGE_EPSILON).max(min_ty)
    };

    let columns = max_tx as i64 - min_tx as i64 + 1;
    let rows = max_ty as i64 - min_ty as i64 + 1;
    if columns <= 0 || rows <= 0 || columns * rows > MAX_VISIBLE_TILES {
        return Vec::new();
    }

    let mut coords = Vec::with_capacity((columns * rows) as usize);
    for tile_x in min_tx..=max_tx {
        for tile_y in min_ty..=max_ty {
            coords.push((tile_x, tile_y));
        }
    }
    coords
}

// ---------------------------------------------------------------------------
// Scale bucketing
// ---------------------------------------------------------------------------

/// Snaps an effective zoom to the nearest [`SCALE_BUCKETS`] step. The distance
/// is measured in log space so a step up and the equivalent step down are
/// equally far from the bucket between them. Non-finite or non-positive zooms
/// fall back to 1.0, which keeps a broken camera from poisoning the cache keys.
pub fn tile_scale_bucket(effective_scale: f64) -> f64 {
    if !effective_scale.is_finite() || effective_scale <= 0.0 {
        return 1.0;
    }
    let clamped = effective_scale.clamp(MIN_SCALE_BUCKET, MAX_SCALE_BUCKET);
    let target = clamped.ln();
    let mut best = SCALE_BUCKETS[0];
    let mut best_distance = f64::INFINITY;
    for bucket in SCALE_BUCKETS {
        let distance = (bucket.ln() - target).abs();
        if distance < best_distance {
            best = bucket;
            best_distance = distance;
        }
    }
    best
}

/// Integer form of [`tile_scale_bucket`], used as the [`TileKey`] scale. The
/// bit pattern of the bucket value is exact for these constants, so equal
/// buckets always produce equal keys.
pub fn scale_bits(scale: f64) -> u64 {
    tile_scale_bucket(scale).to_bits()
}

/// Index of the bucket [`tile_scale_bucket`] picks, for cheap ordering and
/// diagnostics.
pub fn scale_bucket_index(scale: f64) -> u16 {
    let bucket = tile_scale_bucket(scale);
    SCALE_BUCKETS
        .iter()
        .position(|candidate| *candidate == bucket)
        .unwrap_or(0) as u16
}

// ---------------------------------------------------------------------------
// Conversion to GPU textures
// ---------------------------------------------------------------------------

/// Uploads an ARGB32 `ImageSurface` as a GPU texture, transferring ownership of
/// the surface so its pixels are the ones uploaded.
///
/// The texture is declared `B8g8r8a8Premultiplied`, which is byte-for-byte the
/// little-endian layout of `cairo::Format::ARgb32`, so no channel swizzle
/// happens. `glib::Bytes` has to outlive the surface, hence the one copy of the
/// pixel buffer into an owned `Vec`; the alternative (a caller-owned buffer) is
/// not available through `cairo-rs`.
pub fn surface_to_texture(surface: ImageSurface) -> Option<gdk::MemoryTexture> {
    let width = surface.width();
    let height = surface.height();
    let stride = surface.stride() as usize;
    if width <= 0 || height <= 0 || stride < width as usize * 4 {
        return None;
    }
    let data = surface.take_data().ok()?;
    let bytes = glib::Bytes::from_owned(data.as_ref().to_vec());
    Some(gdk::MemoryTexture::new(
        width,
        height,
        gdk::MemoryFormat::B8g8r8a8Premultiplied,
        &bytes,
        stride,
    ))
}

/// Same upload for a surface the caller still owns (a PDF page bitmap, for
/// example), adding one copy of the pixels.
pub fn copy_surface_to_texture(surface: &ImageSurface) -> Option<gdk::MemoryTexture> {
    let width = surface.width();
    let height = surface.height();
    let stride = surface.stride() as usize;
    if width <= 0 || height <= 0 || stride < width as usize * 4 {
        return None;
    }
    let mut pixels = Vec::new();
    surface
        .with_data(|data| pixels.extend_from_slice(data))
        .ok()?;
    if pixels.len() < stride * height as usize {
        return None;
    }
    let bytes = glib::Bytes::from_owned(pixels);
    Some(gdk::MemoryTexture::new(
        width,
        height,
        gdk::MemoryFormat::B8g8r8a8Premultiplied,
        &bytes,
        stride,
    ))
}

// ---------------------------------------------------------------------------
// LRU cache
// ---------------------------------------------------------------------------

struct CachedTile {
    texture: gdk::MemoryTexture,
    scale: f64,
    access_tick: u64,
}

/// LRU cache of uploaded tiles, keyed by [`TileKey`].
///
/// Handles to a texture are cheap: `gdk::MemoryTexture` is a refcounted GObject,
/// so [`TileCache::get`] clones a pointer, not the pixels, and the caller may
/// keep drawing after the cache evicted the entry.
pub struct TileCache {
    max_tiles: usize,
    tick: u64,
    tiles: HashMap<TileKey, CachedTile>,
}

impl Default for TileCache {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_TILES)
    }
}

impl TileCache {
    /// Creates an empty cache holding at most `max_tiles` textures. A zero
    /// capacity is treated as one tile so the cache can always answer.
    pub fn new(max_tiles: usize) -> Self {
        Self {
            max_tiles: max_tiles.max(1),
            tick: 0,
            tiles: HashMap::new(),
        }
    }

    /// Configured capacity.
    pub fn max_tiles(&self) -> usize {
        self.max_tiles
    }

    /// Changes the capacity, evicting immediately when it shrinks.
    pub fn set_max_tiles(&mut self, max_tiles: usize) {
        self.max_tiles = max_tiles.max(1);
        self.evict_to_fit();
    }

    /// Number of cached tiles.
    pub fn len(&self) -> usize {
        self.tiles.len()
    }

    /// Whether no tile is cached.
    pub fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }

    /// Every cached key, for diagnostics and tests.
    pub fn keys(&self) -> Vec<TileKey> {
        self.tiles.keys().copied().collect()
    }

    /// Looks a tile up, marking it as the most recently used one.
    pub fn get(&mut self, key: TileKey) -> Option<gdk::MemoryTexture> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.tiles.get_mut(&key)?;
        entry.access_tick = tick;
        Some(entry.texture.clone())
    }

    /// Whether the tile is cached, without touching the LRU counter.
    pub fn contains(&self, key: TileKey) -> bool {
        self.tiles.contains_key(&key)
    }

    /// The closest cached bucket for one tile coordinate, as `(scale, texture)`.
    ///
    /// This is what makes a zoom step instant: while the tiles for the new
    /// bucket are being rasterised, the canvas draws the nearest existing
    /// bucket stretched, then swaps in the sharp ones as they arrive.
    pub fn find_fallback(
        &mut self,
        page_index: usize,
        tile_x: i32,
        tile_y: i32,
        target_scale: f64,
    ) -> Option<(f64, gdk::MemoryTexture)> {
        let target = tile_scale_bucket(target_scale).ln();
        let mut best: Option<(f64, f64, TileKey)> = None;
        for (key, entry) in &self.tiles {
            if key.page_index != page_index || key.tile_x != tile_x || key.tile_y != tile_y {
                continue;
            }
            let distance = (entry.scale.ln() - target).abs();
            // Ties prefer the sharper bucket, which blurs less when scaled down.
            let better = match best {
                None => true,
                Some((best_distance, best_scale, _)) => {
                    distance < best_distance - 1e-9
                        || ((distance - best_distance).abs() <= 1e-9 && entry.scale > best_scale)
                }
            };
            if better {
                best = Some((distance, entry.scale, *key));
            }
        }
        let (_, _, key) = best?;
        let scale = self.tiles.get(&key)?.scale;
        let texture = self.get(key)?;
        Some((scale, texture))
    }

    /// Stores a tile, replacing an older one for the same key and evicting the
    /// least recently used tiles when the cache is over capacity.
    pub fn insert(&mut self, key: TileKey, scale: f64, texture: gdk::MemoryTexture) {
        self.tick += 1;
        let tick = self.tick;
        self.tiles.insert(
            key,
            CachedTile {
                texture,
                scale: tile_scale_bucket(scale),
                access_tick: tick,
            },
        );
        self.evict_to_fit();
    }

    /// Drops every tile of `page_index` whose world rectangle overlaps `rect`,
    /// across all scale buckets. Tiles that merely touch an edge are kept, so a
    /// damage rectangle exactly on a tile border does not drop the neighbour.
    pub fn invalidate_rect(&mut self, page_index: usize, rect: Rect) {
        if !(rect.x.is_finite() && rect.y.is_finite() && rect.w.is_finite() && rect.h.is_finite()) {
            return;
        }
        self.tiles.retain(|key, _| {
            if key.page_index != page_index {
                return true;
            }
            let tile = tile_world_rect(key.tile_x, key.tile_y);
            !tile.intersects(rect.x, rect.y, rect.w, rect.h)
        });
    }

    /// Drops every tile of one page.
    pub fn invalidate_page(&mut self, page_index: usize) {
        self.tiles.retain(|key, _| key.page_index != page_index);
    }

    /// Drops every tile of every page.
    pub fn clear(&mut self) {
        self.tiles.clear();
    }

    /// Evicts least recently used tiles until the cache fits its capacity.
    fn evict_to_fit(&mut self) {
        while self.tiles.len() > self.max_tiles {
            let Some(oldest) = self
                .tiles
                .iter()
                .min_by_key(|(_, entry)| entry.access_tick)
                .map(|(key, _)| *key)
            else {
                return;
            };
            self.tiles.remove(&oldest);
        }
    }
}

// ---------------------------------------------------------------------------
// Tile rasterisation
// ---------------------------------------------------------------------------

/// Everything one tile rasterisation needs besides the path cache and the
/// painter.
pub struct TileRequest<'a> {
    pub page_index: usize,
    pub tile_x: i32,
    pub tile_y: i32,
    /// Bucket the tile is rasterised at ([`tile_scale_bucket`] of the zoom).
    pub scale_bucket: f64,
    /// Strokes of `page_index`, in z-order.
    pub strokes: &'a [Stroke],
    /// Spatial index of the same page, queried for the tile's candidates.
    pub spatial: &'a SpatialIndex,
    /// Stroke ID → position in `strokes`, used to restore the z-order the
    /// spatial hash does not guarantee.
    pub stroke_indices: &'a HashMap<u64, usize>,
    /// Optional world rectangle the tile is additionally clipped to, for a
    /// partial refresh of an otherwise unchanged tile.
    pub clip_rect: Option<Rect>,
    /// Margin added around the tile rectangle when querying the index; the
    /// default [`TILE_OVERDRAW_PAD`] covers the widest half-width of an
    /// ordinary stroke.
    pub overdraw_pad: f64,
    /// Ink is inverted for the dark canvas.
    pub dark_canvas: bool,
}

impl<'a> TileRequest<'a> {
    /// Request for one tile of `page_index` at `scale`.
    pub fn new(
        page_index: usize,
        tile_x: i32,
        tile_y: i32,
        scale_bucket: f64,
        strokes: &'a [Stroke],
        spatial: &'a SpatialIndex,
        stroke_indices: &'a HashMap<u64, usize>,
    ) -> Self {
        Self {
            page_index,
            tile_x,
            tile_y,
            scale_bucket,
            strokes,
            spatial,
            stroke_indices,
            clip_rect: None,
            overdraw_pad: TILE_OVERDRAW_PAD,
            dark_canvas: false,
        }
    }

    /// Clips the tile to `rect`, e.g. the damaged area of a partial refresh.
    pub fn with_clip(mut self, rect: Rect) -> Self {
        self.clip_rect = Some(rect);
        self
    }

    /// Overrides the query margin, for a caller that knows the widest stroke
    /// half-width on the page.
    pub fn with_overdraw(mut self, overdraw_pad: f64) -> Self {
        self.overdraw_pad = overdraw_pad.max(0.0);
        self
    }

    /// Renders the ink inverted, for the dark canvas.
    pub fn with_dark_canvas(mut self, dark_canvas: bool) -> Self {
        self.dark_canvas = dark_canvas;
        self
    }

    /// Cache key of this tile.
    pub fn key(&self) -> TileKey {
        TileKey::new(self.page_index, self.tile_x, self.tile_y, self.scale_bucket)
    }

    /// World rectangle of the tile.
    pub fn tile_rect(&self) -> Rect {
        tile_world_rect(self.tile_x, self.tile_y)
    }

    /// World rectangle queried from the spatial index.
    pub fn query_rect(&self) -> Rect {
        let tile = self.tile_rect();
        let pad = self.overdraw_pad;
        Rect {
            x: tile.x - pad,
            y: tile.y - pad,
            w: tile.w + pad * 2.0,
            h: tile.h + pad * 2.0,
        }
    }

    /// Pixel size of the tile bitmap at its bucket.
    fn pixel_size(&self) -> (i32, i32) {
        let scale = tile_scale_bucket(self.scale_bucket);
        let width = (TILE_WORLD * scale).round().max(1.0);
        let height = width;
        (width as i32, height as i32)
    }
}

/// ID → z-order index for one page. Duplicate IDs keep their first position so
/// a stale duplicate can never reorder the page.
pub fn stroke_index_map(strokes: &[Stroke]) -> HashMap<u64, usize> {
    let mut indices = HashMap::with_capacity(strokes.len());
    for (index, stroke) in strokes.iter().enumerate() {
        indices.entry(stroke.id).or_insert(index);
    }
    indices
}

/// Rasterises one tile with the default painter (see [`default_paint_stroke`]).
pub fn rasterize_stroke_tile(
    request: &TileRequest<'_>,
    path_cache: &mut HashMap<u64, cairo::Path>,
) -> Option<gdk::MemoryTexture> {
    let dark_canvas = request.dark_canvas;
    rasterize_tile_with_painter(request, path_cache, |ctx, stroke, meta, path| {
        default_paint_stroke(ctx, stroke, meta, path, dark_canvas)
    })
}

/// Rasterises one transparent tile of `request`'s world rectangle at its scale
/// bucket, painting only the strokes the spatial index reports for the tile.
///
/// `painter` decides how one stroke looks, which keeps this module independent
/// of the canvas state: the canvas passes its own `paint_stroke` (or the
/// default below), tests pass a spy.
pub fn rasterize_tile_with_painter(
    request: &TileRequest<'_>,
    path_cache: &mut HashMap<u64, cairo::Path>,
    mut painter: impl FnMut(&Context, &Stroke, Option<&StrokeMeta>, &cairo::Path),
) -> Option<gdk::MemoryTexture> {
    if request.strokes.is_empty() {
        return None;
    }
    // The grid returns hash order; the page's own order is the z-order.
    let mut seen = std::collections::HashSet::new();
    let mut candidates = Vec::new();
    request.spatial.query_page_rect(
        request.page_index,
        request.query_rect(),
        &mut seen,
        &mut candidates,
    );
    let mut ordered: Vec<(usize, u64)> = candidates
        .iter()
        .filter_map(|id| request.stroke_indices.get(id).map(|index| (*index, *id)))
        .collect();
    if ordered.is_empty() {
        // Nothing can reach this tile, so there is no texture to upload.
        return None;
    }
    ordered.sort_unstable();

    let scale = tile_scale_bucket(request.scale_bucket);
    let tile = request.tile_rect();
    let (pixel_width, pixel_height) = request.pixel_size();
    let surface = ImageSurface::create(Format::ARgb32, pixel_width, pixel_height).ok()?;
    {
        let ctx = Context::new(&surface).ok()?;
        ctx.set_antialias(cairo::Antialias::Best);
        ctx.scale(scale, scale);
        ctx.translate(-tile.x, -tile.y);
        if let Some(clip) = request.clip_rect {
            let left = clip.x.max(tile.x);
            let top = clip.y.max(tile.y);
            let right = (clip.x + clip.w).min(tile.x + tile.w);
            let bottom = (clip.y + clip.h).min(tile.y + tile.h);
            if right <= left || bottom <= top {
                return None;
            }
            ctx.rectangle(left, top, right - left, bottom - top);
            ctx.clip();
        }

        for (index, id) in ordered {
            let Some(stroke) = request.strokes.get(index) else {
                continue;
            };
            if stroke.points.is_empty() {
                continue;
            }
            let path = match path_cache.entry(id) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    ctx.new_path();
                    crate::canvas::build_stroke_path(&ctx, stroke);
                    let path = ctx.copy_path().ok()?;
                    entry.insert(path)
                }
            };
            painter(&ctx, stroke, request.spatial.get_meta(id), path);
        }
    }
    surface_to_texture(surface)
}

/// The default ink painter for one stroke: the same style `src/canvas.rs` uses
/// for a committed stroke, driven by `build_stroke_path` and the cached
/// [`StrokeMeta`], so a repaint never rescans the point list.
pub fn default_paint_stroke(
    ctx: &Context,
    stroke: &Stroke,
    meta: Option<&StrokeMeta>,
    path: &cairo::Path,
    dark_canvas: bool,
) {
    let rgb = match meta {
        Some(meta) => meta.rgb,
        None => hex_to_cairo(&stroke.color),
    };
    let has_pressure = match meta {
        Some(meta) => meta.has_pressure,
        None => stroke_has_pressure(stroke),
    };
    let (r, g, b) = if dark_canvas {
        ink_on_dark_canvas(rgb.0, rgb.1, rgb.2)
    } else {
        rgb
    };
    let alpha = if stroke.tool == StrokeTool::Highlighter {
        HIGHLIGHTER_ALPHA
    } else {
        1.0
    };
    ctx.set_source_rgba(r, g, b, alpha);
    ctx.set_line_width(stroke.width.max(MIN_STROKE_WIDTH));
    ctx.set_line_cap(cairo::LineCap::Round);
    ctx.set_line_join(cairo::LineJoin::Round);
    ctx.new_path();
    ctx.append_path(path);
    if has_pressure {
        // The path already is the filled pressure outline.
        let _ = ctx.fill();
        return;
    }
    if stroke.shape.is_some() && stroke.filled {
        ctx.set_source_rgba(r, g, b, SHAPE_WASH_ALPHA * alpha);
        let _ = ctx.fill_preserve();
        // The wash kept the path, so the outline draws over it.
        let _ = ctx.stroke_preserve();
        ctx.new_path();
        return;
    }
    let _ = ctx.stroke();
}

/// Mirror of `ink_on_dark_canvas` in `src/canvas.rs`: light ink stays, dark ink
/// is inverted so it stays visible on the dark canvas.
fn ink_on_dark_canvas(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if luma > 0.35 {
        (r, g, b)
    } else {
        (1.0 - r, 1.0 - g, 1.0 - b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Point;
    use gtk::prelude::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect { x, y, w, h }
    }

    fn solid_texture(width: i32, height: i32) -> gdk::MemoryTexture {
        let mut surface = ImageSurface::create(Format::ARgb32, width, height).unwrap();
        {
            let ctx = Context::new(&surface).unwrap();
            ctx.set_source_rgba(0.0, 0.0, 0.0, 0.0);
            ctx.paint().unwrap();
        }
        let data = surface.data().unwrap().as_ref().to_vec();
        let stride = surface.stride() as usize;
        let bytes = glib::Bytes::from_owned(data);
        gdk::MemoryTexture::new(
            width,
            height,
            gdk::MemoryFormat::B8g8r8a8Premultiplied,
            &bytes,
            stride,
        )
    }

    fn point(x: f64, y: f64, p: f64) -> Point {
        Point { x, y, p }
    }

    fn pen(id: u64, points: Vec<Point>, height: f64, color: &str) -> Stroke {
        Stroke {
            id,
            tool: StrokeTool::Pen,
            color: color.to_string(),
            width: height,
            points,
            shape: None,
            filled: false,
        }
    }

    // ---- visible_tile_coords ----------------------------------------------

    #[test]
    fn visible_tiles_cover_positive_and_negative_world_coordinates() {
        // A 512×512 view starting at the origin is exactly tile (0, 0).
        assert_eq!(
            visible_tile_coords(rect(0.0, 0.0, 512.0, 512.0), None),
            vec![(0, 0)]
        );
        // One pixel further right adds a column, so two tiles are visible.
        assert_eq!(
            visible_tile_coords(rect(0.0, 0.0, 512.5, 512.0), None),
            vec![(0, 0), (1, 0)]
        );
        // The last pixel of a tile still belongs to that tile only.
        assert_eq!(
            visible_tile_coords(rect(511.0, 511.0, 1.0, 1.0), None),
            vec![(0, 0)]
        );
        // Negative coordinates floor towards the lower tile, not towards zero.
        assert_eq!(
            visible_tile_coords(rect(-512.0, -512.0, 512.0, 512.0), None),
            vec![(-1, -1)]
        );
        // A view straddling the origin covers the four tiles around it.
        assert_eq!(
            visible_tile_coords(rect(-0.5, -0.5, 1.0, 1.0), None),
            vec![(-1, -1), (-1, 0), (0, -1), (0, 0)]
        );
        // A view inside one negative tile stays in it.
        assert_eq!(
            visible_tile_coords(rect(-500.0, -500.0, 100.0, 100.0), None),
            vec![(-1, -1)]
        );
    }

    #[test]
    fn visible_tiles_are_clamped_to_the_page_bounds() {
        let page = rect(0.0, 0.0, 880.0, 1244.0);
        // A view far outside the page shows no tile at all.
        assert!(visible_tile_coords(rect(5000.0, 5000.0, 400.0, 400.0), Some(page)).is_empty());
        // The page is 880 wide, so its columns are 0 and 1 only.
        let tiles = visible_tile_coords(rect(-400.0, -400.0, 5000.0, 5000.0), Some(page));
        assert!(tiles.iter().all(|(x, _)| *x == 0 || *x == 1));
        assert!(tiles.iter().all(|(_, y)| (0..=2).contains(y)));
        // A page that does not overlap the view leaves nothing to draw.
        assert!(visible_tile_coords(rect(0.0, 0.0, 100.0, 100.0), Some(page)).len() == 1);
    }

    #[test]
    fn an_invalid_view_asks_for_no_tiles() {
        assert!(visible_tile_coords(rect(f64::NAN, 0.0, 10.0, 10.0), None).is_empty());
        assert!(visible_tile_coords(rect(0.0, 0.0, f64::INFINITY, 10.0), None).is_empty());
        // A degenerate rectangle still names the tile it sits in.
        assert_eq!(
            visible_tile_coords(rect(10.0, 10.0, 0.0, 0.0), None),
            vec![(0, 0)]
        );
    }

    // ---- scale buckets -----------------------------------------------------

    #[test]
    fn scales_snap_to_the_clean_bucket_ladder() {
        for bucket in SCALE_BUCKETS {
            assert_eq!(tile_scale_bucket(bucket), bucket);
            assert_eq!(scale_bits(bucket), bucket.to_bits());
        }
        // Between two buckets the nearer one wins, in log space.
        assert_eq!(tile_scale_bucket(1.05), 1.0);
        assert_eq!(tile_scale_bucket(1.44), 1.4);
        assert_eq!(tile_scale_bucket(2.9), 2.8);
        // Off the ladder the ends clamp instead of extrapolating.
        assert_eq!(tile_scale_bucket(0.05), MIN_SCALE_BUCKET);
        assert_eq!(tile_scale_bucket(64.0), MAX_SCALE_BUCKET);
        // A broken camera cannot poison a key.
        assert_eq!(tile_scale_bucket(f64::NAN), 1.0);
        assert_eq!(tile_scale_bucket(0.0), 1.0);
        assert_eq!(tile_scale_bucket(-2.0), 1.0);
        // The index matches the ladder position.
        assert_eq!(scale_bucket_index(1.0), 2);
        assert_eq!(scale_bucket_index(1.4), 3);
        assert_eq!(scale_bucket_index(9.0), 6);
    }

    #[test]
    fn tile_rectangles_tile_the_world() {
        let a = tile_world_rect(0, 0);
        assert_eq!((a.x, a.y, a.w, a.h), (0.0, 0.0, TILE_WORLD, TILE_WORLD));
        let b = tile_world_rect(-2, 3);
        assert_eq!(b.x, -2.0 * TILE_WORLD);
        assert_eq!(b.y, 3.0 * TILE_WORLD);
        assert_eq!(b.w, TILE_WORLD);
        // Neighbours touch without overlapping.
        let right = tile_world_rect(1, 0);
        assert_eq!(a.x + a.w, right.x);
        let key = TileKey::new(1, 2, -3, 1.41);
        assert_eq!(key.scale(), 1.4);
        assert_eq!(key, TileKey::new(1, 2, -3, 1.4));
    }

    // ---- cache -------------------------------------------------------------

    #[test]
    fn get_touches_the_lru_counter_and_contains_does_not() {
        let mut cache = TileCache::new(8);
        assert!(cache.is_empty());
        let key = TileKey::new(0, 0, 0, 1.0);
        assert!(cache.get(key).is_none());
        cache.insert(key, 1.0, solid_texture(4, 4));
        assert_eq!(cache.len(), 1);
        assert!(!cache.is_empty());
        assert!(cache.contains(key));
        let texture = cache.get(key).expect("cached tile");
        assert_eq!(texture.width(), 4);
        assert_eq!(texture.height(), 4);
    }

    #[test]
    fn the_lru_cap_evicts_the_least_recently_used_tile() {
        let mut cache = TileCache::new(3);
        let keys: Vec<TileKey> = (0..4).map(|i| TileKey::new(0, i, 0, 1.0)).collect();
        for key in &keys[..3] {
            cache.insert(*key, 1.0, solid_texture(2, 2));
        }
        assert_eq!(cache.len(), 3);
        // Touching the oldest tile makes the second one the eviction victim.
        assert!(cache.get(keys[0]).is_some());
        cache.insert(keys[3], 1.0, solid_texture(2, 2));
        assert_eq!(cache.len(), 3);
        assert!(cache.contains(keys[0]), "the touched tile stays");
        assert!(!cache.contains(keys[1]), "the untouched tile is evicted");
        assert!(cache.contains(keys[2]));
        assert!(cache.contains(keys[3]));
        // Re-inserting an existing key replaces it without growing the cache.
        cache.insert(keys[3], 1.0, solid_texture(6, 6));
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(keys[3]).unwrap().width(), 6);
        // Shrinking the capacity evicts immediately.
        cache.set_max_tiles(1);
        assert_eq!(cache.len(), 1);
        assert!(cache.contains(keys[3]));
        assert_eq!(cache.max_tiles(), 1);
    }

    #[test]
    fn invalidate_rect_drops_only_the_tiles_it_overlaps() {
        let mut cache = TileCache::new(DEFAULT_MAX_TILES);
        for tile_x in 0..4 {
            for tile_y in 0..3 {
                for scale in [1.0, 2.0] {
                    cache.insert(
                        TileKey::new(0, tile_x, tile_y, scale),
                        scale,
                        solid_texture(2, 2),
                    );
                }
            }
            // Another page must never be touched by page 0 damage.
            cache.insert(TileKey::new(1, tile_x, 0, 1.0), 1.0, solid_texture(2, 2));
        }
        assert_eq!(cache.len(), 4 * 3 * 2 + 4);

        // Damage inside tile (1, 1) only, across every bucket.
        cache.invalidate_rect(0, rect(TILE_WORLD + 40.0, TILE_WORLD + 40.0, 30.0, 30.0));
        assert_eq!(cache.len(), 4 * 3 * 2 + 4 - 2);
        assert!(!cache.contains(TileKey::new(0, 1, 1, 1.0)));
        assert!(!cache.contains(TileKey::new(0, 1, 1, 2.0)));
        // Neighbours on both sides of the damaged tile survive.
        for (tile_x, tile_y) in [(0, 1), (2, 1), (1, 0), (1, 2), (0, 0)] {
            assert!(cache.contains(TileKey::new(0, tile_x, tile_y, 1.0)));
            assert!(cache.contains(TileKey::new(0, tile_x, tile_y, 2.0)));
        }
        // The other page kept its tile.
        assert!(cache.contains(TileKey::new(1, 1, 0, 1.0)));

        // Damage straddling the border of four tiles drops exactly those four.
        cache.clear();
        for tile_x in 0..3 {
            for tile_y in 0..3 {
                cache.insert(
                    TileKey::new(0, tile_x, tile_y, 1.0),
                    1.0,
                    solid_texture(2, 2),
                );
            }
        }
        assert_eq!(cache.len(), 9);
        cache.invalidate_rect(0, rect(TILE_WORLD - 10.0, TILE_WORLD - 10.0, 20.0, 20.0));
        assert_eq!(cache.len(), 5);
        for (tile_x, tile_y) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            assert!(
                !cache.contains(TileKey::new(0, tile_x, tile_y, 1.0)),
                "tile ({tile_x}, {tile_y}) overlaps the damage"
            );
        }
        for (tile_x, tile_y) in [(2, 2), (2, 0), (0, 2), (2, 1), (1, 2)] {
            assert!(cache.contains(TileKey::new(0, tile_x, tile_y, 1.0)));
        }

        // A damage rectangle starting exactly on the tile border drops only the
        // tile to its right, because the left tile merely touches it.
        cache.clear();
        cache.insert(TileKey::new(0, 0, 0, 1.0), 1.0, solid_texture(2, 2));
        cache.insert(TileKey::new(0, 1, 0, 1.0), 1.0, solid_texture(2, 2));
        cache.invalidate_rect(0, rect(TILE_WORLD, 0.0, 10.0, 10.0));
        assert_eq!(cache.len(), 1);
        assert!(cache.contains(TileKey::new(0, 0, 0, 1.0)));
        cache.insert(TileKey::new(0, 1, 0, 1.0), 1.0, solid_texture(2, 2));
        // Damage entirely inside the left tile leaves its neighbour alone.
        cache.invalidate_rect(0, rect(TILE_WORLD - 10.0, 0.0, 2.0, 10.0));
        assert_eq!(cache.len(), 1);
        assert!(cache.contains(TileKey::new(0, 1, 0, 1.0)));
        cache.insert(TileKey::new(0, 0, 0, 1.0), 1.0, solid_texture(2, 2));
        // A NaN rectangle is ignored rather than clearing the cache.
        cache.invalidate_rect(0, rect(f64::NAN, 0.0, 10.0, 10.0));
        assert_eq!(cache.len(), 2);

        // Page-wide and whole-cache invalidation.
        cache.invalidate_page(0);
        assert!(cache.is_empty());
        cache.insert(TileKey::new(0, 0, 0, 1.0), 1.0, solid_texture(2, 2));
        cache.insert(TileKey::new(3, 0, 0, 1.0), 1.0, solid_texture(2, 2));
        cache.invalidate_page(0);
        assert_eq!(cache.len(), 1);
        assert!(cache.contains(TileKey::new(3, 0, 0, 1.0)));
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn find_fallback_picks_the_closest_cached_scale_bucket() {
        let mut cache = TileCache::new(DEFAULT_MAX_TILES);
        assert!(cache.find_fallback(0, 0, 0, 1.0).is_none());
        cache.insert(TileKey::new(0, 0, 0, 1.0), 1.0, solid_texture(2, 2));
        cache.insert(TileKey::new(0, 0, 0, 4.0), 4.0, solid_texture(8, 8));

        let (scale, texture) = cache
            .find_fallback(0, 0, 0, 2.0)
            .expect("a fallback bucket");
        // 2.0 sits exactly between 1.0 and 4.0 in log space, so the tie goes to
        // the sharper bucket, which blurs less when it is scaled down.
        assert_eq!(scale, 4.0);
        assert_eq!(texture.width(), 8);

        let (scale, _) = cache
            .find_fallback(0, 0, 0, 3.5)
            .expect("a fallback bucket");
        assert_eq!(scale, 4.0);

        // Only the same tile coordinate and page may answer.
        assert!(cache.find_fallback(0, 1, 0, 1.0).is_none());
        assert!(cache.find_fallback(1, 0, 0, 1.0).is_none());

        // With the exact bucket cached it is preferred over the neighbours.
        cache.insert(TileKey::new(0, 0, 0, 2.0), 2.0, solid_texture(3, 3));
        let (scale, texture) = cache.find_fallback(0, 0, 0, 2.0).expect("exact bucket");
        assert_eq!(scale, 2.0);
        assert_eq!(texture.width(), 3);
        // An off-ladder target is bucketed first, so 1.35 asks for 1.4 … which
        // is not cached yet and falls back to the nearest of 1, 2 and 4.
        let (scale, _) = cache.find_fallback(0, 0, 0, 1.35).expect("fallback");
        assert_eq!(scale, 1.0);
        // Using a fallback counts as a use, so the tile stays resident.
        assert!(cache.contains(TileKey::new(0, 0, 0, 1.0)));
        let mut tiny = TileCache::new(2);
        tiny.insert(TileKey::new(0, 0, 0, 1.0), 1.0, solid_texture(2, 2));
        tiny.insert(TileKey::new(0, 0, 0, 4.0), 4.0, solid_texture(8, 8));
        assert!(tiny.find_fallback(0, 0, 0, 2.0).is_some());
        tiny.insert(TileKey::new(0, 1, 0, 1.0), 1.0, solid_texture(2, 2));
        assert!(
            tiny.contains(TileKey::new(0, 0, 0, 4.0)),
            "the fallback touch kept this tile"
        );
        assert!(!tiny.contains(TileKey::new(0, 0, 0, 1.0)));
    }

    // ---- texture upload ----------------------------------------------------

    #[test]
    fn surface_to_texture_keeps_premultiplied_bgra_pixels() {
        let mut surface = ImageSurface::create(Format::ARgb32, 4, 2).unwrap();
        {
            let ctx = Context::new(&surface).unwrap();
            // Half-transparent orange, so the premultiplication is observable.
            ctx.set_source_rgba(1.0, 0.5, 0.25, 0.5);
            ctx.paint().unwrap();
        }
        let expected = surface.data().unwrap().as_ref().to_vec();
        let stride = surface.stride() as usize;
        assert_eq!(stride, 16);

        let texture = surface_to_texture(surface).expect("texture");
        assert_eq!(texture.width(), 4);
        assert_eq!(texture.height(), 2);

        let mut downloaded = vec![0u8; stride * 2];
        texture.download(&mut downloaded, stride);
        assert_eq!(
            downloaded, expected,
            "the upload must not swizzle or un-premultiply"
        );

        // Byte order is BGRA: blue is the premultiplied 0.25 · 0.5 and red the
        // premultiplied 1.0 · 0.5, both within one step of the 8-bit rounding.
        let (b, g, r, a) = (downloaded[0], downloaded[1], downloaded[2], downloaded[3]);
        assert!((a as i32 - 128).abs() <= 1, "alpha {a}");
        assert!((b as i32 - 32).abs() <= 1, "blue {b}");
        assert!((g as i32 - 64).abs() <= 1, "green {g}");
        assert!((r as i32 - 128).abs() <= 1, "red {r}");
        assert!(
            b <= a && g <= a && r <= a,
            "premultiplied channels fit alpha"
        );

        // A transparent surface uploads as transparent black.
        let clear = ImageSurface::create(Format::ARgb32, 2, 2).unwrap();
        let texture = copy_surface_to_texture(&clear).expect("texture");
        let mut pixels = vec![0u8; 8 * 2];
        texture.download(&mut pixels, 8);
        assert_eq!(pixels, vec![0u8; 8 * 2]);
        // The copy path must match the owned path pixel for pixel.
        let mut again = ImageSurface::create(Format::ARgb32, 3, 1).unwrap();
        {
            let ctx = Context::new(&again).unwrap();
            ctx.set_source_rgba(0.0, 0.75, 0.25, 1.0);
            ctx.paint().unwrap();
        }
        let expected = again.data().unwrap().as_ref().to_vec();
        let texture = copy_surface_to_texture(&again).expect("texture");
        let mut downloaded = vec![0u8; 12];
        texture.download(&mut downloaded, 12);
        assert_eq!(downloaded, expected);
        // A degenerate surface has no texture.
        let empty = ImageSurface::create(Format::ARgb32, 0, 0).unwrap();
        assert!(copy_surface_to_texture(&empty).is_none());
    }

    // ---- rasterisation -----------------------------------------------------

    fn sample_page() -> Vec<Stroke> {
        let mut strokes = Vec::new();
        for i in 0..48u64 {
            // Twelve columns of strokes span tiles (0, 0) and (1, 0) with a
            // few strokes crossing the shared border at x = TILE_WORLD.
            let x = 30.0 + (i % 12) as f64 * 62.0;
            let y = 30.0 + (i / 12) as f64 * 110.0;
            let mut stroke = pen(
                i + 1,
                vec![
                    point(x, y, 0.35),
                    point(x + 40.0, y + 25.0, 0.85),
                    point(x + 85.0, y + 5.0, 0.5),
                ],
                6.0,
                if i % 3 == 0 { "#c0392b" } else { "#23262b" },
            );
            if i % 5 == 0 {
                stroke.tool = StrokeTool::Highlighter;
                stroke.width = 18.0;
            }
            strokes.push(stroke);
        }
        strokes
    }

    /// The same tile rendered the naive way: every stroke of the page, one
    /// Cairo pass, no spatial query and no path cache.
    fn render_tile_directly(strokes: &[Stroke], tile: Rect, scale: f64) -> ImageSurface {
        let size = (TILE_WORLD * scale).round() as i32;
        let surface = ImageSurface::create(Format::ARgb32, size, size).unwrap();
        {
            let ctx = Context::new(&surface).unwrap();
            ctx.set_antialias(cairo::Antialias::Best);
            ctx.scale(scale, scale);
            ctx.translate(-tile.x, -tile.y);
            for stroke in strokes {
                ctx.new_path();
                crate::canvas::build_stroke_path(&ctx, stroke);
                let path = ctx.copy_path().unwrap();
                default_paint_stroke(&ctx, stroke, None, &path, false);
            }
        }
        surface
    }

    #[test]
    fn a_rasterised_tile_matches_a_direct_render_of_the_same_rectangle() {
        let strokes = sample_page();
        let mut spatial = SpatialIndex::new();
        spatial.ensure_pages(1);
        for stroke in &strokes {
            spatial.add_stroke(0, stroke);
        }
        let indices = stroke_index_map(&strokes);
        assert_eq!(indices.len(), strokes.len());

        // Tiles (0, 0) and (1, 0) both carry ink, so the comparison also covers
        // a stroke the two tiles share.
        for (tile_x, tile_y) in [(0, 0), (1, 0)] {
            for scale in [1.0, 1.4, 2.0] {
                let request =
                    TileRequest::new(0, tile_x, tile_y, scale, &strokes, &spatial, &indices);
                let mut path_cache = HashMap::new();
                let texture = rasterize_stroke_tile(&request, &mut path_cache)
                    .unwrap_or_else(|| panic!("tile ({tile_x}, {tile_y}) at {scale} must render"));

                let mut reference =
                    render_tile_directly(&strokes, request.tile_rect(), tile_scale_bucket(scale));
                let mut expected = reference.data().unwrap().as_ref().to_vec();
                let stride = reference.stride() as usize;
                let mut actual = vec![0u8; stride * reference.height() as usize];
                texture.download(&mut actual, stride);
                // Keep the mutable borrow of the reference surface short.
                expected.truncate(stride * reference.height() as usize);
                assert_eq!(
                    actual.len(),
                    expected.len(),
                    "tile ({tile_x}, {tile_y}) at {scale} has the wrong pixel size"
                );
                let differing = actual
                    .iter()
                    .zip(expected.iter())
                    .filter(|(a, b)| a != b)
                    .count();
                assert_eq!(
                    differing,
                    0,
                    "tile ({tile_x}, {tile_y}) at {scale} differs from a direct render \
                     in {differing} of {} bytes",
                    expected.len()
                );
                // The path cache is reused on the next frame of the same bucket.
                let second = rasterize_stroke_tile(&request, &mut path_cache).unwrap();
                let mut again = vec![0u8; stride * texture.height() as usize];
                second.download(&mut again, stride);
                assert_eq!(again, actual, "a re-render from the cache must match");
            }
        }
    }

    #[test]
    fn an_empty_or_offscreen_tile_produces_no_texture() {
        let strokes = sample_page();
        let mut spatial = SpatialIndex::new();
        spatial.ensure_pages(1);
        for stroke in &strokes {
            spatial.add_stroke(0, stroke);
        }
        let indices = stroke_index_map(&strokes);

        // No strokes at all.
        let empty: Vec<Stroke> = Vec::new();
        let request = TileRequest::new(0, 0, 0, 1.0, &empty, &spatial, &indices);
        assert!(rasterize_stroke_tile(&request, &mut HashMap::new()).is_none());

        // A tile far away from every stroke.
        let request = TileRequest::new(0, 40, 40, 1.0, &strokes, &spatial, &indices);
        assert!(rasterize_stroke_tile(&request, &mut HashMap::new()).is_none());

        // A clip that misses the tile leaves nothing to upload.
        let request = TileRequest::new(0, 0, 0, 1.0, &strokes, &spatial, &indices).with_clip(rect(
            TILE_WORLD * 4.0,
            TILE_WORLD * 4.0,
            10.0,
            10.0,
        ));
        assert!(rasterize_stroke_tile(&request, &mut HashMap::new()).is_none());
    }

    #[test]
    fn a_tile_only_paints_the_strokes_the_index_reports() {
        let strokes = sample_page();
        let mut spatial = SpatialIndex::new();
        spatial.ensure_pages(1);
        for stroke in &strokes {
            spatial.add_stroke(0, stroke);
        }
        let indices = stroke_index_map(&strokes);
        let request = TileRequest::new(0, 0, 0, 1.0, &strokes, &spatial, &indices);
        let mut painted = Vec::new();
        let mut segments = 0usize;
        let texture =
            rasterize_tile_with_painter(&request, &mut HashMap::new(), |_, stroke, _, path| {
                painted.push(stroke.id);
                segments += path.iter().count();
            })
            .expect("the tile bitmap is uploaded even when the painter draws nothing");
        // The spy painter painted no ink, so the tile is fully transparent.
        let stride = TILE_WORLD as usize * 4;
        let mut pixels = vec![0u8; stride * TILE_WORLD as usize];
        texture.download(&mut pixels, stride);
        assert!(
            pixels.iter().all(|byte| *byte == 0),
            "blank tile stays clear"
        );
        assert!(segments > 0, "the built paths have geometry");
        assert!(!painted.is_empty());
        // Only strokes that can reach tile (0, 0) are painted, and once each.
        let mut unique = painted.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), painted.len(), "no stroke is painted twice");
        // The grid is cell-coarse, so a candidate may sit up to one cell away
        // from the tile; it can never be further than that.
        let query = request.query_rect();
        let cell = crate::spatial::DEFAULT_CELL_SIZE;
        for id in &painted {
            let stroke = strokes.iter().find(|stroke| stroke.id == *id).unwrap();
            let bounds = crate::spatial::compute_stroke_bounds(stroke).unwrap();
            assert!(
                bounds.intersects(
                    query.x - cell,
                    query.y - cell,
                    query.w + cell * 2.0,
                    query.h + cell * 2.0,
                ),
                "stroke {id} is further than one grid cell from the tile"
            );
        }
        // Every stroke that really reaches the tile is painted: a tile may not
        // miss ink because the index reported the wrong candidates.
        for stroke in &strokes {
            let bounds = crate::spatial::compute_stroke_bounds(stroke).unwrap();
            if bounds.intersects(query.x, query.y, query.w, query.h) {
                assert!(
                    painted.contains(&stroke.id),
                    "stroke {} reaches the tile but was skipped",
                    stroke.id
                );
            }
        }
        // Strokes on the far side of the page are not painted.
        assert!(painted.iter().all(|id| {
            let stroke = strokes.iter().find(|stroke| stroke.id == *id).unwrap();
            stroke.points[0].x < TILE_WORLD * 2.0
        }));
    }

    #[test]
    fn the_query_rect_grows_with_the_overdraw_margin() {
        let strokes = sample_page();
        let spatial = SpatialIndex::new();
        let indices = HashMap::new();
        let request = TileRequest::new(0, 1, -1, 1.0, &strokes, &spatial, &indices);
        assert_eq!(request.key(), TileKey::new(0, 1, -1, 1.0));
        assert_eq!(request.query_rect().x, TILE_WORLD - TILE_OVERDRAW_PAD);
        assert_eq!(request.query_rect().w, TILE_WORLD + TILE_OVERDRAW_PAD * 2.0);
        let wide = request.with_overdraw(0.0);
        assert_eq!(wide.query_rect().x, TILE_WORLD);
        assert_eq!(wide.query_rect().w, TILE_WORLD);
    }
}
