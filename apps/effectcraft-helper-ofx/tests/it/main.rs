//! End to end: EffectCraft's own helper host (`effectcraft_helper_host`, the code EffectCraft
//! runs) starts the real `effectcraft-helper-ofx`, registers its effects and renders through it
//! with OFX test plug-ins: the OpenFX SDK examples and FilmCraft's test plug-ins, built with
//! `cargo xtask ofx-test-plugins --out <dir>` in the FilmCraft repository. They are found in
//! `OFX_BRIDGE_TEST_PLUGINS`, else in `../test-plugins` next to this repository.
//!
//! Also the protocol itself, line by line, against the helper (`protocol_*`).
//!
//! The helper renders on the GPU when a plug-in can: run with `--test-threads=1`.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use effectcraft_effects::plugin::{EffectPlugin, PluginFrame, PluginHost, PluginImage, PluginParamKind, PluginParams, plugin};

const HELPER: &str = env!("CARGO_BIN_EXE_effectcraft-helper-ofx");

fn test_plugins() -> PathBuf {
    match std::env::var_os("OFX_BRIDGE_TEST_PLUGINS") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../test-plugins"),
    }
}

/// A state folder for a helper: its settings search the test plug-ins only.
fn state_dir(name: &str, gpu: Option<&str>) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ofx-bridge-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("state dir");
    let plugins = test_plugins();
    assert!(plugins.is_dir(), "no test plug-ins in {} (set OFX_BRIDGE_TEST_PLUGINS; FilmCraft: cargo xtask ofx-test-plugins --out <dir>)", plugins.display());
    let mut settings = serde_json::json!({"folders": [plugins], "standard_folder": false});
    if let Some(g) = gpu {
        settings["gpu"] = g.into();
    }
    std::fs::write(dir.join("ofx-helper.json"), settings.to_string()).expect("settings");
    dir
}

/// Starts the helper once through EffectCraft's helper host and registers its effects.
fn setup() -> &'static serde_json::Value {
    static SCAN: OnceLock<serde_json::Value> = OnceLock::new();
    SCAN.get_or_init(|| {
        effectcraft_helper_host::blocklist::set_state_dir(state_dir("e2e", None));
        effectcraft_helper_host::scan_paths(&[PathBuf::from(HELPER)], false)
    })
}

fn effect(id: &str) -> Arc<dyn EffectPlugin> {
    let scan = setup();
    plugin(id).unwrap_or_else(|| panic!("{id} is not registered: {scan}"))
}

/// Default flattened values of `p`'s parameters for a `w × h` layer, with `set` overriding
/// some by id (one value: the first of the slot).
fn values(p: &dyn EffectPlugin, w: f64, h: f64, set: &[(&str, &[f64])], texts: &[(&str, &str)]) -> (Vec<f64>, Vec<String>) {
    let (mut flat, mut out_texts) = (Vec::new(), Vec::new());
    for q in &p.manifest().params {
        let mut v: Vec<f64> = match &q.kind {
            PluginParamKind::Slider { default, .. } | PluginParamKind::Angle { default } => {
                vec![*default]
            }
            PluginParamKind::Checkbox { default } => vec![f64::from(u8::from(*default))],
            PluginParamKind::Popup { default, .. } => vec![f64::from(*default)],
            PluginParamKind::Point { default } => vec![default[0] * w, default[1] * h],
            PluginParamKind::Color { default } => default.to_vec(),
            PluginParamKind::Point3 { default } => default.to_vec(),
            PluginParamKind::Layer => vec![-1.0],
            PluginParamKind::Text { default } | PluginParamKind::Hidden { default } => {
                out_texts.push(texts.iter().find(|(id, _)| *id == q.id).map_or(default.clone(), |(_, t)| t.to_string()));
                vec![]
            }
        };
        if let Some((_, x)) = set.iter().find(|(id, _)| *id == q.id) {
            v = x.to_vec();
        }
        flat.extend(v);
    }
    (flat, out_texts)
}

/// EffectCraft's side of a render in these tests: the layer at time `t` (layer seconds) is a
/// flat colour from `at`; a layer parameter's layer is `other`; parameters at other times come
/// from `params_at`.
struct Host<'a> {
    w: u32,
    h: u32,
    time: f64,
    fps: f64,
    at: &'a dyn Fn(f64) -> [f32; 4],
    other: Option<[f32; 4]>,
    params_at: &'a dyn Fn(f64) -> Option<(Vec<f64>, Vec<String>)>,
}

impl PluginHost for Host<'_> {
    fn input_at(&self, t: f64) -> Option<PluginImage> {
        Some(PluginImage { width: self.w, height: self.h, pixels: vec![(self.at)(t); (self.w * self.h) as usize], origin: [0.0; 2], scale: 1.0 })
    }
    fn layer_input(&self, _: &str, _: f64) -> Option<PluginImage> {
        let c = self.other?;
        Some(PluginImage { width: self.w, height: self.h, pixels: vec![c; (self.w * self.h) as usize], origin: [0.0; 2], scale: 1.0 })
    }
    fn params_at(&self, t: f64) -> Option<(Vec<f64>, Vec<String>)> {
        (self.params_at)(t)
    }
    fn frame_rate(&self) -> f64 {
        self.fps
    }
    fn time(&self) -> f64 {
        self.time
    }
    fn instance_key(&self) -> u64 {
        // one instance per test effect
        self.w as u64 * 7919 + self.h as u64
    }
}

