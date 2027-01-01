//! Loading a plug-in binary, describing its plug-ins, and running instances.

#![allow(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::Mutex;

use libloading::Library;
use ofx_protocol::{
    ClipInfo, ColourRequest, ColourStyle, Drawing, GlView, GpuApi, GpuStatus, ImageDesc, ImageMemory, InstanceColour, InteractInfo, KeyOp, MAX_CHOICE_OPTIONS,
    MAX_CURVES, MAX_INTERACT_SIDE, MAX_KEYS_PER_REQUEST, MAX_LABEL_TEXT, MAX_OTHER_FRAMES, MAX_PARAM_STATES, OverlayEvent, OverlayKind, OverlayPixels,
    OverlayRequest, ParamInfo, ParamInteractRequest, ParamKind, ParamState, ParamValue, PluginColour, PluginInfo, ProjectInfo, RegionRequest, RenderColour,
    RenderRequest, SkippedPlugin, Support, clean_key_times, sane_colourspace, sane_pixel_aspect, sanitise_colourspaces, sanitise_curves, sanitise_preferred,
};

use crate::animation;
use crate::cuda::Cuda;
use crate::depth::{self, Depth};
use crate::device::{Buffer, Gpu};
use crate::ffi::*;
use crate::gl::Gl;
use crate::objects::{ClipImage, Effect, Interact, Param, ParamData, data_from_value, lock, param_shape, value_of};
use crate::opencl::OpenCl;
use crate::props::{PropertySet, cstring};
use crate::region;
use crate::shm::Mapping;
use crate::suites;

static PROJECT_SIZE: Mutex<(f64, f64)> = Mutex::new((1920.0, 1080.0));

pub fn project_size() -> (f64, f64) {
    *lock(&PROJECT_SIZE)
}

struct Plugin {
    entry: OfxPluginEntryPoint,
    info: PluginInfo,
    /// The descriptor described in `info.context`.
    descriptor: Box<Effect>,
    /// The depth its clips use (FilmCraft's float pictures are converted to it).
    depth: Depth,
    /// The entry point of its overlay: the Draw Suite one (`kOfxImageEffectPluginPropOverlayInteractV2`),
    /// else the OpenGL one (`…V1`, `true`: it draws with OpenGL).
    overlay: Option<(OfxPluginEntryPoint, bool)>,
    /// The overlay's descriptor, once described (on first use).
    overlay_descriptor: Option<Box<Interact>>,
    /// Whether its V1 overlay draws with OpenGL, once known: it gets a Draw Suite context too,
    /// and one that records primitives with it (as many V1 overlays do) needs no OpenGL; one that
    /// records nothing is drawn again with an OpenGL framebuffer bound, and so from then on.
    overlay_gl: Option<bool>,
    /// Parameter interacts (`kOfxParamPropInteractV1`), by parameter name.
    param_interacts: HashMap<String, ParamInteract>,
}

/// A parameter's interact: its entry point and its descriptor, once described (on first use),
/// and whether it draws with OpenGL (learnt: a draw that records nothing through the Draw Suite
/// is drawn again with an OpenGL framebuffer bound, and every draw after).
struct ParamInteract {
    entry: OfxPluginEntryPoint,
    descriptor: Option<Box<Interact>>,
    gl: bool,
}

/// Most parameter interacts one instance keeps.
const MAX_PARAM_INTERACTS: usize = 64;

struct Instance {
    /// (identifier, context) of its plug-in.
    plugin: (String, String),
    effect: Box<Effect>,
    project: ProjectInfo,
    /// Its overlay's interact instance, created on the first overlay event.
    interact: Option<Box<Interact>>,
    /// Its parameter interacts' instances, by parameter name, created on their first event.
    param_interacts: HashMap<String, Box<Interact>>,
    /// The pixel aspect its clips have now (`kOfxImagePropPixelAspectRatio`): the clip being
    /// rendered's, the project's until the first render.
    pixel_aspect: std::cell::Cell<f64>,
    /// `kOfxActionOpenGLContextAttached`: not yet sent (0), sent (1), refused (2: the instance
    /// never renders with OpenGL).
    gl_attached: std::cell::Cell<u8>,
    /// No values of the app's reached it yet: it holds the plug-in's defaults.
    fresh: std::cell::Cell<bool>,
}

/// What a render produced besides the picture.
pub struct Rendered {
    /// The output pixels for a blob output (empty otherwise: shared memory and GPU outputs are
    /// written in place).
    pub pixels: Vec<u8>,
    pub gpu: Option<GpuApi>,
    /// Values the plug-in set while told about FilmCraft's edits (`Response::Rendered::changed`).
    pub changed: BTreeMap<String, ParamValue>,
    /// Parameters whose state differs from the description.
    pub state: BTreeMap<String, ParamState>,
    /// Keyframes the plug-in set or deleted while told about FilmCraft's edits.
    pub keys: Vec<KeyOp>,
    /// The output's colourspace (colour-managed renders).
    pub output_colourspace: Option<String>,
    /// Milliseconds spent getting the inputs ready (conversions, uploads to the GPU), in the
    /// plug-in's render actions, and writing the output (downloads, conversions).
    pub timings: [f64; 3],
    /// The clips' preferred colourspaces now (colour-managed renders).
    pub preferred: BTreeMap<String, Vec<String>>,
}

/// What a button press or a sync changed: values (OFX names), parameter states afterwards and
/// keyframe operations.
pub struct Changes {
    pub values: BTreeMap<String, ParamValue>,
    pub state: BTreeMap<String, ParamState>,
    pub keys: Vec<KeyOp>,
}

/// What an interact event did ([`Host::overlay`], [`Host::param_interact`]): whether the
/// plug-in took it, the parameters it changed, the keyframes it set or deleted, and the
/// interact drawn afterwards.
pub struct InteractResult {
    pub handled: bool,
    pub changed: BTreeMap<String, ParamValue>,
    pub drawing: Option<Drawing>,
    pub keys: Vec<KeyOp>,
    /// What it drew with OpenGL (with `drawing`): where, and the packed pixels.
    pub image: Option<(OverlayPixels, Vec<u8>)>,
    /// It was drawn, said OK and recorded nothing through the Draw Suite (and drew without
    /// OpenGL): maybe an OpenGL interact.
    pub empty_draw: bool,
}

/// What the OpenGL context is: not offered (`FILMCRAFT_OFX_GPU` without `opengl`, or another
/// OS), not opened yet (it opens when a plug-in first needs it), open, or failed to open.
enum GlState {
    Off,
    Closed,
    Ready(Box<Gl>),
    Failed,
}

impl GlState {
    fn ready(&self) -> Option<&Gl> {
        match self {
            GlState::Ready(g) => Some(g),
            _ => None,
        }
    }
}

/// An error that makes the render go again on the CPU: the plug-in's OpenGL render failed
/// (`kOfxStatGPURenderFailed`, `kOfxStatGPUOutOfMemory`), as `ofxGPURender.h` asks hosts to.
const GL_RETRY: &str = "the plug-in's OpenGL render failed";

/// `kOfxPropChangeReason` values.
const USER_EDITED: &str = "OfxChangeUserEdited";
const TIME_CHANGED: &str = "OfxChangeTime";

pub struct Host {
    /// The plug-in binaries loaded, in order (never unloaded: OFX binaries can't be unloaded
    /// safely; a process can be ended).
    libraries: Vec<Library>,
    /// The binaries loaded, by path, so one isn't loaded twice.
    binaries: Vec<String>,
    /// The app evaluates every parameter at any time, though it doesn't say where its keyframes
    /// are ([`Host::set_values_at_any_time`]).
    any_time: bool,
    /// By (identifier, context): a plug-in offering an effect context and the transition or
    /// retimer context is described in each.
    plugins: HashMap<(String, String), Plugin>,
    instances: HashMap<u64, Instance>,
    next_instance: u64,
    pub cuda: Option<Cuda>,
    pub opencl: Option<OpenCl>,
    gl: GlState,
    /// What the hello said has changed since (OpenGL opened, or failed to): sent with the next
    /// response that can carry it.
    gpu_update: Option<GpuStatus>,
    /// This request renders without OpenGL (its OpenGL render failed).
    no_gl: bool,
    /// Whether FilmCraft's GPU memory may be imported (`FILMCRAFT_OFX_GPU=…,noimport` turns it
    /// off, to test the shared-memory path on a machine that can import).
    import: bool,
    /// Shared memory regions FilmCraft named, by name.
    mappings: HashMap<String, Mapping>,
    /// Base addresses of mappings pinned for CUDA (unpinned before they are unmapped).
    pinned: Vec<usize>,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.unmap_all();
    }
}

/// Calls an action. `handle` is the effect (or NULL for global actions).
fn call(entry: OfxPluginEntryPoint, action: &str, handle: *const c_void, in_args: Option<&PropertySet>, out_args: Option<&PropertySet>) -> OfxStatus {
    let action = cstring(action);
    let h = |p: Option<&PropertySet>| p.map_or(std::ptr::null_mut(), PropertySet::handle);
    // SAFETY: `entry` is the plug-in's mainEntry; the action name is NUL-terminated and the
    // handles are live host objects (or NULL where OFX allows it). A crash in here takes down
    // only this helper process, which is the point of running plug-ins in one.
    unsafe { entry(action.as_ptr(), handle, h(in_args), h(out_args)) }
}

fn ok(status: OfxStatus) -> bool {
    status == kOfxStatOK || status == kOfxStatReplyDefault
}

/// The contexts a plug-in is hosted in as an effect, in order of preference (the first the
/// plug-in offers is used).
const CONTEXTS: [(&str, &str); 3] =
    [("OfxImageEffectContextFilter", "Filter"), ("OfxImageEffectContextGeneral", "General"), ("OfxImageEffectContextGenerator", "Generator")];

/// The transition context (`kOfxImageEffectContextTransition`), described besides the effect
/// context when a plug-in offers it.
const TRANSITION: (&str, &str) = ("OfxImageEffectContextTransition", "Transition");

/// The host-managed transition parameter (`kOfxImageEffectTransitionParamName`), 0 → 1.
const TRANSITION_PARAM: &str = "Transition";

/// The retimer context (`kOfxImageEffectContextRetimer`), described besides the effect context
/// when a plug-in offers it: FilmCraft's clip speed says which frame of `Source` to show, the
/// plug-in makes it.
const RETIMER: (&str, &str) = ("OfxImageEffectContextRetimer", "Retimer");

/// The host-managed retimer parameter (`kOfxImageEffectRetimerParamName`): the frame of
/// `Source` to show, fractional.
const RETIMER_PARAM: &str = "SourceTime";

/// The OFX name of a context FilmCraft hosts, from its short name.
fn long_context(short: &str) -> Option<&'static str> {
    CONTEXTS.iter().chain([&TRANSITION, &RETIMER]).find(|(_, s)| *s == short).map(|(long, _)| *long)
}

/// The parameter the host sets in `context` as time passes (not a user edit), if any.
fn host_param(context: &str) -> Option<&'static str> {
    match context {
        c if c == TRANSITION.1 => Some(TRANSITION_PARAM),
        c if c == RETIMER.1 => Some(RETIMER_PARAM),
        _ => None,
    }
}

/// The input clips FilmCraft gives images to in `context` (the others stay unconnected).
fn connected_inputs(context: &str) -> &'static [&'static str] {
    if context == TRANSITION.1 { &["SourceFrom", "SourceTo"] } else { &["Source"] }
}

/// The input clip that is the layer itself, for a plug-in whose input clips are `clips` (names
/// and whether each is a mask), in `context` (short name). The standard's `Source` (`SourceFrom`
/// in a transition); a filter, General or retimer plug-in that names its inputs otherwise
/// (greyscalelabs Nano: `A` and `B`) gets its first input that isn't a mask, as editing hosts
/// do; a generator has none.
pub fn main_input<'a>(context: &str, clips: impl IntoIterator<Item = (&'a str, bool)> + Clone) -> Option<String> {
    let standard = match context {
        c if c == TRANSITION.1 => "SourceFrom",
        "Generator" => return None,
        _ => "Source",
    };
    if context == TRANSITION.1 || clips.clone().into_iter().any(|(name, _)| name == standard) {
        return Some(standard.to_string());
    }
    let inputs = clips.into_iter().filter(|(name, _)| *name != "Output");
    let mut masks = Vec::new();
    for (name, mask) in inputs {
        if !mask {
            return Some(name.to_string());
        }
        masks.push(name);
    }
    masks.first().map(|m| m.to_string())
}

impl Default for Host {
    fn default() -> Self {
        Host::new()
    }
}

impl Host {
    /// A host opening the GPU APIs `OFX_GPU` (or `FILMCRAFT_OFX_GPU`) names; all when unset.
    pub fn new() -> Host {
        Host::with_gpu(wanted_gpu_apis())
    }

    /// A host opening the GPU APIs `spec` names (`cuda`, `opencl`, `opengl`, comma-separated, or
    /// `cpu` for none; `noimport` added keeps frames in host memory), as the environment
    /// variable [`Host::new`] reads does.
    pub fn with_gpu_spec(spec: &str) -> Host {
        Host::with_gpu(parse_gpu_apis(spec))
    }

    fn with_gpu((want_cuda, want_opencl, want_gl, import): (bool, bool, bool, bool)) -> Host {
        let cuda = if want_cuda {
            match Cuda::open() {
                Ok(c) => {
                    log::info!("CUDA rendering on {}", c.device_name);
                    Some(c)
                }
                Err(e) => {
                    log::info!("no CUDA rendering: {e}");
                    None
                }
            }
        } else {
            None
        };
        let opencl = if want_opencl {
            match OpenCl::open() {
                Ok(c) => {
                    let import = if c.can_import_filmcraft_memory() { "imports FilmCraft's GPU memory" } else { "can't import FilmCraft's GPU memory" };
                    log::info!("OpenCL rendering on {} ({import})", c.device_name);
                    Some(c)
                }
                Err(e) => {
                    log::info!("no OpenCL rendering: {e}");
                    None
                }
            }
        } else {
            None
        };
        Host {
            libraries: Vec::new(),
            binaries: Vec::new(),
            any_time: false,
            plugins: HashMap::new(),
            instances: HashMap::new(),
            next_instance: 1,
            cuda,
            opencl,
            gl: if want_gl && cfg!(windows) { GlState::Closed } else { GlState::Off },
            gpu_update: None,
            no_gl: false,
            import,
            mappings: HashMap::new(),
            pinned: Vec::new(),
        }
    }

    /// The GPU APIs this helper renders with (`Response::Hello.gpu`). OpenGL is listed until it
    /// fails to open (it opens on first use).
    pub fn gpu_apis(&self) -> Vec<GpuApi> {
        let gl = matches!(self.gl, GlState::Closed | GlState::Ready(_)).then_some(GpuApi::OpenGl);
        self.cuda.iter().map(|_| GpuApi::Cuda).chain(self.opencl.iter().map(|_| GpuApi::OpenCl)).chain(gl).collect()
    }

    /// Opens OpenGL if it is offered and not open yet; the change goes to FilmCraft with the next
    /// response ([`Host::take_gpu_update`]).
    fn ensure_gl(&mut self) {
        if !matches!(self.gl, GlState::Closed) {
            return;
        }
        let t = std::time::Instant::now();
        self.gl = match Gl::open() {
            Ok(g) => {
                let import = if g.can_import_filmcraft_memory() { "imports FilmCraft's GPU memory" } else { "can't import FilmCraft's GPU memory" };
                log::info!("OpenGL rendering on {} ({import}; opened in {:.0} ms)", g.description, t.elapsed().as_secs_f64() * 1000.0);
                GlState::Ready(Box::new(g))
            }
            Err(e) => {
                log::warn!("no OpenGL: {e}; OpenGL plug-ins render on the CPU and OpenGL overlays aren't drawn");
                GlState::Failed
            }
        };
        self.gpu_update = Some(GpuStatus { gpu: self.gpu_apis(), gpu_import: self.gpu_import() });
    }

    /// What changed in the GPU APIs since the hello (or the last update), once.
    pub fn take_gpu_update(&mut self) -> Option<GpuStatus> {
        self.gpu_update.take()
    }

    /// The GPU APIs that can import FilmCraft's exported GPU memory (`Response::Hello.gpu_import`).
    pub fn gpu_import(&self) -> Vec<GpuApi> {
        if !self.import {
            return Vec::new();
        }
        let cuda = self.cuda.as_ref().filter(|c| c.can_import()).map(|_| GpuApi::Cuda);
        let opencl = self.opencl.as_ref().filter(|c| c.can_import_filmcraft_memory()).map(|_| GpuApi::OpenCl);
        let gl = self.gl.ready().filter(|g| g.can_import_filmcraft_memory()).map(|_| GpuApi::OpenGl);
        cuda.into_iter().chain(opencl).chain(gl).collect()
    }

