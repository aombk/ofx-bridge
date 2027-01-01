//! OFX plug-ins as EffectCraft effects: instances, padding and renders.
//!
//! This runs in a worker process (one per OFX binary, see [`crate::router`]), which serves one
//! request at a time on one thread, so the OFX host lives in a thread-local [`Bridge`]. A render
//! runs in three steps: the instance and the frames the plug-in will read are worked out, then
//! those frames are asked for with the host free, then the plug-in renders. A frame the plug-in
//! asks for beyond them is asked for during the render. Either way, when EffectCraft needs an
//! effect of this helper to answer (a layer below with an OpenFX effect), the router passes that
//! nested render to another worker, never back into this busy one.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};

use effectcraft_effects::plugin::{EffectPlugin, PluginFrame, PluginHost, PluginImage, PluginManifest, PluginParams};
use ofx_core::{Frame, Frontend, Host};
use ofx_protocol::{
    ColourRequest, GpuApi, ImageDesc, ImageMemory, MessageKind, ParamValue, PluginInfo, ProjectInfo, RegionRequest, RenderColour, RenderRequest, TimedImage,
};

use crate::colour::{self, Encoding};
use crate::mode;
use crate::params::{self, Context, Described, RETIMER_PARAM, Values};
use crate::pixels::{self, Geometry};

/// Most frames of other times sent with a render (the core's limit).
const MAX_OTHER_FRAMES: usize = ofx_protocol::MAX_OTHER_FRAMES;
/// Frame rate assumed before EffectCraft says (padding requests don't).
const DEFAULT_FPS: f64 = 30.0;
/// Clip length (frames) assumed for layers without a source range.
const DEFAULT_DURATION: f64 = 100_000.0;

/// One OFX plug-in in one context, as an EffectCraft effect.
pub struct EffectDef {
    pub binary: String,
    pub info: PluginInfo,
    pub context: Context,
    pub described: Described,
    /// The input clip that is the layer itself ([`Context::main_clip`]).
    pub main: Option<String>,
}

pub struct OfxEffect {
    pub def: std::sync::Arc<EffectDef>,
}

/// An instance of the plug-in for one applied effect (EffectCraft's instance key).
struct Inst {
    ofx: u64,
    effect: String,
    project: ProjectInfo,
    /// The values last sent: only changes are sent, so what a plug-in sets itself (in reaction
    /// to an edit, from a button) stays until the user changes that parameter.
    sent: BTreeMap<String, ParamValue>,
    /// Each button's checkbox at the last render (a checkbox not seen yet was off: a button
    /// toggled before the first render presses at the first render).
    buttons: BTreeMap<String, bool>,
    /// The OFX time it rendered last.
    last_time: Option<f64>,
    /// Where it rendered last (`Some(None)`: the CPU), to say when that changes.
    rendered_on: Option<Option<GpuApi>>,
}

#[derive(Default)]
struct Bridge {
    host: Option<Host>,
    /// The GPU APIs to open (the settings' `gpu`), when the host is made.
    gpu: Option<String>,
    instances: HashMap<u64, Inst>,
}

/// A worker's own shared memory region for the frame's OFX copy and the plug-in's output: the
/// same pages every frame, which the core pins for the GPU (copies at full PCIe speed, no fresh
/// 33 MB allocations per 1080p frame).
struct Staging {
    name: String,
    map: ofx_core::shm::Mapping,
}

impl Staging {
    /// Room for two pictures of `bytes` each (input, output), made again larger as needed.
    fn at_least(have: &mut Option<Staging>, bytes: usize) -> Option<&Staging> {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let need = Staging::output_offset(bytes) + bytes;
        if have.as_ref().is_none_or(|s| s.map.len() < need) {
            // a little more, so a slightly larger frame (padding) doesn't make it again
            let len = (need + need / 8).next_multiple_of(1 << 16);
            let name = format!("ofx-bridge-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            match ofx_core::shm::Mapping::create(&name, len as u64) {
                Ok(map) => *have = Some(Staging { name, map }),
                Err(e) => {
                    log::warn!("no staging memory ({e}): frames go through ordinary memory");
                    *have = None;
                }
            }
        }
        have.as_ref()
    }
    fn output_offset(bytes: usize) -> usize {
        bytes.next_multiple_of(4096)
    }
}

