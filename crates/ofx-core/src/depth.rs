//! Pixel depths: FilmCraft always sends and receives RGBA 32-bit float; plug-ins that only take
//! 8-bit, 16-bit or half-float pictures get theirs converted around the render.

/// A pixel depth a plug-in renders at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    Float,
    Half,
    Short,
    Byte,
}

impl Depth {
    /// FilmCraft's order of preference.
    const PREFERENCE: [Depth; 4] = [Depth::Float, Depth::Half, Depth::Short, Depth::Byte];

    pub fn ofx_name(self) -> &'static str {
        match self {
            Depth::Float => "OfxBitDepthFloat",
            Depth::Half => "OfxBitDepthHalf",
            Depth::Short => "OfxBitDepthShort",
            Depth::Byte => "OfxBitDepthByte",
        }
    }

    /// Bytes per component.
    pub fn component_bytes(self) -> usize {
        match self {
            Depth::Float => 4,
            Depth::Half | Depth::Short => 2,
            Depth::Byte => 1,
        }
    }

    /// Bytes per RGBA pixel.
    pub fn pixel_bytes(self) -> usize {
        self.component_bytes() * 4
    }

    /// The best depth among those a plug-in supports (`kOfxImageEffectPropSupportedPixelDepths`).
    /// A plug-in that lists none is taken to do float, as before; `None` when it lists only
    /// depths FilmCraft can't convert to.
    pub fn pick(supported: &[String]) -> Option<Depth> {
        if supported.is_empty() {
            return Some(Depth::Float);
        }
        Self::PREFERENCE.into_iter().find(|d| supported.iter().any(|s| s == d.ofx_name()))
    }
}

/// Largest finite half-float.
const HALF_MAX: f32 = 65504.0;

/// `[0, 1]` → `0..=max`, rounded; out-of-range values clamp and NaN becomes 0.
fn to_unorm(v: f32, max: f32) -> f32 {
    if v.is_nan() || v <= 0.0 {
        0.0
    } else if v >= 1.0 {
        max
    } else {
        (v * max).round()
    }
}

pub fn f32_to_u8(v: f32) -> u8 {
    to_unorm(v, 255.0) as u8
}

pub fn f32_to_u16(v: f32) -> u16 {
    to_unorm(v, 65535.0) as u16
}

pub fn u8_to_f32(v: u8) -> f32 {
    f32::from(v) / 255.0
}

pub fn u16_to_f32(v: u16) -> f32 {
    f32::from(v) / 65535.0
}

/// IEEE 754 binary16, rounded to nearest even. NaN becomes 0 and values beyond the half range
/// (infinities included) clamp to ±65504, so a plug-in never sees a non-finite value.
pub fn f32_to_f16(v: f32) -> u16 {
    let v = if v.is_nan() { 0.0 } else { v.clamp(-HALF_MAX, HALF_MAX) };
    let x = v.to_bits();
    let sign = ((x >> 16) & 0x8000) as u16;
    let exp = ((x >> 23) & 0xff) as i32;
    let mant = x & 0x007f_ffff;
    if exp == 0 {
        // Zero or an f32 subnormal: far below the smallest half.
        return sign;
    }
    let e = exp - 127 + 15;
    if e <= 0 {
        // A half subnormal (or zero): the value in units of 2^-24.
        if e < -10 {
            return sign;
        }
        let m = mant | 0x0080_0000;
        let shift = (14 - e) as u32; // 14..=24
        let mut h = m >> shift;
        let rem = m & ((1u32 << shift) - 1);
        let halfway = 1u32 << (shift - 1);
        if rem > halfway || (rem == halfway && h & 1 == 1) {
            // A carry into the exponent field gives the smallest normal, as it should.
            h += 1;
        }
        return sign | h as u16;
    }
    // Normal (the clamp keeps `e` at most 30, and 65504 rounds to itself).
    let mut h = ((e as u32) << 10) | (mant >> 13);
    let rem = mant & 0x1fff;
    if rem > 0x1000 || (rem == 0x1000 && h & 1 == 1) {
        h += 1;
    }
    sign | (h.min(0x7bff) as u16)
}