    /// The app can tell every parameter's value at any time but not where its keyframes are
    /// (EffectCraft's helper protocol): plug-ins reading a value at another time get the app's,
    /// though the parameter reports no keyframes. Off by default: only parameters with keyframe
    /// times in the request are asked for (FilmCraft).
    pub fn set_values_at_any_time(&mut self, on: bool) {
        self.any_time = on;
        suites::ANY_TIME.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether `binary` was loaded already ([`Host::describe`]).
    pub fn has_binary(&self, binary: &str) -> bool {
        self.binaries.iter().any(|b| b == binary)
    }

    /// Loads `binary` and describes its image-effect plug-ins. A host may load several binaries
    /// (FilmCraft runs one helper per binary; EffectCraft's helper loads them all); a plug-in
    /// identifier another binary described already is skipped.
    pub fn describe(&mut self, binary: &str) -> Result<(Vec<PluginInfo>, Vec<SkippedPlugin>), String> {
        if self.has_binary(binary) {
            return Err(format!("{binary} is loaded already"));
        }
        // SAFETY: loading the plug-in runs its initialisers: third-party code, isolated in this
        // process.
        let library = unsafe { load_library(binary) }.map_err(|e| format!("can't load {binary}: {e}"))?;
        // SAFETY: OFX entry points have these signatures (ofxCore.h).
        let count: libloading::Symbol<'_, OfxGetNumberOfPlugins> =
            unsafe { library.get(b"OfxGetNumberOfPlugins\0") }.map_err(|e| format!("not an OFX binary: {e}"))?;
        // SAFETY: as above.
        let get: libloading::Symbol<'_, OfxGetPlugin> = unsafe { library.get(b"OfxGetPlugin\0") }.map_err(|e| format!("not an OFX binary: {e}"))?;
        let host = suites::host(self.cuda.is_some(), self.opencl.is_some(), !matches!(self.gl, GlState::Off));
        // SAFETY: optional OFX 1.4 entry point, called first when present.
        if let Ok(set_host) = unsafe { library.get::<OfxSetHost>(b"OfxSetHost\0") } {
            // SAFETY: `host` is the static host struct.
            let status = unsafe { set_host(host) };
            log::debug!("OfxSetHost returned {status}");
        }
        // SAFETY: plain call into the plug-in.
        let n = unsafe { count() }.clamp(0, 1024);
        let bundle = bundle_root(binary);
        let mut described = Vec::new();
        let mut skipped = Vec::new();
        for i in 0..n {
            // SAFETY: `i` is in 0..OfxGetNumberOfPlugins().
            let p = unsafe { get(i) };
            if p.is_null() {
                continue;
            }
            // SAFETY: a non-null `OfxPlugin` stays valid while the binary is loaded.
            let p = unsafe { &*p };
            // SAFETY: OFX strings are NUL-terminated.
            let (api, id) =
                unsafe { (crate::props::c_str(p.pluginApi).unwrap_or_default(), crate::props::c_str(p.pluginIdentifier).unwrap_or_default().to_string()) };
            if api != "OfxImageEffectPluginAPI" || p.apiVersion != 1 {
                skipped.push(SkippedPlugin { identifier: id, reason: format!("{api} v{} is not an image effect", p.apiVersion) });
                continue;
            }
            let (Some(set_host), Some(entry)) = (p.setHost, p.mainEntry) else {
                skipped.push(SkippedPlugin { identifier: id, reason: "no entry points".into() });
                continue;
            };
            // SAFETY: OFX: setHost before any action; the host struct is static.
            unsafe { set_host(host as *mut OfxHost) };
            match describe_plugin(entry, &id, p.pluginVersionMajor, p.pluginVersionMinor, &bundle) {
                Ok((plugins, not_hosted)) => {
                    for plugin in plugins {
                        let key = (id.clone(), plugin.info.context.clone());
                        if self.plugins.contains_key(&key) {
                            skipped.push(SkippedPlugin { identifier: id.clone(), reason: "described already (by this binary or another)".into() });
                            continue;
                        }
                        described.push(plugin.info.clone());
                        self.plugins.insert(key, plugin);
                    }
                    for reason in not_hosted {
                        skipped.push(SkippedPlugin { identifier: id.clone(), reason });
                    }
                }
                Err(reason) => skipped.push(SkippedPlugin { identifier: id, reason }),
            }
        }
        self.libraries.push(library);
        self.binaries.push(binary.to_string());
        Ok((described, skipped))
    }

    /// Creates an instance; returns its id and, in the General context, the time domain the
    /// plug-in reports (`kOfxImageEffectActionGetTimeDomain`).
    pub fn create_instance(
        &mut self,
        plugin: &str,
        context: &str,
        project: ProjectInfo,
        colour: Option<InstanceColour>,
    ) -> Result<(u64, Option<[f64; 2]>), String> {
        let key = (plugin.to_string(), context.to_string());
        let p = match self.plugins.get(&key) {
            Some(p) => p,
            None if self.plugins.keys().any(|(id, _)| id == plugin) => return Err(format!("{plugin} was not described in the {context} context")),
            None => return Err(format!("no plug-in {plugin} in this binary")),
        };
        // canonical coordinates are pixels widened by their aspect
        let par = sane_pixel_aspect(project.pixel_aspect);
        *lock(&PROJECT_SIZE) = (f64::from(project.width.max(1)) * par, f64::from(project.height.max(1)));
        let effect = Effect::copy_of(&p.descriptor);
        let ctx = long_context(context).ok_or_else(|| format!("FilmCraft doesn't host the {context} context"))?;
        let props = &effect.props;
        props.set_str("OfxPropType", "OfxTypeImageEffectInstance");
        props.set_str("OfxImageEffectPropContext", ctx);
        props.set_ptr("OfxPropInstanceData", std::ptr::null());
        let (w, h) = (f64::from(project.width.max(1)) * par, f64::from(project.height.max(1)));
        props.set_doubles("OfxImageEffectPropProjectSize", &[w, h]);
        props.set_doubles("OfxImageEffectPropProjectExtent", &[w, h]);
        props.set_doubles("OfxImageEffectPropProjectOffset", &[0.0, 0.0]);
        // (kOfxImageEffectPropProjectPixelAspectRatio)
        props.set_double("OfxImageEffectPropPixelAspectRatio", par);
        props.set_double("OfxImageEffectInstancePropEffectDuration", project.duration.max(1.0));
        props.set_int("OfxImageEffectInstancePropSequentialRender", 0);
        props.set_double("OfxImageEffectPropFrameRate", if project.frame_rate > 0.0 { project.frame_rate } else { 25.0 });
        props.set_int("OfxPropIsInteractive", 1);
        props.set_str("OfxImageEffectPropPixelDepth", p.depth.ofx_name());
        props.set_str("OfxImageEffectPropComponents", "OfxImageComponentRGBA");
        // The instance's colour management is what FilmCraft negotiated (the descriptor's copy
        // holds what the plug-in offers, which isn't what it gets).
        set_instance_colour(props, colour.as_ref());
        // Optional inputs are connected per render, when FilmCraft sends them an image.
        let inputs = connected_inputs(context);
        let clips = lock(&effect.clips);
        let main = main_input(context, clips.iter().map(|c| (c.name.as_str(), c.props.int("OfxImageClipPropIsMask") == Some(1))));
        for c in clips.iter() {
            let connected = c.name == "Output" || inputs.contains(&c.name.as_str()) || main.as_deref() == Some(c.name.as_str());
            c.set_instance_props(connected, project.frame_rate.max(1.0), project.duration, p.depth);
            c.props.set_double("OfxImagePropPixelAspectRatio", par);
        }
        drop(clips);
        let status = call(p.entry, "OfxActionCreateInstance", effect.handle(), None, None);
        if !ok(status) {
            return Err(format!("{plugin} refused to create an instance ({})", status_name(status)));
        }
        clip_preferences(p.entry, &effect, p.depth, par);
        let domain = if context == "General" { time_domain(p.entry, &effect, project.duration.max(1.0)) } else { None };
        let id = self.next_instance;
        self.next_instance = self.next_instance.saturating_add(1);
        let pixel_aspect = std::cell::Cell::new(par);
        let gl_attached = std::cell::Cell::new(0);
        let fresh = std::cell::Cell::new(true);
        self.instances.insert(id, Instance { plugin: key, effect, project, interact: None, param_interacts: HashMap::new(), pixel_aspect, gl_attached, fresh });
        Ok((id, domain))
    }

    /// The persistent message of instance `id` (`setPersistentMessage`), if it has one.
    pub fn persistent(&self, id: u64) -> Option<ofx_protocol::PluginMessage> {
        suites::persistent(self.instances.get(&id)?.effect.handle())
    }

    /// `kOfxActionSyncPrivateData` for FilmCraft's values of one effect instance: the values are
    /// stored (and reported, as for a button press), the plug-in writes the state it keeps to
    /// itself into its parameters, and the parameters it wrote come back.
    pub fn sync_private_data(
        &mut self,
        id: u64,
        time: f64,
        values: &BTreeMap<String, ParamValue>,
        keys: &BTreeMap<String, Vec<f64>>,
    ) -> Result<Changes, String> {
        let inst = self.instances.get(&id).ok_or("no such instance")?;
        let plugin = self.plugins.get(&inst.plugin).ok_or("instance without plug-in")?;
        let _times = animation::Scope::begin(time);
        let changed = set_params(&inst.effect, values);
        set_keys(&inst.effect, keys, self.any_time);
        report_edits(plugin.entry, inst, &changed, &[], time, [1.0, 1.0]);
        let before = param_snapshot(&inst.effect);
        // (keyframes it sets here are its own state at that time, not edits: the value now goes)
        let status = call(plugin.entry, "OfxActionSyncPrivateData", inst.effect.handle(), None, None);
        if !ok(status) && status != kOfxStatReplyDefault {
            log::warn!("{}: syncing its private data returned {}", inst.plugin.0, status_name(status));
        }
        Ok(Changes { values: diff(&before, param_snapshot(&inst.effect)), state: param_states(&plugin.info, &inst.effect), keys: Vec::new() })
    }

    /// `kOfxActionPurgeCaches` on every instance.
    pub fn purge_caches(&mut self) {
        for inst in self.instances.values() {
            if let Some(p) = self.plugins.get(&inst.plugin) {
                call(p.entry, "OfxActionPurgeCaches", inst.effect.handle(), None, None);
            }
        }
    }

    /// `kOfxActionBeginInstanceEdit` (`editing`) or `kOfxActionEndInstanceEdit` for instance `id`.
    pub fn edit(&mut self, id: u64, editing: bool) -> Result<(), String> {
        let inst = self.instances.get(&id).ok_or("no such instance")?;
        let p = self.plugins.get(&inst.plugin).ok_or("instance without plug-in")?;
        let action = if editing { "OfxActionBeginInstanceEdit" } else { "OfxActionEndInstanceEdit" };
        call(p.entry, action, inst.effect.handle(), None, None);
        Ok(())
    }

    /// One overlay event: the values FilmCraft sent are stored (and reported as edits, as for a
    /// render), the plug-in's overlay gets the event, and the parameters it changed meanwhile
    /// come back, with the overlay drawn again when the event may have changed it.
    pub fn overlay(&mut self, req: &OverlayRequest) -> Result<InteractResult, String> {
        let key = self.instances.get(&req.instance).ok_or("no such instance")?.plugin.clone();
        let plugin = self.plugins.get(&key).ok_or("instance without plug-in")?;
        let v1 = plugin.overlay.is_some_and(|(_, gl)| gl);
        let known = plugin.overlay_gl;
        // an OpenGL overlay draws into a framebuffer of FilmCraft's view (the context opens on
        // its first OpenGL draw)
        let use_gl = v1 && known == Some(true) && !matches!(self.gl, GlState::Off | GlState::Failed);
        if use_gl {
            self.ensure_gl();
        }
        let mut result = self.overlay_once(req, &req.event, use_gl)?;
        if v1 && known.is_none() && result.drawing.is_some() {
            let gl = result.empty_draw && !matches!(self.gl, GlState::Off | GlState::Failed);
            if let Some(p) = self.plugins.get_mut(&key) {
                p.overlay_gl = Some(gl);
            }
            if gl {
                self.ensure_gl();
                if self.gl.ready().is_some() {
                    let again = self.overlay_once(req, &OverlayEvent::Draw, true)?;
                    result.drawing = again.drawing;
                    result.image = again.image;
                }
            }
        }
        Ok(result)
    }

    fn overlay_once(&mut self, req: &OverlayRequest, event: &OverlayEvent, gl_overlay: bool) -> Result<InteractResult, String> {
        let key = self.instances.get(&req.instance).ok_or("no such instance")?.plugin.clone();
        let name = key.0.clone();
        let plugin = self.plugins.get_mut(&key).ok_or("instance without plug-in")?;
        let (entry, _) = plugin.overlay.ok_or_else(|| format!("{name} has no overlay FilmCraft can draw"))?;
        // the overlay is described once, before its first instance
        if plugin.overlay_descriptor.is_none() {
            let desc = Interact::new(None);
            let status = call(entry, "OfxActionDescribe", desc.handle(), None, None);
            if !ok(status) {
                return Err(format!("{name}: describing its overlay failed ({})", status_name(status)));
            }
            plugin.overlay_descriptor = Some(desc);
        }
        let main = plugin.entry;
        let inst = self.instances.get_mut(&req.instance).ok_or("no such instance")?;
        let _times = animation::Scope::begin(req.time);
        let changed = set_params(&inst.effect, &req.params);
        set_keys(&inst.effect, &req.keys, self.any_time);
        report_edits(main, inst, &changed, &[], req.time, [1.0, 1.0]);
        if inst.interact.is_none() {
            let interact = Interact::new(Some(&inst.effect));
            let status = call(entry, "OfxActionCreateInstance", interact.handle(), None, None);
            if !ok(status) {
                return Err(format!("{name}: creating its overlay failed ({})", status_name(status)));
            }
            inst.interact = Some(interact);
        }
        let interact = inst.interact.as_deref().ok_or("no overlay")?;
        let mut scale = req.pixel_scale.map(|s| if s.is_finite() && s > 0.0 { s.clamp(1e-6, 1e6) } else { 1.0 });
        let gl = match (gl_overlay, self.gl.ready()) {
            (true, Some(g)) => {
                // FilmCraft's view, or the project's frame at the pixel scale
                let (pw, ph) = project_size();
                let fallback = GlView { rect: [0.0, 0.0, pw, ph], size: [(pw / scale[0]).clamp(1.0, 1e6) as u32, (ph / scale[1]).clamp(1.0, 1e6) as u32] };
                let view = req.gl.and_then(GlView::sanitised).or_else(|| fallback.sanitised());
                if let Some(v) = view {
                    // canonical units per framebuffer pixel
                    scale = [(v.rect[2] - v.rect[0]) / f64::from(v.size[0]), (v.rect[3] - v.rect[1]) / f64::from(v.size[1])];
                    interact.props.set_ints("OfxInteractPropViewportSize", &v.size.map(|s| i32::try_from(s).unwrap_or(i32::MAX)));
                }
                view.map(|v| (g, v))
            }
            _ => None,
        };
        interact.props.set_doubles("OfxInteractPropPixelScale", &scale);
        Ok(interact_event(main, entry, interact, &inst.effect, req.time, scale, event, gl))
    }

    /// One event for the interact of parameter `req.param` (a custom parameter UI in Effect
    /// Controls), as [`Host::overlay`]: the interact draws in its own pixels, origin bottom-left,
    /// in a canvas `req.size` large (`kOfxParamPropInteractSize`), at pixel scale 1.
    pub fn param_interact(&mut self, req: &ParamInteractRequest) -> Result<InteractResult, String> {
        let key = self.instances.get(&req.instance).ok_or("no such instance")?.plugin.clone();
        let uses_gl = self.plugins.get(&key).and_then(|p| p.param_interacts.get(&req.param)).is_some_and(|pi| pi.gl);
        if uses_gl {
            self.ensure_gl();
        }
        let mut result = self.param_interact_once(req, &req.event, uses_gl)?;
        // A draw that recorded nothing: maybe it draws with OpenGL. Drawn again with a
        // framebuffer bound, and so from now on.
        if result.empty_draw && !uses_gl && !matches!(self.gl, GlState::Off | GlState::Failed) {
            if let Some(pi) = self.plugins.get_mut(&key).and_then(|p| p.param_interacts.get_mut(&req.param)) {
                pi.gl = true;
            }
            self.ensure_gl();
            if self.gl.ready().is_some() {
                let again = self.param_interact_once(req, &OverlayEvent::Draw, true)?;
                result.drawing = again.drawing;
                result.image = again.image;
            }
        }
        Ok(result)
    }

    fn param_interact_once(&mut self, req: &ParamInteractRequest, event: &OverlayEvent, gl: bool) -> Result<InteractResult, String> {
        let key = self.instances.get(&req.instance).ok_or("no such instance")?.plugin.clone();
        let name = key.0.clone();
        let plugin = self.plugins.get_mut(&key).ok_or("instance without plug-in")?;
        let pi = plugin.param_interacts.get_mut(&req.param).ok_or_else(|| format!("{name}: parameter {} has no interact", req.param))?;
        let entry = pi.entry;
        // described once, before its first instance
        if pi.descriptor.is_none() {
            let desc = Interact::new(None);
            let status = call(entry, "OfxActionDescribe", desc.handle(), None, None);
            if !ok(status) {
                return Err(format!("{name}: describing the interact of {} failed ({})", req.param, status_name(status)));
            }
            pi.descriptor = Some(desc);
        }
        let main = plugin.entry;
        let inst = self.instances.get_mut(&req.instance).ok_or("no such instance")?;
        let _times = animation::Scope::begin(req.time);
        let changed = set_params(&inst.effect, &req.params);
        set_keys(&inst.effect, &req.keys, self.any_time);
        report_edits(main, inst, &changed, &[], req.time, [1.0, 1.0]);
        if !inst.param_interacts.contains_key(&req.param) {
            if inst.param_interacts.len() >= MAX_PARAM_INTERACTS {
                return Err(format!("{name}: too many parameter interacts"));
            }
            let interact = Interact::new(Some(&inst.effect));
            interact.props.set_strs("OfxInteractPropSlaveToParam", &[req.param.as_str()]);
            let status = call(entry, "OfxActionCreateInstance", interact.handle(), None, None);
            if !ok(status) {
                return Err(format!("{name}: creating the interact of {} failed ({})", req.param, status_name(status)));
            }
            inst.param_interacts.insert(req.param.clone(), interact);
        }
        let interact = inst.param_interacts.get(&req.param).ok_or("no interact")?;
        let size = req.size.map(|v| if v.is_finite() { v.clamp(1.0, MAX_INTERACT_SIDE) } else { 1.0 });
        if let Some((p, _)) = inst.effect.params.find(&req.param)
            && let Some(p) = Param::from_handle(p.cast())
        {
            p.props.set_doubles("OfxParamPropInteractSize", &size);
        }
        interact.props.set_ints("OfxInteractPropViewportSize", &size.map(|v| v.round() as i32));
        interact.props.set_doubles("OfxInteractPropPixelScale", &[1.0, 1.0]);
        // (a canvas: its own pixels, origin bottom-left, one framebuffer pixel per point)
        let view = GlView { rect: [0.0, 0.0, size[0].round().max(1.0), size[1].round().max(1.0)], size: size.map(|v| v.round().max(1.0) as u32) };
        let gl = if gl { self.gl.ready().zip(view.sanitised()) } else { None };
        Ok(interact_event(main, entry, interact, &inst.effect, req.time, [1.0, 1.0], event, gl))
    }

    /// `kOfxImageEffectActionGetFramesNeeded`: the frame ranges of each input clip (the render
    /// time alone when the plug-in doesn't say).
    /// A push button: the plug-in's instance-changed action for it, then the dialogs it asked
    /// for (plug-ins open their own windows here: a profile builder, a looks editor), and the
    /// parameters it changed meanwhile, with the parameter states after it.
    pub fn press_button(
        &mut self,
        id: u64,
        param: &str,
        time: f64,
        scale: [f64; 2],
        values: &BTreeMap<String, ParamValue>,
        keys: &BTreeMap<String, Vec<f64>>,
    ) -> Result<Changes, String> {
        self.press_button_at(id, param, time, scale, values, keys, &[])
    }

    /// [`Host::press_button`], where the values named in `time_changed` moved with time (their
    /// animation) rather than by an edit: the plug-in hears of them with `kOfxChangeTime`.
    pub fn press_button_at(
        &mut self,
        id: u64,
        param: &str,
        time: f64,
        scale: [f64; 2],
        values: &BTreeMap<String, ParamValue>,
        keys: &BTreeMap<String, Vec<f64>>,
        time_changed: &[String],
    ) -> Result<Changes, String> {
        let inst = self.instances.get(&id).ok_or("no such instance")?;
        let plugin = self.plugins.get(&inst.plugin).ok_or("instance without plug-in")?;
        if !lock(&inst.effect.params.params).iter().any(|p| p.name == param) {
            return Err(format!("{} has no parameter {param}", inst.plugin.0));
        }
        let _times = animation::Scope::begin(time);
        *lock(&suites::TIME) = (time, 0.0, inst.project.duration.max(1.0));
        let changed = set_params(&inst.effect, values);
        set_keys(&inst.effect, keys, self.any_time);
        // FilmCraft's own edits first, so the plug-in reacts to the button with current values.
        let (timed, edited): (Vec<String>, Vec<String>) = changed.into_iter().partition(|n| time_changed.contains(n));
        let first = report_edits(plugin.entry, inst, &edited, &timed, time, scale);
        instance_changed(plugin.entry, &inst.effect, &timed, time, scale, TIME_CHANGED);
        set_params(&inst.effect, &first);
        let before = param_snapshot(&inst.effect);
        suites::record_key_ops();
        *lock(&suites::DIALOGS) = Some(Vec::new());
        // A plug-in may read its inputs when a button is pressed (a palette taken from the
        // frame): frames come from the app on demand, in host memory at the plug-in's depth.
        let depth = plugin.depth;
        let par = inst.pixel_aspect.get();
        let mut held: Vec<Vec<u8>> = Vec::new();
        let mut fetch = |clip: &str, t: f64| -> Option<ClipImage> {
            if held.len() >= MAX_OTHER_FRAMES {
                return None;
            }
            let crate::frontend::Frame::Pixels { bounds, pixels } = crate::frontend::ask_frame(clip, t)? else { return None };
            let desc = ImageDesc::packed(bounds, ImageMemory::Blob { index: 0 });
            let row = usize::try_from(desc.row_bytes).ok()?;
            let (bytes, row_bytes) = depth::prepare(&pixels, row, bounds, bounds, depth, false).ok()?;
            held.push(bytes);
            let data = held.last()?.as_ptr() as usize;
            Some(ClipImage { data, bounds, rod: bounds, row_bytes: i32::try_from(row_bytes).ok()?, render_scale: scale, depth, alpha: false, pixel_aspect: par })
        };
        for c in lock(&inst.effect.clips).iter() {
            *lock(&c.time) = time;
        }
        suites::with_fetcher(&mut fetch, || instance_changed(plugin.entry, &inst.effect, &[param.to_string()], time, scale, USER_EDITED));
        suites::release_all_images();
        for c in lock(&inst.effect.clips).iter() {
            lock(&c.others).clear();
        }
        let dialogs = lock(&suites::DIALOGS).take().unwrap_or_default();
        for user_data in dialogs {
            // SAFETY: `entry` is the plug-in's mainEntry; the dialog action takes the effect and the
            // plug-in's own user data in the in-args slot, as it was given to RequestDialog.
            let status = unsafe { cstring_call(plugin.entry, "OfxActionDialog", inst.effect.handle(), user_data as OfxPropertySetHandle) };
            if !ok(status) {
                log::warn!("{}: dialog action returned {}", inst.plugin.0, status_name(status));
            }
        }
        let key_ops = suites::take_key_ops();
        let after = param_snapshot(&inst.effect);
        Ok(Changes { values: unkeyed(diff(&before, after), &key_ops), state: param_states(&plugin.info, &inst.effect), keys: key_ops })
    }

    /// `kOfxImageEffectActionGetFramesNeeded`: the frame ranges of each input clip (the render
    /// time alone when the plug-in doesn't say).
    pub fn frames_needed(&mut self, id: u64, time: f64) -> Result<BTreeMap<String, Vec<[f64; 2]>>, String> {
        self.frames_needed_with(id, time, &BTreeMap::new())
    }

    /// [`Host::frames_needed`] with the app's values `params`, which the coming render brings. As
    /// for [`Host::region`], they are set for the action alone.
    pub fn frames_needed_with(&mut self, id: u64, time: f64, params: &BTreeMap<String, ParamValue>) -> Result<BTreeMap<String, Vec<[f64; 2]>>, String> {
        let inst = self.instances.get(&id).ok_or("no such instance")?;
        let plugin = self.plugins.get(&inst.plugin).ok_or("instance without plug-in")?;
        let _times = animation::Scope::begin(time);
        let saved: Vec<(ParamData, Vec<Vec<(f64, f64)>>)> =
            lock(&inst.effect.params.params).iter().map(|p| (lock(&p.value).clone(), lock(&p.curves).clone())).collect();
        set_params(&inst.effect, params);
        let inputs: Vec<String> = lock(&inst.effect.clips).iter().map(|c| c.name.clone()).filter(|n| n != "Output").collect();
        let in_args = PropertySet::new();
        in_args.set_double("OfxPropTime", time);
        let out = PropertySet::new();
        for c in &inputs {
            out.set_doubles(&format!("OfxImageClipPropFrameRange_{c}"), &[time, time]);
        }
        let status = call(plugin.entry, "OfxImageEffectActionGetFramesNeeded", inst.effect.handle(), Some(&in_args), Some(&out));
        for (p, (value, curves)) in lock(&inst.effect.params.params).iter().zip(saved) {
            *lock(&p.value) = value;
            *lock(&p.curves) = curves;
        }
        let mut ranges = BTreeMap::new();
        for c in inputs {
            let v = if status == kOfxStatOK { out.doubles(&format!("OfxImageClipPropFrameRange_{c}")) } else { vec![time, time] };
            let pairs: Vec<[f64; 2]> =
                v.as_chunks::<2>().0.iter().filter(|p| p[0].is_finite() && p[1].is_finite()).map(|p| [p[0].min(p[1]), p[0].max(p[1])]).take(64).collect();
            ranges.insert(c, if pairs.is_empty() { vec![[time, time]] } else { pairs });
        }
        Ok(ranges)
    }

    /// The output's region of definition (pixels at the render scale, origin at the frame's
    /// bottom-left corner) for a render with FilmCraft's values and inputs `req`, so FilmCraft
    /// can make the output large enough before it renders. The values are set for the action
    /// alone: the ones the instance had are put back, so the render that follows tells the
    /// plug-in about the edits as usual.
    pub fn region(&mut self, req: &RegionRequest) -> Result<Option<[i32; 4]>, String> {
        let inst = self.instances.get(&req.instance).ok_or("no such instance")?;
        let plugin = self.plugins.get(&inst.plugin).ok_or("instance without plug-in")?;
        let _times = animation::Scope::begin(req.time);
        let saved: Vec<(ParamData, Vec<Vec<(f64, f64)>>)> =
            lock(&inst.effect.params.params).iter().map(|p| (lock(&p.value).clone(), lock(&p.curves).clone())).collect();
        set_params(&inst.effect, &req.params);
        set_keys(&inst.effect, &req.keys, self.any_time);
        let par = sane_pixel_aspect(req.pixel_aspect);
        let geo = [req.render_scale[0] / par, req.render_scale[1]];
        for c in lock(&inst.effect.clips).iter() {
            *lock(&c.rod) = req.inputs.get(&c.name).map(|b| region::to_canonical(*b, geo));
        }
        let rod = region_of_definition(plugin.entry, &inst.effect, req.time, req.render_scale);
        for c in lock(&inst.effect.clips).iter() {
            *lock(&c.rod) = None;
        }
        for (p, (value, curves)) in lock(&inst.effect.params.params).iter().zip(saved) {
            *lock(&p.value) = value;
            *lock(&p.curves) = curves;
        }
        // infinite edges are the inputs' (their union): the picture, not the most it can grow
        let within = req.inputs.values().copied().reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]);
        Ok(rod.and_then(|r| region::bounded(r, geo, within)))
    }

    /// The colourspaces a colour-managed instance prefers with FilmCraft's values `req`
    /// (`kOfxImageEffectActionGetClipPreferences`). As for [`Host::region`], the values are set
    /// for the action alone and the instance's are put back; its clip preferences are asked
    /// for again with them, so its clips are as they were.
    pub fn colour(&mut self, req: &ColourRequest) -> Result<BTreeMap<String, Vec<String>>, String> {
        let inst = self.instances.get(&req.instance).ok_or("no such instance")?;
        let plugin = self.plugins.get(&inst.plugin).ok_or("instance without plug-in")?;
        let _times = animation::Scope::begin(req.time);
        let saved: Vec<(ParamData, Vec<Vec<(f64, f64)>>)> =
            lock(&inst.effect.params.params).iter().map(|p| (lock(&p.value).clone(), lock(&p.curves).clone())).collect();
        set_params(&inst.effect, &req.params);
        set_keys(&inst.effect, &req.keys, self.any_time);
        let par = inst.pixel_aspect.get();
        clip_preferences(plugin.entry, &inst.effect, plugin.depth, par);
        let preferred = preferred_colourspaces(&inst.effect);
        for (p, (value, curves)) in lock(&inst.effect.params.params).iter().zip(saved) {
            *lock(&p.value) = value;
            *lock(&p.curves) = curves;
        }
        clip_preferences(plugin.entry, &inst.effect, plugin.depth, par);
        Ok(preferred)
    }

    pub fn destroy_instance(&mut self, id: u64) -> Result<(), String> {
        let inst = self.instances.remove(&id).ok_or("no such instance")?;
        suites::forget_persistent(inst.effect.handle());
        if let Some(p) = self.plugins.get(&inst.plugin) {
            // the interacts go first: they may refer to the effect
            if let (Some(i), Some((entry, _))) = (&inst.interact, p.overlay) {
                call(entry, "OfxActionDestroyInstance", i.handle(), None, None);
            }
            for (name, i) in &inst.param_interacts {
                if let Some(pi) = p.param_interacts.get(name) {
                    call(pi.entry, "OfxActionDestroyInstance", i.handle(), None, None);
                }
            }
            // with the context it was attached to current, as ofxGPURender.h asks
            if inst.gl_attached.get() == 1
                && let Some(g) = self.gl.ready()
                && g.make_current().is_ok()
            {
                call(p.entry, "OfxActionOpenGLContextDetached", inst.effect.handle(), None, None);
            }
            call(p.entry, "OfxActionDestroyInstance", inst.effect.handle(), None, None);
        }
        Ok(())
    }

    /// Renders one frame. `blobs` are the request's blobs. A plug-in whose OpenGL render fails
    /// renders again on the CPU (pictures in host memory only: FilmCraft's GPU memory can't).
    pub fn render(&mut self, req: &RenderRequest, blobs: &[Vec<u8>]) -> Result<Rendered, String> {
        if req.gpu == Some(GpuApi::OpenGl) {
            self.ensure_gl();
        }
        self.no_gl = false;
        let result = self.render_once(req, blobs);
        let host_memory = req.inputs.values().chain(std::iter::once(&req.output)).all(|d| !matches!(d.memory, ImageMemory::Gpu(_)));
        match result {
            Err(e) if e.starts_with(GL_RETRY) && host_memory => {
                log::info!("{e}; rendering on the CPU");
                if let Some(g) = self.gl.ready() {
                    g.flush();
                }
                self.no_gl = true;
                let again = self.render_once(req, blobs);
                self.no_gl = false;
                again
            }
            r => r,
        }
    }

    fn render_once(&mut self, req: &RenderRequest, blobs: &[Vec<u8>]) -> Result<Rendered, String> {
        let started = std::time::Instant::now();
        for desc in req.inputs.values().chain(std::iter::once(&req.output)) {
            if let ImageMemory::Shared { name, len, .. } = &desc.memory
                && !self.mappings.contains_key(name)
            {
                if self.mappings.len() >= 8 {
                    self.unmap_all();
                }
                let m = Mapping::open(name, *len)?;
                // Pinned memory makes CUDA uploads and downloads several times faster.
                if let Some(c) = &self.cuda {
                    if c.pin(m.base(), m.len()) {
                        self.pinned.push(m.base() as usize);
                        log::debug!("shared memory {name} ({} MB) pinned for CUDA copies", m.len() >> 20);
                    } else {
                        log::debug!("shared memory {name} couldn't be pinned: CUDA copies from it are slower");
                    }
                }
                self.mappings.insert(name.clone(), m);
            }
        }
        let inst = self.instances.get(&req.instance).ok_or("no such instance")?;
        let plugin = self.plugins.get(&inst.plugin).ok_or("instance without plug-in")?;
        // Values at other times are FilmCraft's, asked for while the request lasts.
        let _times = animation::Scope::begin(req.time);
        let changed = set_params(&inst.effect, &req.params);
        set_keys(&inst.effect, &req.keys, self.any_time);
        // Clip preferences follow the parameters the plug-in lists as their masters
        // (`kOfxImageEffectPropClipPreferencesSlaveParam`, a colourspace choice…).
        let masters = inst.effect.props.strings("OfxImageEffectPropClipPreferencesSlaveParam");
        let prefs_changed = changed.iter().any(|n| masters.contains(n));
        // The plug-in hears about every value that changed since its last request, as hosts tell
        // plug-ins about edits: animated ones as time changes, the others as user edits. What it
        // sets itself in reaction to the edits goes back to FilmCraft; reactions to time don't.
        // The host moves a transition (its progress) and a retimer (its source time) along as
        // time passes: not user edits.
        let moved = host_param(&inst.plugin.1);
        // The app may also say which values moved with time (`time_changed`: it has no keyframe
        // times to send).
        let (timed, edited): (Vec<String>, Vec<String>) =
            changed.into_iter().partition(|n| req.keys.contains_key(n) || moved == Some(n.as_str()) || req.time_changed.contains(n));
        let before = param_snapshot(&inst.effect);
        suites::record_key_ops();
        let first = report_edits(plugin.entry, inst, &edited, &timed, req.time, req.render_scale);
        let key_ops = suites::take_key_ops();
        let plugin_changed = unkeyed(diff(&before, param_snapshot(&inst.effect)), &key_ops);
        instance_changed(plugin.entry, &inst.effect, &timed, req.time, req.render_scale, TIME_CHANGED);
        set_params(&inst.effect, &first);
        let depth = plugin.depth;
        let scale = req.render_scale;
        // pixels per canonical unit: canonical x is pixels widened by their aspect
        let par = sane_pixel_aspect(req.pixel_aspect);
        let geo = [scale[0] / par, scale[1]];
        *lock(&suites::TIME) = (req.time, 0.0, inst.project.duration.max(1.0));
        // Optional inputs are connected while FilmCraft sends them an image; the plug-in hears of
        // each change (and is asked for its clip preferences again: a mask may want alpha alone).
        let mut connections = Vec::new();
        for c in lock(&inst.effect.clips).iter() {
            if c.name == "Output" || c.name == "Source" {
                continue;
            }
            let now = req.inputs.contains_key(&c.name);
            if now != c.connected() {
                c.props.set_int("OfxImageClipPropConnected", i32::from(now));
                connections.push(c.name.clone());
            }
        }
        // The clips' pixel aspect is the one of the clip being rendered (one instance serves
        // every clip of a sequence): the plug-in is asked for its preferences again when it
        // changes.
        let par_changed = (inst.pixel_aspect.get() - par).abs() > 1e-9;
        if par_changed {
            inst.pixel_aspect.set(par);
            for c in lock(&inst.effect.clips).iter() {
                c.props.set_double("OfxImagePropPixelAspectRatio", par);
            }
        }
        if !connections.is_empty() {
            report_changes(plugin.entry, &inst.effect, &connections, "OfxTypeClip", req.time, scale, USER_EDITED);
        }
        if !connections.is_empty() || par_changed || prefs_changed {
            clip_preferences(plugin.entry, &inst.effect, depth, par);
        }
        // Colour management: each input is in the colourspace FilmCraft says (masks and inputs
        // FilmCraft leaves out have none), and the plug-in says what the output will be.
        let output_colourspace = req.colour.as_ref().map(|c| colour_render_setup(plugin.entry, &inst.effect, c));
        // Each input's region of definition is its picture (canonical coordinates).
        for c in lock(&inst.effect.clips).iter() {
            *lock(&c.rod) = req.inputs.get(&c.name).map(|d| region::to_canonical(d.bounds, geo));
        }
        // The output region shrinks the render window (the rest of the output is cleared, in
        // host or GPU memory); FilmCraft makes the output as large as the region it allows.
        let mut window = req.window;
        if let Some(rod) = region_of_definition(plugin.entry, &inst.effect, req.time, scale).and_then(|r| region::to_pixels(r, geo)) {
            window = region::intersect(window, rod).unwrap_or([window[0], window[1], window[0], window[1]]);
        }
        let empty = window[0] >= window[2] || window[1] >= window[3];
        if window != req.window {
            log::debug!("{}: region of definition shrinks the render window {:?} to {:?}", inst.plugin.0, req.window, window);
        }
        // What each input must cover: the region the plug-in reads, padded with transparent
        // pixels where it reaches beyond the frame.
        let names: Vec<String> = req.inputs.keys().cloned().collect();
        let rois =
            if empty { HashMap::new() } else { regions_of_interest(plugin.entry, &inst.effect, req.time, scale, region::to_canonical(window, geo), &names) };
        let alpha_clips: Vec<String> = lock(&inst.effect.clips).iter().filter(|c| c.is_alpha()).map(|c| c.name.clone()).collect();
        // Plug-ins that don't take float pictures render on the CPU, where the helper converts.
        let api = req.gpu.filter(|api| depth == Depth::Float && plugin.info.gpu.get(api).is_some_and(|s| s.available()));
        let gpu = match api {
            Some(GpuApi::Cuda) => Some(Gpu::Cuda(self.cuda.as_ref().ok_or("CUDA rendering asked for, but this helper has no CUDA device")?)),
            Some(GpuApi::OpenCl) => Some(Gpu::OpenCl(self.opencl.as_ref().ok_or("OpenCL rendering asked for, but this helper has no OpenCL device")?)),
            // OpenGL when it opened, the instance accepts the context and the picture fits its
            // textures; else the CPU (from host memory)
            Some(GpuApi::OpenGl) => match self.gl.ready() {
                Some(g) if !self.no_gl && gl_usable(g, plugin.entry, inst, req) => Some(Gpu::OpenGl(g)),
                _ => None,
            },
            // Not implemented in the helper (FilmCraft only asks for APIs the helper lists).
            Some(GpuApi::Metal) | None => None,
        };
        if let Some(g) = gpu {
            g.make_current()?;
        }
        let mappings = &self.mappings;
        let float_row = |desc: &ImageDesc| i32::try_from(desc.row_bytes).unwrap_or(i32::MAX);
        // Rows of a picture converted to the plug-in's depth, tightly packed.
        let converted_row = |desc: &ImageDesc| -> Result<(usize, i32), String> {
            let row = (desc.width() as usize).checked_mul(depth.pixel_bytes()).ok_or("picture too large")?;
            Ok((row, i32::try_from(row).map_err(|_| "picture too large")?))
        };
        let size = |desc: &ImageDesc| -> Result<(usize, usize, usize), String> {
            Ok((desc.width() as usize, desc.height() as usize, usize::try_from(desc.row_bytes).map_err(|_| "rows too long")?))
        };
        // Host memory behind a CPU-side image: a blob of this request or a shared region.
        let host_bytes = |desc: &ImageDesc, what: &str| -> Result<(*mut u8, usize), String> {
            let len = usize::try_from(desc.byte_len().ok_or_else(|| format!("bad {what} size"))?).map_err(|_| format!("{what} too large"))?;
            match &desc.memory {
                ImageMemory::Blob { index } => {
                    let b = blobs.get(*index as usize).ok_or_else(|| format!("missing {what} blob"))?;
                    if b.len() < len {
                        return Err(format!("{what} has {} bytes, needs {len}", b.len()));
                    }
                    // Plug-ins only read inputs; the cast is for OFX's `void *`.
                    Ok((b.as_ptr().cast_mut(), len))
                }
                ImageMemory::Shared { name, offset, .. } => {
                    let m = mappings.get(name).ok_or("shared memory not open")?;
                    Ok((m.range(*offset, len as u64).ok_or_else(|| format!("{what} lies outside its shared memory"))?, len))
                }
                ImageMemory::Gpu(_) => Err(format!("{what} is in GPU memory")),
            }
        };

        let mut device: Vec<Buffer<'_>> = Vec::new();
        // FilmCraft's GPU memory behind inputs padded on the device: (index in `device` of the
        // padded copy, the import, where it goes), copied once imported memory is the API's.
        let mut imports: Vec<Buffer<'_>> = Vec::new();
        let mut pads: Vec<Pad> = Vec::new();
        // Inputs converted to the plug-in's depth, padded or reduced to alpha. Each buffer's
        // heap block stays put while the list grows, so the addresses handed to the plug-in stay
        // valid until the end.
        let mut converted: Vec<Vec<u8>> = Vec::new();
        let mut images: Vec<(String, ClipImage)> = Vec::new();
        // Inputs at the render time, then other frames of temporal plug-ins.
        let mut others: Vec<(String, f64, ClipImage)> = Vec::new();
        let all = req.inputs.iter().map(|(c, d)| (c, None, d)).chain(req.other_frames.iter().take(MAX_OTHER_FRAMES).map(|f| (&f.clip, Some(f.time), &f.image)));
        for (clip, at, desc) in all {
            let alpha = alpha_clips.contains(clip);
            // (an infinite region of interest, the default of a plug-in with an infinite region
            // of definition, needs no padding: there is nothing beyond the picture to give)
            let bounds = match rois.get(clip).and_then(|r| region::bounded(*r, geo, Some(desc.bounds))) {
                Some(roi) => region::padded(desc.bounds, roi),
                None => desc.bounds,
            };
            let reshape = alpha || bounds != desc.bounds;
            if bounds != desc.bounds && at.is_none() {
                log::debug!("{}: {clip} padded from {:?} to {:?} for its region of interest", inst.plugin.0, desc.bounds, bounds);
            }
            // `desc` converted for the plug-in: (bytes, row length).
            let prepared = |to: Depth| -> Result<(Vec<u8>, usize), String> {
                let (p, len) = host_bytes(desc, clip)?;
                let (_, _, src_row) = size(desc)?;
                // SAFETY: `p` points to `len` readable bytes (checked by `host_bytes`).
                let src = unsafe { std::slice::from_raw_parts(p.cast_const(), len) };
                depth::prepare(src, src_row, desc.bounds, bounds, to, alpha).map_err(|e| format!("{clip}: {e}"))
            };
            let row_i32 = |row: usize| i32::try_from(row).map_err(|_| "picture too large".to_string());
            let (addr, row, bounds) = match (&desc.memory, gpu) {
                // FilmCraft's GPU memory is padded on the device for a region of interest beyond
                // it (RGBA: alpha-only inputs never come from GPU memory), else used as it is.
                (ImageMemory::Gpu(g), Some(c)) if bounds != desc.bounds && !alpha => {
                    let len = desc.byte_len().ok_or("bad input size")?;
                    let w = usize::try_from(i64::from(bounds[2]) - i64::from(bounds[0])).map_err(|_| "bad padding")?;
                    let h = usize::try_from(i64::from(bounds[3]) - i64::from(bounds[1])).map_err(|_| "bad padding")?;
                    let row = w.checked_mul(16).ok_or("picture too large")?;
                    let src_row = usize::try_from(desc.row_bytes).map_err(|_| "rows too long")?;
                    let rect = region::Rect2d::placed(desc.bounds, src_row, bounds, row).ok_or("padding outside the picture")?;
                    imports.push(c.import(g, len)?);
                    device.push(c.alloc(row.checked_mul(h).ok_or("picture too large")?.max(16))?);
                    pads.push(Pad { padded: device.len() - 1, import: imports.len() - 1, rect, bounds, inner: desc.bounds, row });
                    (device.last().map_or(0, Buffer::image_data), row_i32(row)?, bounds)
                }
                (ImageMemory::Gpu(g), Some(c)) => {
                    let len = desc.byte_len().ok_or("bad input size")?;
                    device.push(c.import(g, len)?);
                    (device.last().map_or(0, Buffer::image_data), float_row(desc), desc.bounds)
                }
                (_, Some(c)) if reshape => {
                    let (bytes, row) = prepared(Depth::Float)?;
                    let d = c.alloc(bytes.len().max(16))?;
                    d.upload(&bytes)?;
                    device.push(d);
                    (device.last().map_or(0, Buffer::image_data), row_i32(row)?, bounds)
                }
                (_, Some(c)) => {
                    let (p, len) = host_bytes(desc, clip)?;
                    let d = c.alloc(len)?;
                    // SAFETY: `p` points to `len` readable bytes (checked by `host_bytes`).
                    d.upload(unsafe { std::slice::from_raw_parts(p, len) })?;
                    device.push(d);
                    (device.last().map_or(0, Buffer::image_data), float_row(desc), desc.bounds)
                }
                (_, None) if reshape => {
                    let (bytes, row) = prepared(depth)?;
                    converted.push(bytes);
                    (converted.last().map_or(0, |b| b.as_ptr() as usize), row_i32(row)?, bounds)
                }
                (_, None) if depth != Depth::Float => {
                    let (p, len) = host_bytes(desc, clip)?;
                    let (w, h, src_row) = size(desc)?;
                    // SAFETY: `p` points to `len` readable bytes (checked by `host_bytes`).
                    let src = unsafe { std::slice::from_raw_parts(p.cast_const(), len) };
                    converted.push(depth::encode(src, src_row, w, h, depth).map_err(|e| format!("{clip}: {e}"))?);
                    (converted.last().map_or(0, |b| b.as_ptr() as usize), converted_row(desc)?.1, desc.bounds)
                }
                (_, None) => (host_bytes(desc, clip)?.0 as usize, float_row(desc), desc.bounds),
            };
            let image = ClipImage { data: addr, bounds, rod: desc.bounds, row_bytes: row, render_scale: scale, depth, alpha, pixel_aspect: par };
            match at {
                None => images.push((clip.clone(), image)),
                Some(t) => others.push((clip.clone(), t, image)),
            }
        }
        let out_len = usize::try_from(req.output.byte_len().ok_or("bad output size")?).map_err(|_| "output too large")?;
        let mut out_blob = Vec::new();
        let out_host: Option<*mut u8> = match &req.output.memory {
            ImageMemory::Blob { .. } => {
                out_blob = vec![0u8; out_len];
                Some(out_blob.as_mut_ptr())
            }
            ImageMemory::Shared { .. } => Some(host_bytes(&req.output, "output")?.0),
            ImageMemory::Gpu(_) => None,
        };
        // The plug-in renders into this when its depth isn't float.
        let mut out_converted: Vec<u8> = Vec::new();
        let (out_addr, out_row) = match (&req.output.memory, gpu) {
            (ImageMemory::Gpu(g), Some(c)) => {
                device.push(c.import(g, out_len as u64)?);
                (device.last().map_or(0, Buffer::image_data), float_row(&req.output))
            }
            (_, Some(c)) => {
                device.push(c.alloc(out_len)?);
                (device.last().map_or(0, Buffer::image_data), float_row(&req.output))
            }
            (ImageMemory::Gpu(_), None) => return Err("GPU output for a CPU render".into()),
            (_, None) if depth != Depth::Float => {
                let (row, row_i32) = converted_row(&req.output)?;
                // No larger than the float output, which `out_len` already sized.
                out_converted = vec![0u8; row.checked_mul(req.output.height() as usize).ok_or("output too large")?];
                (out_converted.as_mut_ptr() as usize, row_i32)
            }
            (_, None) => (out_host.map_or(0, |p| p as usize), float_row(&req.output)),
        };
        let ob = req.output.bounds;
        images.push((
            "Output".to_string(),
            ClipImage { data: out_addr, bounds: ob, rod: ob, row_bytes: out_row, render_scale: scale, depth, alpha: false, pixel_aspect: par },
        ));

        // (a retimer's Source image is the frame its source time shows, not the render time's)
        let input_time = req.input_time.filter(|t| t.is_finite()).unwrap_or(req.time);
        for c in lock(&inst.effect.clips).iter() {
            *lock(&c.image) = images.iter().find(|(n, _)| *n == c.name).map(|(_, i)| *i);
            *lock(&c.others) = others.iter().filter(|(n, _, _)| *n == c.name).map(|(_, t, i)| (*t, *i)).collect();
            *lock(&c.time) = if c.name == "Output" { req.time } else { input_time };
        }
        // Frames a temporal plug-in asks for beyond the ones sent, from the app on demand.
        let mut fetched_maps: HashMap<String, Mapping> = HashMap::new();
        // Pixels the app handed over; each buffer's heap block stays put while the list grows.
        let mut fetched_owned: Vec<Vec<u8>> = Vec::new();
        let mut fetched_dev: Vec<Buffer<'_>> = Vec::new();
        let mut fetch = |clip: &str, t: f64| -> Option<ClipImage> {
            if depth != Depth::Float || fetched_maps.len() + fetched_owned.len() >= MAX_OTHER_FRAMES {
                return None;
            }
            let (bounds, row_bytes, p, bytes) = match crate::frontend::ask_frame(clip, t)? {
                crate::frontend::Frame::Desc(desc) => {
                    let ImageMemory::Shared { name, len, offset } = &desc.memory else { return None };
                    if !fetched_maps.contains_key(name) {
                        fetched_maps.insert(name.clone(), Mapping::open(name, *len).ok()?);
                    }
                    let bytes = desc.byte_len()?;
                    (desc.bounds, desc.row_bytes, fetched_maps.get(name)?.range(*offset, bytes)?, bytes)
                }
                crate::frontend::Frame::Pixels { bounds, pixels } => {
                    let desc = ImageDesc::packed(bounds, ImageMemory::Blob { index: 0 });
                    let bytes = desc.byte_len()?;
                    if (pixels.len() as u64) < bytes {
                        return None;
                    }
                    fetched_owned.push(pixels);
                    (bounds, desc.row_bytes, fetched_owned.last()?.as_ptr().cast_mut(), bytes)
                }
            };
            let data = match gpu {
                Some(c) => {
                    let d = c.alloc(usize::try_from(bytes).ok()?).ok()?;
                    // SAFETY: `bytes` bytes at `p` are readable: checked against the mapping by
                    // `range`, or against the length of the pixels handed over.
                    d.upload(unsafe { std::slice::from_raw_parts(p, bytes as usize) }).ok()?;
                    let ptr = d.image_data();
                    fetched_dev.push(d);
                    ptr
                }
                None => p as usize,
            };
            Some(ClipImage {
                data,
                bounds,
                rod: bounds,
                row_bytes: i32::try_from(row_bytes).ok()?,
                render_scale: scale,
                depth,
                alpha: false,
                pixel_aspect: par,
            })
        };
        // An OpenGL render draws into a framebuffer the output's size, copied into the output
        // buffer afterwards.
        let target = match gpu {
            Some(Gpu::OpenGl(g)) if !empty => {
                let (w, h) =
                    (i32::try_from(req.output.width()).map_err(|_| "output too wide")?, i32::try_from(req.output.height()).map_err(|_| "output too tall")?);
                Some(g.begin_target(w, h)?)
            }
            _ => None,
        };
        if let Some(g) = gpu {
            g.begin(&device)?;
            if let Err(e) = g.begin(&imports) {
                let _ = g.end(&device);
                return Err(e);
            }
            // padded inputs: transparent margins around FilmCraft's picture
            let padded = pads.iter().try_for_each(|p| -> Result<(), String> {
                let (Some(dst), Some(src)) = (device.get(p.padded), imports.get(p.import)) else { return Err("padded input missing".into()) };
                dst.clear_outside(p.row, p.bounds, p.inner)?;
                dst.copy_rect_from(src, &p.rect)
            });
            if let Err(e) = padded {
                let _ = g.end(&imports);
                let _ = g.end(&device);
                return Err(e);
            }
        }
        let prepared_at = started.elapsed();
        let mut result = if empty {
            Ok(None)
        } else {
            suites::with_fetcher(&mut fetch, || match (gpu, &target) {
                (Some(Gpu::OpenGl(g)), Some(t)) => {
                    crate::gl::with_render(g, t, || render_actions(plugin.entry, &inst.effect, req, window, gpu, Some(t.texture)))
                }
                _ => render_actions(plugin.entry, &inst.effect, req, window, gpu, None),
            })
        };
        // (the plug-in may queue GPU work it doesn't wait for: that is counted in the download)
        let rendered_at = started.elapsed();
        // what the plug-in drew goes into the output buffer (unless it said identity or failed)
        if let (Some(Gpu::OpenGl(g)), Some(t)) = (gpu, target) {
            let rendered = matches!(result, Ok(None));
            let out = if rendered { device.last().and_then(Buffer::gl) } else { None };
            let row = usize::try_from(req.output.row_bytes).map_err(|_| "rows too long")?;
            if let Err(e) = g.end_target(t, out, row)
                && rendered
            {
                result = Err(e);
            }
        }
        suites::release_all_images();
        for c in lock(&inst.effect.clips).iter() {
            *lock(&c.image) = None;
            lock(&c.others).clear();
            *lock(&c.rod) = None;
        }
        // Pixels outside the window are transparent (an output region smaller than the frame),
        // unless the plug-in says the output is an input unchanged.
        let identity = matches!(result, Ok(Some(_)));
        // An identity output is that input, in its colourspace.
        let output_colourspace = match (&result, output_colourspace) {
            (Ok(Some((clip, _))), Some(_)) => Some(clip_colourspace(&inst.effect, clip).unwrap_or_default()),
            (_, cs) => cs,
        };
        let clear = window != req.window && !identity;
        // The plug-in may say the output is another frame of that input (a frame hold, an
        // offset): the app's picture of it, one sent already or asked for now. The input at hand
        // stands in when the app has none.
        let slipped: Option<(ImageDesc, Vec<u8>)> = match &result {
            Ok(Some((clip, t))) if (t - input_time).abs() > 1e-3 && out_host.is_some() => {
                let sent = req.other_frames.iter().find(|f| f.clip == *clip && (f.time - t).abs() < 1e-3 && !matches!(f.image.memory, ImageMemory::Gpu(_)));
                match sent {
                    Some(f) => Some((f.image.clone(), Vec::new())),
                    None => match crate::frontend::ask_frame(clip, *t) {
                        Some(crate::frontend::Frame::Pixels { bounds, pixels }) => {
                            let desc = ImageDesc::packed(bounds, ImageMemory::Blob { index: 0 });
                            desc.byte_len().is_some_and(|n| n <= pixels.len() as u64).then_some((desc, pixels))
                        }
                        Some(crate::frontend::Frame::Desc(desc)) => match &desc.memory {
                            ImageMemory::Shared { name, len, offset } => Mapping::open(name, *len).ok().and_then(|m| {
                                let n = desc.byte_len()?;
                                let p = m.range(*offset, n)?;
                                // SAFETY: `n` readable bytes at `p`, checked by `range`.
                                let bytes = unsafe { std::slice::from_raw_parts(p.cast_const(), usize::try_from(n).ok()?) }.to_vec();
                                Some((ImageDesc { memory: ImageMemory::Blob { index: 0 }, ..desc.clone() }, bytes))
                            }),
                            _ => None,
                        },
                        None => None,
                    },
                }
            }
            _ => None,
        };
        let from_host = slipped.is_some();

        // The output, written while imported GPU memory is still OpenCL's.
        let write_output = || -> Result<(), String> {
            let Some((src, _)) = result? else {
                if gpu.is_none() && depth != Depth::Float && !empty {
                    let p = out_host.ok_or("output buffer missing")?;
                    let (w, h, dst_row) = size(&req.output)?;
                    // SAFETY: `p` points to `out_len` writable bytes (a blob we own or a checked
                    // shared range), and nothing else refers to them while the slice lives.
                    let dst = unsafe { std::slice::from_raw_parts_mut(p, out_len) };
                    depth::decode(&out_converted, w, h, depth, dst, dst_row)?;
                }
                return Ok(());
            };
            // The plug-in says the output is this input unchanged: FilmCraft's picture, in its
            // place in the output (which may be larger), transparent around it.
            let input = images.iter().position(|(n, _)| *n == src).ok_or_else(|| format!("identity clip {src} has no image"))?;
            let desc = match &slipped {
                Some((desc, _)) => desc,
                None => req.inputs.get(&src).ok_or("identity input missing")?,
            };
            let src_row = usize::try_from(desc.row_bytes).map_err(|_| "rows too long")?;
            let out_row = usize::try_from(req.output.row_bytes).map_err(|_| "rows too long")?;
            // (copied whole when both are laid out alike, else row by row)
            let alike = desc.bounds == req.output.bounds && src_row == out_row;
            let placed = if alike { None } else { region::Rect2d::placed(desc.bounds, src_row, req.output.bounds, out_row) };
            match gpu {
                Some(_) if !from_host => {
                    // (an input padded on the device: its import holds FilmCraft's picture)
                    let i = match pads.iter().find(|p| p.padded == input) {
                        Some(p) => imports.get(p.import),
                        None => device.get(input),
                    };
                    let (Some(o), Some(i)) = (device.last(), i) else { return Err("identity buffers missing".into()) };
                    match placed {
                        Some(rect) => {
                            o.clear_outside(out_row, req.output.bounds, desc.bounds)?;
                            o.copy_rect_from(i, &rect)?;
                        }
                        None => o.copy_from(i)?,
                    }
                }
                _ => {
                    // Copied at float precision, whatever the plug-in's depth.
                    let (from, len) = match &slipped {
                        Some((_, bytes)) if !bytes.is_empty() => (bytes.as_ptr().cast_mut(), bytes.len()),
                        _ => host_bytes(desc, "input")?,
                    };
                    if let Some(to) = out_host
                        && from != to
                    {
                        match placed {
                            Some(rect) if rect.fits(len, out_len) => {
                                // SAFETY: `to` points to `out_len` writable bytes, `from` to
                                // `len` readable ones in another image; `fits` checked every row
                                // lies inside both.
                                let (dst, src) = unsafe { (std::slice::from_raw_parts_mut(to, out_len), std::slice::from_raw_parts(from.cast_const(), len)) };
                                region::clear_outside(dst, out_row, req.output.bounds, desc.bounds);
                                for r in 0..rect.rows {
                                    let (a, b) = (r * rect.src_pitch, rect.dst_offset + r * rect.dst_pitch);
                                    if let (Some(s), Some(d)) = (src.get(a..a + rect.width), dst.get_mut(b..b + rect.width)) {
                                        d.copy_from_slice(s);
                                    }
                                }
                            }
                            _ => {
                                let n = out_len.min(len);
                                // SAFETY: both point to at least `n` bytes (sizes checked above)
                                // in different images.
                                unsafe { std::ptr::copy_nonoverlapping(from.cast_const(), to, n) };
                            }
                        }
                    }
                }
            }
            Ok(())
        };
        let mut written = write_output();
        // FilmCraft's GPU memory as the output: cleared outside the window on the device.
        if written.is_ok() && clear && out_host.is_none() {
            let row = usize::try_from(req.output.row_bytes).map_err(|_| "rows too long")?;
            written = device.last().ok_or_else(|| "output buffer missing".to_string()).and_then(|o| o.clear_outside(row, req.output.bounds, window));
        }
        drop(converted);
        if let Some(g) = gpu {
            // Also after a failed render: imported memory goes back, and no work is left queued.
            let ended_imports = g.end(&imports);
            let ended = g.end(&device);
            written?;
            ended_imports?;
            ended?;
            if let Some(p) = out_host
                && !from_host
            {
                let o = device.last().ok_or("output buffer missing")?;
                // SAFETY: `p` points to `out_len` writable bytes (a blob we own or a checked
                // shared range).
                o.download(unsafe { std::slice::from_raw_parts_mut(p, out_len) })?;
            }
        } else {
            written?;
        }
        if clear && let Some(p) = out_host {
            // SAFETY: `p` points to `out_len` writable bytes (a blob we own or a checked shared
            // range), and nothing else refers to them now.
            let out = unsafe { std::slice::from_raw_parts_mut(p, out_len) };
            region::clear_outside(out, usize::try_from(req.output.row_bytes).map_err(|_| "rows too long")?, req.output.bounds, window);
        }
        let preferred = if req.colour.is_some() { preferred_colourspaces(&inst.effect) } else { BTreeMap::new() };
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        let timings = [ms(prepared_at), ms(rendered_at.saturating_sub(prepared_at)), ms(started.elapsed().saturating_sub(rendered_at))];
        Ok(Rendered {
            timings,
            pixels: out_blob,
            gpu: gpu.map(Gpu::api),
            changed: plugin_changed,
            state: param_states(&plugin.info, &inst.effect),
            keys: key_ops,
            output_colourspace: output_colourspace.filter(|s| !s.is_empty()),
            preferred,
        })
    }

    fn unmap_all(&mut self) {
        if let Some(c) = &self.cuda {
            for p in self.pinned.drain(..) {
                c.unpin(p as *mut u8);
            }
        }
        self.mappings.clear();
    }

    pub fn shutdown(&mut self) {
        let ids: Vec<u64> = self.instances.keys().copied().collect();
        for id in ids {
            let _ = self.destroy_instance(id);
        }
        // once per plug-in, as it was loaded, though it may be described in two contexts
        let mut unloaded = std::collections::HashSet::new();
        for ((id, _), p) in &self.plugins {
            if unloaded.insert(id.as_str()) {
                call(p.entry, "OfxActionUnload", std::ptr::null(), None, None);
            }
        }
    }
}

