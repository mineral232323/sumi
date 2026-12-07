//! GSK drawing for the canvas: the infinite-canvas background, the page card
//! and its printed paper, live ink, the lasso and the selection box.
//!
//! Patch B moves the canvas off the CPU `ImageSurface` onto `WidgetImpl::snapshot`,
//! where a frame is a render-node graph the GPU replays. These helpers build
//! that graph. They intentionally mirror the Cairo drawing in `canvas.rs` — the
//! same colours, radii, spacings and stroke outlines — so swapping the widget
//! over does not change how a note looks.
//!
//! Everything here draws in the snapshot's current user space. The caller
//! pushes the camera transform (`translate(tx, ty)`, `scale(zoom, zoom)`) once,
//! so the helpers work in world units and only correct line widths and dashes
//! by `zoom`.

use std::f64::consts::PI;

use gtk::gdk;
use gtk::graphene;
use gtk::gsk;
use gtk::prelude::*;

use crate::model::{
    hex_to_cairo, PaperPattern, Point, Rect, ShapeKind, Stroke, StrokeTool, INFINITE_GRID,
};

/// How far stylus pressure may widen or narrow a pen stroke, as a fraction of
/// the chosen size. Pressure 0.5 — what a mouse or touch screen reports — keeps
/// the plain width. Mirrors `PRESSURE_RANGE` in `canvas.rs`.
const PRESSURE_RANGE: f64 = 0.45;

/// Longest miter the pressure outline allows at a sharp corner before the
/// offset has to be clipped, as in `canvas.rs`.
const MITER_LIMIT: f64 = 2.5;

/// World-space spacing a committed outline is sampled at: fine enough that a
/// curve stays smooth, coarse enough to keep the path small.
const OUTLINE_SPACING: f64 = 0.75;

/// Device-pixel spacing the in-progress stroke is outlined at, so a motion
/// event costs a fraction of a committed stroke's outline.
const LIVE_OUTLINE_SPACING: f64 = 2.5;

/// Space between the printed lines of a ruled, grid or dotted sheet.
const PAPER_LINE_SPACING: f64 = 44.0;

/// Corner radius of a page card, in world units.
const PAGE_RADIUS: f64 = 7.0;

/// Radius of one background grid dot, in device pixels.
const GRID_DOT_RADIUS: f32 = 1.05;

/// Smallest on-screen grid pitch, in device pixels: below it the dots would
/// read as a solid tint, so the pitch doubles instead.
const MIN_GRID_STEP: f64 = 13.0;

/// Dots one background frame may hold. A very large viewport on a coarse
/// display would otherwise build tens of thousands of circles per frame, so the
/// pitch doubles until the count fits.
const MAX_GRID_DOTS: f64 = 12_000.0;

/// Where the three paper gradient stops sit between the centre of the canvas
/// and the end of the gradient.
const GRADIENT_OFFSETS: [f32; 3] = [0.0, 0.65, 1.0];

/// The paper gradient and the dot colour of the infinite canvas, for the light
/// and the dark theme.
struct InfinitePalette {
    stops: [(f64, f64, f64); 3],
    dot: (f64, f64, f64, f64),
}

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

fn rgba(r: f64, g: f64, b: f64, a: f64) -> gdk::RGBA {
    gdk::RGBA::new(r as f32, g as f32, b as f32, a as f32)
}

/// Ink for the dark infinite canvas. A near-black pen would disappear into the
/// dark paper, so dark ink is drawn light there; the stored colour never
/// changes, which keeps light mode, page notes and the PDF export intact.
fn ink_on_dark_canvas(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if luma > 0.35 {
        (r, g, b)
    } else {
        (1.0 - r, 1.0 - g, 1.0 - b)
    }
}

/// A stroke colour as a `gdk::RGBA`: `#rrggbb` parsed exactly as the Cairo
/// canvas parses it, then lightened for the dark infinite canvas when
/// `dark_canvas` is set.
pub fn ink_rgba(hex: &str, alpha: f32, dark_canvas: bool) -> gdk::RGBA {
    let (r, g, b) = hex_to_cairo(hex);
    let (r, g, b) = if dark_canvas {
        ink_on_dark_canvas(r, g, b)
    } else {
        (r, g, b)
    };
    gdk::RGBA::new(r as f32, g as f32, b as f32, alpha)
}

fn bounds_of(rect: Rect) -> graphene::Rect {
    graphene::Rect::new(
        rect.x as f32,
        rect.y as f32,
        rect.w.max(0.0) as f32,
        rect.h.max(0.0) as f32,
    )
}

fn point(x: f64, y: f64) -> graphene::Point {
    graphene::Point::new(x as f32, y as f32)
}

/// A rounded-rectangle path, the GSK equivalent of `rounded_rect` in
/// `canvas.rs`.
fn rounded_rect_path(rect: Rect, radius: f32) -> gsk::Path {
    let builder = gsk::PathBuilder::new();
    builder.add_rounded_rect(&gsk::RoundedRect::from_rect(bounds_of(rect), radius));
    builder.to_path()
}

/// The flat backdrop of a note the canvas cannot draw yet (no note open), as
/// `draw_scene_culled` paints it before anything else.
pub fn append_canvas_backdrop(snapshot: &gtk::Snapshot, w: f32, h: f32, dark: bool) {
    let bounds = graphene::Rect::new(0.0, 0.0, w.max(1.0), h.max(1.0));
    let colour = if dark {
        rgba(0.075, 0.08, 0.09, 1.0)
    } else {
        rgba(0.92, 0.915, 0.895, 1.0)
    };
    snapshot.append_color(&colour, &bounds);
}