thread_local! {
    static STAGING: RefCell<Option<Staging>> = const { RefCell::new(None) };
    static BRIDGE: RefCell<Bridge> = RefCell::new(Bridge::default());
    /// The errors a plug-in posted when an instance last failed, by EffectCraft's instance key:
    /// plug-ins often post them once, so later failures quote them again (EffectCraft shows the
    /// last render's error).
    static LAST_NOTES: RefCell<HashMap<u64, String>> = RefCell::new(HashMap::new());
    /// The messages logged already: a plug-in posting one every frame is logged once (then at
    /// debug level).
    static LOGGED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

/// Runs `f` on the bridge; an error when it is busy (a render nested in one of this helper's).
fn with_bridge<R>(f: impl FnOnce(&mut Bridge) -> Result<R, String>) -> Result<R, String> {
    BRIDGE.with(|b| {
        let mut b =
            b.try_borrow_mut().map_err(|_| "this OpenFX worker is busy with another render (the helper sends nested renders to other workers)".to_string())?;
        f(&mut b)
    })
}

/// The GPU APIs plug-ins may render with (before the first render).
pub fn set_gpu(spec: Option<String>) {
    let _ = with_bridge(|b| {
        b.gpu = spec;
        Ok(())
    });
}

/// Frees what instance `key` holds (EffectCraft's `destroy`).
pub fn destroy(key: u64) {
    LAST_NOTES.with(|l| l.borrow_mut().remove(&key));
    let _ = with_bridge(|b| {
        if let (Some(i), Some(h)) = (b.instances.remove(&key), b.host.as_mut()) {
            let _ = h.destroy_instance(i.ofx);
        }
        Ok(())
    });
}

/// Ends the plug-ins' instances before the helper exits.
pub fn shutdown() {
    let _ = with_bridge(|b| {
        if let Some(h) = b.host.as_mut() {
            h.shutdown();
        }
        Ok(())
    });
}

impl Bridge {
    fn host(&mut self) -> &mut Host {
        let gpu = self.gpu.clone();
        self.host.get_or_insert_with(|| {
            let mut h = match gpu {
                Some(spec) => Host::with_gpu_spec(&spec),
                None => Host::new(),
            };
            // EffectCraft evaluates every parameter at any time (`params_at`) but doesn't say
            // where its keyframes are.
            h.set_values_at_any_time(true);
            h
        })
    }

    /// The OFX instance for EffectCraft's instance `key`, created (or created again, for
    /// another layer size or frame rate) as needed; another length is set on the one there is.
    /// `fps` / `duration` `None`: unknown (kept).
    fn instance(&mut self, def: &EffectDef, key: u64, layer: [f64; 2], fps: Option<f64>, duration: Option<f64>) -> Result<u64, String> {
        let width = layer[0].round().clamp(1.0, 1e6) as u32;
        let height = layer[1].round().clamp(1.0, 1e6) as u32;
        if let Some(i) = self.instances.get_mut(&key)
            && i.effect == def.described.manifest.id
            && i.project.width == width
            && i.project.height == height
            && fps.is_none_or(|f| (f - i.project.frame_rate).abs() < 1e-6)
        {
            // (a padding request comes first and doesn't know the length)
            if let (Some(d), Some(h)) = (duration, self.host.as_mut())
                && (d - i.project.duration).abs() > 1e-6
            {
                h.set_duration(i.ofx, d)?;
                i.project.duration = d;
            }
            return Ok(i.ofx);
        }
        let old = self.instances.remove(&key);
        let host = self.host();
        if let Some(old) = &old {
            let _ = host.destroy_instance(old.ofx);
        }
        if !host.has_binary(&def.binary) {
            let (plugins, _) = host.describe(&def.binary)?;
            log::info!("loaded {} ({} plug-ins)", def.binary, plugins.len());
        }
        let frame_rate = fps.or(old.as_ref().map(|o| o.project.frame_rate)).unwrap_or(DEFAULT_FPS);
        let project = ProjectInfo { width, height, pixel_aspect: 1.0, frame_rate, duration: duration.unwrap_or(DEFAULT_DURATION) };
        let (ofx, _) = host.create_instance(&def.info.identifier, &def.info.context, project.clone(), colour::instance(&def.info))?;
        // A new OFX instance starts from the plug-in's defaults (all values are sent again), but
        // the buttons' checkboxes were seen already: changing the layer's size presses nothing.
        let buttons = old.map(|o| o.buttons).unwrap_or_default();
        self.instances.insert(
            key,
            Inst { ofx, effect: def.described.manifest.id.clone(), project, sent: BTreeMap::new(), buttons, last_time: None, rendered_on: None },
        );
        Ok(ofx)
    }
}

/// An image EffectCraft handed over, as OFX bytes and bounds on the frame's pixel grid,
/// converted from the working values to `to`.
fn image_bytes(img: &PluginImage, frame: &Geometry, working: Encoding, to: Encoding) -> Option<([i32; 4], Vec<u8>)> {
    let (geo, mut px) = if (img.scale - frame.scale).abs() > 1e-9 {
        // another resolution: resampled onto the frame's grid
        (*frame, img.on_grid(frame.width, frame.height, frame.origin, frame.scale))
    } else {
        (Geometry::of_image(img, frame.layer), img.pixels.clone())
    };
    if px.len() != geo.pixels() {
        return None;
    }
    colour::convert(&mut px, working, to);
    Some((geo.bounds(), pixels::to_ofx(&px, geo.width, geo.height)))
}

/// EffectCraft, as the core's front-end during a render: frames and values at other times.
struct Ask<'a> {
    host: &'a dyn PluginHost,
    def: &'a EffectDef,
    geo: Geometry,
    fps: f64,
    layers: &'a BTreeMap<String, String>,
    encodings: &'a BTreeMap<String, Encoding>,
    working: Encoding,
}

