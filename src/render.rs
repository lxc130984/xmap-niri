//! CPU rendering of the minimap into a premultiplied BGRA8888 buffer
//! (wl_shm ARGB8888 byte order).
//!
//! Every tile is a device-pixel-aligned rounded rectangle with an integer
//! border — a far more constrained shape than what a general path rasterizer
//! (tiny-skia) is built for. Measured on the reference scene, one such
//! rounded-rect fill through tiny-skia's generic pipeline cost ~430 µs,
//! dominating the whole frame. The dedicated span rasterizer below exploits
//! the constraints instead:
//!
//! - Rects are snapped to whole device pixels, so straight edges have exact
//!   coverage — no anti-aliasing needed anywhere except the corners.
//! - Interiors are written as row spans (word-pattern stores for opaque
//!   colors, load-check-store for blended ones).
//! - Corner insets sample the same quadratic Bézier the old path builder
//!   used (control point on the corner), so shapes match the previous
//!   output; corner *arcs* lose AA, invisible at 2-4 px radii.
//! - Premultiply and src-over blending reproduce tiny-skia's rounding, so
//!   interior pixels stay byte-identical to the old renderer.
//!
//! Spans are written in BGRA byte order directly, and icon pixmaps are
//! pre-swapped in the icon cache, so the framebuffer holds BGRA natively
//! and the former per-frame RGBA→BGRA swap pass is gone entirely.
//! tiny-skia remains in use only for icon decoding (PNG/SVG).

use tiny_skia::Pixmap;

use crate::config::parse_hex;
use crate::icons::{self, SharedIcons};
use crate::layout::Row;

/// Padding around the content inside the widget, logical pixels.
pub const PADDING: f32 = 4.0;

/// One workspace row to draw in "all" mode.
pub struct RowView<'a> {
    pub is_active: bool,
    pub row: Row<'a>,
}

/// Device-space rectangle: x, y, w, h in physical pixels.
type RectI = (i32, i32, i32, i32);

/// A straight RGBA color, premultiplied, in BGRA byte order.
#[derive(Clone, Copy)]
struct PremulBgra {
    b: u8,
    g: u8,
    r: u8,
    a: u8,
}

impl PremulBgra {
    fn word(self) -> [u8; 4] {
        [self.b, self.g, self.r, self.a]
    }
}

/// tiny-skia's `premultiply_u8` (rounded `c*a/255`), reproduced so blended
/// bytes match the previous tiny-skia output exactly.
fn premultiply_u8(c: u8, a: u8) -> u8 {
    let prod = u32::from(c) * u32::from(a) + 128;
    ((prod + (prod >> 8)) >> 8) as u8
}

fn color_from_hex(hex: &str, alpha: f32) -> Option<PremulBgra> {
    let (r, g, b) = parse_hex(hex)?;
    let to_u8 = |v: f32| (v * 255.0 + 0.5) as u8;
    let a = to_u8(alpha.clamp(0.0, 1.0));
    Some(PremulBgra {
        b: premultiply_u8(to_u8(b), a),
        g: premultiply_u8(to_u8(g), a),
        r: premultiply_u8(to_u8(r), a),
        a,
    })
}

/// First covered column offset from the rect edge for the rounded corner at
/// `dy` rows below the corner's top (radius `r`).
///
/// The old paths approximated each corner with a quadratic Bézier whose
/// control point sits on the corner: along it, `y(t) = y + t²·r` and
/// `x_left(t) = x + r·(1-t)²`. Sampling each pixel row at its centre
/// therefore gives an inset of `r·(1-√((dy+½)/r))²`, and the first covered
/// column is the first pixel centre at or past that edge.
///
/// Note: at device radii <= 2 the sampled inset rounds away entirely, so
/// corners render square — a deliberate half-pixel concession; at scale 2
/// (the common case) the default radius of 2 logical px is 4 device px and
/// rounds visibly.
fn corner_inset(r: i32, dy: i32) -> i32 {
    if r <= 0 || dy >= r {
        return 0;
    }
    let t2 = (dy as f32 + 0.5) / r as f32;
    let inset = r as f32 * (1.0 - t2.sqrt()).powi(2);
    (inset - 0.5).ceil() as i32
}

/// Horizontal span `[x0, x1)` of a rounded rect at absolute device row `yy`;
/// `(0, 0)` when the row is outside or fully clipped by the corners.
fn rounded_span(rect: RectI, r: i32, yy: i32) -> (i32, i32) {
    let (x, y, w, h) = rect;
    if w <= 0 || h <= 0 || yy < y || yy >= y + h {
        return (0, 0);
    }
    let ins = corner_inset(r, yy - y).max(corner_inset(r, y + h - 1 - yy));
    let x0 = x + ins;
    let x1 = x + w - ins;
    if x0 >= x1 {
        (0, 0)
    } else {
        (x0, x1)
    }
}

/// Write one horizontal span of a premultiplied BGRA color, blending over
/// the destination like tiny-skia's lowp `source_over`:
/// `out = src + (dst · (255 - src_a) + 255) >> 8`.
///
/// `span` is the exact byte range of the span inside the frame row; frame
/// clamping is hoisted to the callers, which already intersect with the
/// canvas. Opaque colors are pure word-pattern stores; blended colors test
/// two pixels per u64 — a transparent destination pair takes the pattern
/// store in one shot, and a transparent single pixel takes the source
/// unchanged (the blend formula yields exactly that).
#[inline]
fn write_span(span: &mut [u8], color: PremulBgra) {
    let src = color.word();
    let src32 = u32::from_le_bytes(src);
    if color.a == 255 {
        let pat = src32 as u64 | ((src32 as u64) << 32);
        let (words, tail) = span.as_chunks_mut::<8>();
        for w in words {
            w.copy_from_slice(&pat.to_le_bytes());
        }
        for px in tail.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&src);
        }
        return;
    }
    let inv = 255 - color.a as u16;
    let over = |s: u8, d: u8| (s as u16 + ((d as u16 * inv + 255) >> 8)) as u8;
    let blend_px = |px: &mut [u8; 4]| {
        if px[3] == 0 {
            px.copy_from_slice(&src);
        } else {
            *px = [
                over(color.b, px[0]),
                over(color.g, px[1]),
                over(color.r, px[2]),
                over(color.a, px[3]),
            ];
        }
    };
    let (pairs, tail) = span.as_chunks_mut::<8>();
    for pair in pairs {
        if u64::from_le_bytes(*pair) == 0 {
            let pat = src32 as u64 | ((src32 as u64) << 32);
            pair.copy_from_slice(&pat.to_le_bytes());
        } else {
            for px in pair.as_chunks_mut::<4>().0 {
                blend_px(px);
            }
        }
    }
    for px in tail.as_chunks_mut::<4>().0 {
        blend_px(px);
    }
}

