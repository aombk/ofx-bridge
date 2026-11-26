//! Colour: what EffectCraft's pixel values mean, and what OFX plug-ins are told.
//!
//! EffectCraft's frames hold the project's working values. Without colour management (the
//! default project) they are display-referred sRGB-encoded values (Rec. 709 primaries); with
//! Project Settings ▸ Linearize Working Space they are linear light. The helper protocol doesn't
//! say which, so the helper assumes the default and `EFFECTCRAFT_OFX_LINEAR=1` says the project
//! is linear.
//!
//! Plug-ins without OFX 1.5 colour management get the working values as they are. Colour-managed
//! ones are offered the native config's Core style (Basic to Basic-only plug-ins); each input is
//! sent in the first colourspace of the plug-in's preferences that the helper can make (the sRGB
//! encoding or linear light, Rec. 709 primaries, or raw), else in the working values, and the
//! output is converted back from the colourspace the plug-in says it made.

use ofx_protocol::{ColourStyle, InstanceColour, NATIVE_CONFIG, PluginInfo};

/// An encoding of Rec. 709 / sRGB primaries the helper converts between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    /// The sRGB transfer function (`srgb_tx`, `ofx_display_sdr`).
    Srgb,
    /// Linear light (`lin_rec709_srgb`, `ofx_scene_linear`).
    Linear,
    /// Not colour (`ofx_raw`): never converted.
    Raw,
}

/// The working values' encoding.
pub fn working() -> Encoding {
    if std::env::var("EFFECTCRAFT_OFX_LINEAR").is_ok_and(|v| v == "1") { Encoding::Linear } else { Encoding::Srgb }
}

/// The colour management an instance of `info` gets (`None`: the plug-in has none).
pub fn instance(info: &PluginInfo) -> Option<InstanceColour> {
    let style = match info.colour.style {
        ColourStyle::None => return None,
        ColourStyle::Basic => ColourStyle::Basic,
        _ => ColourStyle::Core,
    };
    // a plug-in listing configs must know the native one
    if !info.colour.configs.is_empty() && !info.colour.configs.iter().any(|c| c == NATIVE_CONFIG) {
        return None;
    }
    let display = if style == ColourStyle::Basic { "ofx_display_sdr" } else { "srgb_display" };
    Some(InstanceColour { style, config: NATIVE_CONFIG.into(), display: display.into() })
}

/// The name an encoding goes by under `style`.
pub fn name(e: Encoding, style: ColourStyle) -> &'static str {
    match (e, style) {
        (Encoding::Srgb, ColourStyle::Basic) => "ofx_display_sdr",
        (Encoding::Linear, ColourStyle::Basic) => "ofx_scene_linear",
        (Encoding::Raw, ColourStyle::Basic) => "ofx_raw",
        (Encoding::Srgb, _) => "srgb_tx",
        (Encoding::Linear, _) => "lin_rec709_srgb",
        (Encoding::Raw, _) => "Raw",
    }
}

/// The encoding a colourspace name stands for, among those the helper makes (names, aliases and
/// roles of the native config, without regard to case).
pub fn parse(name: &str) -> Option<Encoding> {
    let n = name.trim().to_ascii_lowercase();
    match n.as_str() {
        "srgb_tx"
        | "srgb - texture"
        | "srgb encoded rec.709 (srgb)"
        | "srgb_texture"
        | "srgb_display"
        | "srgb - display"
        | "ofx_display_sdr"
        | "color_picking"
        | "matte_paint"
        | "texture_paint" => Some(Encoding::Srgb),
        "lin_rec709_srgb" | "linear rec.709 (srgb)" | "lin_rec709" | "lin_srgb" | "srgb - linear" | "ofx_scene_linear" | "scene_linear" | "rendering" => {
            Some(Encoding::Linear)
        }
        "raw" | "ofx_raw" | "data" => Some(Encoding::Raw),
        _ => None,
    }
}

/// The encoding to send an input in: the first preference the helper can make, else the working
/// values.
pub fn pick(preferred: &[String], working: Encoding) -> Encoding {
    preferred.iter().find_map(|n| parse(n)).unwrap_or(working)
}

fn srgb_to_linear(v: f32) -> f32 {
    let a = v.abs();
    let l = if a <= 0.040_45 { a / 12.92 } else { ((a + 0.055) / 1.055).powf(2.4) };
    l.copysign(v)
}

fn linear_to_srgb(v: f32) -> f32 {
    let a = v.abs();
    let e = if a <= 0.003_130_8 { a * 12.92 } else { 1.055 * a.powf(1.0 / 2.4) - 0.055 };
    e.copysign(v)
}

/// Converts premultiplied pixels from one encoding to another (on straight colour; raw is never
/// converted). Values beyond 0–1 keep their sign and extend the curve.
pub fn convert(pixels: &mut [[f32; 4]], from: Encoding, to: Encoding) {
    let f: fn(f32) -> f32 = match (from, to) {
        (Encoding::Srgb, Encoding::Linear) => srgb_to_linear,
        (Encoding::Linear, Encoding::Srgb) => linear_to_srgb,
        _ => return,
    };
    for p in pixels {
        let a = p[3];
        if a <= 0.0 {
            continue;
        }
        for c in &mut p[..3] {
            *c = f(*c / a) * a;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions_round_trip_on_straight_colour() {
        let mut px = vec![[0.25, 0.5, 0.1, 0.5], [0.0, 0.0, 0.0, 0.0], [2.0, -0.1, 0.9, 1.0]];
        let before = px.clone();
        convert(&mut px, Encoding::Srgb, Encoding::Linear);
        assert!(px[0][0] < before[0][0], "linear values of mid-greys are darker");
        assert_eq!(px[0][3], 0.5);
        convert(&mut px, Encoding::Linear, Encoding::Srgb);
        for (a, b) in px.iter().zip(&before) {
            for c in 0..4 {
                assert!((a[c] - b[c]).abs() < 1e-5, "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn preferences_pick_what_the_helper_makes() {
        let prefs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(pick(&prefs(&["ACEScg", "lin_rec709_srgb"]), Encoding::Srgb), Encoding::Linear);
        assert_eq!(pick(&prefs(&["ACEScg"]), Encoding::Srgb), Encoding::Srgb);
        assert_eq!(pick(&prefs(&["OFX_DISPLAY_SDR"]), Encoding::Linear), Encoding::Srgb);
    }
}