/// Binary16 → f32. Never NaN: a NaN half becomes 0 and infinities become ±65504.
pub fn f16_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = i32::from((h >> 10) & 0x1f);
    let mant = f32::from(h & 0x03ff);
    match exp {
        0 => sign * mant * 2f32.powi(-24),
        31 if mant == 0.0 => sign * HALF_MAX,
        31 => 0.0,
        _ => sign * (1.0 + mant / 1024.0) * 2f32.powi(exp - 15),
    }
}

/// The channels of a picture as a plug-in takes or draws it. FilmCraft's own are RGBA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Components {
    Rgba,
    Rgb,
    Alpha,
}

impl Components {
    pub fn ofx_name(self) -> &'static str {
        match self {
            Components::Rgba => "OfxImageComponentRGBA",
            Components::Rgb => "OfxImageComponentRGB",
            Components::Alpha => "OfxImageComponentAlpha",
        }
    }

    /// Which channels of an RGBA pixel these are.
    fn channels(self) -> &'static [usize] {
        match self {
            Components::Rgba => &[0, 1, 2, 3],
            Components::Rgb => &[0, 1, 2],
            Components::Alpha => &[3],
        }
    }

    pub fn count(self) -> usize {
        self.channels().len()
    }
}

/// Converts `width × height` RGBA f32 pixels (rows `src_row` bytes apart, little-endian) to
/// `depth`, tightly packed. Errors when `src` is too short for the size.
pub fn encode(src: &[u8], src_row: usize, width: usize, height: usize, depth: Depth) -> Result<Vec<u8>, String> {
    let in_row = width.checked_mul(16).ok_or("picture too large")?;
    let out_row = width.checked_mul(depth.pixel_bytes()).ok_or("picture too large")?;
    let out_len = out_row.checked_mul(height).ok_or("picture too large")?;
    check_len(src.len(), src_row, in_row, height, "input")?;
    let mut out = vec![0u8; out_len];
    if out_row == 0 {
        return Ok(out);
    }
    for (y, dst) in out.chunks_exact_mut(out_row).enumerate() {
        let start = y.saturating_mul(src_row);
        let Some(line) = src.get(start..start.saturating_add(in_row)) else { return Err("input too short".into()) };
        let values = line.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b));
        match depth {
            Depth::Float => dst.copy_from_slice(line),
            Depth::Half => dst.as_chunks_mut::<2>().0.iter_mut().zip(values).for_each(|(d, v)| *d = f32_to_f16(v).to_le_bytes()),
            Depth::Short => dst.as_chunks_mut::<2>().0.iter_mut().zip(values).for_each(|(d, v)| *d = f32_to_u16(v).to_le_bytes()),
            Depth::Byte => dst.iter_mut().zip(values).for_each(|(d, v)| *d = f32_to_u8(v)),
        }
    }
    Ok(out)
}

/// Most bytes one prepared input may take (a plug-in asking for a huge region of interest gets
/// less).
pub const MAX_PREPARED_BYTES: usize = 1 << 30;