impl Frontend for Ask<'_> {
    fn frame(&mut self, clip: &str, time: f64) -> Option<Frame> {
        let t = time / self.fps;
        let img = if Some(clip) == self.def.main.as_deref() { self.host.input_at(t)? } else { self.host.layer_input(self.layers.get(clip)?, t)? };
        let to = self.encodings.get(clip).copied().unwrap_or(self.working);
        let (bounds, pixels) = image_bytes(&img, &self.geo, self.working, to)?;
        Some(Frame::Pixels { bounds, pixels })
    }

    fn params(&mut self, times: &[f64]) -> Option<Vec<BTreeMap<String, ParamValue>>> {
        let mut out = Vec::with_capacity(times.len());
        for t in times {
            let map = match self.host.params_at(t / self.fps) {
                Some((flat, texts)) => params::values(&self.def.described, &flat, &texts, &self.geo).ofx,
                None => BTreeMap::new(),
            };
            out.push(map);
        }
        Some(out)
    }
}

/// The frames other than the current one a temporal plug-in says it reads, nearest first.
fn other_times(ranges: &[[f64; 2]], now: f64) -> Vec<f64> {
    let mut v: Vec<f64> = Vec::new();
    for r in ranges {
        let (a, b) = (r[0].max(now - 1000.0).ceil(), r[1].min(now + 1000.0).floor());
        let mut t = a;
        while t <= b && v.len() < 4096 {
            if (t - now).abs() > 1e-6 {
                v.push(t);
            }
            t += 1.0;
        }
    }
    v.sort_by(|a, b| (a - now).abs().total_cmp(&(b - now).abs()));
    v.dedup();
    v.truncate(MAX_OTHER_FRAMES);
    v
}

fn sane_fps(f: f64) -> f64 {
    if f.is_finite() && f > 0.0 { f } else { DEFAULT_FPS }
}

impl OfxEffect {
    fn main_clip(&self) -> Option<&str> {
        self.def.main.as_deref()
    }

