//! EffectCraft's frames as OFX images and back.
//!
//! EffectCraft's buffers are premultiplied RGBA `f32`, rows top to bottom, with layer pixel
//! (0, 0) at buffer position `origin` (padding moves it) and `scale` buffer pixels per layer
//! pixel. OFX images are the same pixels with rows bottom to top, addressed in pixel
//! coordinates whose origin is the layer's bottom-left corner at the render scale (the OFX
//! project is the layer).

use effectcraft_effects::plugin::{PluginFrame, PluginImage};

/// Where a buffer lies: its size, the buffer position of layer pixel (0, 0), the buffer pixels
/// per layer pixel and the layer's size in layer pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometry {
    pub width: u32,
    pub height: u32,
    pub origin: [f64; 2],
    pub scale: f64,
    pub layer: [f64; 2],
}

impl Geometry {
    pub fn of_frame(f: &PluginFrame) -> Geometry {
        Geometry { width: f.width, height: f.height, origin: f.origin, scale: sane_scale(f.scale), layer: f.layer_size }
    }

    /// An image EffectCraft handed over (the input at another time, another layer) on the
    /// layer `layer`.
    pub fn of_image(img: &PluginImage, layer: [f64; 2]) -> Geometry {
        Geometry { width: img.width, height: img.height, origin: img.origin, scale: sane_scale(img.scale), layer }
    }

    /// The layer's height in buffer pixels.
    fn layer_height(&self) -> i64 {
        (self.layer[1] * self.scale).round() as i64
    }

    /// The buffer's bounds in OFX pixel coordinates, `[x1, y1, x2, y2]`.
    pub fn bounds(&self) -> [i32; 4] {
        let (ox, oy) = (self.origin[0].round() as i64, self.origin[1].round() as i64);
        let hb = self.layer_height();
        let (w, h) = (i64::from(self.width), i64::from(self.height));
        let c = |v: i64| i32::try_from(v).unwrap_or(if v < 0 { i32::MIN } else { i32::MAX });
        [c(-ox), c(hb - (h - oy)), c(w - ox), c(hb + oy)]
    }

    /// The layer's own bounds (no padding) in OFX pixel coordinates.
    pub fn layer_bounds(&self) -> [i32; 4] {
        let c = |v: f64| i32::try_from(v.round() as i64).unwrap_or(0);
        [0, 0, c(self.layer[0] * self.scale), c(self.layer[1] * self.scale)]
    }

    /// A buffer position (EffectCraft's points arrive so) in OFX canonical coordinates: layer
    /// pixels from the bottom-left corner.
    pub fn canonical(&self, p: [f64; 2]) -> [f64; 2] {
        [(p[0] - self.origin[0]) / self.scale, self.layer[1] - (p[1] - self.origin[1]) / self.scale]
    }

    /// A size or offset that arrived as a point, in OFX canonical coordinates: layer pixels,
    /// measured as EffectCraft measures it, so y isn't turned.
    pub fn size(&self, p: [f64; 2]) -> [f64; 2] {
        [(p[0] - self.origin[0]) / self.scale, (p[1] - self.origin[1]) / self.scale]
    }

    pub fn pixels(&self) -> usize {
        self.width as usize * self.height as usize
    }
}

fn sane_scale(s: f64) -> f64 {
    if s.is_finite() && s > 1e-6 { s } else { 1.0 }
}

/// EffectCraft's rows (top first) as an OFX image's bytes (bottom row first).
pub fn to_ofx(pixels: &[[f32; 4]], width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let mut out = Vec::with_capacity(pixels.len() * 16);
    for row in (0..height as usize).rev() {
        if let Some(r) = pixels.get(row * w..(row + 1) * w) {
            out.extend_from_slice(bytemuck::cast_slice(r));
        }
    }
    out
}

/// [`to_ofx`] into `out` (at least `pixels.len() * 16` bytes).
pub fn to_ofx_into(pixels: &[[f32; 4]], width: u32, height: u32, out: &mut [u8]) {
    let w = width as usize;
    let row_bytes = w * 16;
    for (i, dst) in out.chunks_exact_mut(row_bytes).take(height as usize).enumerate() {
        if let Some(r) = pixels.get((height as usize - 1 - i) * w..(height as usize - i) * w) {
            dst.copy_from_slice(bytemuck::cast_slice(r));
        }
    }
}

/// An OFX image's bytes (bottom row first) into EffectCraft's rows (top first). Rows the bytes
/// don't cover are left as they are.
pub fn from_ofx(bytes: &[u8], width: u32, height: u32, out: &mut [[f32; 4]]) {
    let w = width as usize;
    let row_bytes = w * 16;
    for (i, src) in bytes.chunks_exact(row_bytes).take(height as usize).enumerate() {
        let row = height as usize - 1 - i;
        let Some(dst) = out.get_mut(row * w..(row + 1) * w) else {
            continue;
        };
        match bytemuck::try_cast_slice::<u8, [f32; 4]>(src) {
            Ok(px) => dst.copy_from_slice(px),
            // (bytes not aligned for f32: read per value)
            Err(_) => {
                for (d, s) in dst.iter_mut().zip(src.as_chunks::<16>().0) {
                    for (c, b) in d.iter_mut().zip(s.as_chunks::<4>().0) {
                        *c = f32::from_ne_bytes(*b);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_grows_the_bounds_around_the_layer() {
        let plain = Geometry { width: 100, height: 50, origin: [0.0; 2], scale: 1.0, layer: [100.0, 50.0] };
        assert_eq!(plain.bounds(), plain.layer_bounds());
        let padded = Geometry { width: 106, height: 56, origin: [3.0; 2], ..plain };
        assert_eq!(padded.bounds(), [-3, -3, 103, 53]);
        // the top-left buffer pixel of the layer is its top-left corner, OFX y up
        assert_eq!(padded.canonical([3.0, 3.0]), [0.0, 50.0]);
    }

    #[test]
    fn rows_flip_and_come_back() {
        let px: Vec<[f32; 4]> = (0..6).map(|i| [i as f32, 0.0, 0.0, 1.0]).collect();
        let bytes = to_ofx(&px, 3, 2);
        assert_eq!(f32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]), 3.0, "the bottom row comes first");
        let mut back = vec![[0.0; 4]; 6];
        from_ofx(&bytes, 3, 2, &mut back);
        assert_eq!(back, px);
        let mut into = vec![0u8; bytes.len()];
        to_ofx_into(&px, 3, 2, &mut into);
        assert_eq!(into, bytes);
    }
}