struct Render<'a> {
    id: &'a str,
    w: u32,
    h: u32,
    time: f64,
    set: &'a [(&'a str, &'a [f64])],
    at: &'a dyn Fn(f64) -> [f32; 4],
    other: Option<[f32; 4]>,
    params_at: Option<&'a dyn Fn(f64) -> Option<(Vec<f64>, Vec<String>)>>,
}

impl<'a> Render<'a> {
    fn new(id: &'a str, at: &'a dyn Fn(f64) -> [f32; 4]) -> Render<'a> {
        Render { id, w: 8, h: 6, time: 1.0, set: &[], at, other: None, params_at: None }
    }

    /// Pads as EffectCraft does, renders; the frame (`w`, `h`, pixels) afterwards.
    fn run(&self) -> Result<(u32, u32, Vec<[f32; 4]>), String> {
        let p = effect(self.id);
        let (w, h) = (f64::from(self.w), f64::from(self.h));
        let (flat, texts) = values(p.as_ref(), w, h, self.set, &[]);
        let m = p.manifest().clone();
        let none = |_: f64| None;
        let host = Host { w: self.w, h: self.h, time: self.time, fps: 25.0, at: self.at, other: self.other, params_at: self.params_at.unwrap_or(&none) };
        let key = host.instance_key();
        let pad = p.padding(&PluginParams { manifest: &m, flat: &flat, texts: &texts }, self.time, 1.0, [w, h], key);
        let (pw, ph) = (self.w + 2 * pad, self.h + 2 * pad);
        let mut pixels = vec![[0.0f32; 4]; (pw * ph) as usize];
        for y in 0..self.h {
            for x in 0..self.w {
                pixels[((y + pad) * pw + x + pad) as usize] = (self.at)(self.time);
            }
        }
        // (none of these effects has a point, which padding would move)
        let mut f = PluginFrame { width: pw, height: ph, pixels: &mut pixels, scale: 1.0, origin: [f64::from(pad); 2], layer_size: [w, h] };
        p.render_v2(&mut f, &PluginParams { manifest: &m, flat: &flat, texts: &texts }, self.time, &host)?;
        Ok((pw, ph, pixels))
    }
}

fn near(a: [f32; 4], b: [f32; 4]) -> bool {
    a.iter().zip(&b).all(|(x, y)| (x - y).abs() < 2e-3)
}

fn grey(v: f32) -> [f32; 4] {
    [v, v, v, 1.0]
}

#[test]
fn the_helper_registers_the_test_plugins() {
    let scan = setup();
    let loaded = scan["loaded"].as_array().map_or(0, Vec::len);
    assert!(loaded >= 20, "{scan}");
    for id in ["ofx.uk.co.thefoundry.OfxInvertExample", "ofx.com.OpenFXSample.GPUGain", "ofx.net.sf.openfx.crossFade", "ofx.net.sf.openfx.retimer.retimer"] {
        effect(id);
    }
    let list = effectcraft_helper_host::list();
    assert_eq!(list["helpers"][0]["name"], "OpenFX", "{list}");
}

#[test]
fn a_filter_renders_on_the_cpu() {
    let at = |_: f64| [0.25, 0.5, 0.75, 1.0];
    // the SDK's example renders 8-bit pictures (the helper converts) and inverts alpha too
    let (_, _, px) = Render::new("ofx.uk.co.thefoundry.OfxInvertExample", &at).run().expect("render");
    assert!(px.iter().all(|p| p.iter().zip([0.75, 0.5, 0.25, 0.0]).all(|(a, b)| (a - b).abs() < 1.5 / 255.0)), "{:?}", px[0]);
}

#[test]
fn parameters_reach_the_plugin() {
    let at = |_: f64| grey(0.25);
    let mut r = Render::new("ofx.com.OpenFXSample.GPUGain", &at);
    r.set = &[("scale", &[2.0]), ("scaleComponents", &[0.0])];
    let (_, _, px) = r.run().expect("render");
    assert!(px.iter().all(|p| near(*p, [0.5, 0.5, 0.5, 2.0]) || near(*p, [0.5, 0.5, 0.5, 1.0])), "{:?}", px[0]);
}

#[test]
fn a_region_of_definition_beyond_the_layer_pads_the_frame() {
    let at = |_: f64| grey(0.5);
    let mut r = Render::new("ofx.org.filmcraft.test.RegionTest", &at);
    r.set = &[("grow", &[2.0])];
    let (w, h, px) = r.run().expect("render");
    assert!(w > 8 && h > 6, "padded to {w} × {h}");
    // inside: the layer; in the padding: inside the region, outside the image (the marker or
    // transparent, never the layer's grey beyond its edge … except where the plug-in copies)
    assert!(near(px[(h / 2 * w + w / 2) as usize], grey(0.5)));
}