    fn render(&self, frame: &mut PluginFrame, p: &PluginParams, time: f64, host: &dyn PluginHost) -> Result<(), String> {
        let def = &*self.def;
        let geo = Geometry::of_frame(frame);
        if geo.pixels() == 0 || frame.pixels.len() != geo.pixels() {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let fps = sane_fps(host.frame_rate());
        let now = time * fps;
        let key = host.instance_key();
        let mut vals: Values = params::values(&def.described, p.flat, p.texts, &geo);
        let working = colour::working();
        let range = host.frame_range().filter(|r| r.0.is_finite() && r.1.is_finite() && r.1 > r.0);
        // retimers show the frame at time × speed + offset, within the layer's source
        let source_time = (def.context == Context::Retimer).then(|| {
            let s = now * vals.speed / 100.0 + vals.offset;
            match range {
                Some((a, b)) => s.clamp(a * fps, (b * fps - 1.0).max(a * fps)),
                None => s,
            }
        });
        if let Some(s) = source_time {
            vals.ofx.insert(RETIMER_PARAM.into(), ParamValue::Double(vec![s]));
        }

        // 1. The instance, what changed, the frames it will read and the colourspaces it wants.
        let style = colour::instance(&def.info).map(|c| c.style);
        let (instance, send, prev, last_time, presses, times, encodings) = with_bridge(|b| {
            let instance = b.instance(def, key, geo.layer, Some(fps), range.map(|r| (r.1 - r.0) * fps))?;
            let inst = b.instances.get_mut(&key).ok_or("instance missing")?;
            let send: BTreeMap<String, ParamValue> =
                vals.ofx.iter().filter(|(k, v)| inst.sent.get(*k) != Some(*v)).map(|(k, v)| (k.clone(), v.clone())).collect();
            // what was sent for them before (EffectCraft's values at the last render)
            let prev: BTreeMap<String, ParamValue> = send.keys().filter_map(|k| Some((k.clone(), inst.sent.get(k)?.clone()))).collect();
            let last_time = inst.last_time;
            let presses = presses(&inst.buttons, &vals.buttons);
            inst.buttons = vals.buttons.clone();
            let temporal = def.info.temporal_clip_access || def.info.clips.iter().any(|c| c.temporal_access);
            let main = self.main_clip();
            let times = match (source_time, main) {
                (Some(s), _) => {
                    let f = s.floor();
                    if s - f > 1e-6 { vec![f + 1.0] } else { vec![] }
                }
                (None, Some(m)) if temporal => {
                    let ranges = b.host().frames_needed_with(instance, now, &send).unwrap_or_default();
                    other_times(ranges.get(m).map(Vec::as_slice).unwrap_or(&[]), now)
                }
                _ => vec![],
            };
            let mut encodings = BTreeMap::new();
            if style.is_some() {
                let req = ColourRequest { instance, time: now, params: send.clone(), keys: BTreeMap::new() };
                let preferred = b.host().colour(&req).unwrap_or_default();
                for c in &def.info.clips {
                    if c.name != "Output" {
                        encodings.insert(c.name.clone(), colour::pick(preferred.get(&c.name).map(Vec::as_slice).unwrap_or(&[]), working));
                    }
                }
            }
            Ok((instance, send, prev, last_time, presses, times, encodings))
        })?;
        // Values that changed only because time moved (keyframes, expressions): EffectCraft's
        // value at the last render's time is still the one sent then. The plug-in hears of them
        // as time changes, not as edits.
        let time_changed = match last_time {
            Some(last) if (last - now).abs() > 1e-6 && !prev.is_empty() => match host.params_at(last / fps) {
                Some((flat, texts)) => {
                    let then = params::values(&def.described, &flat, &texts, &geo).ofx;
                    timed(&send, &prev, &then)
                }
                None => Vec::new(),
            },
            _ => Vec::new(),
        };
        let enc = |clip: &str| encodings.get(clip).copied().unwrap_or(working);

        // 2. The images, asked for while the host is free.
        let bounds = geo.bounds();
        let mut blobs: Vec<Vec<u8>> = Vec::new();
        let mut inputs = BTreeMap::new();
        let add = |blobs: &mut Vec<Vec<u8>>, b: [i32; 4], bytes: Vec<u8>| {
            blobs.push(bytes);
            ImageDesc::packed(b, ImageMemory::Blob { index: u32::try_from(blobs.len() - 1).unwrap_or(u32::MAX) })
        };
        let frame_bytes = geo.pixels() * 16;
        let staged = STAGING.with(|s| Staging::at_least(&mut s.borrow_mut(), frame_bytes).map(|s| (s.name.clone(), s.map.len())));
        let staging = |f: &mut dyn FnMut(&mut [u8])| {
            STAGING.with(|s| {
                if let Some(s) = s.borrow().as_ref() {
                    f(s.map.bytes());
                }
            })
        };
        let staged_desc = |b: [i32; 4], offset: usize| {
            staged.as_ref().map(|(name, len)| ImageDesc::packed(b, ImageMemory::Shared { name: name.clone(), len: *len as u64, offset: offset as u64 }))
        };
        let mut main_staged = false;
        if let Some(m) = self.main_clip()
            && staged.is_some()
            && source_time.map(f64::floor).is_none_or(|f| (f - now).abs() <= 1e-6)
        {
            // the frame's OFX copy straight into the staging memory
            let converted;
            let px: &[[f32; 4]] = if enc(m) == working {
                frame.pixels
            } else {
                let mut c = frame.pixels.to_vec();
                colour::convert(&mut c, working, enc(m));
                converted = c;
                &converted
            };
            staging(&mut |b| pixels::to_ofx_into(px, geo.width, geo.height, &mut b[..frame_bytes]));
            if let Some(d) = staged_desc(bounds, 0) {
                inputs.insert(m.to_string(), d);
                main_staged = true;
            }
        }
        if let Some(m) = self.main_clip()
            && !main_staged
        {
            let at_source = source_time.map(f64::floor).filter(|f| (f - now).abs() > 1e-6);
            let image = match at_source {
                Some(f) => host.input_at(f / fps).and_then(|img| image_bytes(&img, &geo, working, enc(m))),
                None if enc(m) == working => Some((bounds, pixels::to_ofx(frame.pixels, geo.width, geo.height))),
                None => {
                    let mut px = frame.pixels.to_vec();
                    colour::convert(&mut px, working, enc(m));
                    Some((bounds, pixels::to_ofx(&px, geo.width, geo.height)))
                }
            };
            if let Some((b, bytes)) = image {
                inputs.insert(m.to_string(), add(&mut blobs, b, bytes));
            }
        }
        for (clip, param) in &vals.layers {
            if let Some((b, bytes)) = host.layer_input(param, time).and_then(|img| image_bytes(&img, &geo, working, enc(clip))) {
                inputs.insert(clip.clone(), add(&mut blobs, b, bytes));
            }
        }
        // a transition always has somewhere to go: nothing (transparent) when no layer is chosen
        if def.context == Context::Transition && !inputs.contains_key("SourceTo") {
            inputs.insert("SourceTo".into(), add(&mut blobs, bounds, vec![0u8; geo.pixels() * 16]));
        }
        let mut other_frames = Vec::new();
        if let Some(m) = self.main_clip() {
            for t in &times {
                if let Some((b, bytes)) = host.input_at(t / fps).and_then(|img| image_bytes(&img, &geo, working, enc(m))) {
                    other_frames.push(TimedImage { clip: m.to_string(), time: *t, image: add(&mut blobs, b, bytes) });
                }
            }
        }

        // 3. The render.
        let gathered = started.elapsed();
        let render_colour = style.map(|s| RenderColour {
            clips: inputs.keys().map(|c| (c.clone(), colour::name(enc(c), s).to_string())).collect(),
            output: vec![colour::name(working, s).to_string()],
        });
        let scale = [geo.scale, geo.scale];
        let result = with_bridge(|b| {
            let api = {
                let h = b.host();
                def.info.pick_gpu(&h.gpu_apis())
            };
            let mut req = RenderRequest {
                instance,
                time: now,
                render_scale: scale,
                window: bounds,
                params: send.clone(),
                keys: BTreeMap::new(),
                inputs,
                other_frames,
                output: staged_desc(bounds, Staging::output_offset(frame_bytes)).unwrap_or_else(|| ImageDesc::packed(bounds, ImageMemory::Blob { index: 0 })),
                gpu: api,
                pixel_aspect: 1.0,
                colour: render_colour,
                input_time: source_time.map(f64::floor),
                status: Some(mode::status(mode::current(), geo.scale, now, last_time)),
                time_changed: time_changed.clone(),
            };
            let mut ask = Ask { host, def, geo, fps, layers: &vals.layers, encodings: &encodings, working };
            let h = b.host();
            let rendered = ofx_core::with_frontend(&mut ask, || {
                ofx_core::suites::begin_request(false);
                for name in &presses {
                    match h.press_button_at(instance, name, now, scale, &send, &BTreeMap::new(), &time_changed) {
                        Ok(_) => {
                            log::info!("{}: pressed {name}", def.described.manifest.name);
                            // the press set EffectCraft's values: sent again with the render,
                            // they would undo what the button set (`All clips → Render`)
                            req.params.clear();
                        }
                        Err(e) => {
                            log::warn!("{}: pressing {name}: {e}", def.described.manifest.name)
                        }
                    }
                }
                let t = std::time::Instant::now();
                let r = h.render(&req, &blobs);
                ofx_core::suites::end_request();
                r.map(|done| (done, t.elapsed()))
            });
            let persistent = h.persistent(instance);
            if let Some(inst) = b.instances.get_mut(&key) {
                inst.sent.extend(send);
                inst.last_time = Some(now);
                if let Ok((done, _)) = &rendered
                    && inst.rendered_on != Some(done.gpu)
                {
                    inst.rendered_on = Some(done.gpu);
                    let on = done.gpu.map_or_else(|| "the CPU".to_string(), |g| format!("{g:?} (from the exchange file)"));
                    log::info!("{} renders on {on}", def.described.manifest.name);
                }
            }
            Ok((rendered, persistent))
        })?;
        let messages = ofx_core::suites::take_messages();
        for m in &messages {
            log_message(&def.described.manifest.name, m);
        }
        let (rendered, persistent) = result;
        let done = rendered.map_err(|e| {
            let mut e = format!("{}: {e}", def.described.manifest.name);
            let notes: Vec<&str> = messages.iter().chain(persistent.iter()).filter(|m| m.kind == MessageKind::Error).map(|m| m.text.as_str()).collect();
            let notes = LAST_NOTES.with(|l| {
                let mut l = l.borrow_mut();
                if notes.is_empty() {
                    l.get(&key).cloned()
                } else {
                    let n = notes.join("; ");
                    l.insert(key, n.clone());
                    Some(n)
                }
            });
            if let Some(n) = notes {
                e.push_str(": ");
                e.push_str(&n);
            }
            e
        })?;
        LAST_NOTES.with(|l| l.borrow_mut().remove(&key));
        let (done, core) = done;
        let back = std::time::Instant::now();
        if staged.is_some() {
            let out = Staging::output_offset(frame_bytes);
            staging(&mut |b| pixels::from_ofx(&b[out..out + frame_bytes], geo.width, geo.height, frame.pixels));
        } else {
            pixels::from_ofx(&done.pixels, geo.width, geo.height, frame.pixels);
        }
        if style.is_some() {
            let out = done.output_colourspace.as_deref().and_then(colour::parse).unwrap_or(working);
            if out != working {
                colour::convert(frame.pixels, out, working);
            }
        }
        log::debug!(
            "{}: {}×{} on {:?}: {:.1} ms (images {:.1} ms, the core's render with uploads and downloads {:.1} ms: inputs {:.1}, plug-in {:.1}, output {:.1}; back into the frame {:.1} ms)",
            def.described.manifest.name,
            geo.width,
            geo.height,
            done.gpu,
            started.elapsed().as_secs_f64() * 1000.0,
            gathered.as_secs_f64() * 1000.0,
            core.as_secs_f64() * 1000.0,
            done.timings[0],
            done.timings[1],
            done.timings[2],
            back.elapsed().as_secs_f64() * 1000.0
        );
        Ok(())
    }
}

/// The buttons whose checkbox changed since the last render (`was`; one not seen yet was off).
fn presses(was: &BTreeMap<String, bool>, now: &BTreeMap<String, bool>) -> Vec<String> {
    now.iter().filter(|(name, on)| was.get(*name).copied().unwrap_or(false) != **on).map(|(name, _)| name.clone()).collect()
}

/// Of the values to send, those that moved with time: EffectCraft's value at the last render's
/// time (`then`) is still the one sent then (`prev`), so nobody edited them.
fn timed(send: &BTreeMap<String, ParamValue>, prev: &BTreeMap<String, ParamValue>, then: &BTreeMap<String, ParamValue>) -> Vec<String> {
    send.keys().filter(|k| prev.get(*k).is_some_and(|p| then.get(*k) == Some(p))).cloned().collect()
}

/// A plug-in's message in the log: errors and warnings as warnings, each text once (again at
/// debug level: plug-ins may post one every frame).
fn log_message(effect: &str, m: &ofx_protocol::PluginMessage) {
    let first = LOGGED.with(|l| {
        let mut l = l.borrow_mut();
        if l.len() > 4096 {
            l.clear();
        }
        l.insert(format!("{effect}\u{1f}{}", m.text))
    });
    let level = match (first, m.kind) {
        (false, _) => log::Level::Debug,
        (true, MessageKind::Error | MessageKind::Fatal | MessageKind::Warning) => log::Level::Warn,
        (true, _) => log::Level::Info,
    };
    log::log!(level, "{effect}: {:?}: {}", m.kind, m.text);
}

impl EffectPlugin for OfxEffect {
    fn manifest(&self) -> &PluginManifest {
        &self.def.described.manifest
    }

