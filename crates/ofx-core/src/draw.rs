//! The OFX 1.5 Draw Suite: plug-in overlays draw lines, shapes and text into a context that
//! records them; FilmCraft paints the recording on the Program monitor. A context is live only
//! during one `kOfxInteractActionDraw` (calls outside it fail, as the suite specifies), and what
//! one draw keeps is capped ([`MAX_DRAW_ITEMS`], [`MAX_DRAW_POINTS`], [`MAX_DRAW_TEXT`]): a
//! plug-in that draws more is cut off, never allowed to grow the helper's memory without bound.

#![allow(unsafe_code)]

use std::ffi::{c_char, c_int, c_void};
use std::sync::Mutex;

use ofx_protocol::{DrawItem, Drawing, MAX_DRAW_ITEMS, MAX_DRAW_POINTS, MAX_DRAW_TEXT, Primitive, Stipple, truncate_text};

use crate::ffi::*;
use crate::guard;
use crate::handles::{self, Kind};
use crate::objects::lock;

#[derive(Default)]
struct Recorder {
    colour: [f32; 4],
    width: f32,
    stipple: Stipple,
    items: Vec<DrawItem>,
    points: usize,
    truncated: bool,
}

impl Recorder {
    /// Room for one more item of `n` points: how many of them are kept (0: none, the drawing is
    /// full).
    fn room(&mut self, n: usize) -> usize {
        if self.items.len() >= MAX_DRAW_ITEMS {
            self.truncated = true;
            return 0;
        }
        let room = MAX_DRAW_POINTS.saturating_sub(self.points).min(n);
        if room < n {
            self.truncated = true;
        }
        room
    }

    fn push(&mut self, primitive: Primitive, points: Vec<[f64; 2]>, text: String, align: i32) {
        self.points = self.points.saturating_add(points.len());
        self.items.push(DrawItem { primitive, points, colour: self.colour, width: self.width, stipple: self.stipple, text, align });
    }
}

/// A draw context: its address is the `OfxDrawContextHandle` plug-ins get.
struct DrawContext {
    rec: Mutex<Recorder>,
}

/// Runs `draw` with a fresh draw context (its handle as the argument) and returns what was drawn
/// meanwhile. The context is gone afterwards: a plug-in keeping its handle gets errors.
pub fn record<R>(draw: impl FnOnce(OfxDrawContextHandle) -> R) -> (R, Drawing) {
    let ctx = Box::new(DrawContext { rec: Mutex::new(Recorder { colour: [1.0, 1.0, 1.0, 1.0], ..Recorder::default() }) });
    let addr = ctx.as_ref() as *const DrawContext as usize;
    handles::register(addr, Kind::DrawContext);
    struct Unregister(usize);
    impl Drop for Unregister {
        fn drop(&mut self) {
            handles::unregister(self.0);
        }
    }
    let unregister = Unregister(addr);
    let r = draw(addr as OfxDrawContextHandle);
    drop(unregister);
    let rec = ctx.rec.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    (r, Drawing { items: rec.items, truncated: rec.truncated })
}

/// Runs `f` on the live context behind `h`; `kOfxStatFailed` outside a draw action.
fn with(h: OfxDrawContextHandle, f: impl FnOnce(&mut Recorder) -> OfxStatus) -> OfxStatus {
    guard(|| {
        if !handles::is_live(h as usize, Kind::DrawContext) {
            return kOfxStatFailed;
        }
        // SAFETY: registered draw-context addresses are live boxes owned by `record`, which
        // unregisters them before the box is freed; the reference lives for this call.
        let ctx = unsafe { &*(h as *const DrawContext) };
        f(&mut lock(&ctx.rec))
    })
}

/// The host's colours for overlays (`OfxStandardColour`), RGBA.
pub fn standard_colour(which: c_int) -> Option<[f32; 4]> {
    Some(match which {
        0 => [0.0, 0.0, 0.0, 1.0],   // background
        1 => [1.0, 0.85, 0.2, 1.0],  // active
        2 => [0.35, 0.75, 1.0, 1.0], // selected
        3 => [0.9, 0.9, 0.9, 1.0],   // deselected
        4 => [1.0, 1.0, 1.0, 1.0],   // marquee foreground
        5 => [0.0, 0.0, 0.0, 0.5],   // marquee background
        6 => [1.0, 1.0, 1.0, 1.0],   // text
        _ => return None,
    })
}