/// A float RGBA picture as the plug-in takes it: `src` (rows `src_row` bytes apart) covers
/// `src_bounds`; the result covers `bounds`, transparent where `src` has no pixels, at `depth`,
/// with the channels of `comps`, rows tightly packed. Returns the bytes and the row length.
pub fn prepare(src: &[u8], src_row: usize, src_bounds: [i32; 4], bounds: [i32; 4], depth: Depth, comps: Components) -> Result<(Vec<u8>, usize), String> {
    let span = |b: [i32; 4], i: usize| usize::try_from(i64::from(b[i + 2]) - i64::from(b[i])).unwrap_or(0);
    let (sw, sh) = (span(src_bounds, 0), span(src_bounds, 1));
    let (w, h) = (span(bounds, 0), span(bounds, 1));
    check_len(src.len(), src_row, sw.checked_mul(16).ok_or("picture too large")?, sh, "input")?;
    let px = comps.count() * depth.component_bytes();
    let row = w.checked_mul(px).ok_or("picture too large")?;
    let len = row.checked_mul(h).filter(|n| *n <= MAX_PREPARED_BYTES).ok_or("picture too large")?;
    let mut out = vec![0u8; len];
    if row == 0 {
        return Ok((out, row));
    }
    // The columns of `bounds` that `src` has.
    let x0 = bounds[0].max(src_bounds[0]);
    let x1 = bounds[2].min(src_bounds[2]);
    let cols = usize::try_from(i64::from(x1) - i64::from(x0)).unwrap_or(0);
    let dx = usize::try_from(i64::from(x0) - i64::from(bounds[0])).unwrap_or(0);
    let sx = usize::try_from(i64::from(x0) - i64::from(src_bounds[0])).unwrap_or(0);
    for (y, dst) in out.chunks_exact_mut(row).enumerate() {
        let Some(sy) = usize::try_from(i64::from(bounds[1]) + y as i64 - i64::from(src_bounds[1])).ok().filter(|sy| *sy < sh) else { continue };
        if cols == 0 {
            continue;
        }
        let start = sy.saturating_mul(src_row).saturating_add(sx * 16);
        let Some(line) = src.get(start..start.saturating_add(cols * 16)) else { return Err("input too short".into()) };
        let Some(dst) = dst.get_mut(dx * px..(dx + cols) * px) else { return Err("output too short".into()) };
        for (d, p) in dst.chunks_exact_mut(px).zip(line.as_chunks::<16>().0) {
            let v = |c: usize| f32::from_le_bytes([p[c * 4], p[c * 4 + 1], p[c * 4 + 2], p[c * 4 + 3]]);
            for (k, c) in comps.channels().iter().enumerate() {
                let x = v(*c);
                match depth {
                    Depth::Float => d[k * 4..k * 4 + 4].copy_from_slice(&(if x.is_nan() { 0.0 } else { x }).to_le_bytes()),
                    Depth::Half => d[k * 2..k * 2 + 2].copy_from_slice(&f32_to_f16(x).to_le_bytes()),
                    Depth::Short => d[k * 2..k * 2 + 2].copy_from_slice(&f32_to_u16(x).to_le_bytes()),
                    Depth::Byte => d[k] = f32_to_u8(x),
                }
            }
        }
    }
    Ok((out, row))
}