    fn render(&self, _frame: &mut PluginFrame, _params: &PluginParams, _time: f64) -> Result<(), String> {
        Err("OpenFX effects render through EffectCraft's helper protocol".into())
    }

    fn source(&self) -> String {
        self.def.binary.clone()
    }

    fn padding(&self, p: &PluginParams, time: f64, scale: f64, layer_size: [f64; 2], instance_key: u64) -> u32 {
        let def = &*self.def;
        let Some(main) = self.main_clip() else {
            return 0;
        };
        if !(layer_size[0] >= 1.0 && layer_size[1] >= 1.0 && scale.is_finite() && scale > 0.0) {
            return 0;
        }
        let w = (layer_size[0] * scale).round() as u32;
        let h = (layer_size[1] * scale).round() as u32;
        let geo = Geometry { width: w, height: h, origin: [0.0; 2], scale, layer: layer_size };
        let vals = params::values(&def.described, p.flat, p.texts, &geo);
        let r = with_bridge(|b| {
            let instance = b.instance(def, instance_key, layer_size, None, None)?;
            let fps = b.instances.get(&instance_key).map_or(DEFAULT_FPS, |i| i.project.frame_rate);
            let req = RegionRequest {
                instance,
                time: time * fps,
                render_scale: [scale, scale],
                pixel_aspect: 1.0,
                params: vals.ofx.clone(),
                keys: BTreeMap::new(),
                inputs: BTreeMap::from([(main.to_string(), geo.layer_bounds())]),
            };
            b.host().region(&req)
        });
        let _ = ofx_core::suites::take_messages();
        match r {
            Ok(Some(rod)) => {
                let lb = geo.layer_bounds();
                let over = [lb[0] - rod[0], lb[1] - rod[1], rod[2] - lb[2], rod[3] - lb[3]].into_iter().max().unwrap_or(0).max(0);
                // as FilmCraft: at most half the layer on each side
                let cap = (w.max(h) / 2).min(4096);
                u32::try_from(over).unwrap_or(0).min(cap)
            }
            Ok(None) => 0,
            Err(e) => {
                log::warn!("{}: region of definition: {e}", def.described.manifest.name);
                0
            }
        }
    }