unsafe extern "C" fn get_colour(h: OfxDrawContextHandle, which: c_int, colour: *mut OfxRGBAColourF) -> OfxStatus {
    with(h, |_| {
        let Some([r, g, b, a]) = standard_colour(which) else { return kOfxStatErrValue };
        if colour.is_null() {
            return kOfxStatErrValue;
        }
        // SAFETY: the plug-in's non-null return location for one colour.
        unsafe { colour.write(OfxRGBAColourF { r, g, b, a }) };
        kOfxStatOK
    })
}

unsafe extern "C" fn set_colour(h: OfxDrawContextHandle, colour: *const OfxRGBAColourF) -> OfxStatus {
    if colour.is_null() {
        return kOfxStatErrValue;
    }
    // SAFETY: OFX: a pointer to one colour.
    let c = unsafe { colour.read() };
    with(h, |rec| {
        rec.colour = [c.r, c.g, c.b, c.a].map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 });
        kOfxStatOK
    })
}

unsafe extern "C" fn set_line_width(h: OfxDrawContextHandle, width: f32) -> OfxStatus {
    with(h, |rec| {
        rec.width = if width.is_finite() { width.clamp(0.0, 64.0) } else { 0.0 };
        kOfxStatOK
    })
}

unsafe extern "C" fn set_line_stipple(h: OfxDrawContextHandle, pattern: c_int) -> OfxStatus {
    with(h, |rec| {
        rec.stipple = match pattern {
            0 => Stipple::Solid,
            1 => Stipple::Dot,
            2 => Stipple::Dash,
            3 => Stipple::AltDash,
            4 => Stipple::DotDash,
            _ => return kOfxStatErrValue,
        };
        kOfxStatOK
    })
}

unsafe extern "C" fn draw(h: OfxDrawContextHandle, primitive: c_int, points: *const OfxPointD, count: c_int) -> OfxStatus {
    let (primitive, least) = match primitive {
        0 => (Primitive::Lines, 2),
        1 => (Primitive::LineStrip, 2),
        2 => (Primitive::LineLoop, 2),
        3 => (Primitive::Rectangle, 2),
        4 => (Primitive::Polygon, 3),
        5 => (Primitive::Ellipse, 2),
        _ => return kOfxStatErrValue,
    };
    let Ok(n) = usize::try_from(count) else { return kOfxStatErrValue };
    if n < least || points.is_null() {
        return kOfxStatErrValue;
    }
    let n = if matches!(primitive, Primitive::Rectangle | Primitive::Ellipse) { 2 } else { n };
    with(h, |rec| {
        // only the points that fit are read, however many the plug-in claims
        let keep = rec.room(n);
        if keep < least {
            return kOfxStatOK;
        }
        // SAFETY: OFX: `points` holds `count` points, and `keep <= count`.
        let pts = unsafe { std::slice::from_raw_parts(points, keep) };
        let pts: Vec<[f64; 2]> = pts.iter().map(|p| [p.x, p.y]).filter(|p| p[0].is_finite() && p[1].is_finite()).collect();
        if pts.len() >= least {
            rec.push(primitive, pts, String::new(), 0);
        }
        kOfxStatOK
    })
}

unsafe extern "C" fn draw_text(h: OfxDrawContextHandle, text: *const c_char, pos: *const OfxPointD, align: c_int) -> OfxStatus {
    if text.is_null() || pos.is_null() {
        return kOfxStatErrValue;
    }
    // SAFETY: OFX: a NUL-terminated UTF-8 string and one point.
    let (t, p) = unsafe { (std::ffi::CStr::from_ptr(text), pos.read()) };
    // (only the first bytes are kept, so a huge string costs no more than a short one)
    let bytes = t.to_bytes();
    let mut s = String::from_utf8_lossy(bytes.get(..bytes.len().min(MAX_DRAW_TEXT * 2)).unwrap_or_default()).into_owned();
    truncate_text(&mut s, MAX_DRAW_TEXT);
    with(h, |rec| {
        if !(p.x.is_finite() && p.y.is_finite()) {
            return kOfxStatErrValue;
        }
        if rec.room(1) == 1 && !s.is_empty() {
            rec.push(Primitive::Text, vec![[p.x, p.y]], s, align);
        }
        kOfxStatOK
    })
}