/// Converts tightly packed `depth` pixels back to RGBA f32 in `dst` (rows `dst_row` bytes
/// apart). RGB pixels come out opaque. Errors when either buffer is too short.
pub fn decode(src: &[u8], width: usize, height: usize, depth: Depth, comps: Components, dst: &mut [u8], dst_row: usize) -> Result<(), String> {
    let px = comps.count().checked_mul(depth.component_bytes()).ok_or("picture too large")?;
    let in_row = width.checked_mul(px).ok_or("picture too large")?;
    let out_row = width.checked_mul(16).ok_or("picture too large")?;
    check_len(src.len(), in_row, in_row, height, "plug-in output")?;
    check_len(dst.len(), dst_row, out_row, height, "output")?;
    if in_row == 0 {
        return Ok(());
    }
    for (y, line) in src.chunks_exact(in_row).take(height).enumerate() {
        let start = y.saturating_mul(dst_row);
        let Some(out) = dst.get_mut(start..start.saturating_add(out_row)) else { return Err("output too short".into()) };
        if comps != Components::Rgba {
            for (d, s) in out.as_chunks_mut::<16>().0.iter_mut().zip(line.chunks_exact(px)) {
                let mut v = [0.0, 0.0, 0.0, 1.0f32];
                for (c, b) in comps.channels().iter().zip(s.chunks_exact(depth.component_bytes())) {
                    v[*c] = match (depth, b) {
                        (Depth::Float, &[a, b, c, d]) => f32::from_le_bytes([a, b, c, d]),
                        (Depth::Half, &[a, b]) => f16_to_f32(u16::from_le_bytes([a, b])),
                        (Depth::Short, &[a, b]) => u16_to_f32(u16::from_le_bytes([a, b])),
                        (Depth::Byte, &[a]) => u8_to_f32(a),
                        _ => 0.0,
                    };
                }
                d.as_chunks_mut::<4>().0.iter_mut().zip(v).for_each(|(d, v)| *d = v.to_le_bytes());
            }
            continue;
        }
        let pixels = out.as_chunks_mut::<4>().0.iter_mut();
        match depth {
            Depth::Float => out.copy_from_slice(line),
            Depth::Half => pixels.zip(line.as_chunks::<2>().0).for_each(|(d, s)| *d = f16_to_f32(u16::from_le_bytes(*s)).to_le_bytes()),
            Depth::Short => pixels.zip(line.as_chunks::<2>().0).for_each(|(d, s)| *d = u16_to_f32(u16::from_le_bytes(*s)).to_le_bytes()),
            Depth::Byte => pixels.zip(line).for_each(|(d, s)| *d = u8_to_f32(*s).to_le_bytes()),
        }
    }
    Ok(())
}