    fn render_v2(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64, host: &dyn PluginHost) -> Result<(), String> {
        self.render(frame, params, time, host)
    }

    fn reads_other_times(&self) -> bool {
        self.def.info.temporal_clip_access || self.def.context == Context::Retimer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons_press_on_each_change_and_at_the_first_render_when_on() {
        let on = |v: bool| BTreeMap::from([("go".to_string(), v)]);
        assert!(presses(&BTreeMap::new(), &on(false)).is_empty());
        assert_eq!(presses(&BTreeMap::new(), &on(true)), vec!["go".to_string()], "toggled (or saved on) before the first render");
        assert_eq!(presses(&on(true), &on(false)), vec!["go".to_string()]);
        assert!(presses(&on(true), &on(true)).is_empty());
    }

    #[test]
    fn values_that_moved_with_time_are_told_apart_from_edits() {
        let d = |x: f64| ParamValue::Double(vec![x]);
        let send = BTreeMap::from([("anim".to_string(), d(2.0)), ("edited".to_string(), d(5.0)), ("new".to_string(), d(1.0))]);
        let prev = BTreeMap::from([("anim".to_string(), d(1.0)), ("edited".to_string(), d(4.0))]);
        // at the last render's time: `anim` is as sent then (its keyframes moved it), `edited`
        // isn't any more (an edit), `new` was never sent
        let then = BTreeMap::from([("anim".to_string(), d(1.0)), ("edited".to_string(), d(5.0)), ("new".to_string(), d(1.0))]);
        assert_eq!(timed(&send, &prev, &then), vec!["anim".to_string()]);
    }

    #[test]
    fn other_frames_are_the_nearest_ones_asked_for() {
        assert_eq!(other_times(&[[9.0, 11.0]], 10.0), vec![9.0, 11.0]);
        assert!(other_times(&[[10.0, 10.0]], 10.0).is_empty());
        let many = other_times(&[[0.0, 100.0]], 50.0);
        assert_eq!(many.len(), MAX_OTHER_FRAMES);
        assert!(many.iter().all(|t| (t - 50.0).abs() <= 8.0));
    }
}