/// An input padded on the GPU: FilmCraft's picture (`import`, covering `inner`) copied into
/// `padded` (covering `bounds`, rows `row` bytes apart) through `rect`, transparent around it.
struct Pad {
    padded: usize,
    import: usize,
    rect: region::Rect2d,
    bounds: [i32; 4],
    inner: [i32; 4],
    row: usize,
}

/// Loads a plug-in so that DLLs next to it resolve (plug-ins ship their dependencies in the
/// bundle).
///
/// # Safety
/// Runs the binary's initialisers.
unsafe fn load_library(binary: &str) -> Result<Library, libloading::Error> {
    #[cfg(windows)]
    {
        use libloading::os::windows::{LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, Library as WinLibrary};
        let absolute = std::path::absolute(binary).unwrap_or_else(|_| binary.into());
        // SAFETY: forwarded from the caller.
        unsafe { WinLibrary::load_with_flags(absolute, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS) }.map(Library::from)
    }
    #[cfg(not(windows))]
    {
        // SAFETY: forwarded from the caller.
        unsafe { Library::new(binary) }
    }
}

/// The GPU APIs to open (CUDA, OpenCL, OpenGL), and whether FilmCraft's GPU memory may be
/// imported: `OFX_GPU` (or FilmCraft's `FILMCRAFT_OFX_GPU`; `cuda`, `opencl`, `opengl`,
/// comma-separated, or `cpu` for none; `noimport` added keeps frames in shared memory) forces
/// them, for testing one API on a machine that has several. Unset: all, importing. OpenGL opens
/// only when a plug-in first needs it.
fn wanted_gpu_apis() -> (bool, bool, bool, bool) {
    let Ok(v) = std::env::var("OFX_GPU").or_else(|_| std::env::var("FILMCRAFT_OFX_GPU")) else { return (true, true, true, true) };
    parse_gpu_apis(&v)
}