/// A rasterised page — an imported PDF page, or one of Patch B's cached
/// world-space tiles — stretched into `rect`.
///
/// `scaled` picks `append_scaled_texture`, which lets the GPU filter a texture
/// drawn at a different size than it was rasterised at; `append_texture` blits
/// one-to-one and is what a tile at its own scale uses.
pub fn append_gsk_page_texture(
    snapshot: &gtk::Snapshot,
    texture: &gdk::Texture,
    rect: Rect,
    scaled: bool,
) {
    let bounds = bounds_of(rect);
    if scaled {
        snapshot.append_scaled_texture(texture, gsk::ScalingFilter::Linear, &bounds);
    } else {
        snapshot.append_texture(texture, &bounds);
    }
}

/// The background of the infinite canvas: the paper gradient and the repeating
/// dot grid, both in screen space.
///
/// `tx`, `ty` and `zoom` are the camera, so the dots stay put on screen when the
/// camera moves: their period is `INFINITE_GRID * zoom` and their phase is the
/// camera translation wrapped into one period, exactly as the repeating Cairo
/// pattern in `draw_infinite_background` does.
pub fn append_infinite_background(
    snapshot: &gtk::Snapshot,
    w: f32,
    h: f32,
    tx: f64,
    ty: f64,
    zoom: f64,
    dark: bool,
) {
    let (w, h) = (w.max(1.0), h.max(1.0));
    let palette = infinite_palette(dark);
    let bounds = graphene::Rect::new(0.0, 0.0, w, h);
    // One radial gradient from just above the middle of the window, the same
    // centre and radius the Cairo canvas paints once per size and theme.
    let stops: Vec<gsk::ColorStop> = palette
        .stops
        .iter()
        .zip(GRADIENT_OFFSETS)
        .map(|(stop, offset)| gsk::ColorStop::new(offset, rgba(stop.0, stop.1, stop.2, 1.0)))
        .collect();
    let radius = w.max(h) * 0.85;
    snapshot.append_radial_gradient(
        &bounds,
        &point(w as f64 * 0.5, h as f64 * 0.42),
        radius,
        radius,
        0.0,
        1.0,
        &stops,
    );

    let step = grid_pitch(w, h, zoom);
    let ox = tx.rem_euclid(step);
    let oy = ty.rem_euclid(step);
    let builder = gsk::PathBuilder::new();
    let mut y = oy - step;
    while y <= h as f64 + step {
        let mut x = ox - step;
        while x <= w as f64 + step {
            builder.add_circle(&point(x, y), GRID_DOT_RADIUS);
            x += step;
        }
        y += step;
    }
    snapshot.append_fill(
        &builder.to_path(),
        gsk::FillRule::Winding,
        &rgba(palette.dot.0, palette.dot.1, palette.dot.2, palette.dot.3),
    );
}

/// On-screen pitch of the background dot grid, in device pixels: never finer
/// than is readable, and never so fine that a frame has to build more than
/// `MAX_GRID_DOTS` circles.
fn grid_pitch(w: f32, h: f32, zoom: f64) -> f64 {
    let mut step = (INFINITE_GRID * zoom).max(1e-3);
    while step < MIN_GRID_STEP {
        step *= 2.0;
    }
    loop {
        let across = (w as f64 / step).ceil().max(0.0) + 2.0;
        let down = (h as f64 / step).ceil().max(0.0) + 2.0;
        if across * down <= MAX_GRID_DOTS || step > 4096.0 {
            return step;
        }
        step *= 2.0;
    }
}

/// The page card's paper, printed pattern and shadow: what `draw_page_card`
/// paints before the ink is drawn on top.
pub fn append_page_card_chrome(
    snapshot: &gtk::Snapshot,
    rect: Rect,
    pattern: PaperPattern,
    dark: bool,
) {
    let radius = PAGE_RADIUS as f32;
    // Two soft layers stand in for the two hard silhouettes the Cairo canvas
    // fills: the wide, faint one in the same place as its (-4, +10) copy, the
    // tight one where its (+1, +6) copy sits.
    let silhouette = gsk::RoundedRect::from_rect(bounds_of(rect), radius);
    snapshot.append_outset_shadow(
        &silhouette,
        &rgba(0.0, 0.0, 0.0, if dark { 0.18 } else { 0.035 }),
        -4.0,
        10.0,
        4.0,
        18.0,
    );
    snapshot.append_outset_shadow(
        &silhouette,
        &rgba(0.0, 0.0, 0.0, if dark { 0.42 } else { 0.075 }),
        1.0,
        6.0,
        0.0,
        4.0,
    );

    // The sheet itself, then the printed pattern clipped to its rounded edge.
    let sheet = rounded_rect_path(rect, radius);
    snapshot.append_fill(&sheet, gsk::FillRule::Winding, &rgba(0.998, 0.997, 0.991, 1.0));
    if pattern == PaperPattern::Blank {
        return;
    }
    snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(bounds_of(rect), radius));
    append_paper_pattern(snapshot, rect, pattern);
    snapshot.pop();
}