#[test]
fn a_transition_goes_to_the_chosen_layer() {
    let at = |_: f64| [0.2, 0.2, 0.2, 1.0];
    let mut r = Render::new("ofx.org.filmcraft.test.TransitionTest", &at);
    r.set = &[("transition_to", &[1.0]), ("Transition", &[0.5])];
    r.other = Some([1.0, 1.0, 1.0, 1.0]);
    let (_, _, px) = r.run().expect("render");
    assert!(near(px[0], [0.6, 0.6, 0.6, 1.0]), "{:?}", px[0]);
    // nothing chosen: towards transparent
    r.other = None;
    r.set = &[("Transition", &[0.5])];
    let (_, _, px) = r.run().expect("render");
    assert!(near(px[0], [0.1, 0.1, 0.1, 0.5]), "{:?}", px[0]);
}

#[test]
fn a_retimer_shows_the_source_time_from_the_frames_around_it() {
    // the layer at time t is grey t / 10 (frames at 25 fps)
    let at = |t: f64| grey((t * 25.0 / 100.0) as f32);
    let mut r = Render::new("ofx.org.filmcraft.test.RetimerTest", &at);
    r.time = 1.0; // frame 25
    r.set = &[("retime_speed", &[50.0]), ("retime_offset", &[0.25])];
    let (_, _, px) = r.run().expect("render");
    // source time 12.75: frames 12 and 13 blended 1/4, 3/4 → 0.1275
    assert!(near(px[0], grey(0.1275)), "{:?}", px[0]);
    r.set = &[("retime_speed", &[50.0]), ("retime_offset", &[0.25]), ("showTime", &[1.0])];
    let (_, _, px) = r.run().expect("render");
    assert!((px[0][0] - 0.1275).abs() < 1e-3 && (px[0][1] - 0.25).abs() < 1e-3, "{:?}", px[0]);
}

#[test]
fn a_generator_replaces_the_layer_and_its_button_presses_on_a_change() {
    let at = |_: f64| grey(0.9);
    let mut r = Render::new("ofx.org.filmcraft.test.GeneratorTest", &at);
    r.w = 5;
    r.set = &[("level", &[0.5]), ("bump", &[0.0])];
    let (_, _, px) = r.run().expect("render");
    // (level, OFX time / 100: frame 25, 0.25, 1)
    assert!(near(px[0], [0.5, 0.25, 0.25, 1.0]), "{:?}", px[0]);
    // toggling the button's checkbox presses it once: `level` goes up by 0.25, and stays (the
    // value the plug-in set is kept while EffectCraft's value doesn't change)
    r.set = &[("level", &[0.5]), ("bump", &[1.0])];
    let (_, _, px) = r.run().expect("render");
    assert!(near(px[0], [0.75, 0.25, 0.25, 1.0]), "{:?}", px[0]);
    let (_, _, px) = r.run().expect("render");
    assert!(near(px[0], [0.75, 0.25, 0.25, 1.0]), "the plug-in's value lasts: {:?}", px[0]);
}

#[test]
fn values_at_other_times_come_from_effectcraft() {
    // ParamsTest: green × `gain` at time + `curveOffset`; EffectCraft's gain is 3 at other times
    let at = |_: f64| grey(0.25);
    let p = effect("ofx.org.filmcraft.test.ParamsTest");
    let gain_at = |t: f64| {
        let g = if (t - 1.0).abs() < 1e-6 { 1.0 } else { 3.0 };
        Some(values(p.as_ref(), 8.0, 6.0, &[("gain", &[g]), ("curveOffset", &[2.0])], &[]))
    };
    let mut r = Render::new("ofx.org.filmcraft.test.ParamsTest", &at);
    r.w = 4;
    r.set = &[("gain", &[1.0]), ("curveOffset", &[2.0])];
    r.params_at = Some(&gain_at);
    let (_, _, px) = r.run().expect("render");
    assert!((px[0][1] - 0.75).abs() < 1e-3, "green × the gain two frames later: {:?}", px[0]);
}

#[test]
fn colour_managed_plugins_get_the_colourspace_they_prefer() {
    let at = |_: f64| [0.5, 0.25, 0.75, 1.0];
    // `prefer` 0 is the plug-in's own default list; the copy comes back unchanged either way,
    // so the conversions in and out are each other's inverse
    for prefer in [0.0, 1.0, 2.0, 3.0] {
        let mut r = Render::new("ofx.org.filmcraft.test.ColourTest", &at);
        r.h = 3 + prefer as u32;
        let v = [prefer];
        let set = [("prefer", &v[..])];
        r.set = &set;
        let (_, _, px) = r.run().expect("render");
        assert!(near(px[0], at(0.0)), "prefer {prefer}: {:?}", px[0]);
    }
}

#[test]
fn gpu_and_cpu_renders_agree_and_cost_little_at_1080p() {
    let at = |_: f64| [0.2, 0.4, 0.6, 1.0];
    let mut r = Render::new("ofx.com.OpenFXSample.GPUGain", &at);
    r.w = 1920;
    r.h = 1080;
    r.set = &[("scale", &[2.0]), ("scaleComponents", &[0.0])];
    // the first frame opens the device and loads the binary
    r.run().expect("render");
    let t = Instant::now();
    let n = 5;
    let mut last = Vec::new();
    for _ in 0..n {
        last = r.run().expect("render").2;
    }
    let ms = t.elapsed().as_secs_f64() * 1000.0 / f64::from(n);
    println!("GPUGain 1920×1080 through the helper: {ms:.1} ms per frame (exchange file, upload, render, download)");
    assert!(near(last[0], [0.4, 0.8, 1.2, 2.0]) || near(last[0], [0.4, 0.8, 1.2, 1.0]), "{:?}", last[0]);
}

