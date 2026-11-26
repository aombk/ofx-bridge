//! Regions of definition and interest: rectangles in OFX canonical coordinates (pixels at render
//! scale 1) and in pixels, and how much padding an input gets.
//!
//! FilmCraft's working picture has the clip's frame size and can't grow, so the helper keeps
//! the output inside that frame. What it can do is honour a plug-in's regions: an output region
//! of definition smaller than the frame shrinks the render window (the rest is transparent), and
//! an input region of interest beyond the frame gets an input padded with transparent pixels,
//! instead of an image whose bounds say less than the plug-in asked for.

/// Coordinates beyond this are treated as infinite (OFX's `kOfxFlagInfiniteMax` and friends).
const LIMIT: f64 = (1u32 << 30) as f64;

/// An input is padded by at most this many pixels on each side, and by no more than its own
/// larger side.
pub const MAX_PADDING: i32 = 4096;

/// `[x1, y1, x2, y2]` pixels → canonical coordinates at `scale`.
pub fn to_canonical(b: [i32; 4], scale: [f64; 2]) -> [f64; 4] {
    let (sx, sy) = (sane_scale(scale[0]), sane_scale(scale[1]));
    [f64::from(b[0]) / sx, f64::from(b[1]) / sy, f64::from(b[2]) / sx, f64::from(b[3]) / sy]
}

/// Canonical coordinates → the pixels they cover at `scale` (rounded outwards, infinite edges
/// clamped). `None` for NaN.
pub fn to_pixels(c: [f64; 4], scale: [f64; 2]) -> Option<[i32; 4]> {
    if c.iter().any(|v| v.is_nan()) {
        return None;
    }
    let (sx, sy) = (sane_scale(scale[0]), sane_scale(scale[1]));
    let px = |v: f64, s: f64, up: bool| -> i32 {
        let v = (v * s).clamp(-LIMIT, LIMIT);
        (if up { v.ceil() } else { v.floor() }) as i32
    };
    Some([px(c[0], sx, false), px(c[1], sy, false), px(c[2], sx, true), px(c[3], sy, true)])
}

/// The pixels (at `scale`) of a region of definition `rod` in canonical coordinates, with its
/// infinite edges (`kOfxFlagInfiniteMin` / `…Max`, or anything as far) replaced by the edges of
/// `within`, the inputs' bounds in pixels. An infinite region of definition (the SDK's noise
/// generator, "I can draw anywhere") says the plug-in isn't bounded, not that the host should grow
/// the picture as far as it can: FilmCraft takes it as the picture, as hosts take it as the
/// project's format. Without inputs, as [`to_pixels`]. `None` for NaN.
pub fn bounded(rod: [f64; 4], scale: [f64; 2], within: Option<[i32; 4]>) -> Option<[i32; 4]> {
    let px = to_pixels(rod, scale)?;
    let Some(w) = within else { return Some(px) };
    let edge = |i: usize| if rod[i].abs() < LIMIT { px[i] } else { w[i] };
    Some([edge(0), edge(1), edge(2), edge(3)])
}

fn sane_scale(s: f64) -> f64 {
    if s.is_finite() && s > 0.0 { s.clamp(1e-3, 1e3) } else { 1.0 }
}

/// The overlap of two rectangles, `None` when they don't overlap.
pub fn intersect(a: [i32; 4], b: [i32; 4]) -> Option<[i32; 4]> {
    let r = [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])];
    (r[0] < r[2] && r[1] < r[3]).then_some(r)
}

/// The bounds an input covering `frame` gets for a region of interest `roi`: the frame, grown
/// towards the region where it reaches beyond the frame, within [`MAX_PADDING`].
pub fn padded(frame: [i32; 4], roi: [i32; 4]) -> [i32; 4] {
    let w = i64::from(frame[2]) - i64::from(frame[0]);
    let h = i64::from(frame[3]) - i64::from(frame[1]);
    if w <= 0 || h <= 0 || roi[0] >= roi[2] || roi[1] >= roi[3] {
        return frame;
    }
    let pad = i64::from(MAX_PADDING).min(w.max(h));
    let grow = |edge: i32, want: i32, outwards: i64| -> i32 {
        let (edge, want) = (i64::from(edge), i64::from(want));
        let by = ((want - edge) * outwards).clamp(0, pad);
        (edge + by * outwards).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    };
    [grow(frame[0], roi[0], -1), grow(frame[1], roi[1], -1), grow(frame[2], roi[2], 1), grow(frame[3], roi[3], 1)]
}