/// The printed lines, squares or dots under the ink, as `draw_paper_pattern`
/// draws them: a soft grey that reads as printed paper without competing with
/// the ink.
fn append_paper_pattern(snapshot: &gtk::Snapshot, rect: Rect, pattern: PaperPattern) {
    let spacing = PAPER_LINE_SPACING;
    // Start a little below the top edge so the first line is not on the border.
    let first = spacing * 0.9;
    let builder = gsk::PathBuilder::new();
    match pattern {
        PaperPattern::Blank => return,
        PaperPattern::Ruled => {
            let mut y = rect.y + first;
            while y < rect.y + rect.h - 2.0 {
                builder.move_to((rect.x + 2.0) as f32, y as f32);
                builder.line_to((rect.x + rect.w - 2.0) as f32, y as f32);
                y += spacing;
            }
        }
        PaperPattern::Grid => {
            let mut y = rect.y + first;
            while y < rect.y + rect.h - 2.0 {
                builder.move_to((rect.x + 2.0) as f32, y as f32);
                builder.line_to((rect.x + rect.w - 2.0) as f32, y as f32);
                y += spacing;
            }
            let mut x = rect.x + spacing;
            while x < rect.x + rect.w - 2.0 {
                builder.move_to(x as f32, (rect.y + 2.0) as f32);
                builder.line_to(x as f32, (rect.y + rect.h - 2.0) as f32);
                x += spacing;
            }
        }
        PaperPattern::Dots => {
            let radius = 1.7;
            let mut y = rect.y + first;
            while y < rect.y + rect.h - 2.0 {
                let mut x = rect.x + spacing;
                while x < rect.x + rect.w - 2.0 {
                    builder.add_circle(&point(x, y), radius as f32);
                    x += spacing;
                }
                y += spacing;
            }
            snapshot.append_fill(
                &builder.to_path(),
                gsk::FillRule::Winding,
                &rgba(0.62, 0.66, 0.74, 0.55),
            );
            return;
        }
    }
    let stroke = gsk::Stroke::new(1.4);
    stroke.set_line_cap(gsk::LineCap::Butt);
    stroke.set_line_join(gsk::LineJoin::Round);
    snapshot.append_stroke(
        &builder.to_path(),
        &stroke,
        &rgba(0.62, 0.66, 0.74, 0.55),
    );
}