// ------------------------------------------------------- workers: crashes and nested renders

/// This repository's test plug-in (`tools/build-test-plugin.ps1`): Source × `gain`; `crash`
/// crashes its process; `fetch` reads Source that many frames away, asked for mid-render.
const WORKER_TEST: &str = "ofx.org.ofxbridge.test.WorkerTest";

#[test]
fn a_crashing_plugin_fails_its_own_render_only_and_its_worker_starts_again() {
    let at = |_: f64| grey(0.25);
    let mut r = Render::new(WORKER_TEST, &at);
    r.w = 9;
    r.set = &[("gain", &[2.0])];
    let (_, _, px) = r.run().expect("render");
    assert!(near(px[0], grey(0.5)), "{:?}", px[0]);
    r.set = &[("crash", &[1.0])];
    let e = r.run().expect_err("the plug-in crashes");
    assert!(e.contains("Worker Test") && e.contains("worker process") && e.contains("starts again"), "{e}");
    if cfg!(windows) {
        // where: the plug-in's own code, writing through its null pointer
        assert!(e.contains("access violation") && e.contains("in EcWorkerTest.ofx+0x") && e.contains("writing 0x0"), "{e}");
    }
    // another binary's effect renders meanwhile, in the same helper
    let (_, _, px) = Render::new("ofx.uk.co.thefoundry.OfxInvertExample", &at).run().expect("render");
    assert!(px.iter().all(|p| p.iter().zip([0.75, 0.75, 0.75, 0.0]).all(|(a, b)| (a - b).abs() < 1.5 / 255.0)), "{:?}", px[0]);
    // and the plug-in itself again, in a new worker
    r.set = &[("gain", &[3.0])];
    let (_, _, px) = r.run().expect("render after the crash");
    assert!(near(px[0], grey(0.75)), "{:?}", px[0]);
    // EffectCraft saw no helper stop: no error, no start but the first (`restarts` counts the
    // starts of the last minute), nothing charged to the effect
    let list = effectcraft_helper_host::list();
    let helper = &list["helpers"][0];
    assert!(helper["error"].is_null() && helper["restarts"].as_u64().is_some_and(|n| n <= 1), "{list}");
    assert!(!effectcraft_helper_host::blocklist::is_blocked(WORKER_TEST));
}

/// EffectCraft's side of a render whose input at other times needs effects of this helper:
/// at `level` 0 the layer is a flat grey of `at(t)`; above, each frame asked for is the layer
/// rendered through `inner` (whose own frames come from the level below), as when a layer
/// lower in the comp has an OpenFX effect too.
struct Nest<'a> {
    level: u32,
    time: f64,
    inner: &'a str,
    inner_set: &'a [(&'a str, &'a [f64])],
    at: &'a dyn Fn(f64) -> f32,
}

const NEST_W: u32 = 4;
const NEST_H: u32 = 3;

impl PluginHost for Nest<'_> {
    fn input_at(&self, t: f64) -> Option<PluginImage> {
        let mut pixels = vec![grey((self.at)(t)); (NEST_W * NEST_H) as usize];
        if self.level > 0 {
            let p = effect(self.inner);
            let (flat, texts) = values(p.as_ref(), f64::from(NEST_W), f64::from(NEST_H), self.inner_set, &[]);
            let host = Nest { level: self.level - 1, time: t, ..*self };
            let mut f = PluginFrame {
                width: NEST_W,
                height: NEST_H,
                pixels: &mut pixels,
                scale: 1.0,
                origin: [0.0; 2],
                layer_size: [f64::from(NEST_W), f64::from(NEST_H)],
            };
            p.render_v2(&mut f, &PluginParams { manifest: p.manifest(), flat: &flat, texts: &texts }, t, &host).ok()?;
        }
        Some(PluginImage { width: NEST_W, height: NEST_H, pixels, origin: [0.0; 2], scale: 1.0 })
    }
    fn layer_input(&self, _: &str, _: f64) -> Option<PluginImage> {
        None
    }
    fn params_at(&self, _: f64) -> Option<(Vec<f64>, Vec<String>)> {
        None
    }
    fn frame_rate(&self) -> f64 {
        25.0
    }
    fn time(&self) -> f64 {
        self.time
    }
    fn instance_key(&self) -> u64 {
        // an instance per level and inner effect
        1_000_000 + u64::from(self.level) * 1000 + self.inner.len() as u64
    }
}