fn parse_gpu_apis(v: &str) -> (bool, bool, bool, bool) {
    let v = v.to_ascii_lowercase();
    let names: Vec<&str> = v.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    let api = |n: &str| matches!(n, "cuda" | "opencl" | "opengl" | "gl" | "cpu" | "none");
    if names.iter().any(|n| !api(n) && *n != "noimport") {
        log::warn!("FILMCRAFT_OFX_GPU={v}: expected cuda, opencl, opengl, cpu or noimport; opening every GPU API");
        return (true, true, true, true);
    }
    let any_api = names.iter().any(|n| api(n));
    let has = |n: &str| !any_api || names.contains(&n);
    (has("cuda"), has("opencl"), has("opengl") || (any_api && names.contains(&"gl")), !names.contains(&"noimport"))
}

/// Whether instance `inst` renders `req` with OpenGL: the picture fits the context's textures
/// and the instance took the context (`kOfxActionOpenGLContextAttached`, sent before its first
/// OpenGL render; a refusal sends it to the CPU for good, out of memory for this render).
fn gl_usable(g: &Gl, entry: OfxPluginEntryPoint, inst: &Instance, req: &RenderRequest) -> bool {
    let fits = |d: &ImageDesc| i64::from(d.width()) <= i64::from(g.max_texture) && i64::from(d.height()) <= i64::from(g.max_texture);
    if !req.inputs.values().chain(std::iter::once(&req.output)).all(fits) {
        log::info!("{}: a picture larger than OpenGL's {} pixel textures renders on the CPU", inst.plugin.0, g.max_texture);
        return false;
    }
    match inst.gl_attached.get() {
        1 => true,
        2 => false,
        _ => {
            if g.make_current().is_err() {
                return false;
            }
            let status = call(entry, "OfxActionOpenGLContextAttached", inst.effect.handle(), None, None);
            match status {
                kOfxStatOK | kOfxStatReplyDefault => {
                    inst.gl_attached.set(1);
                    true
                }
                kOfxStatErrMemory => false,
                other => {
                    log::info!("{} refused the OpenGL context ({}); it renders on the CPU", inst.plugin.0, status_name(other));
                    inst.gl_attached.set(2);
                    false
                }
            }
        }
    }
}