pub static DRAW_SUITE: OfxDrawSuiteV1 =
    OfxDrawSuiteV1 { getColour: get_colour, setColour: set_colour, setLineWidth: set_line_width, setLineStipple: set_line_stipple, draw, drawText: draw_text };

/// The suite as `fetchSuite` returns it.
pub fn suite() -> *const c_void {
    &DRAW_SUITE as *const _ as *const c_void
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_are_recorded_with_their_state() {
        let ((), d) = record(|ctx| {
            let red = OfxRGBAColourF { r: 1.0, g: 0.0, b: 0.0, a: 1.0 };
            // SAFETY: test calls through the suite with valid arguments.
            unsafe {
                assert_eq!(set_colour(ctx, &red), kOfxStatOK);
                assert_eq!(set_line_width(ctx, 3.0), kOfxStatOK);
                assert_eq!(set_line_stipple(ctx, 2), kOfxStatOK);
                let pts = [OfxPointD { x: 0.0, y: 0.0 }, OfxPointD { x: 10.0, y: 5.0 }, OfxPointD { x: f64::NAN, y: 1.0 }];
                assert_eq!(draw(ctx, 1, pts.as_ptr(), 3), kOfxStatOK);
                assert_eq!(draw(ctx, 4, pts.as_ptr(), 2), kOfxStatErrValue, "a polygon needs three points");
                assert_eq!(draw(ctx, 9, pts.as_ptr(), 2), kOfxStatErrValue);
                assert_eq!(draw(ctx, 0, std::ptr::null(), 2), kOfxStatErrValue);
                assert_eq!(set_line_stipple(ctx, 7), kOfxStatErrValue);
                let mut c = OfxRGBAColourF::default();
                assert_eq!(get_colour(ctx, 6, &mut c), kOfxStatOK);
                assert_eq!(get_colour(ctx, 99, &mut c), kOfxStatErrValue);
                let text = c"label";
                assert_eq!(draw_text(ctx, text.as_ptr(), &OfxPointD { x: 1.0, y: 2.0 }, 0x11), kOfxStatOK);
            }
        });
        assert!(!d.truncated);
        assert_eq!(d.items.len(), 2);
        assert_eq!(d.items[0].primitive, Primitive::LineStrip);
        assert_eq!(d.items[0].points, vec![[0.0, 0.0], [10.0, 5.0]], "non-finite points are dropped");
        assert_eq!((d.items[0].colour, d.items[0].width, d.items[0].stipple), ([1.0, 0.0, 0.0, 1.0], 3.0, Stipple::Dash));
        assert_eq!((d.items[1].text.as_str(), d.items[1].align), ("label", 0x11));
    }

    #[test]
    fn a_flood_of_primitives_is_capped() {
        let pts: Vec<OfxPointD> = (0..4096).map(|i| OfxPointD { x: f64::from(i), y: 0.0 }).collect();
        let long = std::ffi::CString::new("é".repeat(100_000)).unwrap();
        let ((), d) = record(|ctx| {
            for _ in 0..100_000 {
                // SAFETY: `pts` holds 4096 points.
                unsafe { draw(ctx, 1, pts.as_ptr(), 4096) };
            }
            // SAFETY: a valid C string and point.
            unsafe { draw_text(ctx, long.as_ptr(), &OfxPointD::default(), 0) };
        });
        assert!(d.truncated);
        assert!(d.items.len() <= MAX_DRAW_ITEMS);
        assert!(d.items.iter().map(|i| i.points.len()).sum::<usize>() <= MAX_DRAW_POINTS);
    }

    #[test]
    fn a_context_outside_its_draw_is_dead() {
        let (ctx, _) = record(|ctx| ctx);
        let pts = [OfxPointD::default(); 2];
        // SAFETY: the handle is checked before use; the points are valid.
        unsafe {
            assert_eq!(draw(ctx, 0, pts.as_ptr(), 2), kOfxStatFailed);
            assert_eq!(set_line_width(std::ptr::null_mut(), 1.0), kOfxStatFailed);
        }
        let text = c"x";
        // SAFETY: as above.
        assert_eq!(unsafe { draw_text(ctx, text.as_ptr(), &OfxPointD::default(), 0) }, kOfxStatFailed);
    }
}