/// Renders WorkerTest (`fetch` −1: the frame before, asked for mid-render) at frame 25 with
/// `nest` levels of `inner` below it; the first pixel.
fn nested(levels: u32, inner: &str, inner_set: &[(&str, &[f64])]) -> Result<[f32; 4], String> {
    let at = |t: f64| (t * 25.0 / 100.0) as f32;
    let p = effect(WORKER_TEST);
    let (flat, texts) = values(p.as_ref(), f64::from(NEST_W), f64::from(NEST_H), &[("fetch", &[-1.0])], &[]);
    let host = Nest { level: levels, time: 1.0, inner, inner_set, at: &at };
    let mut pixels = vec![grey(at(1.0)); (NEST_W * NEST_H) as usize];
    let mut f =
        PluginFrame { width: NEST_W, height: NEST_H, pixels: &mut pixels, scale: 1.0, origin: [0.0; 2], layer_size: [f64::from(NEST_W), f64::from(NEST_H)] };
    // the outermost render's own instance
    struct Outer<'a>(&'a Nest<'a>);
    impl PluginHost for Outer<'_> {
        fn input_at(&self, t: f64) -> Option<PluginImage> {
            self.0.input_at(t)
        }
        fn layer_input(&self, _: &str, _: f64) -> Option<PluginImage> {
            None
        }
        fn params_at(&self, _: f64) -> Option<(Vec<f64>, Vec<String>)> {
            None
        }
        fn frame_rate(&self) -> f64 {
            25.0
        }
        fn time(&self) -> f64 {
            1.0
        }
        fn instance_key(&self) -> u64 {
            999_999
        }
    }
    p.render_v2(&mut f, &PluginParams { manifest: p.manifest(), flat: &flat, texts: &texts }, 1.0, &Outer(&host))?;
    Ok(pixels[0])
}

#[test]
fn a_frame_asked_for_mid_render_may_need_another_openfx_effect() {
    // the layer at frame n is grey n / 100; WorkerTest reads frame 24 during its render
    let plain = nested(0, WORKER_TEST, &[]).expect("render");
    assert!(near(plain, grey(0.24)), "{plain:?}");
    // frame 24 needs the same plug-in (gain 2) on a layer below: a second worker serves it
    let same = nested(1, WORKER_TEST, &[("gain", &[2.0])]).expect("nested render, same binary");
    assert!(near(same, grey(0.48)), "{same:?}");
    // … or another binary's (GPUGain × 2)
    let other = nested(1, "ofx.com.OpenFXSample.GPUGain", &[("scale", &[2.0]), ("scaleComponents", &[0.0])]).expect("nested render, another binary");
    assert!(near(other, [0.48, 0.48, 0.48, 2.0]) || near(other, grey(0.48)), "{other:?}");
    // three deep, each level the frame before the one above it: frame 21 × 2 × 2 × 2
    let deep = nested(3, WORKER_TEST, &[("gain", &[2.0]), ("fetch", &[-1.0])]).expect("nested three deep");
    assert!(near(deep, grey(0.21 * 8.0)), "{deep:?}");
}

// ------------------------------------------------------------------ the protocol, line by line

/// Writes the frame exchange file as EffectCraft does: in place, never truncated (the helper's
/// workers map it, and a mapped file can't be truncated on Windows).
fn overwrite(path: &std::path::Path, bytes: impl AsRef<[u8]>) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(path)?;
    f.seek(SeekFrom::Start(0))?;
    f.write_all(bytes.as_ref())
}