/// `IsIdentity`, then begin-sequence, render and end-sequence. Returns the identity clip and
/// the time of its frame to use, if the plug-in reported one.
fn render_actions(
    entry: OfxPluginEntryPoint,
    effect: &Effect,
    req: &RenderRequest,
    window: [i32; 4],
    gpu: Option<Gpu<'_>>,
    gl_output: Option<u32>,
) -> Result<Option<(String, f64)>, String> {
    let h = effect.handle();
    let (cuda, opencl) = match gpu {
        Some(Gpu::Cuda(c)) => (Some(c), None),
        Some(Gpu::OpenCl(c)) => (None, Some(c)),
        Some(Gpu::OpenGl(_)) | None => (None, None),
    };
    let gl = matches!(gpu, Some(Gpu::OpenGl(_)));
    let gpu_args = |p: &PropertySet| {
        // OpenGL: images come through the OpenGL render suite; the output's texture is bound
        p.set_int("OfxImageEffectPropOpenGLEnabled", i32::from(gl));
        if let Some(t) = gl_output {
            p.set_int("OfxImageEffectPropOpenGLTextureIndex", i32::try_from(t).unwrap_or(0));
            p.set_int("OfxImageEffectPropOpenGLTextureTarget", 0x0DE1);
        }
        p.set_int("OfxImageEffectPropCudaEnabled", i32::from(cuda.is_some()));
        p.set_ptr("OfxImageEffectPropCudaStream", cuda.map_or(std::ptr::null_mut(), |c| c.stream()));
        p.set_int("OfxImageEffectPropMetalEnabled", 0);
        // OFX 1.5 OpenCL buffers: each image's `kOfxImagePropData` is its `cl_mem`.
        p.set_int("OfxImageEffectPropOpenCLEnabled", i32::from(opencl.is_some()));
        p.set_ptr("OfxImageEffectPropOpenCLCommandQueue", opencl.map_or(std::ptr::null_mut(), |c| c.queue()));
    };

    let id_in = PropertySet::new();
    id_in.set_double("OfxPropTime", req.time);
    id_in.set_str("OfxImageEffectPropFieldToRender", "OfxFieldNone");
    id_in.set_ints("OfxImageEffectPropRenderWindow", &window);
    id_in.set_doubles("OfxImageEffectPropRenderScale", &req.render_scale);
    let id_out = PropertySet::new();
    id_out.set_str("OfxPropName", "");
    id_out.set_double("OfxPropTime", req.time);
    if call(entry, "OfxImageEffectActionIsIdentity", h, Some(&id_in), Some(&id_out)) == kOfxStatOK {
        let clip = id_out.string("OfxPropName").unwrap_or_default();
        if !clip.is_empty() {
            let time = id_out.doubles("OfxPropTime").first().copied().filter(|t| t.is_finite()).unwrap_or(req.time);
            return Ok(Some((clip, time)));
        }
    }

    // What kind of render it is: the app's word, else an interactive one (a viewer).
    let render_status = req.status.unwrap_or_default();
    let seq = PropertySet::new();
    seq.set_doubles("OfxImageEffectPropFrameRange", &[req.time, req.time]);
    seq.set_double("OfxImageEffectPropFrameStep", 1.0);
    seq.set_int("OfxPropIsInteractive", i32::from(render_status.interactive));
    seq.set_doubles("OfxImageEffectPropRenderScale", &req.render_scale);
    seq.set_int("OfxImageEffectPropSequentialRenderStatus", i32::from(render_status.sequential));
    seq.set_int("OfxImageEffectPropInteractiveRenderStatus", i32::from(render_status.interactive));
    gpu_args(&seq);
    let gl_failed = |status: OfxStatus| gl && matches!(status, kOfxStatGPUOutOfMemory | kOfxStatGPURenderFailed);
    let status = call(entry, "OfxImageEffectActionBeginSequenceRender", h, Some(&seq), None);
    if gl_failed(status) {
        return Err(format!("{GL_RETRY} ({})", status_name(status)));
    }
    if !ok(status) {
        return Err(format!("begin sequence render failed ({})", status_name(status)));
    }

    let args = PropertySet::new();
    args.set_double("OfxPropTime", req.time);
    args.set_str("OfxImageEffectPropFieldToRender", "OfxFieldNone");
    args.set_ints("OfxImageEffectPropRenderWindow", &window);
    args.set_doubles("OfxImageEffectPropRenderScale", &req.render_scale);
    args.set_int("OfxImageEffectPropSequentialRenderStatus", i32::from(render_status.sequential));
    args.set_int("OfxImageEffectPropInteractiveRenderStatus", i32::from(render_status.interactive));
    args.set_int("OfxImageEffectPropRenderQualityDraft", i32::from(render_status.draft));
    gpu_args(&args);
    let status = call(entry, "OfxImageEffectActionRender", h, Some(&args), None);
    call(entry, "OfxImageEffectActionEndSequenceRender", h, Some(&seq), None);
    if gl_failed(status) {
        return Err(format!("{GL_RETRY} ({})", status_name(status)));
    }
    if !ok(status) {
        return Err(format!("render failed ({})", status_name(status)));
    }
    Ok(None)
}