/// A rectangle of rows in two pitched buffers: `rows` rows of `width` bytes, from `src_offset`
/// (rows `src_pitch` bytes apart) to `dst_offset` (rows `dst_pitch` apart).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect2d {
    pub src_offset: usize,
    pub src_pitch: usize,
    pub dst_offset: usize,
    pub dst_pitch: usize,
    pub width: usize,
    pub rows: usize,
}

impl Rect2d {
    /// Whether the rows lie inside a source of `src_len` and a destination of `dst_len` bytes.
    pub fn fits(&self, src_len: usize, dst_len: usize) -> bool {
        let end = |offset: usize, pitch: usize| -> Option<usize> {
            if self.rows == 0 || self.width == 0 {
                return Some(offset);
            }
            (self.width <= pitch).then_some(())?;
            offset.checked_add(pitch.checked_mul(self.rows - 1)?)?.checked_add(self.width)
        };
        end(self.src_offset, self.src_pitch).is_some_and(|e| e <= src_len) && end(self.dst_offset, self.dst_pitch).is_some_and(|e| e <= dst_len)
    }

    /// Where a float RGBA picture covering `inner` (rows `inner_row` bytes apart) goes in one
    /// covering `outer` (rows `outer_row` apart), bottom rows first; `None` when `inner` isn't
    /// inside `outer`.
    pub fn placed(inner: [i32; 4], inner_row: usize, outer: [i32; 4], outer_row: usize) -> Option<Rect2d> {
        if inner[0] < outer[0] || inner[1] < outer[1] || inner[2] > outer[2] || inner[3] > outer[3] || inner[0] > inner[2] || inner[1] > inner[3] {
            return None;
        }
        let d = |a: i32, b: i32| usize::try_from(i64::from(a) - i64::from(b)).ok();
        let (dx, dy, w, h) = (d(inner[0], outer[0])?, d(inner[1], outer[1])?, d(inner[2], inner[0])?, d(inner[3], inner[1])?);
        Some(Rect2d {
            src_offset: 0,
            src_pitch: inner_row,
            dst_offset: dy.checked_mul(outer_row)?.checked_add(dx.checked_mul(16)?)?,
            dst_pitch: outer_row,
            width: w.checked_mul(16)?,
            rows: h,
        })
    }
}

/// Part of a picture: `rows` rows from row `row` (bottom first), `cols` pixels from column `col`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub row: usize,
    pub rows: usize,
    pub col: usize,
    pub cols: usize,
}

/// The parts of a picture covering `bounds` that lie outside `window` (at most four: below,
/// above, left and right of it).
pub fn outside(bounds: [i32; 4], window: [i32; 4]) -> Vec<Span> {
    let span = |a: i32, b: i32| usize::try_from(i64::from(a) - i64::from(b)).unwrap_or(0);
    let (w, h) = (span(bounds[2], bounds[0]), span(bounds[3], bounds[1]));
    let all = Span { row: 0, rows: h, col: 0, cols: w };
    let Some(r) = intersect(bounds, window) else { return if w > 0 && h > 0 { vec![all] } else { Vec::new() } };
    let (r0, r1, c0, c1) = (span(r[1], bounds[1]), span(r[3], bounds[1]), span(r[0], bounds[0]), span(r[2], bounds[0]));
    [
        Span { row: 0, rows: r0, col: 0, cols: w },
        Span { row: r1, rows: h.saturating_sub(r1), col: 0, cols: w },
        Span { row: r0, rows: r1 - r0, col: 0, cols: c0 },
        Span { row: r0, rows: r1 - r0, col: c1, cols: w.saturating_sub(c1) },
    ]
    .into_iter()
    .filter(|s| s.rows > 0 && s.cols > 0)
    .collect()
}