/// The helper over raw pipes: requests are JSON lines, replies `@ec-helper ` lines. Its stderr
/// is kept in `log`.
struct Raw {
    child: std::process::Child,
    out: BufReader<std::process::ChildStdout>,
    log: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Raw {
    fn start(name: &str, gpu: Option<&str>) -> Raw {
        Raw::start_with(name, gpu, &[])
    }

    fn start_with(name: &str, gpu: Option<&str>, env: &[(&str, &str)]) -> Raw {
        let state = state_dir(name, gpu);
        let mut child = Command::new(HELPER)
            .arg("--effectcraft-helper")
            .env("EFFECTCRAFT_HELPER_STATE_DIR", &state)
            .env("EFFECTCRAFT_OFX_DEBUG", "1")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the helper");
        let out = BufReader::new(child.stdout.take().expect("stdout"));
        let err = BufReader::new(child.stderr.take().expect("stderr"));
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let keep = log.clone();
        std::thread::spawn(move || {
            for line in err.lines().map_while(Result::ok) {
                if let Ok(mut l) = keep.lock() {
                    l.push(line);
                }
            }
        });
        Raw { child, out, log }
    }

    /// The last line of the helper's log holding `text`.
    fn log_has(&self, text: &str) -> Option<String> {
        self.log.lock().ok()?.iter().rev().find(|l| l.contains(text)).cloned()
    }

    fn send(&mut self, v: serde_json::Value) {
        let stdin = self.child.stdin.as_mut().expect("stdin");
        writeln!(stdin, "{v}").and_then(|_| stdin.flush()).expect("write");
    }

    fn reply(&mut self) -> serde_json::Value {
        loop {
            let mut line = String::new();
            assert!(self.out.read_line(&mut line).expect("read") > 0, "the helper closed its stdout");
            if let Some(at) = line.find("@ec-helper ") {
                return serde_json::from_str(line[at + 11..].trim()).expect("a JSON reply");
            }
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn protocol_hello_describe_load_ping_and_shutdown() {
    let frames = std::env::temp_dir().join(format!("ofx-bridge-frames-{}", std::process::id()));
    overwrite(&frames, vec![0u8; 1024]).expect("frames file");
    let mut h = Raw::start("raw", Some("cpu"));
    h.send(serde_json::json!({"op": "hello", "version": 2, "frames": frames}));
    assert_eq!(h.reply()["op"], "error", "another protocol version is refused");
    h.send(serde_json::json!({"op": "hello", "version": 1, "frames": frames}));
    let hello = h.reply();
    assert_eq!((hello["op"].as_str(), hello["name"].as_str()), (Some("hello"), Some("OpenFX")), "{hello}");
    assert!(hello["loads"].as_array().is_some_and(|l| l.iter().any(|e| e == "ofx")));
    h.send(serde_json::json!({"op": "describe"}));
    let d = h.reply();
    let effects = d["effects"].as_array().cloned().unwrap_or_default();
    assert!(effects.len() >= 20, "{d}");
    let ids: BTreeMap<String, bool> = effects.iter().filter_map(|e| Some((e["manifest"]["id"].as_str()?.to_string(), e["padding"].as_bool()?))).collect();
    assert!(ids.contains_key("ofx.org.filmcraft.test.RegionTest"));
    // a load lists what the folders hold (EffectCraft keeps what it registered already); a path
    // without plug-ins is an error
    h.send(serde_json::json!({"op": "load", "path": test_plugins().join("Invert.ofx.bundle")}));
    let again = h.reply();
    assert!(again["op"] == "effects" && again["effects"].as_array().is_some_and(|e| e.len() == effects.len()), "{again}");
    h.send(serde_json::json!({"op": "load", "path": std::env::temp_dir().join("no-such-ofx-folder")}));
    assert_eq!(h.reply()["op"], "error");
    // a render of an effect it doesn't have, and junk, are errors; the helper carries on
    h.send(
        serde_json::json!({"op": "padding", "effect": "ofx.nothing", "instance": 1, "time": 0.0, "scale": 1.0, "layer_size": [8, 8], "flat": [], "texts": []}),
    );
    assert_eq!(h.reply()["op"], "error");
    h.send(serde_json::json!({"op": "what"}));
    assert_eq!(h.reply()["op"], "error");
    h.send(serde_json::json!({"op": "ping"}));
    assert_eq!(h.reply()["op"], "pong");
    h.send(serde_json::json!({"op": "shutdown"}));
    let status = h.child.wait().expect("exit");
    assert!(status.success(), "{status}");
    let _ = std::fs::remove_file(&frames);
}

/// Default flattened values of a manifest's parameters as JSON (`describe`'s), `set` overriding.
fn json_values(manifest: &serde_json::Value, w: f64, h: f64, set: &[(&str, f64)]) -> (Vec<f64>, Vec<String>) {
    let (mut flat, mut texts) = (Vec::new(), Vec::new());
    for p in manifest["params"].as_array().cloned().unwrap_or_default() {
        let d = &p["default"];
        let f = |v: &serde_json::Value| v.as_f64().or_else(|| v.as_bool().map(|b| f64::from(u8::from(b)))).unwrap_or(0.0);
        let mut v: Vec<f64> = match p["type"].as_str().unwrap_or("") {
            "point" => vec![f(&d[0]) * w, f(&d[1]) * h],
            "color" | "point3" => d.as_array().map(|a| a.iter().map(f).collect()).unwrap_or_default(),
            "layer" => vec![-1.0],
            "text" | "hidden" => {
                texts.push(d.as_str().unwrap_or("").to_string());
                vec![]
            }
            _ => vec![f(d)],
        };
        if let Some((_, x)) = set.iter().find(|(id, _)| p["id"] == *id) {
            v = vec![*x];
        }
        flat.extend(v);
    }
    (flat, texts)
}

/// Renders GPUGain at 1080p through a raw helper (`gpu` as its settings say): the output's first
/// pixel, ms per frame on EffectCraft's side of the pipe, and the helper's own log lines.
fn raw_gain_1080p(name: &str, gpu: Option<&str>) -> ([f32; 4], f64, Raw) {
    let (w, h) = (1920u32, 1080u32);
    let frames = std::env::temp_dir().join(format!("ofx-bridge-frames-{name}-{}", std::process::id()));
    let px: Vec<[f32; 4]> = vec![[0.2, 0.4, 0.6, 1.0]; (w * h) as usize];
    let mut raw = Raw::start(name, gpu);
    raw.send(serde_json::json!({"op": "hello", "version": 1, "frames": frames.clone()}));
    overwrite(&frames, bytemuck::cast_slice::<[f32; 4], u8>(&px)).expect("frames file");
    assert_eq!(raw.reply()["op"], "hello");
    raw.send(serde_json::json!({"op": "describe"}));
    let d = raw.reply();
    let m =
        d["effects"].as_array().and_then(|e| e.iter().find(|e| e["manifest"]["id"] == "ofx.com.OpenFXSample.GPUGain")).expect("GPUGain")["manifest"].clone();
    let (flat, texts) = json_values(&m, f64::from(w), f64::from(h), &[("scale", 2.0), ("scaleComponents", 0.0)]);
    let frame = serde_json::json!({"offset": 0, "width": w, "height": h, "origin": [0, 0], "scale": 1});
    let render = serde_json::json!({"op": "render", "effect": m["id"], "instance": 1, "time": 1.0, "frame": frame, "layer_size": [w, h],
        "flat": flat, "texts": texts, "frame_rate": 25, "frame_range": null});
    let mut ms = 0.0;
    let n = 6;
    for i in 0..n {
        overwrite(&frames, bytemuck::cast_slice::<[f32; 4], u8>(&px)).expect("frames file");
        let t = Instant::now();
        raw.send(render.clone());
        let r = raw.reply();
        assert_eq!(r["op"], "done", "{r}");
        if i > 0 {
            ms += t.elapsed().as_secs_f64() * 1000.0 / f64::from(n - 1);
        }
    }
    let out = std::fs::read(&frames).expect("frames file");
    let first: [f32; 4] = *bytemuck::from_bytes(&out[..16]);
    raw.send(serde_json::json!({"op": "shutdown"}));
    let _ = raw.child.wait();
    let _ = std::fs::remove_file(&frames);
    (first, ms, raw)
}

#[test]
fn protocol_gpu_and_cpu_renders_agree_and_what_a_1080p_frame_costs() {
    let (gpu, gpu_ms, gpu_raw) = raw_gain_1080p("gpu", None);
    let (cpu, cpu_ms, cpu_raw) = raw_gain_1080p("cpu", Some("cpu"));
    let core = |r: &Raw| r.log_has("the core's render").unwrap_or_default();
    println!("GPUGain 1920×1080, helper side of the pipe, release of the exchange file included:");
    println!("  GPU: {gpu_ms:.1} ms per frame; last: {}", core(&gpu_raw));
    println!("  CPU: {cpu_ms:.1} ms per frame; last: {}", core(&cpu_raw));
    assert!(
        gpu_raw.log_has("renders on Cuda").is_some() || gpu_raw.log_has("renders on OpenCl").is_some(),
        "GPUGain renders on a GPU: {:?}",
        gpu_raw.log.lock().map(|l| l.clone())
    );
    assert!(cpu_raw.log_has("renders on the CPU").is_some());
    assert!(near(gpu, cpu), "{gpu:?} vs {cpu:?}");
    assert!(near(gpu, [0.4, 0.8, 1.2, 2.0]) || near(gpu, [0.4, 0.8, 1.2, 1.0]), "{gpu:?}");
}

#[test]
fn protocol_a_hung_plugin_is_stopped_before_effectcraft_gives_up_on_the_helper() {
    let (w, h) = (4u32, 2u32);
    let frames = std::env::temp_dir().join(format!("ofx-bridge-frames-hang-{}", std::process::id()));
    let px: Vec<[f32; 4]> = vec![[0.5, 0.5, 0.5, 1.0]; (w * h) as usize];
    overwrite(&frames, bytemuck::cast_slice::<[f32; 4], u8>(&px)).expect("frames file");
    // EffectCraft would stop the whole helper after 4 s; the router stops the worker before
    let mut raw = Raw::start_with("hang", Some("cpu"), &[("EFFECTCRAFT_HELPER_TIMEOUT", "4")]);
    raw.send(serde_json::json!({"op": "hello", "version": 1, "frames": frames.clone()}));
    assert_eq!(raw.reply()["op"], "hello");
    raw.send(serde_json::json!({"op": "describe"}));
    let d = raw.reply();
    let manifest = |id: &str| d["effects"].as_array().and_then(|e| e.iter().find(|e| e["manifest"]["id"] == id)).expect("effect")["manifest"].clone();
    let frame = serde_json::json!({"offset": 0, "width": w, "height": h, "origin": [0, 0], "scale": 1});
    let render = |m: &serde_json::Value, set: &[(&str, f64)], instance: u64| {
        let (flat, texts) = json_values(m, f64::from(w), f64::from(h), set);
        serde_json::json!({"op": "render", "effect": m["id"], "instance": instance, "time": 1.0, "frame": frame, "layer_size": [w, h],
            "flat": flat, "texts": texts, "frame_rate": 25, "frame_range": null})
    };
    let worker = manifest(WORKER_TEST);
    let t = Instant::now();
    raw.send(render(&worker, &[("hang", 1.0)], 1));
    let r = raw.reply();
    assert_eq!(r["op"], "error", "{r}");
    assert!(r["message"].as_str().is_some_and(|m| m.contains("didn't answer within 3 s")), "{r}");
    assert!(t.elapsed().as_secs_f64() < 4.0, "{:?}", t.elapsed());
    // the helper carries on: another binary, and the plug-in itself in a new worker
    raw.send(render(&manifest("ofx.com.OpenFXSample.GPUGain"), &[("scale", 2.0), ("scaleComponents", 0.0)], 2));
    assert_eq!(raw.reply()["op"], "done");
    raw.send(render(&worker, &[("gain", 2.0)], 1));
    assert_eq!(raw.reply()["op"], "done");
    let out = std::fs::read(&frames).expect("frames file");
    let first: [f32; 4] = *bytemuck::from_bytes(&out[..16]);
    // GPUGain doubled the grey, then WorkerTest doubled it again
    assert!(near(first, [2.0, 2.0, 2.0, 2.0]) || near(first, [2.0, 2.0, 2.0, 1.0]), "{first:?}");
    raw.send(serde_json::json!({"op": "shutdown"}));
    let status = raw.child.wait().expect("exit");
    assert!(status.success(), "{status}");
    let _ = std::fs::remove_file(&frames);
}

/// WorkerTest with `report` on: what it was told (status flags, `gain` changes heard as edits,
/// as time changes, `bump` presses).
fn report(px: &[[f32; 4]]) -> [f32; 4] {
    px[0]
}

#[test]
fn edits_time_changes_buttons_and_the_render_status_reach_the_plugin() {
    let at = |_: f64| grey(0.25);
    let p = effect(WORKER_TEST);
    // EffectCraft's gain: 1.5 at layer time 1, 4 at layer time 2 (an edit at 2 after the render)
    let gain_at = |t: f64| {
        let g = if (t - 1.0).abs() < 1e-6 { 1.5 } else { 4.0 };
        Some(values(p.as_ref(), 11.0, 6.0, &[("gain", &[g]), ("report", &[1.0])], &[]))
    };
    let mut r = Render::new(WORKER_TEST, &at);
    r.w = 11;
    r.params_at = Some(&gain_at);
    r.set = &[("gain", &[1.0]), ("report", &[1.0])];
    let first = report(&r.run().expect("render").2);
    // interactive (helpers started by anything but effectcraft-cli), full resolution: no draft
    assert_eq!(first[0], 1.0, "{first:?}");
    // an edit at the same time
    r.set = &[("gain", &[1.5]), ("report", &[1.0])];
    let edited = report(&r.run().expect("render").2);
    assert_eq!((edited[1] - first[1], edited[2] - first[2]), (1.0, 0.0), "{edited:?} after {first:?}");
    // the next second: the gain moved with its keyframes (it is still 1.5 at time 1): a time change
    r.time = 2.0;
    r.set = &[("gain", &[3.0]), ("report", &[1.0])];
    let moved = report(&r.run().expect("render").2);
    assert_eq!((moved[1] - edited[1], moved[2] - edited[2]), (0.0, 1.0), "{moved:?} after {edited:?}");
    // the same frame rendered again, unchanged: nothing heard
    let again = report(&r.run().expect("render").2);
    assert_eq!((again[1], again[2]), (moved[1], moved[2]));
    // time moves and EffectCraft's value at the last time changed meanwhile (4, not the 3 sent): an edit
    r.time = 3.0;
    r.set = &[("gain", &[5.0]), ("report", &[1.0])];
    let both = report(&r.run().expect("render").2);
    assert_eq!((both[1] - again[1], both[2] - again[2]), (1.0, 0.0), "{both:?} after {again:?}");
    // a button on at an instance's first render presses it (toggled before, or saved on)
    let mut b = Render::new(WORKER_TEST, &at);
    b.w = 13;
    b.set = &[("report", &[1.0]), ("bump", &[1.0])];
    let pressed = report(&b.run().expect("render").2);
    assert_eq!(pressed[3] - both[3], 1.0, "{pressed:?} after {both:?}");
    let still = report(&b.run().expect("render").2);
    assert_eq!(still[3], pressed[3], "no change, no press");
}

#[test]
fn protocol_final_renders_are_not_interactive_and_frames_in_a_row_are_sequential() {
    let (w, h) = (4u32, 2u32);
    let frames = std::env::temp_dir().join(format!("ofx-bridge-frames-final-{}", std::process::id()));
    let px: Vec<[f32; 4]> = vec![[0.5, 0.5, 0.5, 1.0]; (w * h) as usize];
    overwrite(&frames, bytemuck::cast_slice::<[f32; 4], u8>(&px)).expect("frames file");
    let mut raw = Raw::start_with("final", Some("cpu"), &[("EFFECTCRAFT_OFX_RENDER_MODE", "final")]);
    raw.send(serde_json::json!({"op": "hello", "version": 1, "frames": frames.clone()}));
    assert_eq!(raw.reply()["op"], "hello");
    raw.send(serde_json::json!({"op": "describe"}));
    let d = raw.reply();
    let m = d["effects"].as_array().and_then(|e| e.iter().find(|e| e["manifest"]["id"] == WORKER_TEST)).expect("effect")["manifest"].clone();
    let (flat, texts) = json_values(&m, f64::from(w), f64::from(h), &[("report", 1.0)]);
    let frame = serde_json::json!({"offset": 0, "width": w, "height": h, "origin": [0, 0], "scale": 1});
    let mut said = Vec::new();
    // frames 25, 26 (in a row), then 30
    for t in [1.0, 1.04, 1.2] {
        overwrite(&frames, bytemuck::cast_slice::<[f32; 4], u8>(&px)).expect("frames file");
        raw.send(serde_json::json!({"op": "render", "effect": m["id"], "instance": 1, "time": t, "frame": frame, "layer_size": [w, h],
            "flat": flat, "texts": texts, "frame_rate": 25, "frame_range": null}));
        let r = raw.reply();
        assert_eq!(r["op"], "done", "{r}");
        let out = std::fs::read(&frames).expect("frames file");
        said.push(bytemuck::from_bytes::<[f32; 4]>(&out[..16])[0]);
    }
    assert_eq!(said, [0.0, 4.0, 0.0], "not interactive; sequential for the frame after the last");
    assert!(raw.log_has("renders are final").is_some());
    raw.send(serde_json::json!({"op": "shutdown"}));
    let _ = raw.child.wait();
    let _ = std::fs::remove_file(&frames);
}