/// Asks for clip preferences (at creation, and when an input is connected or disconnected),
/// offering RGBA at the plug-in's depth, or alpha alone on clips that only take alpha. A plug-in
/// may ask for alpha alone on an input that takes both (a mask); FilmCraft then sends the alpha
/// channel. Other answers are logged (FilmCraft has no other layout to give).
fn clip_preferences(entry: OfxPluginEntryPoint, effect: &Effect, depth: Depth, par: f64) {
    let out = PropertySet::new();
    let supported = |c: &crate::objects::Clip| c.props.strings("OfxImageEffectPropSupportedComponents");
    for c in lock(&effect.clips).iter() {
        let only_alpha = c.name != "Output" && crate::objects::only_alpha(&supported(c));
        out.set_str(&format!("OfxImageClipPropComponents_{}", c.name), if only_alpha { "OfxImageComponentAlpha" } else { "OfxImageComponentRGBA" });
        out.set_str(&format!("OfxImageClipPropDepth_{}", c.name), depth.ofx_name());
        out.set_double(&format!("OfxImageClipPropPAR_{}", c.name), par);
    }
    out.set_double("OfxImageEffectPropFrameRate", effect.props.doubles("OfxImageEffectPropFrameRate").first().copied().unwrap_or(25.0));
    out.set_str("OfxImageClipPropFieldOrder", "OfxFieldNone");
    out.set_str("OfxImageEffectPropPreMultiplication", "OfxImageAlphaPremultiplied");
    out.set_int("OfxImageClipPropContinuousSamples", 0);
    out.set_int("OfxImageEffectFrameVarying", 0);
    let status = call(entry, "OfxImageEffectActionGetClipPreferences", effect.handle(), None, Some(&out));
    for c in lock(&effect.clips).iter() {
        let comp = out.string(&format!("OfxImageClipPropComponents_{}", c.name)).unwrap_or_default();
        let list = supported(c);
        let takes_alpha = list.iter().any(|s| s == "OfxImageComponentAlpha");
        let alpha = c.name != "Output" && (crate::objects::only_alpha(&list) || (ok(status) && takes_alpha && comp == "OfxImageComponentAlpha"));
        c.set_alpha(alpha);
        if ok(status) && !comp.is_empty() && comp != "OfxImageComponentRGBA" && !(alpha && comp == "OfxImageComponentAlpha") {
            log::warn!("clip {} prefers {comp}; FilmCraft sends {}", c.name, if alpha { "alpha" } else { "RGBA" });
        }
        let wants_par = out.doubles(&format!("OfxImageClipPropPAR_{}", c.name)).first().copied().unwrap_or(par);
        if ok(status) && (wants_par - par).abs() > 1e-6 {
            log::warn!("clip {} prefers pixels {wants_par} wide; FilmCraft sends {par}", c.name);
        }
        let wants = out.string(&format!("OfxImageClipPropDepth_{}", c.name)).unwrap_or_default();
        if ok(status) && wants != depth.ofx_name() && !wants.is_empty() {
            log::warn!("clip {} prefers {wants}; FilmCraft sends {}", c.name, depth.ofx_name());
        }
        // (OFX 1.5 colour management; nothing when the plug-in doesn't say)
        let preferred = if ok(status) { sanitise_colourspaces(&out.strings(&format!("OfxImageClipPropPreferredColourspaces_{}", c.name))) } else { Vec::new() };
        *lock(&c.preferred) = preferred;
    }
}

/// Sets an instance's colour management properties (`ofxColour.h`): the negotiated style,
/// config and display colourspace, or style None.
fn set_instance_colour(props: &PropertySet, colour: Option<&InstanceColour>) {
    match colour {
        Some(c) => {
            props.set_str("OfxImageEffectPropColourManagementStyle", c.style.ofx_name());
            props.set_str("OfxImageEffectPropColourManagementConfig", &c.config);
            props.set_str("OfxImageEffectPropDisplayColourspace", &c.display);
        }
        None => {
            props.set_str("OfxImageEffectPropColourManagementStyle", ColourStyle::None.ofx_name());
            props.remove("OfxImageEffectPropColourManagementConfig");
            props.remove("OfxImageEffectPropDisplayColourspace");
        }
    }
}

/// Each clip's preferred colourspaces, as of the last clip preferences.
fn preferred_colourspaces(effect: &Effect) -> BTreeMap<String, Vec<String>> {
    sanitise_preferred(lock(&effect.clips).iter().map(|c| (c.name.clone(), lock(&c.preferred).clone())).collect())
}

/// The colourspace clip `name` is in (`kOfxImageClipPropColourspace`), if it has one.
fn clip_colourspace(effect: &Effect, name: &str) -> Option<String> {
    let clips = lock(&effect.clips);
    clips.iter().find(|c| c.name == name)?.props.string("OfxImageClipPropColourspace").filter(|s| !s.is_empty())
}

/// The prefix of a clip cross-reference (`OfxColourspace_<clip>`).
const CLIP_REFERENCE: &str = "OfxColourspace_";

/// Before a colour-managed render: sets the inputs' colourspaces as FilmCraft sends them
/// (removed on clips it says nothing about: masks, alpha-only and unconnected inputs), then asks
/// the plug-in for its output's (`kOfxImageEffectActionGetOutputColourspace`, with FilmCraft's
/// preferences) and sets it on the output clip. Returns it with cross-references resolved; the
/// first input's colourspace when the plug-in leaves it to the host, or names nothing usable.
fn colour_render_setup(entry: OfxPluginEntryPoint, effect: &Effect, colour: &RenderColour) -> String {
    let mut first: Option<String> = None;
    for c in lock(&effect.clips).iter() {
        if c.name == "Output" {
            continue;
        }
        // OFX: colour management is off on masks and on clips that get alpha alone
        let managed = !c.is_alpha() && c.props.int("OfxImageClipPropIsMask") != Some(1);
        match colour.clips.get(&c.name).and_then(|s| sane_colourspace(s)).filter(|_| managed) {
            Some(cs) => {
                c.props.set_str("OfxImageClipPropColourspace", cs);
                if first.is_none() || c.name == "Source" || c.name == "SourceFrom" {
                    first = Some(cs.to_string());
                }
            }
            None => c.props.remove("OfxImageClipPropColourspace"),
        }
    }
    let first = first.unwrap_or_default();
    let in_args = PropertySet::new();
    let host_wants: Vec<&str> = colour.output.iter().filter_map(|s| sane_colourspace(s)).take(ofx_protocol::MAX_COLOURSPACES).collect();
    in_args.set_strs("OfxImageClipPropPreferredColourspaces", &host_wants);
    let out_args = PropertySet::new();
    out_args.set_str("OfxImageClipPropColourspace", "");
    let status = call(entry, "OfxImageEffectActionGetOutputColourspace", effect.handle(), Some(&in_args), Some(&out_args));
    let answer = if status == kOfxStatOK { out_args.string("OfxImageClipPropColourspace").unwrap_or_default() } else { String::new() };
    let resolved = match sane_colourspace(&answer) {
        Some(a) => match a.strip_prefix(CLIP_REFERENCE) {
            Some(clip) => clip_colourspace(effect, clip).unwrap_or_else(|| {
                log::debug!("the output colourspace refers to clip {clip}, which has none; using {first}");
                first.clone()
            }),
            None => a.to_string(),
        },
        None => first.clone(),
    };
    if let Some(out) = lock(&effect.clips).iter().find(|c| c.name == "Output") {
        if resolved.is_empty() {
            out.props.remove("OfxImageClipPropColourspace");
        } else {
            out.props.set_str("OfxImageClipPropColourspace", &resolved);
        }
    }
    resolved
}

/// `kOfxImageEffectActionGetTimeDomain` (General context only): the frames `[first, last]` the
/// plug-in can produce, or `None` when it doesn't say (or says nonsense). The default is the
/// clip's length, `[0, duration]`.
fn time_domain(entry: OfxPluginEntryPoint, effect: &Effect, duration: f64) -> Option<[f64; 2]> {
    let out = PropertySet::new();
    out.set_doubles("OfxImageEffectPropFrameRange", &[0.0, duration]);
    let status = call(entry, "OfxImageEffectActionGetTimeDomain", effect.handle(), None, Some(&out));
    if status != kOfxStatOK {
        return None;
    }
    match out.doubles("OfxImageEffectPropFrameRange").as_slice() {
        [a, b] if a.is_finite() && b.is_finite() && a.abs() < 1e12 && b.abs() < 1e12 => Some([a.min(*b), a.max(*b)]),
        _ => None,
    }
}

/// `kOfxImageEffectActionGetRegionOfDefinition`: the output's region at `time`, in canonical
/// coordinates; `None` when the plug-in leaves it to the host (the inputs' region).
fn region_of_definition(entry: OfxPluginEntryPoint, effect: &Effect, time: f64, scale: [f64; 2]) -> Option<[f64; 4]> {
    let in_args = PropertySet::new();
    in_args.set_double("OfxPropTime", time);
    in_args.set_doubles("OfxImageEffectPropRenderScale", &scale);
    let out = PropertySet::new();
    out.set_doubles("OfxImageEffectPropRegionOfDefinition", &[0.0; 4]);
    if call(entry, "OfxImageEffectActionGetRegionOfDefinition", effect.handle(), Some(&in_args), Some(&out)) != kOfxStatOK {
        return None;
    }
    let v = out.doubles("OfxImageEffectPropRegionOfDefinition");
    let r = [*v.first()?, *v.get(1)?, *v.get(2)?, *v.get(3)?];
    (!r.iter().any(|x| x.is_nan())).then_some(r)
}

/// `kOfxImageEffectActionGetRegionsOfInterest`: the region of each input in `clips` the plug-in
/// reads to render `window` (canonical coordinates). An input it doesn't name needs `window`.
fn regions_of_interest(
    entry: OfxPluginEntryPoint,
    effect: &Effect,
    time: f64,
    scale: [f64; 2],
    window: [f64; 4],
    clips: &[String],
) -> HashMap<String, [f64; 4]> {
    let in_args = PropertySet::new();
    in_args.set_double("OfxPropTime", time);
    in_args.set_doubles("OfxImageEffectPropRenderScale", &scale);
    in_args.set_doubles("OfxImageEffectPropRegionOfInterest", &window);
    let out = PropertySet::new();
    for c in clips {
        out.set_doubles(&format!("OfxImageClipPropRoI_{c}"), &window);
    }
    let status = call(entry, "OfxImageEffectActionGetRegionsOfInterest", effect.handle(), Some(&in_args), Some(&out));
    clips
        .iter()
        .map(|c| {
            let v = if status == kOfxStatOK { out.doubles(&format!("OfxImageClipPropRoI_{c}")) } else { Vec::new() };
            let r = match v.as_slice() {
                [x1, y1, x2, y2, ..] if ![x1, y1, x2, y2].iter().any(|x| x.is_nan()) => [*x1, *y1, *x2, *y2],
                _ => window,
            };
            (c.clone(), r)
        })
        .collect()
}

/// Stores FilmCraft's values; returns the names of parameters whose value changed.
fn set_params(effect: &Effect, values: &BTreeMap<String, ParamValue>) -> Vec<String> {
    let mut changed = Vec::new();
    for p in lock(&effect.params.params).iter() {
        let Some(v) = values.get(&p.name) else { continue };
        // a parametric parameter's control points replace its curves
        if let ParamValue::Curves { curves } = v {
            if p.kind == "OfxParamTypeParametric" && set_curves(p, curves) {
                changed.push(p.name.clone());
            }
            continue;
        }
        let Some(data) = data_from_value(&p.kind, v) else { continue };
        let mut value = lock(&p.value);
        if *value != data {
            *value = data;
            changed.push(p.name.clone());
        }
    }
    changed
}

/// Stores the keyframe times FilmCraft sent (cleaned, at most [`MAX_KEYS_PER_REQUEST`] in all);
/// parameters it sent none for don't animate. Values the plug-in set at other times in the last
/// request are forgotten. `any_time`: the app evaluates every parameter at any time
/// ([`Host::set_values_at_any_time`]), so values at other times are asked for also without
/// keyframe times.
fn set_keys(effect: &Effect, keys: &BTreeMap<String, Vec<f64>>, any_time: bool) {
    let mut budget = MAX_KEYS_PER_REQUEST;
    for p in lock(&effect.params.params).iter() {
        let mut k = keys.get(&p.name).map(|k| clean_key_times(k)).unwrap_or_default();
        k.truncate(budget);
        budget = budget.saturating_sub(k.len());
        p.props.set_int("OfxParamPropIsAnimating", i32::from(!k.is_empty()));
        p.host_keys.store(any_time || !k.is_empty(), std::sync::atomic::Ordering::Relaxed);
        *lock(&p.keys) = k;
        lock(&p.overrides).clear();
    }
}

/// The values in `after` that differ from `before`.
fn diff(before: &BTreeMap<String, ParamValue>, after: BTreeMap<String, ParamValue>) -> BTreeMap<String, ParamValue> {
    after.into_iter().filter(|(name, v)| before.get(name) != Some(v)).collect()
}

/// `changed` without the parameters the plug-in set or deleted keyframes of: those go to
/// FilmCraft as keyframe operations, which say more than the value now.
fn unkeyed(mut changed: BTreeMap<String, ParamValue>, keys: &[KeyOp]) -> BTreeMap<String, ParamValue> {
    for op in keys {
        changed.remove(op.param());
    }
    changed
}

/// A parameter's label as the description gives it: its own, or its name when it has none.
fn label_of(p: &Param) -> String {
    let mut label = p.props.string("OfxPropLabel").filter(|s| !s.is_empty()).unwrap_or_else(|| p.name.clone());
    ofx_protocol::truncate_text(&mut label, MAX_LABEL_TEXT);
    label
}

/// Parameters whose enabled / secret state, label, hint or choice options differ from the
/// plug-in's description now (plug-ins change them in reaction to edits). The texts are cut to
/// the protocol's caps here, so a plug-in can't make a response huge.
fn param_states(info: &PluginInfo, effect: &Effect) -> BTreeMap<String, ParamState> {
    let mut out = BTreeMap::new();
    for p in lock(&effect.params.params).iter() {
        if out.len() >= MAX_PARAM_STATES {
            break;
        }
        let Some(described) = info.params.iter().find(|d| d.name == p.name) else { continue };
        let mut now = ParamState {
            enabled: p.props.int("OfxParamPropEnabled") != Some(0),
            secret: p.props.int("OfxParamPropSecret") == Some(1),
            ..ParamState::default()
        };
        let mut differs = (now.enabled, now.secret) != (described.enabled, described.secret);
        let label = label_of(p);
        if label != described.label {
            now.label = Some(label);
            differs = true;
        }
        let mut hint = p.props.string("OfxParamPropHint").unwrap_or_default();
        ofx_protocol::truncate_text(&mut hint, MAX_LABEL_TEXT);
        if hint != described.hint {
            now.hint = Some(hint);
            differs = true;
        }
        if let ParamKind::Choice { options, .. } = &described.kind {
            let mut current = p.props.strings("OfxParamPropChoiceOption");
            current.truncate(MAX_CHOICE_OPTIONS);
            if current != *options {
                now.options = Some(current);
                differs = true;
            }
        }
        if differs {
            out.insert(p.name.clone(), now.sanitised());
        }
    }
    out
}

/// What the interact (`entry`, instance `interact`) of `effect` (whose plug-in's main entry is
/// `main`) did with `event` at OFX time `time`, `scale` canonical units per screen pixel: the
/// parameters it changed and the keyframes it set or deleted meanwhile (the plug-in hears of its
/// own changes, as hosts tell it), and the interact drawn again when the event may have
/// changed it (always for a draw).
/// With `gl`, each draw also has an OpenGL framebuffer covering the view bound, and what it drew
/// there comes back as pixels.
#[allow(clippy::too_many_arguments)]
fn interact_event(
    main: OfxPluginEntryPoint,
    entry: OfxPluginEntryPoint,
    interact: &Interact,
    effect: &Effect,
    time: f64,
    scale: [f64; 2],
    event: &OverlayEvent,
    gl: Option<(&Gl, GlView)>,
) -> InteractResult {
    let args = PropertySet::new();
    args.set_ptr("OfxPropEffectInstance", effect.handle());
    args.set_doubles("OfxInteractPropPixelScale", &scale);
    args.set_doubles("OfxInteractPropBackgroundColour", &[0.0, 0.0, 0.0]);
    args.set_double("OfxPropTime", time);
    args.set_doubles("OfxImageEffectPropRenderScale", &[1.0, 1.0]);
    type Pixels = Option<(OverlayPixels, Vec<u8>)>;
    let draw = |args: &PropertySet| -> (OfxStatus, Drawing, Pixels) {
        interact.redraw.store(false, std::sync::atomic::Ordering::Relaxed);
        let run = || {
            crate::draw::record(|ctx| {
                args.set_ptr("OfxInteractPropDrawContext", ctx);
                let status = call(entry, "OfxInteractActionDraw", interact.handle(), Some(args), None);
                args.set_ptr("OfxInteractPropDrawContext", std::ptr::null());
                status
            })
        };
        let Some((g, view)) = gl else {
            let (status, drawing) = run();
            return (status, drawing, None);
        };
        match g.draw_overlay(view, run) {
            (Some((status, drawing)), Ok(pixels)) => (status, drawing, pixels),
            (Some((status, drawing)), Err(e)) => {
                log::warn!("OpenGL overlay: {e}");
                (status, drawing, None)
            }
            (None, e) => {
                log::warn!("OpenGL overlay: {}; drawn without OpenGL", e.err().unwrap_or_default());
                let (status, drawing) = run();
                (status, drawing, None)
            }
        }
    };
    let empty = |status: OfxStatus, d: &Drawing, image: &Pixels| status == kOfxStatOK && d.items.is_empty() && image.is_none() && gl.is_none();
    let pen = |position: [f64; 2], pressure: f64| {
        let p = position.map(|v| if v.is_finite() { v } else { 0.0 });
        args.set_doubles("OfxInteractPropPenPosition", &p);
        let viewport = [p[0] / scale[0], p[1] / scale[1]].map(|v| v.clamp(-1e9, 1e9) as i32);
        args.set_ints("OfxInteractPropPenViewportPosition", &viewport);
        args.set_double("OfxInteractPropPenPressure", if pressure.is_finite() { pressure.clamp(0.0, 1.0) } else { 1.0 });
    };
    let key = |sym: i32, text: &str| {
        // (the header spells these with a `k`, unlike other property names)
        args.set_int("kOfxPropKeySym", sym);
        args.set_str("kOfxPropKeyString", text);
    };
    let action = match event {
        OverlayEvent::Draw => {
            let (status, drawing, image) = draw(&args);
            let empty_draw = empty(status, &drawing, &image);
            return InteractResult { handled: status == kOfxStatOK, changed: BTreeMap::new(), drawing: Some(drawing), keys: Vec::new(), image, empty_draw };
        }
        OverlayEvent::PenDown { position, pressure } => {
            pen(*position, *pressure);
            "OfxInteractActionPenDown"
        }
        OverlayEvent::PenMotion { position, pressure } => {
            pen(*position, *pressure);
            "OfxInteractActionPenMotion"
        }
        OverlayEvent::PenUp { position, pressure } => {
            pen(*position, *pressure);
            "OfxInteractActionPenUp"
        }
        OverlayEvent::KeyDown { sym, text } => {
            key(*sym, text);
            "OfxInteractActionKeyDown"
        }
        OverlayEvent::KeyUp { sym, text } => {
            key(*sym, text);
            "OfxInteractActionKeyUp"
        }
        OverlayEvent::GainFocus => "OfxInteractActionGainFocus",
        OverlayEvent::LoseFocus => "OfxInteractActionLoseFocus",
    };
    let before = param_snapshot(effect);
    suites::record_key_ops();
    let status = call(entry, action, interact.handle(), Some(&args), None);
    let names: Vec<String> = param_snapshot(effect).into_iter().filter(|(n, v)| before.get(n) != Some(v)).map(|(n, _)| n).collect();
    // the plug-in hears of its own changes, as hosts tell it (it may derive more from them)
    instance_changed(main, effect, &names, time, [1.0, 1.0], "OfxChangePluginEdited");
    let keys = suites::take_key_ops();
    let changed = unkeyed(diff(&before, param_snapshot(effect)), &keys);
    let handled = status == kOfxStatOK;
    let redraw = handled || !changed.is_empty() || !keys.is_empty() || interact.redraw.load(std::sync::atomic::Ordering::Relaxed);
    let (drawing, image, empty_draw) = if redraw {
        let (status, drawing, image) = draw(&args);
        let e = empty(status, &drawing, &image);
        (Some(drawing), image, e)
    } else {
        (None, None, false)
    };
    InteractResult { handled, changed, drawing, keys, image, empty_draw }
}