/// Clears the pixels of a float RGBA picture (rows `row` bytes apart, covering `bounds`)
/// outside `window`.
pub fn clear_outside(bytes: &mut [u8], row: usize, bounds: [i32; 4], window: [i32; 4]) {
    let w = usize::try_from(i64::from(bounds[2]) - i64::from(bounds[0])).unwrap_or(0);
    let h = usize::try_from(i64::from(bounds[3]) - i64::from(bounds[1])).unwrap_or(0);
    let inside = intersect(bounds, window);
    let span = |a: i32, b: i32| usize::try_from(i64::from(a) - i64::from(b)).unwrap_or(0);
    for y in 0..h {
        let Some(line) = bytes.get_mut(y.saturating_mul(row)..y.saturating_mul(row).saturating_add(w * 16)) else { return };
        let py = i64::from(bounds[1]) + y as i64;
        match inside {
            Some(r) if py >= i64::from(r[1]) && py < i64::from(r[3]) => {
                let (x0, x1) = (span(r[0], bounds[0]), span(r[2], bounds[0]));
                line.get_mut(..x0 * 16).into_iter().for_each(|b| b.fill(0));
                line.get_mut(x1 * 16..).into_iter().for_each(|b| b.fill(0));
            }
            _ => line.fill(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_and_pixel_rectangles() {
        assert_eq!(to_canonical([0, 0, 960, 540], [0.5, 0.5]), [0.0, 0.0, 1920.0, 1080.0]);
        assert_eq!(to_pixels([0.0, 0.0, 1920.0, 1080.0], [0.5, 0.5]), Some([0, 0, 960, 540]));
        assert_eq!(to_pixels([-0.5, 0.2, 10.1, 9.9], [1.0, 1.0]), Some([-1, 0, 11, 10]), "rounded outwards");
        assert_eq!(to_pixels([-f64::MAX, f64::NEG_INFINITY, f64::MAX, f64::INFINITY], [1.0, 1.0]), Some([-(1 << 30), -(1 << 30), 1 << 30, 1 << 30]));
        assert_eq!(to_pixels([f64::NAN, 0.0, 1.0, 1.0], [1.0, 1.0]), None);
        // a broken scale is taken as 1
        assert_eq!(to_canonical([0, 0, 4, 4], [0.0, f64::NAN]), [0.0, 0.0, 4.0, 4.0]);
    }

    #[test]
    fn infinite_edges_take_the_inputs_bounds() {
        let inf = [f64::from(i32::MIN), -2_147_483_647.0, 2_147_483_647.0, f64::INFINITY];
        let frame = Some([0, 0, 480, 270]);
        // at a quarter scale the infinite edges are within the pixel limits: still infinite
        assert_eq!(bounded(inf, [0.25, 0.25], frame), frame, "a generator's infinite region is the picture");
        assert_eq!(bounded(inf, [1.0, 1.0], frame), frame);
        let glow = [-80.0, -80.0, 2_147_483_647.0, 1160.0];
        assert_eq!(bounded(glow, [0.25, 0.25], frame), Some([-20, -20, 480, 290]), "finite edges stay");
        assert_eq!(bounded(inf, [1.0, 1.0], None), to_pixels(inf, [1.0, 1.0]), "no inputs: as before");
        assert_eq!(bounded([f64::NAN, 0.0, 1.0, 1.0], [1.0, 1.0], frame), None);
    }

    #[test]
    fn overlaps() {
        assert_eq!(intersect([0, 0, 10, 10], [5, -5, 20, 5]), Some([5, 0, 10, 5]));
        assert_eq!(intersect([0, 0, 10, 10], [10, 0, 20, 10]), None);
        assert_eq!(intersect([0, 0, 10, 10], [3, 3, 3, 9]), None);
    }

    #[test]
    fn inputs_grow_towards_the_region_of_interest_within_limits() {
        let frame = [0, 0, 100, 50];
        assert_eq!(padded(frame, [10, 10, 20, 20]), frame, "a region inside the frame needs nothing");
        assert_eq!(padded(frame, [-8, -4, 108, 54]), [-8, -4, 108, 54], "a blur's margin");
        assert_eq!(padded(frame, [-8, 20, 50, 30]), [-8, 0, 100, 50], "only where it reaches beyond");
        assert_eq!(padded(frame, [i32::MIN, i32::MIN, i32::MAX, i32::MAX]), [-100, -100, 200, 150], "at most the larger side");
        assert_eq!(padded([0, 0, 10_000, 10], [-1 << 20, 0, 10, 10]), [-MAX_PADDING, 0, 10_000, 10]);
        assert_eq!(padded(frame, [5, 5, 5, 5]), frame, "an empty region");
        assert_eq!(padded([0, 0, 0, 0], [-5, -5, 5, 5]), [0, 0, 0, 0]);
    }

    #[test]
    fn spans_outside_a_window_and_placed_rectangles() {
        let b = [0, 0, 10, 6];
        let all = |v: Vec<Span>| v.iter().map(|s| s.rows * s.cols).sum::<usize>();
        // a window in the middle: below, above, left, right; 60 - 12 pixels
        let spans = outside(b, [2, 1, 6, 4]);
        assert_eq!(spans.len(), 4);
        assert_eq!(all(spans), 60 - 12);
        assert_eq!(outside(b, b), Vec::new(), "nothing outside the whole picture");
        assert_eq!(outside(b, [20, 20, 30, 30]), vec![Span { row: 0, rows: 6, col: 0, cols: 10 }], "a window elsewhere: everything");
        assert_eq!(outside([0, 0, 0, 0], [0, 0, 1, 1]), Vec::new());
        assert_eq!(all(outside([-4, -2, 6, 4], [0, 0, 2, 2])), 60 - 4, "negative origins");
        // a 4×2 picture at (-1, -1) in a 6×4 one: one row up, one pixel in
        let r = Rect2d::placed([0, 0, 4, 2], 64, [-1, -1, 5, 3], 96).unwrap();
        assert_eq!(r, Rect2d { src_offset: 0, src_pitch: 64, dst_offset: 96 + 16, dst_pitch: 96, width: 64, rows: 2 });
        assert!(r.fits(128, 384));
        assert!(!r.fits(127, 384) && !r.fits(128, 96 + 16 + 96 + 63));
        assert_eq!(Rect2d::placed([0, 0, 7, 2], 112, [-1, -1, 5, 3], 96), None, "wider than the outer picture");
        // hostile pitches and sizes never overflow
        let huge = Rect2d { src_offset: usize::MAX, src_pitch: usize::MAX, dst_offset: 0, dst_pitch: 16, width: 16, rows: usize::MAX };
        assert!(!huge.fits(usize::MAX, usize::MAX));
        let narrow = Rect2d { src_offset: 0, src_pitch: 8, dst_offset: 0, dst_pitch: 16, width: 16, rows: 2 };
        assert!(!narrow.fits(1 << 20, 1 << 20), "rows wider than their pitch");
    }

    #[test]
    fn output_outside_the_window_is_cleared() {
        // 3x2 picture, every byte 1; keep the middle pixel of the top row.
        let mut px = vec![1u8; 3 * 2 * 16];
        clear_outside(&mut px, 48, [0, 0, 3, 2], [1, 1, 2, 2]);
        let set: Vec<usize> = (0..6).filter(|i| px[i * 16..i * 16 + 16].iter().all(|b| *b == 1)).collect();
        assert_eq!(set, vec![4]);
        let mut px = vec![1u8; 16];
        clear_outside(&mut px, 16, [0, 0, 1, 1], [5, 5, 6, 6]);
        assert!(px.iter().all(|b| *b == 0));
        clear_outside(&mut [0u8; 4], 16, [0, 0, 1, 1], [0, 0, 1, 1]);
    }
}