/// The hairline around a page card, drawn at one device pixel whatever the
/// zoom, as `draw_page_card` does at the end.
pub fn append_page_card_border(snapshot: &gtk::Snapshot, rect: Rect, zoom: f64, dark: bool) {
    let stroke_width = 1.0 / zoom.max(1e-6);
    let inset = 0.5;
    let border = rounded_rect_path(
        Rect {
            x: rect.x + inset,
            y: rect.y + inset,
            w: rect.w - inset * 2.0,
            h: rect.h - inset * 2.0,
        },
        PAGE_RADIUS as f32,
    );
    let stroke = gsk::Stroke::new(stroke_width as f32);
    stroke.set_line_cap(gsk::LineCap::Butt);
    stroke.set_line_join(gsk::LineJoin::Round);
    snapshot.append_stroke(
        &border,
        &stroke,
        &rgba(0.0, 0.0, 0.0, if dark { 0.25 } else { 0.05 }),
    );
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

/// Half-width of a pen stroke at one sample, for a nominal width `base`.
fn pressure_half_width(base: f64, p: f64) -> f64 {
    let t = ((p - 0.5) * 2.0).clamp(-1.0, 1.0);
    (base.max(0.4) * 0.5 * (1.0 + PRESSURE_RANGE * t)).max(0.2)
}

/// A stroke's colour and the alpha its tool paints with.
fn stroke_ink(stroke: &Stroke, alpha: f32, dark_canvas: bool) -> gdk::RGBA {
    let alpha = if stroke.tool == StrokeTool::Highlighter {
        0.30 * alpha
    } else {
        alpha
    };
    ink_rgba(&stroke.color, alpha, dark_canvas)
}

/// A round-capped, round-joined stroke of `width` world units.
fn pen_stroke(width: f64) -> gsk::Stroke {
    let stroke = gsk::Stroke::new(width.max(0.4) as f32);
    stroke.set_line_cap(gsk::LineCap::Round);
    stroke.set_line_join(gsk::LineJoin::Round);
    stroke
}

/// Build the path of one stroke, ready for `append_fill` or `append_stroke`.
///
/// The flag is `true` when the path is a closed pressure outline, which has to
/// be filled instead of stroked. `scratch` carries the smoothed points between
/// frames, so drawing the live stroke does not allocate.
pub fn build_gsk_stroke_path(
    stroke: &Stroke,
    zoom: f64,
    scratch: &mut Vec<Point>,
) -> Option<(gsk::Path, bool)> {
    let builder = gsk::PathBuilder::new();
    if let Some(kind) = stroke.shape {
        append_shape_path(&builder, kind, &stroke.points)?;
        return Some((builder.to_path(), false));
    }
    smooth_points_into(&stroke.points, scratch);
    if scratch.is_empty() {
        return None;
    }
    if pressure_varies(stroke) {
        // Coarser outline than a committed stroke: while the pen is down the
        // curve only has to look right, and the final quality arrives on lift.
        let spacing = (LIVE_OUTLINE_SPACING / zoom.max(1e-6)).max(OUTLINE_SPACING);
        append_pressure_outline(&builder, scratch, stroke.width, spacing);
        return Some((builder.to_path(), true));
    }
    if scratch.len() == 1 {
        // A tiny segment plus round caps renders as a dot.
        let (x, y) = (scratch[0].x as f32, scratch[0].y as f32);
        builder.move_to(x, y);
        builder.line_to(x + 0.01, y);
        return Some((builder.to_path(), false));
    }
    append_centripetal_spline(&builder, scratch);
    Some((builder.to_path(), false))
}

/// Draw the in-progress stroke. A pressure outline is filled, a filled shape
/// gets its wash, everything else is stroked with the tool's width and alpha.
pub fn append_gsk_live_stroke(
    snapshot: &gtk::Snapshot,
    stroke: &Stroke,
    zoom: f64,
    scratch: &mut Vec<Point>,
    dark_canvas: bool,
) {
    let Some((path, filled_outline)) = build_gsk_stroke_path(stroke, zoom, scratch) else {
        return;
    };
    let ink = stroke_ink(stroke, 1.0, dark_canvas);
    if filled_outline {
        snapshot.append_fill(&path, gsk::FillRule::Winding, &ink);
        return;
    }
    if stroke.shape.is_some() && stroke.filled {
        // Wash of the ink colour inside the shape, with the outline over it.
        snapshot.append_fill(
            &path,
            gsk::FillRule::Winding,
            &ink_rgba(&stroke.color, 0.22, dark_canvas),
        );
    }
    snapshot.append_stroke(&path, &pen_stroke(stroke.width), &ink);
}

/// The lasso gesture, filled and then traced with a dashed outline. `points` are
/// in world coordinates, the same space `canvas.rs` keeps the gesture in.
pub fn append_gsk_lasso(snapshot: &gtk::Snapshot, points: &[(f64, f64)], zoom: f64) {
    if points.len() < 2 {
        return;
    }
    let first = points[0];
    let zoom = zoom.max(1e-6);
    let builder = gsk::PathBuilder::new();
    builder.move_to(first.0 as f32, first.1 as f32);
    for waypoint in &points[1..] {
        builder.line_to(waypoint.0 as f32, waypoint.1 as f32);
    }
    builder.close();
    let path = builder.to_path();

    snapshot.append_fill(
        &path,
        gsk::FillRule::Winding,
        &rgba(0.20, 0.48, 0.95, 0.09),
    );
    let stroke = gsk::Stroke::new((1.2 / zoom) as f32);
    stroke.set_line_cap(gsk::LineCap::Round);
    stroke.set_line_join(gsk::LineJoin::Round);
    stroke.set_dash(&[(5.0 / zoom) as f32, (4.0 / zoom) as f32]);
    snapshot.append_stroke(&path, &stroke, &rgba(0.20, 0.48, 0.95, 0.9));
}

/// The box around the selected ink: a faint rounded fill under a dashed
/// border, at the same device-pixel spacing `draw_overlay` uses.
pub fn append_gsk_selection_box(snapshot: &gtk::Snapshot, bounds: Rect, zoom: f64) {
    let zoom = zoom.max(1e-6);
    let rect = selection_box_rect(bounds, zoom);
    let path = rounded_rect_path(rect, 5.0 / zoom as f32);

    snapshot.append_fill(
        &path,
        gsk::FillRule::Winding,
        &rgba(0.20, 0.48, 0.95, 0.07),
    );
    let stroke = gsk::Stroke::new((1.2 / zoom) as f32);
    stroke.set_line_cap(gsk::LineCap::Round);
    stroke.set_line_join(gsk::LineJoin::Round);
    stroke.set_dash(&[(5.0 / zoom) as f32, (4.0 / zoom) as f32]);
    snapshot.append_stroke(&path, &stroke, &rgba(0.20, 0.48, 0.95, 0.9));
}

/// The selection box around world-space `bounds`: padded by a constant four
/// device pixels so it clears the ink it surrounds at any zoom.
fn selection_box_rect(bounds: Rect, zoom: f64) -> Rect {
    let pad = 4.0 / zoom.max(1e-6);
    Rect {
        x: bounds.x - pad,
        y: bounds.y - pad,
        w: bounds.w + pad * 2.0,
        h: bounds.h + pad * 2.0,
    }
}

/// Grey out a stroke an eraser drag is about to take, as `draw_erase_preview`
/// does: a pressure outline is filled and its edge traced, so the antialiased
/// fringe of the ink underneath does not show through.
pub fn append_gsk_erase_preview(
    snapshot: &gtk::Snapshot,
    stroke: &Stroke,
    zoom: f64,
    scratch: &mut Vec<Point>,
) {
    let Some((path, filled_outline)) = build_gsk_stroke_path(stroke, zoom, scratch) else {
        return;
    };
    let grey = rgba(0.58, 0.60, 0.63, 1.0);
    if filled_outline {
        snapshot.append_fill(&path, gsk::FillRule::Winding, &grey);
        snapshot.append_stroke(&path, &pen_stroke(1.0 / zoom.max(1e-6)), &grey);
        return;
    }
    snapshot.append_stroke(&path, &pen_stroke(stroke.width + 0.5), &grey);
}

/// A shape gesture: the shaft, box, ellipse, triangle or arrow that
/// `append_shape_path` traces, in world coordinates.
fn append_shape_path(
    builder: &gsk::PathBuilder,
    kind: ShapeKind,
    points: &[Point],
) -> Option<()> {
    let (x0, y0, x1, y1) = shape_box(points)?;
    match kind {
        ShapeKind::Line => {
            let a = points[0];
            let b = points.get(1).copied().unwrap_or(a);
            builder.move_to(a.x as f32, a.y as f32);
            builder.line_to(b.x as f32, b.y as f32);
        }
        ShapeKind::Rect => {
            builder.move_to(x0 as f32, y0 as f32);
            builder.line_to(x1 as f32, y0 as f32);
            builder.line_to(x1 as f32, y1 as f32);
            builder.line_to(x0 as f32, y1 as f32);
            builder.close();
        }
        ShapeKind::Ellipse => {
            let (cx, cy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
            let rx = ((x1 - x0) * 0.5).max(0.01);
            let ry = ((y1 - y0) * 0.5).max(0.01);
            // Four cubic quadrants: the standard 0.5523 circle constant, which
            // is what Cairo's own arc ends up flattening to.
            const K: f64 = 0.552_284_749_830_793_6;
            builder.move_to((cx + rx) as f32, cy as f32);
            builder.cubic_to(
                (cx + rx) as f32,
                (cy + ry * K) as f32,
                (cx + rx * K) as f32,
                (cy + ry) as f32,
                cx as f32,
                (cy + ry) as f32,
            );
            builder.cubic_to(
                (cx - rx * K) as f32,
                (cy + ry) as f32,
                (cx - rx) as f32,
                (cy + ry * K) as f32,
                (cx - rx) as f32,
                cy as f32,
            );
            builder.cubic_to(
                (cx - rx) as f32,
                (cy - ry * K) as f32,
                (cx - rx * K) as f32,
                (cy - ry) as f32,
                cx as f32,
                (cy - ry) as f32,
            );
            builder.cubic_to(
                (cx + rx * K) as f32,
                (cy - ry) as f32,
                (cx + rx) as f32,
                (cy - ry * K) as f32,
                (cx + rx) as f32,
                cy as f32,
            );
            builder.close();
        }
        ShapeKind::Triangle => {
            let cx = (x0 + x1) * 0.5;
            builder.move_to(cx as f32, y0 as f32);
            builder.line_to(x1 as f32, y1 as f32);
            builder.line_to(x0 as f32, y1 as f32);
            builder.close();
        }
        ShapeKind::Arrow => {
            // A shaft from the start point to the end point, with a head whose
            // size follows the shaft so short arrows keep a readable tip.
            let a = points[0];
            let b = points.get(1).copied().unwrap_or(a);
            let (dx, dy) = (b.x - a.x, b.y - a.y);
            let length = (dx * dx + dy * dy).sqrt();
            if length < 1e-6 {
                return None;
            }
            let (ux, uy) = (dx / length, dy / length);
            let head = (length * 0.28).clamp(6.0, 46.0);
            let half = head * 0.42;
            builder.move_to(a.x as f32, a.y as f32);
            builder.line_to(
                (b.x - ux * head * 0.85) as f32,
                (b.y - uy * head * 0.85) as f32,
            );
            // Head: two barbs off the tip.
            builder.move_to(
                (b.x - ux * head - uy * half) as f32,
                (b.y - uy * head + ux * half) as f32,
            );
            builder.line_to(b.x as f32, b.y as f32);
            builder.line_to(
                (b.x - ux * head + uy * half) as f32,
                (b.y - uy * head - ux * half) as f32,
            );
        }
    }
    Some(())
}

/// Normalized bounding box of a shape gesture: (left, top, right, bottom).
fn shape_box(points: &[Point]) -> Option<(f64, f64, f64, f64)> {
    let a = points.first()?;
    let b = points.get(1).unwrap_or(a);
    Some((a.x.min(b.x), a.y.min(b.y), a.x.max(b.x), a.y.max(b.y)))
}

/// Closed outline of a pen stroke whose width follows the pressure at each
/// sample, so it can be filled.
///
/// The centre line is offset both ways and the two sides are joined by a round
/// cap at each end, which gives one simple closed polygon: the GPU fills it with
/// a winding rule and the tapered line a real pen leaves appears without any
/// seams between the body and the caps. Sharp corners are clipped to
/// `MITER_LIMIT`, which rounds them off instead of letting the offset spike.
fn append_pressure_outline(
    builder: &gsk::PathBuilder,
    points: &[Point],
    base: f64,
    spacing: f64,
) {
    // Outline the same smooth curve a fixed-width stroke is drawn with, rather
    // than the raw samples: a fast curve would otherwise come out faceted.
    let resampled = resample_spline(points, spacing);
    // Repeated samples carry no direction, and a zero-length segment would make
    // the offset normal undefined.
    let mut samples: Vec<(f64, f64, f64)> = Vec::with_capacity(resampled.len());
    for point in &resampled {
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
    let n = samples.len();
    if n == 0 {
        return;
    }
    if n == 1 {
        let (x, y, r) = samples[0];
        builder.add_circle(&point(x, y), r as f32);
        return;
    }

    let dir = |a: (f64, f64, f64), b: (f64, f64, f64)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len = (dx * dx + dy * dy).sqrt().max(1e-9);
        (dx / len, dy / len)
    };
    let mut left: Vec<(f64, f64)> = Vec::with_capacity(n);
    let mut right: Vec<(f64, f64)> = Vec::with_capacity(n);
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
                miter = (1.0 / sin_half).min(MITER_LIMIT);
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

    builder.move_to(left[0].0 as f32, left[0].1 as f32);
    for waypoint in &left[1..] {
        builder.line_to(waypoint.0 as f32, waypoint.1 as f32);
    }
    // End cap: half a circle around the last sample, from the left offset round
    // to the right one.
    let (ex, ey, er) = samples[n - 1];
    let (dx, dy) = dir(samples[n - 2], samples[n - 1]);
    append_cap(builder, (ex, ey, er), (-dy, dx), (dx, dy));
    for waypoint in right.iter().rev() {
        builder.line_to(waypoint.0 as f32, waypoint.1 as f32);
    }
    // Start cap: the other half, travelled back through the start point.
    let (sx, sy, sr) = samples[0];
    let (dx, dy) = dir(samples[0], samples[1]);
    append_cap(builder, (sx, sy, sr), (dy, -dx), (-dx, -dy));
    builder.close();
}

/// Half a circle of radius `r` around `center`, from `normal` round through
/// `forward` to `-normal`, as the points of a closed cap on the outline.
fn append_cap(
    builder: &gsk::PathBuilder,
    center: (f64, f64, f64),
    normal: (f64, f64),
    forward: (f64, f64),
) {
    const STEPS: usize = 12;
    let (x, y, r) = center;
    for step in 1..STEPS {
        let angle = PI * step as f64 / STEPS as f64;
        let (sin, cos) = angle.sin_cos();
        builder.line_to(
            (x + r * (normal.0 * cos + forward.0 * sin)) as f32,
            (y + r * (normal.1 * cos + forward.1 * sin)) as f32,
        );
    }
}

/// Append a centripetal Catmull-Rom spline as cubic Beziers, one curve per input
/// segment: the same curve `append_centripetal_spline` draws in `canvas.rs`.
fn append_centripetal_spline(builder: &gsk::PathBuilder, points: &[Point]) {
    let n = points.len();
    builder.move_to(points[0].x as f32, points[0].y as f32);
    for i in 0..n - 1 {
        let p0 = points[i.saturating_sub(1)];
        let p1 = points[i];
        let p2 = points[i + 1];
        let p3 = points[(i + 2).min(n - 1)];
        let (c1, c2) = centripetal_controls(p0, p1, p2, p3);
        builder.cubic_to(
            c1.0 as f32,
            c1.1 as f32,
            c2.0 as f32,
            c2.1 as f32,
            p2.x as f32,
            p2.y as f32,
        );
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

/// Centripetal knot spacing (square root of the chord length).
fn knot(a: Point, b: Point) -> f64 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    (dx * dx + dy * dy).sqrt().sqrt().max(1e-4)
}

/// Cubic Bezier control points of the centripetal Catmull-Rom segment
/// `p1 -> p2`, for non-uniform knots `t0..t3`.
fn centripetal_controls(
    p0: Point,
    p1: Point,
    p2: Point,
    p3: Point,
) -> ((f64, f64), (f64, f64)) {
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
    use gtk::glib;

    fn stroke(tool: StrokeTool, points: Vec<Point>, shape: Option<ShapeKind>) -> Stroke {
        Stroke {
            id: 1,
            tool,
            color: "#23262b".to_string(),
            width: 3.2,
            points,
            shape,
            filled: false,
        }
    }

    fn sample(points: &[(f64, f64, f64)]) -> Vec<Point> {
        points
            .iter()
            .map(|(x, y, p)| Point {
                x: *x,
                y: *y,
                p: *p,
            })
            .collect()
    }

    /// A plain pen line, a pressure-varying pen line and one of every shape.
    fn sample_strokes() -> Vec<Stroke> {
        let mut strokes = vec![
            stroke(
                StrokeTool::Pen,
                sample(&[(10.0, 10.0, 0.5), (60.0, 24.0, 0.5), (120.0, 90.0, 0.5)]),
                None,
            ),
            stroke(
                StrokeTool::Pen,
                sample(&[(10.0, 10.0, 0.2), (60.0, 24.0, 0.8), (120.0, 90.0, 0.4)]),
                None,
            ),
            stroke(
                StrokeTool::Highlighter,
                sample(&[(10.0, 10.0, 0.5), (140.0, 10.0, 0.5)]),
                None,
            ),
        ];
        let gesture = sample(&[(10.0, 10.0, 0.5), (140.0, 90.0, 0.5)]);
        for kind in ShapeKind::ALL {
            strokes.push(stroke(StrokeTool::Pen, gesture.clone(), Some(kind)));
        }
        strokes
    }

    #[test]
    fn ink_rgba_matches_the_cairo_pen_colour() {
        let (r, g, b) = hex_to_cairo("#23262b");
        let ink = ink_rgba("#23262b", 1.0, false);
        assert_eq!((ink.red(), ink.green(), ink.blue()), (r as f32, g as f32, b as f32));
        assert_eq!(ink.alpha(), 1.0);
        // A near-black pen is drawn light on the dark infinite canvas.
        let on_dark = ink_rgba("#23262b", 0.5, true);
        assert!(on_dark.red() > 0.8 && on_dark.green() > 0.8 && on_dark.blue() > 0.8);
        assert_eq!(on_dark.alpha(), 0.5);
        // A light pen keeps its colour there, and the alpha is untouched.
        let yellow = ink_rgba("#ffe066", 0.3, true);
        assert!(yellow.red() > 0.9 && yellow.green() > 0.8 && yellow.blue() < 0.5);
        assert_eq!(yellow.alpha(), 0.3);
    }

    #[test]
    fn plain_strokes_build_a_stroked_path() {
        let mut scratch = Vec::new();
        let pen = stroke(
            StrokeTool::Pen,
            sample(&[(10.0, 10.0, 0.5), (60.0, 24.0, 0.5), (120.0, 90.0, 0.5)]),
            None,
        );
        let (path, filled) = build_gsk_stroke_path(&pen, 1.0, &mut scratch)
            .expect("a three point pen stroke is drawable");
        assert!(!filled, "a uniform pressure stroke is stroked, not filled");
        assert!(!path.is_empty());
        let bounds = path.bounds().expect("a drawn path has bounds");
        assert!(bounds.width() > 100.0 && bounds.height() > 70.0);
    }

    #[test]
    fn a_single_point_stroke_still_builds_a_dot() {
        let mut scratch = Vec::new();
        let dot = stroke(StrokeTool::Pen, sample(&[(42.0, 51.0, 0.5)]), None);
        let (path, filled) = build_gsk_stroke_path(&dot, 1.0, &mut scratch).expect("a dot draws");
        assert!(!filled);
        assert!(!path.is_empty());
        // An empty stroke has nothing to draw at all.
        let empty = stroke(StrokeTool::Pen, Vec::new(), None);
        assert!(build_gsk_stroke_path(&empty, 1.0, &mut scratch).is_none());
    }

    #[test]
    fn pressure_strokes_build_a_closed_outline_to_fill() {
        let mut scratch = Vec::new();
        let pen = stroke(
            StrokeTool::Pen,
            sample(&[(10.0, 10.0, 0.2), (60.0, 24.0, 0.9), (120.0, 90.0, 0.35)]),
            None,
        );
        let (path, filled) = build_gsk_stroke_path(&pen, 2.0, &mut scratch)
            .expect("a pressure stroke is drawable");
        assert!(filled, "a pressure outline has to be filled");
        assert!(!path.is_empty());
        assert!(path.is_closed(), "the outline is one closed polygon");
        let bounds = path.bounds().expect("a drawn path has bounds");
        // Wider than the centre line: pressure spreads the outline both ways.
        assert!(bounds.height() > 80.0 && bounds.width() > 110.0);
        // The caps are round, so the outline reaches past the end samples.
        assert!(bounds.x() < 10.0 && bounds.y() < 10.0);
        // A highlighter never takes the pressure outline, even with varying
        // samples, because a marker is drawn at one width.
        let marker = stroke(
            StrokeTool::Highlighter,
            sample(&[(10.0, 10.0, 0.2), (60.0, 24.0, 0.9)]),
            None,
        );
        let (_, filled) =
            build_gsk_stroke_path(&marker, 1.0, &mut scratch).expect("a highlighter draws");
        assert!(!filled);
    }

    #[test]
    fn every_shape_kind_builds_a_path() {
        let mut scratch = Vec::new();
        let gesture = sample(&[(10.0, 10.0, 0.5), (140.0, 90.0, 0.5)]);
        for kind in ShapeKind::ALL {
            let shape = stroke(StrokeTool::Pen, gesture.clone(), Some(kind));
            let (path, filled) = build_gsk_stroke_path(&shape, 1.0, &mut scratch)
                .unwrap_or_else(|| panic!("{kind:?} builds a path"));
            assert!(!filled, "{kind:?} is stroked, not filled");
            assert!(!path.is_empty(), "{kind:?} builds a non-empty path");
            let bounds = path.bounds().expect("a drawn path has bounds");
            assert!(
                bounds.width() > 1.0 && bounds.height() > 1.0,
                "{kind:?} spans the gesture"
            );
        }
        // A zero-length arrow has no shaft to aim, so it draws nothing.
        let flat = stroke(
            StrokeTool::Pen,
            sample(&[(10.0, 10.0, 0.5), (10.0, 10.0, 0.5)]),
            Some(ShapeKind::Arrow),
        );
        assert!(build_gsk_stroke_path(&flat, 1.0, &mut scratch).is_none());
    }

    #[test]
    fn the_grid_pitch_stays_readable_and_bounded() {
        // Zoomed far out the dots keep their on-screen spacing.
        assert!(grid_pitch(1920.0, 1080.0, 0.05) >= MIN_GRID_STEP);
        // Zoomed in the pitch follows the zoom, so the dots move with the paper.
        let zoomed = grid_pitch(1920.0, 1080.0, 4.0);
        assert!((zoomed - INFINITE_GRID * 4.0).abs() < 1e-9);
        // A huge viewport coarsens the pitch instead of building every dot.
        let huge = grid_pitch(30_000.0, 30_000.0, 4.0);
        let dots = (30_000.0 / huge).ceil() * (30_000.0 / huge).ceil();
        assert!(dots <= MAX_GRID_DOTS, "{dots} dots at pitch {huge}");
        assert!(huge > zoomed);
        // A degenerate zoom does not spin forever.
        assert!(grid_pitch(1920.0, 1080.0, 0.0) >= MIN_GRID_STEP);
    }

    #[test]
    fn the_selection_box_keeps_a_constant_device_padding() {
        let bounds = Rect {
            x: 10.0,
            y: 20.0,
            w: 100.0,
            h: 60.0,
        };
        let near = selection_box_rect(bounds, 2.0);
        assert_eq!((near.x, near.y, near.w, near.h), (8.0, 18.0, 104.0, 64.0));
        // Zoomed out, the same four device pixels are more world units.
        let far = selection_box_rect(bounds, 0.5);
        assert_eq!((far.x, far.y, far.w, far.h), (2.0, 12.0, 116.0, 76.0));
    }

    #[test]
    fn the_paper_pattern_matches_the_cairo_spacing() {
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            w: 880.0,
            h: 1244.0,
        };
        // The rules sit on the same 44 unit grid draw_paper_pattern uses.
        assert_eq!(PAPER_LINE_SPACING, 44.0);
        let first = PAPER_LINE_SPACING * 0.9;
        assert!(first < PAPER_LINE_SPACING);
        let lines = (rect.h / PAPER_LINE_SPACING).floor();
        assert!(lines >= 28.0);
    }

    /// A snapshot to draw into, or `None` when GTK cannot be initialised here.
    ///
    /// `gtk::Snapshot::new` insists on GTK having been initialised on the
    /// calling thread, and a test thread is not GTK's main thread; a machine
    /// without a display server has no GDK backend at all. The attempt is
    /// caught instead of asserted, so a headless machine skips the drawing and
    /// still covers every helper through the path tests above.
    fn headless_snapshot() -> Option<gtk::Snapshot> {
        std::panic::catch_unwind(|| {
            if !gtk::is_initialized() {
                let _ = gtk::init();
            }
            gtk::Snapshot::new()
        })
        .ok()
    }

    /// A 2x2 texture standing in for a rasterised page: opaque white, opaque
    /// black. `gdk::MemoryTexture` keeps its bytes, so this is a plain CPU
    /// object that needs no display.
    fn dummy_texture() -> gdk::MemoryTexture {
        let bytes = glib::Bytes::from_static(&[
            0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00,
            0x00, 0xff,
        ]);
        gdk::MemoryTexture::new(2, 2, gdk::MemoryFormat::A8r8g8b8, &bytes, 8)
    }

    /// Set in the child process that does the GTK drawing.
    const SNAPSHOT_CHILD_ENV: &str = "SUMI_GSK_SNAPSHOT_CHILD";
    /// Printed by the child once every helper has drawn into one snapshot.
    const SNAPSHOT_DRAWN: &str = "sumi-gsk-snapshot: drawn";
    /// Printed by the child when this machine cannot initialise GTK.
    const SNAPSHOT_SKIPPED: &str = "sumi-gsk-snapshot: skipped";
    /// The exact name of the child test, for the harness filter.
    const SNAPSHOT_CHILD_TEST: &str = "gsk_draw::tests::snapshot_child_draws_every_helper";

    /// Draw every helper into one snapshot, in a process of its own.
    ///
    /// Initialising GTK inside the test process is not an option: it flips the
    /// crate-wide "initialised" flag, and the canvas tests that run beside this
    /// one then reach libadwaita from a thread that is not GTK's main thread.
    /// So the drawing happens in a child, filtered to the single child test, and
    /// the child says in one line whether it drew or had no GTK to draw with.
    #[test]
    fn every_snapshot_helper_draws_without_panicking() {
        let exe = std::env::current_exe().expect("the test binary has a path");
        let child = std::process::Command::new(exe)
            .args(["--exact", SNAPSHOT_CHILD_TEST, "--nocapture"])
            .env(SNAPSHOT_CHILD_ENV, "1")
            .output()
            .expect("the test binary can be re-run");
        let stdout = String::from_utf8_lossy(&child.stdout);
        let stderr = String::from_utf8_lossy(&child.stderr);
        assert!(
            child.status.success(),
            "drawing into a snapshot failed:\n{stdout}\n{stderr}"
        );
        assert!(
            stdout.contains(SNAPSHOT_DRAWN) || stdout.contains(SNAPSHOT_SKIPPED),
            "the snapshot child did not run:\n{stdout}\n{stderr}"
        );
    }

    #[test]
    fn snapshot_child_draws_every_helper() {
        if std::env::var_os(SNAPSHOT_CHILD_ENV).is_none() {
            // Only the child above owns the GTK drawing; running this directly
            // would initialise GTK in the shared test process.
            return;
        }
        let Some(snapshot) = headless_snapshot() else {
            println!("{SNAPSHOT_SKIPPED}");
            return;
        };
        // What the widget's snapshot() does: push the camera, draw, restore.
        snapshot.save();
        snapshot.translate(&point(24.0, 18.0));
        snapshot.scale(1.5, 1.5);

        append_infinite_background(&snapshot, 1280.0, 800.0, 24.0, 18.0, 1.5, false);
        append_infinite_background(&snapshot, 1280.0, 800.0, 24.0, 18.0, 1.5, true);

        let card = Rect {
            x: 0.0,
            y: 0.0,
            w: 880.0,
            h: 1244.0,
        };
        for pattern in PaperPattern::ALL {
            append_page_card_chrome(&snapshot, card, pattern, false);
            append_page_card_chrome(&snapshot, card, pattern, true);
        }
        append_page_card_border(&snapshot, card, 1.5, false);
        append_page_card_border(&snapshot, card, 1.5, true);

        let mut scratch = Vec::new();
        for stroke in sample_strokes() {
            append_gsk_live_stroke(&snapshot, &stroke, 1.5, &mut scratch, false);
            append_gsk_live_stroke(&snapshot, &stroke, 1.5, &mut scratch, true);
            append_gsk_erase_preview(&snapshot, &stroke, 1.5, &mut scratch);
        }
        // Degenerate input is ignored rather than drawn.
        append_gsk_lasso(&snapshot, &[], 1.5);
        append_gsk_lasso(&snapshot, &[(0.0, 0.0)], 1.5);
        append_gsk_lasso(
            &snapshot,
            &[(0.0, 0.0), (40.0, 10.0), (30.0, 60.0), (4.0, 44.0)],
            1.5,
        );
        append_gsk_selection_box(&snapshot, card, 1.5);
        append_gsk_selection_box(&snapshot, card, 0.5);

        append_canvas_backdrop(&snapshot, 1280.0, 800.0, false);
        append_canvas_backdrop(&snapshot, 1280.0, 800.0, true);
        // A PDF page or a cached tile, blitted at its own scale and then
        // stretched into a card.
        let texture = dummy_texture();
        append_gsk_page_texture(&snapshot, texture.upcast_ref(), card, false);
        append_gsk_page_texture(&snapshot, texture.upcast_ref(), card, true);

        snapshot.restore();
        // Every call above appended a node, so the snapshot is not empty.
        assert!(snapshot.to_node().is_some());
        println!("{SNAPSHOT_DRAWN}");
    }
}