/// The curves of a parametric parameter: `curves` (capped, finite, sorted) for the first
/// `kOfxParamPropParametricDimension` curves; the others keep their points. Whether any changed.
fn set_curves(p: &Param, curves: &[Vec<[f64; 2]>]) -> bool {
    let dim = usize::try_from(p.props.int("OfxParamPropParametricDimension").unwrap_or(1)).unwrap_or(1).clamp(1, MAX_CURVES);
    let new = sanitise_curves(curves);
    let mut cur = lock(&p.curves);
    if cur.len() < dim {
        cur.resize(dim, Vec::new());
    }
    let mut changed = false;
    for (slot, pts) in cur.iter_mut().zip(new).take(dim) {
        let pts: Vec<(f64, f64)> = pts.into_iter().map(|q| (q[0], q[1])).collect();
        if *slot != pts {
            *slot = pts;
            changed = true;
        }
    }
    changed
}

/// The curves of a parametric parameter, as FilmCraft sends them.
fn curves_value(p: &Param) -> ParamValue {
    let dim = usize::try_from(p.props.int("OfxParamPropParametricDimension").unwrap_or(1)).unwrap_or(1).clamp(1, MAX_CURVES);
    let cur = lock(&p.curves);
    let curves = (0..dim).map(|i| cur.get(i).map(|c| c.iter().map(|q| [q.0, q.1]).collect()).unwrap_or_default()).collect::<Vec<_>>();
    ParamValue::Curves { curves: sanitise_curves(&curves) }
}

/// Calls an action with a raw in-args pointer (the dialog action passes the plug-in's user data).
///
/// # Safety
/// `in_args` is whatever the plug-in expects for `action`.
unsafe fn cstring_call(entry: OfxPluginEntryPoint, action: &str, handle: *const c_void, in_args: OfxPropertySetHandle) -> OfxStatus {
    let action = cstring(action);
    // SAFETY: forwarded from the caller; the action name is NUL-terminated.
    unsafe { entry(action.as_ptr(), handle, in_args, std::ptr::null_mut()) }
}

/// Every parameter's current value, as FilmCraft would send it.
fn param_snapshot(effect: &Effect) -> BTreeMap<String, ParamValue> {
    let mut out = BTreeMap::new();
    for p in lock(&effect.params.params).iter() {
        if p.kind == "OfxParamTypeParametric" {
            out.insert(p.name.clone(), curves_value(p));
            continue;
        }
        if let Some(v) = value_of(&p.kind, &lock(&p.value)) {
            out.insert(p.name.clone(), v);
        }
    }
    out
}

/// Tells the plug-in its parameters changed (`kOfxActionInstanceChanged`, for `reason`), so it
/// can update what it derives from them, as hosts do when the user moves a slider.
fn instance_changed(entry: OfxPluginEntryPoint, effect: &Effect, names: &[String], time: f64, scale: [f64; 2], reason: &str) {
    report_changes(entry, effect, names, "OfxTypeParameter", time, scale, reason);
}

/// Tells the plug-in about the app's edits (`edited`; `timed` are the values that moved with
/// time, reported by the caller). The first values of an instance are those of a project that was
/// opened, not one edit after another: a plug-in that answers one of them by setting others
/// (a keyer that derives its range from the key colour) doesn't replace what the app sent.
/// Values the app left at their defaults may still follow. Returns the first values, to put back
/// once the plug-in has heard of `timed` too; none for later edits.
fn report_edits(entry: OfxPluginEntryPoint, inst: &Instance, edited: &[String], timed: &[String], time: f64, scale: [f64; 2]) -> BTreeMap<String, ParamValue> {
    let effect = &inst.effect;
    if !inst.fresh.replace(false) {
        instance_changed(entry, effect, edited, time, scale, USER_EDITED);
        return BTreeMap::new();
    }
    let mut sent = param_snapshot(effect);
    sent.retain(|name, _| edited.contains(name) || timed.contains(name));
    instance_changed(entry, effect, edited, time, scale, USER_EDITED);
    // The plug-in hears of the values put back, once: its answer may set them again.
    let back = set_params(effect, &sent);
    instance_changed(entry, effect, &back, time, scale, USER_EDITED);
    set_params(effect, &sent);
    sent
}

/// `kOfxActionInstanceChanged` for parameters or clips (`kind`: `OfxTypeParameter`,
/// `OfxTypeClip`), as user edits.
fn report_changes(entry: OfxPluginEntryPoint, effect: &Effect, names: &[String], kind: &str, time: f64, scale: [f64; 2], reason: &str) {
    if names.is_empty() {
        return;
    }
    let begin = PropertySet::new();
    begin.set_str("OfxPropChangeReason", reason);
    call(entry, "OfxActionBeginInstanceChanged", effect.handle(), Some(&begin), None);
    for name in names.iter().take(256) {
        let args = PropertySet::new();
        args.set_str("OfxPropType", kind);
        args.set_str("OfxPropName", name);
        args.set_str("OfxPropChangeReason", reason);
        args.set_double("OfxPropTime", time);
        args.set_doubles("OfxImageEffectPropRenderScale", &scale);
        call(entry, "OfxActionInstanceChanged", effect.handle(), Some(&args), None);
    }
    call(entry, "OfxActionEndInstanceChanged", effect.handle(), Some(&begin), None);
}

fn status_name(s: OfxStatus) -> String {
    let name = match s {
        kOfxStatFailed => "failed",
        kOfxStatErrFatal => "fatal error",
        kOfxStatErrUnknown => "unknown",
        kOfxStatErrMissingHostFeature => "missing host feature",
        kOfxStatErrUnsupported => "unsupported",
        kOfxStatErrMemory => "out of memory",
        kOfxStatErrBadHandle => "bad handle",
        kOfxStatErrValue => "bad value",
        kOfxStatUnlicensed => "unlicensed",
        kOfxStatGPUOutOfMemory => "GPU out of memory",
        kOfxStatGPURenderFailed => "GPU render failed",
        _ => return format!("status {s}"),
    };
    name.to_string()
}