/// `height` rows `row` bytes apart, the last `used` bytes long, fit in `len` bytes.
fn check_len(len: usize, row: usize, used: usize, height: usize, what: &str) -> Result<(), String> {
    if height == 0 {
        return Ok(());
    }
    if row < used {
        return Err(format!("{what} rows are shorter than a row of pixels"));
    }
    let need = row.checked_mul(height - 1).and_then(|n| n.checked_add(used)).ok_or_else(|| format!("{what} too large"))?;
    if len < need {
        return Err(format!("{what} has {len} bytes, needs {need}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_deepest_supported_depth() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(Depth::pick(&[]), Some(Depth::Float));
        assert_eq!(Depth::pick(&s(&["OfxBitDepthByte"])), Some(Depth::Byte));
        assert_eq!(Depth::pick(&s(&["OfxBitDepthByte", "OfxBitDepthShort"])), Some(Depth::Short));
        assert_eq!(Depth::pick(&s(&["OfxBitDepthShort", "OfxBitDepthHalf", "OfxBitDepthByte"])), Some(Depth::Half));
        assert_eq!(Depth::pick(&s(&["OfxBitDepthByte", "OfxBitDepthFloat"])), Some(Depth::Float));
        assert_eq!(Depth::pick(&s(&["OfxBitDepthNone"])), None);
    }

    #[test]
    fn integer_depths_round_trip_and_clamp() {
        for b in 0..=255u8 {
            assert_eq!(f32_to_u8(u8_to_f32(b)), b);
        }
        for s in (0..=65535u16).step_by(7).chain([65535]) {
            assert_eq!(f32_to_u16(u16_to_f32(s)), s);
        }
        for (v, b, s) in [(-1.0, 0, 0), (2.0, 255, 65535), (f32::NAN, 0, 0), (f32::INFINITY, 255, 65535), (f32::NEG_INFINITY, 0, 0), (0.5, 128, 32768)] {
            assert_eq!(f32_to_u8(v), b, "{v}");
            assert_eq!(f32_to_u16(v), s, "{v}");
        }
    }

    #[test]
    fn half_round_trips_every_finite_value() {
        for h in 0..=u16::MAX {
            let v = f16_to_f32(h);
            assert!(!v.is_nan() && v.is_finite(), "{h:#06x} gave {v}");
            if (h >> 10) & 0x1f != 31 {
                assert_eq!(f32_to_f16(v), h, "{h:#06x} → {v}");
            }
        }
    }

    #[test]
    fn half_rounds_and_clamps() {
        assert_eq!(f32_to_f16(1.0), 0x3c00);
        assert_eq!(f32_to_f16(-2.0), 0xc000);
        assert_eq!(f32_to_f16(0.5), 0x3800);
        assert_eq!(f32_to_f16(65504.0), 0x7bff);
        assert_eq!(f32_to_f16(1e9), 0x7bff);
        assert_eq!(f32_to_f16(f32::INFINITY), 0x7bff);
        assert_eq!(f32_to_f16(f32::NEG_INFINITY), 0xfbff);
        assert_eq!(f32_to_f16(f32::NAN), 0);
        assert_eq!(f32_to_f16(2f32.powi(-24)), 1);
        assert_eq!(f32_to_f16(2f32.powi(-26)), 0);
        assert_eq!(f32_to_f16(1e-30), 0);
        // Halfway between 1 and the next half rounds to even (1); just above rounds up.
        assert_eq!(f32_to_f16(1.0 + 2f32.powi(-11)), 0x3c00);
        assert_eq!(f32_to_f16(1.0 + 3.0 * 2f32.powi(-11)), 0x3c02);
        assert_eq!(f32_to_f16(1.0 + 2f32.powi(-11) + 2f32.powi(-20)), 0x3c01);
        // Every value lands within half a unit in the last place.
        for i in 0..10_000 {
            let v = (i as f32 - 5000.0) * 0.0137;
            let back = f16_to_f32(f32_to_f16(v));
            assert!((back - v).abs() <= v.abs() * 2f32.powi(-11) + 2f32.powi(-25), "{v} → {back}");
        }
        assert_eq!(f16_to_f32(0x7c00), 65504.0);
        assert_eq!(f16_to_f32(0x7e00), 0.0);
    }

    fn floats(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn unfloats(b: &[u8]) -> Vec<f32> {
        b.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect()
    }

    #[test]
    fn images_convert_with_padded_rows() {
        // Two rows of one pixel, 8 bytes of padding after each row.
        let mut src = floats(&[0.0, 0.25, 1.0, 2.0]);
        src.extend([0xAA; 8]);
        src.extend(floats(&[-1.0, f32::NAN, 0.5, 1.0]));
        for depth in [Depth::Float, Depth::Half, Depth::Short, Depth::Byte] {
            let packed = encode(&src, 24, 1, 2, depth).unwrap();
            assert_eq!(packed.len(), 2 * depth.pixel_bytes());
            let mut out = vec![0xFFu8; 24 * 2];
            decode(&packed, 1, 2, depth, Components::Rgba, &mut out, 24).unwrap();
            let row0 = unfloats(&out[..16]);
            let row1 = unfloats(&out[24..40]);
            let tol = match depth {
                Depth::Byte => 0.5 / 255.0 + 1e-6,
                Depth::Short => 0.5 / 65535.0 + 1e-7,
                _ => 1e-6,
            };
            // Integer depths clamp to [0, 1]; float and half keep 2.
            let want0: [f32; 4] = if matches!(depth, Depth::Float | Depth::Half) { [0.0, 0.25, 1.0, 2.0] } else { [0.0, 0.25, 1.0, 1.0] };
            for (a, b) in row0.iter().zip(want0) {
                assert!((a - b).abs() <= tol, "{depth:?}: {row0:?}");
            }
            if depth != Depth::Float {
                assert!(row1.iter().all(|v| !v.is_nan()), "{depth:?}: {row1:?}");
                assert!((row1[2] - 0.5).abs() <= tol);
            }
            // Padding between rows is left alone.
            assert!(out[16..24].iter().all(|b| *b == 0xFF));
        }
    }

    #[test]
    fn prepared_inputs_are_padded_and_take_alpha_alone() {
        // A 2x1 picture at (0, 0); the plug-in asks for (-1, -1)..(3, 1).
        let src = floats(&[0.1, 0.2, 0.3, 0.5, 0.6, 0.7, 0.8, 1.0]);
        let (rgba, row) = prepare(&src, 32, [0, 0, 2, 1], [-1, -1, 3, 1], Depth::Float, Components::Rgba).unwrap();
        assert_eq!(row, 4 * 16);
        let v = unfloats(&rgba);
        assert!(v[..16].iter().all(|x| *x == 0.0), "the row below the picture is transparent");
        assert_eq!(&v[16..20], &[0.0; 4], "left of the picture");
        assert_eq!(&v[20..28], &[0.1, 0.2, 0.3, 0.5, 0.6, 0.7, 0.8, 1.0]);
        assert_eq!(&v[28..32], &[0.0; 4], "right of the picture");
        let (a, row) = prepare(&src, 32, [0, 0, 2, 1], [0, 0, 2, 1], Depth::Byte, Components::Alpha).unwrap();
        assert_eq!((a, row), (vec![128, 255], 2));
        let (a, _) = prepare(&src, 32, [0, 0, 2, 1], [1, 0, 2, 1], Depth::Float, Components::Alpha).unwrap();
        assert_eq!(unfloats(&a), vec![1.0], "a region inside the picture");
        // Disjoint, empty and hostile regions.
        let (a, _) = prepare(&src, 32, [0, 0, 2, 1], [10, 10, 12, 11], Depth::Half, Components::Rgba).unwrap();
        assert!(a.iter().all(|b| *b == 0));
        assert!(prepare(&src, 32, [0, 0, 2, 1], [5, 5, 5, 5], Depth::Float, Components::Rgba).unwrap().0.is_empty());
        assert!(prepare(&src, 32, [0, 0, 2, 1], [i32::MIN, i32::MIN, i32::MAX, i32::MAX], Depth::Float, Components::Rgba).is_err());
        assert!(prepare(&src[..20], 32, [0, 0, 2, 1], [0, 0, 2, 1], Depth::Float, Components::Rgba).is_err());
    }

    #[test]
    fn rgb_drops_alpha_on_the_way_in_and_is_opaque_on_the_way_out() {
        let src = floats(&[0.0, 0.2, 1.0, 0.5, 1.0, 0.4, 0.0, 0.0]);
        for depth in [Depth::Float, Depth::Half, Depth::Short, Depth::Byte] {
            let (rgb, row) = prepare(&src, 32, [0, 0, 2, 1], [0, 0, 2, 1], depth, Components::Rgb).unwrap();
            assert_eq!(row, 6 * depth.component_bytes(), "{depth:?}");
            let mut back = vec![0u8; 32];
            decode(&rgb, 2, 1, depth, Components::Rgb, &mut back, 32).unwrap();
            for (got, want) in unfloats(&back).iter().zip([0.0, 0.2, 1.0, 1.0, 1.0, 0.4, 0.0, 1.0]) {
                assert!((got - want).abs() < 0.004, "{depth:?}: {got} for {want}");
            }
        }
    }

    #[test]
    fn short_buffers_are_errors() {
        let src = floats(&[0.0; 8]);
        assert!(encode(&src, 16, 1, 3, Depth::Byte).is_err());
        assert!(encode(&src, 8, 1, 2, Depth::Byte).is_err());
        assert!(encode(&src, 16, usize::MAX, 2, Depth::Byte).is_err());
        let packed = encode(&src, 16, 1, 2, Depth::Byte).unwrap();
        let mut out = vec![0u8; 20];
        assert!(decode(&packed, 1, 2, Depth::Byte, Components::Rgba, &mut out, 16).is_err());
        assert!(decode(&packed[..4], 1, 2, Depth::Byte, Components::Rgba, &mut [0u8; 32], 16).is_err());
        assert!(encode(&[], 0, 0, 0, Depth::Half).unwrap().is_empty());
    }
}