/// Clip a device rect to the canvas once; returns the canvas dimensions and
/// the clipped rect.
fn clip_to_frame(pm: &Pixmap, rect: RectI) -> (i32, i32, RectI) {
    let fw = pm.width() as i32;
    let fh = pm.height() as i32;
    let x0 = rect.0.max(0);
    let y0 = rect.1.max(0);
    let x1 = (rect.0 + rect.2).min(fw);
    let y1 = (rect.1 + rect.3).min(fh);
    (fw, fh, (x0, y0, (x1 - x0).max(0), (y1 - y0).max(0)))
}

fn intersect(a: RectI, b: Option<RectI>) -> RectI {
    let Some((bx, by, bw, bh)) = b else {
        return a;
    };
    let x0 = a.0.max(bx);
    let y0 = a.1.max(by);
    let x1 = (a.0 + a.2).min(bx + bw);
    let y1 = (a.1 + a.3).min(by + bh);
    (x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
}

/// Fill a device-pixel-aligned rounded rectangle.
///
/// The rect is clipped to the frame *before* the corner geometry is derived,
/// so a shape straddling the widget edge gets its rounded corner re-anchored
/// at the clipped edge rather than a straight continuation of the off-frame
/// corner — invisible at minimap sizes, and fully-on-frame shapes are
/// byte-identical to the old renderer.
fn fill_rounded(pm: &mut Pixmap, rect: RectI, radius: i32, color: PremulBgra, clip: Option<RectI>) {
    let (x, y, w, h) = intersect(rect, clip);
    if w <= 0 || h <= 0 {
        return;
    }
    let (fw, _, (x, y, w, h)) = clip_to_frame(pm, (x, y, w, h));
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.clamp(0, w / 2).min(h / 2);
    let stride = fw as usize * 4;
    let data = pm.data_mut();
    for yy in y..y + h {
        let (sx0, sx1) = rounded_span((x, y, w, h), r, yy);
        if sx1 <= sx0 {
            continue;
        }
        // The rect is frame-clipped, so the span is in-frame by construction
        // (corner insets only shrink it).
        let off = yy as usize * stride + sx0 as usize * 4;
        write_span(&mut data[off..off + (sx1 - sx0) as usize * 4], color);
    }
}

/// Stroke a device-pixel-aligned rounded rectangle with an integer border.
///
/// tiny-skia centers strokes on the path, so the border spans between an
/// outer rect inflated by half the width and an inner rect deflated by it;
/// per row, the border is the outer span minus the inner span.
fn stroke_rounded(
    pm: &mut Pixmap,
    rect: RectI,
    radius: i32,
    width: i32,
    color: PremulBgra,
    clip: Option<RectI>,
) {
    if width <= 0 {
        return;
    }
    let half = width as f32 / 2.0;
    let out = half.ceil() as i32;
    let outer = intersect(
        (
            rect.0 - out,
            rect.1 - out,
            rect.2 + 2 * out,
            rect.3 + 2 * out,
        ),
        clip,
    );
    let (fw, _, outer) = clip_to_frame(pm, outer);
    let (_, oy, ow, oh) = outer;
    if ow <= 0 || oh <= 0 {
        return;
    }
    let ro = (radius + out).clamp(0, ow / 2).min(oh / 2);
    let ix = rect.0 + out;
    let iy = rect.1 + out;
    let iw = rect.2 - 2 * out;
    let ih = rect.3 - 2 * out;
    // A rect thinner/taller than the stroke leaves no inner region; clamp
    // only when one exists (i32::clamp panics when max < min).
    let ri = if iw > 0 && ih > 0 {
        ((radius as f32 - half).max(0.0) as i32)
            .clamp(0, iw / 2)
            .min(ih / 2)
    } else {
        0
    };
    let stride = fw as usize * 4;
    let data = pm.data_mut();
    for yy in oy..oy + oh {
        let (ox0, ox1) = rounded_span(outer, ro, yy);
        if ox1 <= ox0 {
            continue;
        }
        let (ix0, ix1) = if iw > 0 && ih > 0 && yy >= iy && yy < iy + ih {
            rounded_span((ix, iy, iw, ih), ri, yy)
        } else {
            (0, 0)
        };
        let off = yy as usize * stride;
        // Spans derive from the frame-clipped outer rect, so they stay
        // in-frame. Band endpoints are clamped into the outer span: a tile
        // partially off the frame clips the outer rect but not the inner
        // one, and unclamped endpoints could invert the slice.
        if ix1 > ix0 {
            let e = ix0.clamp(ox0, ox1) as usize * 4;
            write_span(&mut data[off + ox0 as usize * 4..off + e], color);
            if ix1 < ox1 {
                let s0 = ix1.clamp(ox0, ox1) as usize * 4;
                write_span(&mut data[off + s0..off + ox1 as usize * 4], color);
            }
        } else {
            write_span(
                &mut data[off + ox0 as usize * 4..off + ox1 as usize * 4],
                color,
            );
        }
    }
}

/// Logical length to whole device pixels.
fn dev(v: f32, scale: f32) -> i32 {
    (v * scale).round() as i32
}

/// Logical rect `(x, y, w, h)` to a device-pixel-aligned `RectI`, snapping
/// opposite edges independently so adjacent tiles neither gap nor overlap.
fn dev_rect(x: f32, y: f32, w: f32, h: f32, scale: f32) -> RectI {
    let x0 = (x * scale).round() as i32;
    let y0 = (y * scale).round() as i32;
    let x1 = (((x + w) * scale).round() as i32).max(x0 + 1);
    let y1 = (((y + h) * scale).round() as i32).max(y0 + 1);
    (x0, y0, x1 - x0, y1 - y0)
}

/// Render the minimap into a reusable scratch buffer.
///
/// `phys_w`/`phys_h` are buffer pixels, `scale` is the integer buffer scale.
/// The buffer is resized in place and reused, so steady-state redraws never
/// allocate a fresh pixmap.
#[allow(clippy::too_many_arguments)]
pub fn render_into(
    scratch: &mut Vec<u8>,
    phys_w: u32,
    phys_h: u32,
    scale: f32,
    cfg: &crate::config::AppearanceConfig,
    mode: &str,
    focused: Option<&Row>,
    rows: &[RowView],
    icons: &SharedIcons,
    show_icons: bool,
) -> Option<()> {
    let len = phys_w.checked_mul(phys_h).and_then(|n| n.checked_mul(4))? as usize;
    scratch.resize(len, 0);
    // `Vec::resize` keeps the previous bytes; regions the rasterizer does
    // not touch would otherwise keep last frame's pixels and ghost into the
    // new frame.
    scratch.fill(0);
    let mut pixmap = Pixmap::from_vec(
        std::mem::take(scratch),
        tiny_skia::IntSize::from_wh(phys_w, phys_h)?,
    )?;
    let log_w = phys_w as f32 / scale;
    let log_h = phys_h as f32 / scale;

    if cfg.background_opacity > 0.0 {
        if let Some(color) = color_from_hex(&cfg.background, cfg.background_opacity as f32) {
            fill_rounded(
                &mut pixmap,
                (0, 0, phys_w as i32, phys_h as i32),
                dev(cfg.border_radius as f32, scale),
                color,
                None,
            );
        }
    }

    if mode == "all" {
        draw_all(
            &mut pixmap,
            scale,
            cfg,
            rows,
            log_w,
            log_h,
            icons,
            show_icons,
        );
    } else {
        draw_current(
            &mut pixmap,
            scale,
            cfg,
            focused,
            log_w,
            log_h,
            icons,
            show_icons,
        );
    }

    *scratch = pixmap.take();
    Some(())
}

#[allow(clippy::too_many_arguments)]
fn draw_current(
    pix: &mut Pixmap,
    scale: f32,
    cfg: &crate::config::AppearanceConfig,
    focused: Option<&Row>,
    log_w: f32,
    log_h: f32,
    icons: &SharedIcons,
    show_icons: bool,
) {
    let Some(row) = focused else {
        return;
    };
    if !row.has_content() {
        return;
    }
    let inner_h = (log_h - 2.0 * PADDING).max(0.0);
    if inner_h <= 0.0 || row.scale_h() <= 0.0 {
        return;
    }
    let k = inner_h / row.scale_h() as f32;
    let content_w = row.scale_w() as f32 * k;
    let x0 = PADDING + ((log_w - 2.0 * PADDING - content_w).max(0.0)) / 2.0;
    let y0 = PADDING;
    for t in &row.tiles {
        draw_tile(
            pix,
            scale,
            cfg,
            x0 + t.x as f32 * k,
            y0 + t.y as f32 * k,
            t.w as f32 * k,
            t.h as f32 * k,
            t.focused,
            t.is_last_focused,
            None,
            icons,
            t.app_id,
            show_icons,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_all(
    pix: &mut Pixmap,
    scale: f32,
    cfg: &crate::config::AppearanceConfig,
    rows: &[RowView],
    log_w: f32,
    log_h: f32,
    icons: &SharedIcons,
    show_icons: bool,
) {
    if rows.is_empty() {
        return;
    }
    let n = rows.len() as f32;
    let gap = cfg.workspace_gap as f32;
    let row_h = ((log_h - 2.0 * PADDING - (n - 1.0) * gap) / n).max(1.0);

    // One shared scale for all tiled rows, derived from the tallest tiled
    // column, so rows stay comparable. Floating windows are overlays and are
    // deliberately excluded: dragging one must not resize every row.
    let max_tiled_h = rows
        .iter()
        .filter(|r| r.row.has_tiled())
        .map(|r| r.row.max_height as f32)
        .fold(0.0_f32, f32::max);
    if max_tiled_h <= 0.0 && rows.iter().all(|r| !r.row.has_content()) {
        return;
    }
    let k = if max_tiled_h > 0.0 {
        row_h / max_tiled_h
    } else {
        0.0
    };

    let inner_w = (log_w - 2.0 * PADDING).max(0.0);

    let mut y = PADDING;
    for r in rows {
        // Rows without tiled windows scale by their own floating extent so
        // their windows stay visible; everything else shares the global k.
        let (rk, content_w) = if r.row.has_tiled() {
            (k, r.row.total_width as f32 * k)
        } else if r.row.float_height > 0.0 {
            let rk = row_h / r.row.float_height as f32;
            (rk, r.row.float_width as f32 * rk)
        } else {
            (0.0, 0.0)
        };
        // Every row is left-aligned: the same workspace coordinate always
        // maps to the same widget coordinate, so rows never shift relative
        // to each other.
        let row_w = content_w.min(inner_w).max(1.0);
        if r.is_active && cfg.active_workspace_border_width > 0.0 {
            let color =
                color_from_hex(&cfg.active_workspace_border_color, 1.0).unwrap_or(PremulBgra {
                    b: 250,
                    g: 180,
                    r: 137,
                    a: 255,
                });
            // The highlight hugs this row's content so it can never drift
            // away from the tiles it marks.
            stroke_rounded(
                pix,
                dev_rect(PADDING, y, row_w, row_h, scale),
                dev(cfg.border_radius as f32, scale),
                dev(cfg.active_workspace_border_width as f32, scale).max(1),
                color,
                None,
            );
        }

        if r.row.has_content() {
            let clip = dev_rect(PADDING, y, inner_w, row_h, scale);
            for t in &r.row.tiles {
                let x = PADDING + t.x as f32 * rk;
                let ty = y + t.y as f32 * rk;
                draw_tile(
                    pix,
                    scale,
                    cfg,
                    x,
                    ty,
                    t.w as f32 * rk,
                    t.h as f32 * rk,
                    t.focused,
                    t.is_last_focused,
                    Some(clip),
                    icons,
                    t.app_id,
                    show_icons,
                );
            }
        }
        y += row_h + gap;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_tile(
    pix: &mut Pixmap,
    scale: f32,
    cfg: &crate::config::AppearanceConfig,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    focused: bool,
    is_last_focused: bool,
    clip: Option<RectI>,
    icons: &SharedIcons,
    app_id: Option<&str>,
    show_icons: bool,
) {
    let gap = (cfg.gap as f32) * 0.5;
    let rect = dev_rect(
        x + gap,
        y + gap,
        (w - gap * 2.0).max(1.0),
        (h - gap * 2.0).max(1.0),
        scale,
    );
    let rect = intersect(rect, clip);
    let (x, y, w, h) = rect;
    if w <= 0 || h <= 0 {
        return;
    }
    let radius = dev(cfg.border_radius as f32, scale);

    let (fill, alpha) = if focused {
        (&cfg.focused_color, cfg.focused_opacity as f32)
    } else {
        (&cfg.window_color, cfg.window_opacity as f32)
    };
    if alpha > 0.0 {
        if let Some(color) = color_from_hex(fill, alpha) {
            fill_rounded(pix, rect, radius, color, None);
        }
    }

    // The workspace's last-focused window gets a special border so its
    // position is easy to spot in the "all" preview.
    let (border_color, border_width) = if is_last_focused {
        (
            &cfg.active_window_border_color,
            cfg.active_window_border_width,
        )
    } else {
        (&cfg.border_color, cfg.border_width)
    };
    if border_width > 0.0 {
        if let Some(color) = color_from_hex(border_color, 1.0) {
            stroke_rounded(
                pix,
                rect,
                radius,
                dev(border_width as f32, scale).max(1),
                color,
                None,
            );
        }
    }

    if show_icons {
        if let Some(app_id) = app_id {
            icons::with_icon(icons, app_id, |icon| {
                if let Some(icon) = icon {
                    // `x, y, w, h` are the clipped rect in *device* pixels;
                    // draw_icon works in logical units (it re-scales by
                    // `scale`), so convert back — passing device pixels here
                    // double-scales the icon and it drifts off its tile by
                    // its own coordinate, worst towards the bottom-right.
                    icons::draw_icon(
                        pix,
                        icon,
                        scale,
                        x as f32 / scale,
                        y as f32 / scale,
                        w as f32 / scale,
                        h as f32 / scale,
                    );
                }
            });
        }
    }
}

/// Bounding box of the pixels that differ between two equal-sized BGRA
/// frames.
///
/// `None` means the frames are pixel-identical and nothing needs to be
/// redrawn or damaged. A missing or differently-sized `prev` yields the full
/// rectangle, so a fresh surface or a resize always re-uploads everything.
///
/// Identical rows are skipped by a whole-row memcmp (SIMD-fast). Differing
/// rows are located byte-exactly at both ends: 64-byte memcmp blocks skip
/// the equal head and tail, and a scalar walk pins the boundary bytes inside
/// the first differing block. Block scanning is safe for *scattered* diffs
/// (two tiles changing at once — e.g. a focus switch), unlike any
/// early-exit/galloping scheme, which can only find a local boundary and
/// would under-report the damage box.
pub fn diff_bbox(prev: &[u8], next: &[u8], w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    if prev.len() != next.len() || prev.is_empty() {
        return Some((0, 0, w, h));
    }
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut changed = false;
    let stride = w as usize * 4;
    for (y, (prow, nrow)) in prev
        .chunks_exact(stride)
        .zip(next.chunks_exact(stride))
        .enumerate()
    {
        if prow == nrow {
            continue; // identical row: SIMD memcmp beats any walk
        }
        // Byte index of the first / last differing byte in the row; the
        // pixel index is byte / 4. Rows differing at their very ends (fully
        // changed frames, right-edge tile motion) are settled by one byte
        // compare before any block scanning.
        let n = prow.len();
        let first = if prow[0] != nrow[0] {
            0
        } else {
            match first_diff_byte(prow, nrow) {
                Some(i) => i,
                None => continue,
            }
        };
        let last = if prow[n - 1] != nrow[n - 1] {
            n - 1
        } else {
            match last_diff_byte(prow, nrow) {
                Some(i) => i,
                None => continue,
            }
        };
        let row_lo = (first / 4) as u32;
        let row_hi = (last / 4) as u32;
        changed = true;
        min_y = min_y.min(y as u32);
        max_y = max_y.max(y as u32);
        min_x = min_x.min(row_lo);
        max_x = max_x.max(row_hi);
    }
    if changed {
        Some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
    } else {
        None
    }
}

/// Byte index of the first differing byte. Two levels: wide memcmp blocks
/// skip the common head at SIMD speed, then a 16-byte pass (and at most a
/// 16-byte scalar walk) pins the boundary inside the hit block.
fn first_diff_byte(a: &[u8], b: &[u8]) -> Option<usize> {
    const W: usize = 64;
    let (blocks, _) = a.as_chunks::<W>();
    for i in 0..blocks.len() {
        let off = i * W;
        if a[off..off + W] == b[off..off + W] {
            continue;
        }
        let (subs, _) = a[off..off + W].as_chunks::<16>();
        for j in 0..subs.len() {
            let soff = off + j * 16;
            if a[soff..soff + 16] == b[soff..soff + 16] {
                continue;
            }
            return Some(
                soff + a[soff..soff + 16]
                    .iter()
                    .zip(&b[soff..soff + 16])
                    .position(|(x, y)| x != y)
                    .unwrap_or(0),
            );
        }
    }
    let tail = a.len() - a.len() % W;
    a[tail..]
        .iter()
        .zip(&b[tail..])
        .position(|(x, y)| x != y)
        .map(|p| tail + p)
}

/// Byte index of the last differing byte — the mirror image of
/// [`first_diff_byte`], with wider 128-byte blocks for the (usually long)
/// common tail.
fn last_diff_byte(a: &[u8], b: &[u8]) -> Option<usize> {
    const W: usize = 128;
    // The tail beyond the last full block is the RIGHTMOST region: a diff
    // there always beats anything a block can report, so it is checked
    // first — returning from a block hit without looking at the tail would
    // under-report the box.
    let tail = a.len() - a.len() % W;
    if let Some(p) = a[tail..].iter().zip(&b[tail..]).rposition(|(x, y)| x != y) {
        return Some(tail + p);
    }
    let (blocks, _) = a.as_chunks::<W>();
    for i in (0..blocks.len()).rev() {
        let off = i * W;
        if a[off..off + W] == b[off..off + W] {
            continue;
        }
        let (subs, _) = a[off..off + W].as_chunks::<16>();
        for j in (0..subs.len()).rev() {
            let soff = off + j * 16;
            if a[soff..soff + 16] == b[soff..soff + 16] {
                continue;
            }
            return Some(
                soff + a[soff..soff + 16]
                    .iter()
                    .zip(&b[soff..soff + 16])
                    .rposition(|(x, y)| x != y)
                    .unwrap_or(15),
            );
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppearanceConfig, Config};
    use crate::icons::IconCache;
    use crate::ipc::Snapshot;
    use crate::layout;
    use niri_ipc::{Window, WindowLayout, Workspace};
    use std::sync::{Arc, Mutex};

    fn test_window(
        id: u64,
        ws: u64,
        col: usize,
        tile: usize,
        w: f64,
        h: f64,
        view_x: f64,
    ) -> Window {
        Window {
            id,
            title: Some(format!("win{id}")),
            app_id: Some("test".into()),
            pid: None,
            workspace_id: Some(ws),
            is_focused: false,
            is_floating: false,
            is_urgent: false,
            layout: WindowLayout {
                pos_in_scrolling_layout: Some((col, tile)),
                tile_size: (w, h),
                window_size: (w as i32, h as i32),
                tile_pos_in_workspace_view: Some((view_x, 0.0)),
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: None,
        }
    }

    fn ws(id: u64, active: bool, focused: bool) -> Workspace {
        Workspace {
            id,
            idx: 0,
            name: Some(format!("{id}")),
            output: Some("eDP-1".into()),
            is_active: active,
            is_focused: focused,
            is_urgent: false,
            active_window_id: None,
        }
    }

    #[test]
    fn renders_pixels_for_tiled_windows() {
        let mut snap = Snapshot::default();
        snap.state
            .workspaces
            .workspaces
            .insert(1, ws(1, true, true));
        snap.state
            .windows
            .windows
            .insert(10, test_window(10, 1, 1, 1, 800.0, 600.0, 0.0));
        snap.state
            .windows
            .windows
            .insert(11, test_window(11, 1, 1, 2, 800.0, 400.0, 0.0));

        let ws = snap.state.workspaces.workspaces.get(&1).unwrap();
        let row = layout::build_row(ws, &snap.state.windows.windows, None, None, None);
        assert!(row.has_content());
        assert_eq!(row.tiles.len(), 2);

        let cfg = Config::default();
        let icons = Arc::new(Mutex::new(IconCache::default()));
        let mut scratch = Vec::new();
        render_into(
            &mut scratch,
            200,
            200,
            1.0,
            &cfg.appearance,
            "current",
            Some(&row),
            &[],
            &icons,
            false,
        )
        .expect("render should succeed");
        let data = &scratch;
        assert_eq!(data.len(), 200 * 200 * 4);
        // With show_icons=false, tiles draw colored rects: at least one pixel
        // must be non-transparent.
        assert!(data.as_chunks::<4>().0.iter().any(|px| px[3] != 0));

        // Icon mode with an unresolvable app_id filters the row to empty.
        let row = layout::build_row(ws, &snap.state.windows.windows, None, None, Some(&icons));
        assert!(!row.has_content());
    }

    #[test]
    fn appearance_defaults_are_sane() {
        let a = AppearanceConfig::default();
        assert!(a.show_icons);
        assert_eq!(
            parse_hex(&a.window_color),
            Some((69.0 / 255.0, 71.0 / 255.0, 90.0 / 255.0))
        );
    }

    #[test]
    fn all_mode_rows_are_left_aligned() {
        // Two workspaces with different scroll offsets: the same workspace x
        // coordinate must map to the same widget x in every row, and the
        // active-workspace highlight must hug the row's content width.
        let mut snap = Snapshot::default();
        snap.state
            .workspaces
            .workspaces
            .insert(1, ws(1, true, true));
        snap.state
            .workspaces
            .workspaces
            .insert(2, ws(2, false, false));
        snap.state
            .windows
            .windows
            .insert(10, test_window(10, 1, 1, 1, 400.0, 600.0, 50.0));
        snap.state
            .windows
            .windows
            .insert(12, test_window(12, 2, 1, 1, 400.0, 800.0, 200.0));

        let ws1 = snap.state.workspaces.workspaces.get(&1).unwrap();
        let ws2 = snap.state.workspaces.workspaces.get(&2).unwrap();
        let row1 = layout::build_row(ws1, &snap.state.windows.windows, None, None, None);
        let row2 = layout::build_row(ws2, &snap.state.windows.windows, None, None, None);
        let rows = [
            RowView {
                is_active: true,
                row: row1,
            },
            RowView {
                is_active: false,
                row: row2,
            },
        ];

        let cfg = Config::default();
        let icons = Arc::new(Mutex::new(IconCache::default()));
        let mut scratch = Vec::new();
        render_into(
            &mut scratch,
            128,
            212,
            1.0,
            &cfg.appearance,
            "all",
            None,
            &rows,
            &icons,
            false,
        )
        .expect("render should succeed");
        let data = &scratch;

        fn first_colored(data: &[u8], w: usize, y: usize) -> Option<usize> {
            (0..w).find(|&x| data[(y * w + x) * 4 + 3] != 0)
        }
        fn is_border(data: &[u8], w: usize, x: usize, y: usize) -> bool {
            let px = &data[(y * w + x) * 4..(y * w + x) * 4 + 4];
            // BGRA after the renderer's channel swap: blue channel dominates
            // for #89b4fa.
            px[0] > 200 && px[2] < 160
        }

        // Row 0 content starts at y=4, row 1 at y=108 (4 + 100 + 4 gap).
        let left0 = first_colored(data, 128, 40).expect("row 0 has content");
        let left1 = first_colored(data, 128, 150).expect("row 1 has content");
        assert!(
            (left0 as i32 - left1 as i32).abs() <= 1,
            "rows must be left-aligned: left0={left0} left1={left1}"
        );

        // The active highlight is on row 0's top-left corner...
        assert!(
            is_border(data, 128, 4, 4),
            "active border should start at (4,4)"
        );
        // ...and stops at the row's content width (50px), not the widget width.
        assert!(
            !is_border(data, 128, 56, 4),
            "border must not span the full widget"
        );
    }

    #[test]
    fn icons_stay_centered_at_buffer_scale_2() {
        // Regression: draw_tile used to pass its device-pixel tile rect into
        // draw_icon's logical-unit API, double-scaling the icon so it drifted
        // off its tile by its own coordinate — invisible at scale 1, worst
        // towards the bottom-right at scale 2. The icon's pixels must sit
        // centred inside the tile's device rect.
        let mut icon = tiny_skia::Pixmap::new(48, 48).unwrap();
        icon.fill(tiny_skia::Color::from_rgba8(255, 0, 0, 255));
        let icons = Arc::new(Mutex::new(IconCache::default()));
        icons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert("test-icon", icon);

        let mut snap = Snapshot::default();
        snap.state
            .workspaces
            .workspaces
            .insert(1, ws(1, true, true));
        let mut win = test_window(10, 1, 1, 1, 800.0, 400.0, 0.0);
        win.app_id = Some("test-icon".into());
        snap.state.windows.windows.insert(10, win);

        let ws = snap.state.workspaces.workspaces.get(&1).unwrap();
        let row = layout::build_row(ws, &snap.state.windows.windows, None, None, Some(&icons));
        let cfg = Config::default();
        let mut scratch = Vec::new();
        let (pw, ph) = (400u32, 200u32); // 200x100 logical @ scale 2
        render_into(
            &mut scratch,
            pw,
            ph,
            2.0,
            &cfg.appearance,
            "current",
            Some(&row),
            &[],
            &icons,
            true,
        )
        .expect("render should succeed");

        // Expected geometry, device px: k = 92/400 = 0.23; content 184x92
        // logical, horizontally centred -> tile starts at logical (9, 5)
        // after the 1px gap inset -> 364x180 device; icon fit =
        // 0.7*min(182, 90) = 63 -> capped at source size 48 logical (96
        // device), centred in the tile.
        let tile = (18i32, 10i32, 364i32, 180i32); // x, y, w, h
        let icon_w = 96i32;
        let want_x0 = tile.0 + (tile.2 - icon_w) / 2;
        let want_y0 = tile.1 + (tile.3 - icon_w) / 2;

        let mut lo = (i32::MAX, i32::MAX);
        let mut hi = (i32::MIN, i32::MIN);
        for y in 0..ph as i32 {
            for x in 0..pw as i32 {
                let px = &scratch[(y * pw as i32 + x) as usize * 4..][..4];
                let red = px[0] < 40 && px[2] > 200; // BGRA
                if red {
                    lo = (lo.0.min(x), lo.1.min(y));
                    hi = (hi.0.max(x), hi.1.max(y));
                }
            }
        }
        assert!(lo.0 < i32::MAX, "icon should be visible");
        assert!(
            (lo.0 - want_x0).abs() <= 2 && (lo.1 - want_y0).abs() <= 2,
            "icon left/top edge must be centred: got ({}, {}), want ({}, {})",
            lo.0,
            lo.1,
            want_x0,
            want_y0
        );
        assert!(
            (hi.0 - want_x0 - icon_w + 1).abs() <= 2 && (hi.1 - want_y0 - icon_w + 1).abs() <= 2,
            "icon right/bottom edge must be centred: got ({}, {})",
            hi.0,
            hi.1
        );
        // Strictly inside the tile, away from its border ring.
        assert!(lo.0 > tile.0 + 3 && hi.0 < tile.0 + tile.2 - 3);
        assert!(lo.1 > tile.1 + 3 && hi.1 < tile.1 + tile.3 - 3);
    }

    #[test]
    fn icons_are_centered_in_their_tiles() {
        // A 128px icon in a wide, short tile must be centred: the icon's left
        // edge sits at the tile centre minus half the icon width, never scaled
        // by the icon's own shrink factor.
        let mut icon = tiny_skia::Pixmap::new(128, 128).unwrap();
        icon.fill(tiny_skia::Color::from_rgba8(255, 0, 0, 255));
        let icons = Arc::new(Mutex::new(IconCache::default()));
        icons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert("test-icon", icon);

        let mut snap = Snapshot::default();
        snap.state
            .workspaces
            .workspaces
            .insert(1, ws(1, true, true));
        let mut win = test_window(10, 1, 1, 1, 800.0, 400.0, 0.0);
        win.app_id = Some("test-icon".into());
        snap.state.windows.windows.insert(10, win);
        let ws = snap.state.workspaces.workspaces.get(&1).unwrap();
        let row = layout::build_row(ws, &snap.state.windows.windows, None, None, Some(&icons));

        let cfg = Config::default();
        let mut scratch = Vec::new();
        render_into(
            &mut scratch,
            200,
            100,
            1.0,
            &cfg.appearance,
            "current",
            Some(&row),
            &[],
            &icons,
            true,
        )
        .expect("render should succeed");
        let data = &scratch;

        fn red_px(data: &[u8], w: usize, x: usize, y: usize) -> bool {
            let px = &data[(y * w + x) * 4..(y * w + x) * 4 + 4];
            px[0] < 40 && px[2] > 200 // BGRA: red icon keeps B low, R high
        }
        fn leftmost_red(data: &[u8], w: usize, y: usize) -> Option<usize> {
            (0..w).find(|&x| red_px(data, w, x, y))
        }

        // Tile (after the 2px gap inset): x0=9, w=182, h=90; icon 63px
        // centred -> left edge at 68.5, so pixel 69 is the first fully
        // covered one.
        let left = leftmost_red(data, 200, 50).expect("icon should be visible");
        assert!(
            (68..70).contains(&left),
            "icon left edge must be centred, got {left}"
        );
        // Centre pixel is inside the icon...
        assert!(red_px(data, 200, 100, 50));
        // ...while the tile's own left area is the background colour.
        assert!(!red_px(data, 200, 20, 50));
    }

    #[test]
    fn all_mode_marks_last_focused_window() {
        // Rows stay left-aligned; the workspace's last-focused window is
        // outlined with the special border colour instead of being centred.
        let mut snap = Snapshot::default();
        let mut w1 = ws(1, true, true);
        w1.active_window_id = Some(11); // column 2 of workspace 1
        snap.state.workspaces.workspaces.insert(1, w1);
        snap.state
            .workspaces
            .workspaces
            .insert(2, ws(2, false, false));
        for (i, col) in [1usize, 2, 3].into_iter().enumerate() {
            snap.state.windows.windows.insert(
                10 + i as u64,
                test_window(10 + i as u64, 1, col, 1, 300.0, 400.0, 0.0),
            );
            snap.state.windows.windows.insert(
                20 + i as u64,
                test_window(20 + i as u64, 2, col, 1, 300.0, 400.0, 0.0),
            );
        }
        // Window 11 (column 2 of workspace 1) was the last focused one.
        snap.state.windows.windows.get_mut(&11).unwrap().is_focused = true;

        let ws1 = snap.state.workspaces.workspaces.get(&1).unwrap();
        let ws2 = snap.state.workspaces.workspaces.get(&2).unwrap();
        let row1 = layout::build_row(ws1, &snap.state.windows.windows, None, None, None);
        let row2 = layout::build_row(ws2, &snap.state.windows.windows, None, None, None);
        assert_eq!(
            row1.tiles.iter().filter(|t| t.is_last_focused).count(),
            1,
            "exactly one tile marked as last focused"
        );
        assert!(
            row2.tiles.iter().all(|t| !t.is_last_focused),
            "workspace without focus information has no special mark"
        );

        let rows = [
            RowView {
                is_active: true,
                row: row1,
            },
            RowView {
                is_active: false,
                row: row2,
            },
        ];
        let cfg = Config::default();
        let icons = Arc::new(Mutex::new(IconCache::default()));
        let mut scratch = Vec::new();
        render_into(
            &mut scratch,
            150,
            212,
            1.0,
            &cfg.appearance,
            "all",
            None,
            &rows,
            &icons,
            false,
        )
        .expect("render should succeed");
        let data = &scratch;

        fn special_px(data: &[u8], w: usize, x: usize, y: usize) -> bool {
            let px = &data[(y * w + x) * 4..(y * w + x) * 4 + 4];
            // active_window_border_color #f38ba8 -> BGRA (168, 139, 243),
            // distinct from focused fill (250, 180, 137) and window fill.
            px[0] > 140 && px[0] < 200 && px[1] < 180 && px[2] > 230
        }
        fn special_range(data: &[u8], w: usize, y: usize) -> Option<(usize, usize)> {
            let mut lo = None;
            let mut hi = None;
            for x in 0..w {
                if special_px(data, w, x, y) {
                    lo.get_or_insert(x);
                    hi = Some(x);
                }
            }
            Some((lo?, hi?))
        }

        // Both rows are left-aligned: content starts at the same x.
        fn first_colored(data: &[u8], w: usize, y: usize) -> usize {
            (0..w)
                .find(|&x| data[(y * w + x) * 4 + 3] != 0)
                .unwrap_or(w)
        }
        let left0 = first_colored(data, 150, 40);
        let left1 = first_colored(data, 150, 150);
        assert!(
            (left0 as i32 - left1 as i32).abs() <= 1,
            "rows must be left-aligned: left0={left0} left1={left1}"
        );

        // Row 0: the special border outlines column 2 (left ≈ 79, clipped by
        // the widget's inner width at ≈ 146).
        let (lo, hi) = special_range(data, 150, 4).expect("special border visible");
        assert!((78..82).contains(&lo), "special border left edge, got {lo}");
        assert!(
            (142..147).contains(&hi),
            "special border right edge, got {hi}"
        );
        // Row 1: no special border.
        assert!(special_range(data, 150, 108).is_none());
    }

    #[test]
    fn floating_windows_are_placed_in_the_row() {
        let mut snap = Snapshot::default();
        let mut w1 = ws(1, true, true);
        w1.active_window_id = Some(20);
        snap.state.workspaces.workspaces.insert(1, w1);
        // Tiled window at column 1 (workspace x 0) shown at viewport x -200:
        // the viewport's left edge is at workspace x 200.
        snap.state
            .windows
            .windows
            .insert(10, test_window(10, 1, 1, 1, 400.0, 500.0, -200.0));
        // Floating window at viewport (100, 200), size 300x200.
        let mut float = test_window(20, 1, 1, 1, 300.0, 200.0, 100.0);
        float.layout.pos_in_scrolling_layout = None;
        float.layout.tile_pos_in_workspace_view = Some((100.0, 200.0));
        float.layout.window_size = (300, 200);
        float.is_focused = true;
        snap.state.windows.windows.insert(20, float);

        let ws = snap.state.workspaces.workspaces.get(&1).unwrap();
        let row = layout::build_row(ws, &snap.state.windows.windows, None, None, None);

        let tiled = row.tiles.iter().find(|t| t.w == 400.0).unwrap();
        assert_eq!(tiled.x, 0.0);
        let fl = row.tiles.iter().find(|t| t.w == 300.0).unwrap();
        assert_eq!(
            fl.x, 300.0,
            "floating x = viewport offset (200) + view x (100)"
        );
        assert_eq!(fl.y, 200.0);
        assert_eq!(fl.w, 300.0);
        assert_eq!(fl.h, 200.0);
        assert!(fl.is_last_focused);
        // Scaling metrics come from the tiled layout only; the floating
        // window is an overlay and keeps its own extent.
        assert_eq!(row.total_width, 400.0);
        assert_eq!(row.max_height, 500.0);
        assert_eq!(row.float_width, 600.0);
        assert_eq!(row.float_height, 400.0);
        assert_eq!(row.scale_w(), 400.0);
        assert_eq!(row.scale_h(), 500.0);
    }

    #[test]
    fn floating_windows_do_not_rescale_other_rows() {
        // Moving a floating window in one workspace must not change the
        // scaling of any other row (or of the tiled windows in its own row).
        let mut snap = Snapshot::default();
        snap.state
            .workspaces
            .workspaces
            .insert(1, ws(1, true, true));
        snap.state
            .workspaces
            .workspaces
            .insert(2, ws(2, false, false));
        snap.state
            .windows
            .windows
            .insert(10, test_window(10, 1, 1, 1, 400.0, 500.0, 0.0));
        snap.state
            .windows
            .windows
            .insert(20, test_window(20, 2, 1, 1, 300.0, 400.0, 0.0));
        let mut float = test_window(21, 2, 1, 1, 300.0, 200.0, 0.0);
        float.layout.pos_in_scrolling_layout = None;
        float.layout.window_size = (300, 200);
        snap.state.windows.windows.insert(21, float);

        let cfg = Config::default();
        let icons = Arc::new(Mutex::new(IconCache::default()));
        let mut scratch = Vec::new();

        fn row_tile_left(data: &[u8], w: usize, y: usize) -> Option<usize> {
            (0..w).find(|&x| data[(y * w + x) * 4 + 3] != 0)
        }

        let ws1 = snap.state.workspaces.workspaces.get(&1).unwrap();
        let ws2 = snap.state.workspaces.workspaces.get(&2).unwrap();

        // First frame: float near the top of workspace 2.
        snap.state
            .windows
            .windows
            .get_mut(&21)
            .unwrap()
            .layout
            .tile_pos_in_workspace_view = Some((50.0, 10.0));
        {
            let rows = [
                RowView {
                    is_active: true,
                    row: layout::build_row(ws1, &snap.state.windows.windows, None, None, None),
                },
                RowView {
                    is_active: false,
                    row: layout::build_row(ws2, &snap.state.windows.windows, None, None, None),
                },
            ];
            render_into(
                &mut scratch,
                150,
                212,
                1.0,
                &cfg.appearance,
                "all",
                None,
                &rows,
                &icons,
                false,
            )
            .unwrap();
        }
        let row1_left = row_tile_left(&scratch, 150, 40).expect("row 1 tile");
        let row2_tiled_left = row_tile_left(&scratch, 150, 150).expect("row 2 tiled tile");

        // Second frame: float dragged far down, well beyond the tiled area.
        snap.state
            .windows
            .windows
            .get_mut(&21)
            .unwrap()
            .layout
            .tile_pos_in_workspace_view = Some((50.0, 8000.0));
        {
            let rows = [
                RowView {
                    is_active: true,
                    row: layout::build_row(ws1, &snap.state.windows.windows, None, None, None),
                },
                RowView {
                    is_active: false,
                    row: layout::build_row(ws2, &snap.state.windows.windows, None, None, None),
                },
            ];
            render_into(
                &mut scratch,
                150,
                212,
                1.0,
                &cfg.appearance,
                "all",
                None,
                &rows,
                &icons,
                false,
            )
            .unwrap();
        }
        assert_eq!(
            row_tile_left(&scratch, 150, 40),
            Some(row1_left),
            "workspace 1 must not rescale when workspace 2's float moves"
        );
        assert_eq!(
            row_tile_left(&scratch, 150, 150),
            Some(row2_tiled_left),
            "workspace 2's tiled window must not rescale when its float moves"
        );
    }

    #[test]
    fn reused_scratch_does_not_ghost_old_pixels() {
        // Two renders into the same scratch buffer with different content:
        // regions that were covered by a tile in the first frame and are
        // empty in the second must be transparent, not stale pixels from the
        // previous frame.
        let mut snap = Snapshot::default();
        snap.state
            .workspaces
            .workspaces
            .insert(1, ws(1, true, true));
        let mut win = test_window(10, 1, 1, 1, 300.0, 200.0, 0.0);
        win.layout.pos_in_scrolling_layout = None;
        win.is_focused = true;
        win.layout.tile_pos_in_workspace_view = Some((100.0, 100.0));
        snap.state.windows.windows.insert(10, win);

        let cfg = Config::default(); // background_opacity = 0.0
        let icons = Arc::new(Mutex::new(IconCache::default()));
        let mut scratch = Vec::new();

        fn tile_at(data: &[u8], w: usize, x: usize, y: usize) -> bool {
            data[(y * w + x) * 4 + 3] != 0
        }

        {
            let ws = snap.state.workspaces.workspaces.get(&1).unwrap();
            let row = layout::build_row(ws, &snap.state.windows.windows, None, None, None);
            render_into(
                &mut scratch,
                200,
                200,
                1.0,
                &cfg.appearance,
                "current",
                Some(&row),
                &[],
                &icons,
                false,
            )
            .unwrap();
        }
        assert!(
            tile_at(&scratch, 200, 110, 110),
            "first frame draws the floating tile"
        );

        // Move the floating window far outside the widget.
        let win = snap.state.windows.windows.get_mut(&10).unwrap();
        win.layout.tile_pos_in_workspace_view = Some((2000.0, 2000.0));
        {
            let ws = snap.state.workspaces.workspaces.get(&1).unwrap();
            let row = layout::build_row(ws, &snap.state.windows.windows, None, None, None);
            render_into(
                &mut scratch,
                200,
                200,
                1.0,
                &cfg.appearance,
                "current",
                Some(&row),
                &[],
                &icons,
                false,
            )
            .unwrap();
        }
        assert!(
            !tile_at(&scratch, 200, 110, 110),
            "moved tile must not ghost at its old position"
        );
    }

    #[test]
    fn iconless_windows_fall_back_to_rectangles() {
        // Default config: a window whose icon cannot be resolved still gets a
        // tile drawn as a plain rectangle, so no window can ever silently
        // disappear from the map (the "emacs is missing" case).
        let mut snap = Snapshot::default();
        snap.state
            .workspaces
            .workspaces
            .insert(1, ws(1, true, true));
        snap.state
            .windows
            .windows
            .insert(10, test_window(10, 1, 1, 1, 800.0, 600.0, 0.0));

        let ws = snap.state.workspaces.workspaces.get(&1).unwrap();
        let icons = Arc::new(Mutex::new(IconCache::default())); // nothing resolves
        let row = layout::build_row(ws, &snap.state.windows.windows, None, None, None);
        assert!(row.has_content(), "fallback mode keeps iconless windows");

        let cfg = Config::default();
        let mut scratch = Vec::new();
        render_into(
            &mut scratch,
            200,
            100,
            1.0,
            &cfg.appearance,
            "current",
            Some(&row),
            &[],
            &icons,
            true,
        )
        .expect("render should succeed");
        assert!(
            scratch.as_chunks::<4>().0.iter().any(|px| px[3] != 0),
            "iconless tile must draw as a plain rectangle"
        );
    }

    #[test]
    fn sub_pixel_motion_rasterizes_identically() {
        // A tile moving by well under a device pixel must produce a
        // pixel-identical frame so the commit (and the compositor
        // re-composite) is skipped entirely.
        let mut snap = Snapshot::default();
        snap.state
            .workspaces
            .workspaces
            .insert(1, ws(1, true, true));
        let mut win = test_window(10, 1, 1, 1, 300.0, 200.0, 0.0);
        win.layout.pos_in_scrolling_layout = None;
        win.layout.tile_pos_in_workspace_view = Some((100.0, 100.0));
        snap.state.windows.windows.insert(10, win);

        let cfg = Config::default();
        let icons = Arc::new(Mutex::new(IconCache::default()));
        let mut a = Vec::new();
        let mut b = Vec::new();
        for (scratch, vx) in [(&mut a, 100.0_f64), (&mut b, 100.3_f64)] {
            snap.state
                .windows
                .windows
                .get_mut(&10)
                .unwrap()
                .layout
                .tile_pos_in_workspace_view = Some((vx, 100.0));
            let ws = snap.state.workspaces.workspaces.get(&1).unwrap();
            let row = layout::build_row(ws, &snap.state.windows.windows, None, None, None);
            render_into(
                scratch,
                200,
                200,
                1.0,
                &cfg.appearance,
                "current",
                Some(&row),
                &[],
                &icons,
                false,
            )
            .unwrap();
        }
        assert_eq!(
            diff_bbox(&a, &b, 200, 200),
            None,
            "sub-pixel tile motion must not change any pixel"
        );
    }

    #[test]
    fn shapes_partially_offscreen_do_not_panic() {
        // Regression: stroke band endpoints derive from an inner rect that is
        // NOT frame-clipped; a tile hanging off the left/top edge used to
        // invert the write slice. Any placement must stay panic-free.
        let mut pm = tiny_skia::Pixmap::new(32, 32).unwrap();
        let opaque = PremulBgra {
            b: 250,
            g: 180,
            r: 137,
            a: 255,
        };
        let blended = PremulBgra {
            b: 126,
            g: 127,
            r: 158,
            a: 178,
        };
        for (x, y, w, h, r) in [
            (-8, -4, 20, 16, 2),
            (-10, 30, 40, 10, 2),
            (28, 28, 20, 20, 4),
            (-20, -20, 100, 100, 3),
            // Thinner than the stroke: no inner region must exist.
            (5, 5, 2, 20, 0),
            (5, 5, 1, 1, 2),
        ] {
            stroke_rounded(&mut pm, (x, y, w, h), r, 2, opaque, None);
            fill_rounded(&mut pm, (x, y, w, h), r, blended, None);
            // Clipped variants (all-mode row clipping) too.
            stroke_rounded(&mut pm, (x, y, w, h), r, 2, opaque, Some((4, 4, 24, 24)));
            fill_rounded(&mut pm, (x, y, w, h), r, blended, Some((4, 4, 24, 24)));
        }
        assert!(pm.data().as_chunks::<4>().0.iter().any(|p| p[3] != 0));
    }

    #[test]
    fn diff_bbox_tail_only_change_on_odd_width() {
        // Regression: a row that differs only in the final pixel of an
        // odd-width frame must be reported, not panic.
        let a = vec![0u8; 5 * 4 * 4];
        let mut b = a.clone();
        b[3 * 20 + 4 * 4] = 255; // pixel (4, 3): last pixel of row 3
        assert_eq!(diff_bbox(&a, &b, 5, 4), Some((4, 3, 1, 1)));
    }

    #[test]
    fn diff_bbox_tail_block_diff_beats_earlier_block() {
        // Regression: the tail beyond the last 128-byte block is the
        // rightmost region; a diff there must win over any earlier block
        // even when the last full block also differs.
        for w in [33u32, 100] {
            let stride = w as usize * 4;
            let a = vec![7u8; stride];
            let mut b = a.clone();
            b[1] ^= 0x55; // early byte
            b[stride / 2] ^= 0x66; // inside the last full block
            b[stride - 2] ^= 0x77; // tail region (stride % 128 > 0)
            let want_x1 = (stride - 2) / 4;
            assert_eq!(
                diff_bbox(&a, &b, w, 1),
                Some((0, 0, (want_x1 + 1) as u32, 1)),
                "width {w}"
            );
        }
    }

    #[test]
    fn diff_bbox_scattered_row_diffs() {
        // Regression: two separated change clusters in one row (a focus
        // switch between two tiles) must both fall inside the bbox. A
        // galloping/early-exit search finds only the first cluster's local
        // boundary and would under-report the damage.
        let a = vec![0u8; 16 * 4 * 2];
        let mut b = a.clone();
        // pixels 1 and 14 of row 1
        b[64 + 4 + 2] = 9;
        b[64 + 14 * 4 + 1] = 7;
        assert_eq!(diff_bbox(&a, &b, 16, 2), Some((1, 1, 14, 1)));
    }

    #[test]
    fn diff_bbox_is_none_for_identical_frames() {
        let a = vec![0u8; 4 * 4 * 4];
        let b = a.clone();
        assert_eq!(diff_bbox(&a, &b, 4, 4), None);
    }

    #[test]
    fn diff_bbox_finds_the_changed_region() {
        let a = vec![0u8; 4 * 4 * 4];
        let mut b = a.clone();
        // Change a single pixel in the middle of a 4x4 frame.
        b[2 * 16 + 2 * 4 + 3] = 255;
        assert_eq!(diff_bbox(&a, &b, 4, 4), Some((2, 2, 1, 1)));

        // Change pixels at two corners: the bbox spans both.
        b[0] = 1;
        b[3 * 16 + 3 * 4 + 2] = 1;
        assert_eq!(diff_bbox(&a, &b, 4, 4), Some((0, 0, 4, 4)));
    }

    #[test]
    fn diff_bbox_is_full_for_missing_or_resized_previous_frame() {
        let next = vec![7u8; 4 * 4 * 4];
        assert_eq!(diff_bbox(&[], &next, 4, 4), Some((0, 0, 4, 4)));
        assert_eq!(diff_bbox(&[0u8; 8], &next, 4, 4), Some((0, 0, 4, 4)));
    }
}