/// `X.ofx.bundle` for `X.ofx.bundle/Contents/<arch>/X.ofx`.
fn bundle_root(binary: &str) -> String {
    let p = std::path::Path::new(binary);
    p.ancestors().nth(3).map(|b| b.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Load, describe and describe-in-context one plug-in: in the first effect context it offers
/// ([`CONTEXTS`]), and in the transition and retimer contexts when it offers those too. Also
/// returns why a
/// context it offers couldn't be described (a transition without its clips…). A general-context
/// description without a `Source` clip from a plug-in that is really a transition (the SDK's
/// cross fade) is dropped. Fails when no context is hosted.
fn describe_plugin(entry: OfxPluginEntryPoint, id: &str, major: u32, minor: u32, bundle: &str) -> Result<(Vec<Plugin>, Vec<String>), String> {
    let status = call(entry, "OfxActionLoad", std::ptr::null(), None, None);
    if !ok(status) {
        return Err(format!("load failed ({})", status_name(status)));
    }
    let base = Effect::descriptor(bundle);
    let status = call(entry, "OfxActionDescribe", base.handle(), None, None);
    if !ok(status) {
        return Err(format!("describe failed ({})", status_name(status)));
    }
    let contexts = base.props.strings("OfxImageEffectPropSupportedContexts");
    let offers = |long: &str| contexts.iter().any(|c| c == long);
    let effect_context = CONTEXTS.iter().find(|(long, _)| offers(long));
    let transition = offers(TRANSITION.0).then_some(&TRANSITION);
    let retimer = offers(RETIMER.0).then_some(&RETIMER);
    if effect_context.is_none() && transition.is_none() && retimer.is_none() {
        return Err(format!("no context FilmCraft hosts (plug-in offers {})", contexts.join(", ")));
    }
    let mut plugins = Vec::new();
    let mut not_hosted = Vec::new();
    for (long, short) in effect_context.into_iter().chain(transition).chain(retimer) {
        match describe_in_context(entry, Ident { id, major, minor }, &base, &contexts, long, short) {
            Ok(p) => plugins.push(p),
            Err(e) => not_hosted.push(e),
        }
    }
    // A transition that also offers the general context (the SDK's cross fade) describes no
    // `Source` clip there: as an effect it would have nothing to work on.
    if plugins.iter().any(|p| p.info.context == TRANSITION.1) {
        plugins.retain(|p| {
            let useless = p.info.context == "General" && !p.info.clips.iter().any(|c| c.name == "Source");
            if useless {
                log::info!("{id}: its General context has no Source clip, so it is hosted as a transition only");
            }
            !useless
        });
    }
    if plugins.is_empty() {
        return Err(not_hosted.join("; "));
    }
    Ok((plugins, not_hosted))
}

/// A plug-in's identifier and version.
#[derive(Clone, Copy)]
struct Ident<'a> {
    id: &'a str,
    major: u32,
    minor: u32,
}

fn describe_in_context(entry: OfxPluginEntryPoint, who: Ident<'_>, base: &Effect, contexts: &[String], long: &str, short: &str) -> Result<Plugin, String> {
    let describe_in = |long: &str, short: &str| -> Result<Box<Effect>, String> {
        let descriptor = Effect::copy_of(base);
        let in_args = PropertySet::new();
        in_args.set_str("OfxImageEffectPropContext", long);
        let status = call(entry, "OfxImageEffectActionDescribeInContext", descriptor.handle(), Some(&in_args), None);
        if !ok(status) {
            return Err(format!("describe in context {short} failed ({})", status_name(status)));
        }
        Ok(descriptor)
    };
    let mut descriptor = describe_in(long, short)?;
    let mut short = short;
    // A filter that also has a General context with optional inputs besides Source (a mask, a
    // matte) is hosted in General, so those inputs can be connected; it renders as the filter
    // does while they aren't.
    let general = "OfxImageEffectContextGeneral";
    if short == "Filter" && contexts.iter().any(|c| c == general) {
        match describe_in(general, "General") {
            Ok(g) if extra_clips_optional(&g) => {
                descriptor = g;
                short = "General";
            }
            Ok(_) => {}
            Err(e) => log::info!("{}: {e}; hosted as a filter", who.id),
        }
    }
    let mut info = plugin_info(who.id, who.major, who.minor, &descriptor, contexts, short);
    if short == TRANSITION.1 {
        let missing: Vec<&str> = ["SourceFrom", "SourceTo", "Output"].into_iter().filter(|n| !info.clips.iter().any(|c| c.name == *n)).collect();
        if !missing.is_empty() {
            return Err(format!("its Transition context lacks the {} clip", missing.join(", ")));
        }
    }
    if short == RETIMER.1 {
        let missing: Vec<&str> = ["Source", "Output"].into_iter().filter(|n| !info.clips.iter().any(|c| c.name == *n)).collect();
        if !missing.is_empty() {
            return Err(format!("its Retimer context lacks the {} clip", missing.join(", ")));
        }
        if !info.params.iter().any(|p| p.name == RETIMER_PARAM && matches!(p.kind, ParamKind::Double { dim: 1, .. })) {
            return Err(format!("its Retimer context has no {RETIMER_PARAM} parameter"));
        }
    }
    let Some(depth) = Depth::pick(&info.pixel_depths) else {
        return Err(format!("no pixel depth FilmCraft can provide (plug-in offers {})", info.pixel_depths.join(", ")));
    };
    info.render_depth = depth.ofx_name().to_string();
    if depth != Depth::Float {
        // Converted pictures live in host memory, so these plug-ins render on the CPU.
        for s in info.gpu.values_mut() {
            *s = Support::No;
        }
        info.cuda_stream = Support::No;
    }
    // A Draw Suite overlay (V2) is recorded; an OpenGL-only one (V1) draws into a framebuffer.
    let v2 = entry_point(descriptor.props.ptr("OfxImageEffectPluginPropOverlayInteractV2"));
    let v1 = entry_point(descriptor.props.ptr("OfxImageEffectPluginPropOverlayInteractV1"));
    let overlay = v2.map(|e| (e, false)).or(v1.map(|e| (e, true)));
    info.overlay = match overlay {
        Some((_, false)) => OverlayKind::Draw,
        Some((_, true)) => OverlayKind::OpenGl,
        None => OverlayKind::None,
    };
    // Parameter interacts (custom parameter UIs), at most MAX_PARAM_INTERACTS.
    let mut param_interacts = HashMap::new();
    for p in lock(&descriptor.params.params).iter() {
        if param_interacts.len() >= MAX_PARAM_INTERACTS {
            break;
        }
        if let Some(entry) = entry_point(p.props.ptr("OfxParamPropInteractV1")) {
            param_interacts.insert(p.name.clone(), ParamInteract { entry, descriptor: None, gl: false });
        }
    }
    for p in &mut info.params {
        if !param_interacts.contains_key(&p.name) {
            p.interact = None;
        }
    }
    Ok(Plugin { entry, info, descriptor, depth, overlay, overlay_descriptor: None, overlay_gl: None, param_interacts })
}

/// The entry point a plug-in stored in a pointer property (an overlay's main function).
fn entry_point(addr: usize) -> Option<OfxPluginEntryPoint> {
    if addr == 0 {
        return None;
    }
    // SAFETY: OFX: the overlay-interact properties hold the plug-in's `OfxPluginEntryPoint`
    // (a function pointer of that signature, the same size as `usize`); NULL was handled above.
    Some(unsafe { std::mem::transmute::<usize, OfxPluginEntryPoint>(addr) })
}

/// Whether a General-context descriptor has inputs besides Source, all optional.
fn extra_clips_optional(d: &Effect) -> bool {
    let clips = lock(&d.clips);
    let extra: Vec<_> = clips.iter().filter(|c| c.name != "Source" && c.name != "Output").collect();
    clips.iter().any(|c| c.name == "Source") && !extra.is_empty() && extra.iter().all(|c| c.props.int("OfxImageClipPropOptional") == Some(1))
}

fn plugin_info(id: &str, major: u32, minor: u32, d: &Effect, contexts: &[String], context: &str) -> PluginInfo {
    let p = &d.props;
    let label = [p.string("OfxPropLabel"), p.string("OfxPropLongLabel")].into_iter().flatten().find(|s| !s.is_empty()).unwrap_or_else(|| id.to_string());
    let support = |k: &str| Support::from_ofx(&p.string(k).unwrap_or_default());
    let mut gpu = BTreeMap::new();
    gpu.insert(GpuApi::Cuda, support("OfxImageEffectPropCudaRenderSupported"));
    gpu.insert(GpuApi::Metal, support("OfxImageEffectPropMetalRenderSupported"));
    // OpenCL buffers; OpenCL images (`OfxImageEffectPropOpenCLSupported`) aren't hosted.
    gpu.insert(GpuApi::OpenCl, support("OfxImageEffectPropOpenCLRenderSupported"));
    gpu.insert(GpuApi::OpenGl, support("OfxImageEffectPropOpenGLRenderSupported"));
    let clips = lock(&d.clips)
        .iter()
        .map(|c| ClipInfo {
            name: c.name.clone(),
            label: [c.props.string("OfxPropLabel"), c.props.string("OfxPropLongLabel")]
                .into_iter()
                .flatten()
                .map(|s| s.trim().to_string())
                .find(|s| !s.is_empty())
                .unwrap_or_else(|| c.name.clone()),
            optional: c.props.int("OfxImageClipPropOptional") == Some(1),
            is_mask: c.props.int("OfxImageClipPropIsMask") == Some(1),
            temporal_access: c.props.int("OfxImageEffectPropTemporalClipAccess") == Some(1),
            components: c.props.strings("OfxImageEffectPropSupportedComponents"),
        })
        .collect();
    let params = lock(&d.params.params).iter().map(|x| param_info(&x.kind, &x.name, &x.props, &lock(&x.curves))).collect();
    PluginInfo {
        identifier: id.to_string(),
        version_major: major,
        version_minor: minor,
        label,
        grouping: p.string("OfxImageEffectPluginPropGrouping").unwrap_or_default(),
        description: p.string("OfxPropPluginDescription").unwrap_or_default(),
        contexts: contexts.iter().map(|c| c.trim_start_matches("OfxImageEffectContext").to_string()).collect(),
        context: context.to_string(),
        clips,
        params,
        cpu: support("OfxImageEffectPropCPURenderSupported"),
        gpu,
        cuda_stream: support("OfxImageEffectPropCudaStreamSupported"),
        temporal_clip_access: p.int("OfxImageEffectPropTemporalClipAccess") == Some(1),
        supports_tiles: p.int("OfxImageEffectPropSupportsTiles") == Some(1),
        supports_multi_resolution: p.int("OfxImageEffectPropSupportsMultiResolution") == Some(1),
        pixel_depths: p.strings("OfxImageEffectPropSupportedPixelDepths"),
        render_depth: String::new(),
        overlay: OverlayKind::None,
        colour: PluginColour {
            style: ColourStyle::from_ofx(&p.string("OfxImageEffectPropColourManagementStyle").unwrap_or_default()),
            configs: sanitise_colourspaces(&p.strings("OfxImageEffectPropColourManagementAvailableConfigs")),
        },
    }
}

/// One parameter's description; `curves` are a parametric parameter's default control points.
fn param_info(kind: &str, name: &str, p: &PropertySet, curves: &[Vec<(f64, f64)>]) -> ParamInfo {
    let dim = |n: usize| u8::try_from(n).unwrap_or(1);
    let k = match kind {
        "OfxParamTypeDouble" | "OfxParamTypeDouble2D" | "OfxParamTypeDouble3D" => {
            let n = param_shape(kind).map_or(1, |s| s.0);
            ParamKind::Double {
                dim: dim(n),
                default: p.doubles("OfxParamPropDefault"),
                min: p.doubles("OfxParamPropMin"),
                max: p.doubles("OfxParamPropMax"),
                display_min: p.doubles("OfxParamPropDisplayMin"),
                display_max: p.doubles("OfxParamPropDisplayMax"),
                digits: u8::try_from(p.int("OfxParamPropDigits").unwrap_or(2).clamp(0, 10)).unwrap_or(2),
                double_type: p.string("OfxParamPropDoubleType").unwrap_or_default(),
                normalised_default: p.string("OfxParamPropDefaultCoordinateSystem").as_deref() == Some("OfxParamCoordinatesNormalised"),
            }
        }
        "OfxParamTypeParametric" => {
            let dim = usize::try_from(p.int("OfxParamPropParametricDimension").unwrap_or(1)).unwrap_or(1).clamp(1, MAX_CURVES);
            let range = match p.doubles("OfxParamPropParametricRange").as_slice() {
                [a, b, ..] if a.is_finite() && b.is_finite() && a < b => [*a, *b],
                _ => [0.0, 1.0],
            };
            let defaults: Vec<Vec<[f64; 2]>> = (0..dim).map(|i| curves.get(i).map(|c| c.iter().map(|q| [q.0, q.1]).collect()).unwrap_or_default()).collect();
            let colours = p
                .doubles("OfxParamPropParametricUIColour")
                .as_chunks::<3>()
                .0
                .iter()
                .take(dim)
                .map(|c| c.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) as f32 } else { 1.0 }))
                .collect();
            let mut labels = p.strings("OfxParamPropDimensionLabel");
            labels.truncate(dim);
            ParamKind::Parametric { dim: u8::try_from(dim).unwrap_or(1), range, defaults: sanitise_curves(&defaults), labels, colours }
        }
        "OfxParamTypeInteger" | "OfxParamTypeInteger2D" | "OfxParamTypeInteger3D" => {
            let n = param_shape(kind).map_or(1, |s| s.0);
            let ints = |k: &str| p.ints(k).into_iter().map(i64::from).collect();
            ParamKind::Integer {
                dim: dim(n),
                default: ints("OfxParamPropDefault"),
                min: ints("OfxParamPropMin"),
                max: ints("OfxParamPropMax"),
                display_min: ints("OfxParamPropDisplayMin"),
                display_max: ints("OfxParamPropDisplayMax"),
            }
        }
        "OfxParamTypeBoolean" => ParamKind::Boolean { default: p.int("OfxParamPropDefault").unwrap_or(0) != 0 },
        "OfxParamTypeChoice" => {
            ParamKind::Choice { options: p.strings("OfxParamPropChoiceOption"), default: i64::from(p.int("OfxParamPropDefault").unwrap_or(0)) }
        }
        "OfxParamTypeRGB" | "OfxParamTypeRGBA" => {
            ParamKind::Colour { dim: if kind == "OfxParamTypeRGB" { 3 } else { 4 }, default: p.doubles("OfxParamPropDefault") }
        }
        "OfxParamTypeString" => ParamKind::String {
            default: p.string("OfxParamPropDefault").unwrap_or_default(),
            mode: p.string("OfxParamPropStringMode").unwrap_or_default(),
            file_exists: p.int("OfxParamPropStringFilePathExists") != Some(0),
        },
        "OfxParamTypeCustom" => {
            ParamKind::Custom { default: p.string("OfxParamPropDefault").unwrap_or_default(), interpolates: p.ptr("OfxParamPropCustomCallbackV1") != 0 }
        }
        "OfxParamTypePushButton" => ParamKind::PushButton,
        "OfxParamTypeGroup" => ParamKind::Group { open: p.int("OfxParamPropGroupOpen") != Some(0) },
        "OfxParamTypePage" => ParamKind::Page { children: p.strings("OfxParamPropPageChild").into_iter().filter(|c| !c.is_empty()).take(1024).collect() },
        other => ParamKind::Unsupported { ofx_type: other.to_string() },
    };
    let parent = p.string("OfxParamPropParent").filter(|s| !s.is_empty());
    let interact = (p.ptr("OfxParamPropInteractV1") != 0).then(|| {
        let pair = |v: Vec<f64>, d: f64| [v.first().copied().unwrap_or(d), v.get(1).copied().unwrap_or(d)];
        InteractInfo {
            preferred: pair(p.doubles("OfxParamPropInteractPreferedSize"), 10.0),
            minimum: pair(p.doubles("OfxParamPropInteractMinimumSize"), 10.0),
            aspect: p.doubles("OfxParamPropInteractSizeAspect").first().copied().unwrap_or(0.0),
        }
        .sanitised()
    });
    let mut label = p.string("OfxPropLabel").filter(|s| !s.is_empty()).unwrap_or_else(|| name.to_string());
    let mut hint = p.string("OfxParamPropHint").unwrap_or_default();
    ofx_protocol::truncate_text(&mut label, MAX_LABEL_TEXT);
    ofx_protocol::truncate_text(&mut hint, MAX_LABEL_TEXT);
    ParamInfo {
        name: name.to_string(),
        label,
        hint,
        parent,
        animates: p.int("OfxParamPropAnimates") == Some(1),
        secret: p.int("OfxParamPropSecret") == Some(1),
        enabled: p.int("OfxParamPropEnabled") != Some(0),
        kind: k,
        interact,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contexts_map_to_their_ofx_names_and_inputs() {
        assert_eq!(long_context("Filter"), Some("OfxImageEffectContextFilter"));
        assert_eq!(long_context("Transition"), Some("OfxImageEffectContextTransition"));
        assert_eq!(long_context("Retimer"), Some("OfxImageEffectContextRetimer"));
        // FilmCraft never asks for these; a hostile request gets an error, not a filter instance
        assert_eq!(long_context("Paint"), None);
        assert_eq!(long_context(""), None);
        assert_eq!(connected_inputs("Transition"), &["SourceFrom", "SourceTo"]);
        assert_eq!(connected_inputs("Generator"), &["Source"]);
        assert_eq!(connected_inputs("Retimer"), &["Source"]);
        // the layer's clip when a plug-in doesn't name one Source
        let clips = [("Output", false), ("Matte", true), ("A", false), ("B", false)];
        assert_eq!(main_input("Filter", clips).as_deref(), Some("A"));
        assert_eq!(main_input("Filter", [("Source", false), ("A", false)]).as_deref(), Some("Source"));
        assert_eq!(main_input("General", [("Output", false), ("Matte", true)]).as_deref(), Some("Matte"));
        assert_eq!(main_input("Transition", clips).as_deref(), Some("SourceFrom"));
        assert_eq!(main_input("Generator", clips), None);
        // the parameters the host moves along with time
        assert_eq!(host_param("Transition"), Some("Transition"));
        assert_eq!(host_param("Retimer"), Some("SourceTime"));
        assert_eq!(host_param("Filter"), None);
    }

    #[test]
    fn gpu_api_names_pick_what_opens() {
        assert_eq!(parse_gpu_apis("cuda"), (true, false, false, true));
        assert_eq!(parse_gpu_apis("opengl"), (false, false, true, true));
        assert_eq!(parse_gpu_apis("OpenCL, GL"), (false, true, true, true));
        assert_eq!(parse_gpu_apis("cpu"), (false, false, false, true));
        assert_eq!(parse_gpu_apis("noimport"), (true, true, true, false));
        assert_eq!(parse_gpu_apis("opengl,noimport"), (false, false, true, false));
        assert_eq!(parse_gpu_apis("vulkan"), (true, true, true, true), "unknown names open everything");
    }

    /// A filter with an integer parameter `value`, answered by `entry` in this program: a host
    /// with an instance of it. Hold the guard until the test is over.
    fn host_with(entry: OfxPluginEntryPoint, depth: Depth) -> (std::sync::MutexGuard<'static, ()>, Host, u64) {
        let guard = lock(&animation::ONE_REQUEST);
        let plugin = Effect::descriptor("");
        plugin.props.set_strs("OfxImageEffectPropSupportedPixelDepths", &[depth.ofx_name()]);
        plugin.define_clip("Source");
        plugin.define_clip("Output");
        plugin.params.define("OfxParamTypeInteger", "value").expect("a new parameter");
        plugin.params.define("OfxParamTypeInteger", "derived").expect("a new parameter");
        let who = Ident { id: "test", major: 1, minor: 0 };
        let plugin = describe_in_context(entry, who, &plugin, &[], "OfxImageEffectContextFilter", "Filter").expect("described");
        let mut host = Host::with_gpu_spec("cpu");
        host.plugins.insert(("test".into(), "Filter".into()), plugin);
        let project = ProjectInfo { width: 2, height: 2, pixel_aspect: 1.0, frame_rate: 25.0, duration: 100.0 };
        let (id, _) = host.create_instance("test", "Filter", project, None).expect("an instance");
        (guard, host, id)
    }

    /// The parameter `value` as the plug-in reads it.
    fn value(effect: &Effect) -> i32 {
        lock(&effect.params.params).iter().find_map(|p| if let ParamData::Ints(v) = &*lock(&p.value) { v.first().copied() } else { None }).unwrap_or(-1)
    }

    /// Whether the host calls the action `name`.
    fn is(action: *const std::ffi::c_char, name: &str) -> bool {
        // SAFETY: `call` passes a NUL-terminated string.
        unsafe { crate::props::c_str(action) == Some(name) }
    }

    /// Reads as many frames on each side as `value` says.
    extern "C" fn window(action: *const std::ffi::c_char, effect: *const c_void, _: OfxPropertySetHandle, out: OfxPropertySetHandle) -> OfxStatus {
        if is(action, "OfxImageEffectActionGetFramesNeeded")
            && let (Some(e), Some(out)) = (Effect::from_handle(effect), PropertySet::from_handle(out))
        {
            let n = f64::from(value(e));
            out.set_doubles("OfxImageClipPropFrameRange_Source", &[10.0 - n, 10.0 + n]);
            return kOfxStatOK;
        }
        kOfxStatReplyDefault
    }

    #[test]
    fn frames_needed_are_those_of_the_values_given() {
        let (_guard, mut host, id) = host_with(window, Depth::Float);
        let three = BTreeMap::from([("value".to_string(), ParamValue::Int(vec![3]))]);
        assert_eq!(host.frames_needed_with(id, 10.0, &three).expect("frames")["Source"], [[7.0, 13.0]]);
        assert_eq!(host.frames_needed(id, 10.0).expect("frames")["Source"], [[10.0, 10.0]], "the instance keeps its own value");
    }

    /// Sets `derived` to ten times `value` whenever `value` is edited.
    extern "C" fn derives(action: *const std::ffi::c_char, effect: *const c_void, args: OfxPropertySetHandle, _: OfxPropertySetHandle) -> OfxStatus {
        if is(action, "OfxActionInstanceChanged")
            && let (Some(e), Some(args)) = (Effect::from_handle(effect), PropertySet::from_handle(args))
            && args.string("OfxPropName").as_deref() == Some("value")
        {
            let v = i64::from(value(e)) * 10;
            set_params(e, &BTreeMap::from([("derived".to_string(), ParamValue::Int(vec![v]))]));
        }
        if is(action, "OfxImageEffectActionRender") { kOfxStatOK } else { kOfxStatReplyDefault }
    }

    #[test]
    fn a_new_instance_keeps_the_values_it_is_opened_with() {
        let (_guard, mut host, opened) = host_with(derives, Depth::Float);
        let project = ProjectInfo { width: 2, height: 2, pixel_aspect: 1.0, frame_rate: 25.0, duration: 100.0 };
        let (untouched, _) = host.create_instance("test", "Filter", project.clone(), None).expect("an instance");
        let (animated, _) = host.create_instance("test", "Filter", project, None).expect("an instance");
        let derived = |host: &Host, id: u64| param_snapshot(&host.instances[&id].effect)["derived"].clone();
        let source = [floats(&[0.0; 16])];

        let mut saved = request(opened, 3);
        saved.params.insert("derived".into(), ParamValue::Int(vec![7]));
        host.render(&saved, &source).expect("a render");
        assert_eq!(derived(&host, opened), ParamValue::Int(vec![7]), "the project's value, not the plug-in's answer to the other");

        host.render(&request(opened, 4), &source).expect("a render");
        assert_eq!(derived(&host, opened), ParamValue::Int(vec![40]), "an edit afterwards: the plug-in answers it");

        let mut saved = request(untouched, 3);
        saved.params.insert("derived".into(), ParamValue::Int(vec![0]));
        host.render(&saved, &source).expect("a render");
        assert_eq!(derived(&host, untouched), ParamValue::Int(vec![30]), "a value left at its default follows");

        let mut saved = request(animated, 3);
        saved.params.insert("derived".into(), ParamValue::Int(vec![7]));
        saved.keys.insert("value".into(), vec![0.0, 20.0]);
        host.render(&saved, &source).expect("a render");
        assert_eq!(derived(&host, animated), ParamValue::Int(vec![7]), "the same when the other value has keyframes");
    }

    /// The app: frame `t` is filled with `t / 255`, handed over as pixels or in a shared region.
    struct Film {
        region: Option<Mapping>,
    }

    impl Film {
        fn region() -> String {
            format!("ofx-core-film-test-{}", std::process::id())
        }
    }

    impl crate::Frontend for Film {
        fn frame(&mut self, _clip: &str, t: f64) -> Option<crate::Frame> {
            let (bounds, pixels) = ([0, 0, 2, 2], floats(&[t as f32 / 255.0; 16]));
            let Some(region) = &self.region else { return Some(crate::Frame::Pixels { bounds, pixels }) };
            region.bytes().copy_from_slice(&pixels);
            Some(crate::Frame::Desc(ImageDesc::packed(bounds, ImageMemory::Shared { name: Film::region(), len: 64, offset: 0 })))
        }
        fn params(&mut self, _times: &[f64]) -> Option<Vec<BTreeMap<String, ParamValue>>> {
            None
        }
    }

    /// Its output is the Source `value` frames earlier.
    extern "C" fn hold(action: *const std::ffi::c_char, effect: *const c_void, _: OfxPropertySetHandle, out: OfxPropertySetHandle) -> OfxStatus {
        if is(action, "OfxImageEffectActionIsIdentity")
            && let (Some(e), Some(out)) = (Effect::from_handle(effect), PropertySet::from_handle(out))
        {
            out.set_str("OfxPropName", "Source");
            out.set_double("OfxPropTime", 10.0 - f64::from(value(e)));
            return kOfxStatOK;
        }
        kOfxStatReplyDefault
    }

    #[test]
    fn an_identity_shows_the_frame_the_plug_in_names() {
        let (_guard, mut host, id) = host_with(hold, Depth::Float);
        let source = [floats(&[10.0 / 255.0; 16])];
        for region in [None, Some(Mapping::create(&Film::region(), 64).expect("a region"))] {
            let mut app = Film { region };
            let done = crate::with_frontend(&mut app, || host.render(&request(id, 3), &source)).expect("rendered");
            assert_eq!(done.pixels, floats(&[7.0 / 255.0; 16]));
            // the output's rows may be longer than the frame's
            let mut req = request(id, 3);
            req.output.row_bytes = 48;
            let done = crate::with_frontend(&mut app, || host.render(&req, &source)).expect("rendered");
            for row in done.pixels.chunks(48) {
                assert_eq!(row[..32], floats(&[7.0 / 255.0; 8]));
            }
            let done = crate::with_frontend(&mut app, || host.render(&request(id, 0), &source)).expect("rendered");
            assert_eq!(done.pixels, source[0], "the current frame");
        }
    }

    fn floats(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    /// A render of the 2 x 2 picture at frame 10, whose Source is blob 0.
    fn request(id: u64, value: i64) -> RenderRequest {
        let image = ImageDesc::packed([0, 0, 2, 2], ImageMemory::Blob { index: 0 });
        RenderRequest {
            instance: id,
            time: 10.0,
            render_scale: [1.0, 1.0],
            window: [0, 0, 2, 2],
            params: BTreeMap::from([("value".to_string(), ParamValue::Int(vec![value]))]),
            keys: BTreeMap::new(),
            inputs: BTreeMap::from([("Source".to_string(), image.clone())]),
            other_frames: Vec::new(),
            output: image,
            gpu: None,
            pixel_aspect: 1.0,
            colour: None,
            input_time: None,
            status: None,
            time_changed: Vec::new(),
        }
    }
    #[test]
    fn instances_need_a_described_plug_in_and_context() {
        // (no GPU APIs opened: `Host::new` would)
        let mut host = Host {
            libraries: Vec::new(),
            binaries: Vec::new(),
            any_time: false,
            plugins: HashMap::new(),
            instances: HashMap::new(),
            next_instance: 1,
            cuda: None,
            opencl: None,
            gl: GlState::Off,
            gpu_update: None,
            no_gl: false,
            import: false,
            mappings: HashMap::new(),
            pinned: Vec::new(),
        };
        let project = ProjectInfo { width: 16, height: 16, pixel_aspect: 1.0, frame_rate: 25.0, duration: 1.0 };
        assert!(host.create_instance("com.example.None", "Transition", project.clone(), None).is_err());
        assert!(host.create_instance("com.example.None", "Retimer", project, None).is_err());
    }
}
