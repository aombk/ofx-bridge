//! The suites the host hands to plug-ins through `fetchSuite`, and the host property set.

#![allow(unsafe_code)]

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use ofx_protocol::{
    KeyOp, MAX_KEY_OPS, MAX_KEYS_PER_PARAM, MessageKind, PROGRESS_AFTER_MS, PROGRESS_INTERVAL_MS, ParamValue, PluginMessage, ProgressEvent, sanitise_curves,
    sanitise_messages,
};

use crate::animation;
use crate::ffi::*;
use crate::guard;
use crate::handles::{self, Kind};
use crate::objects::{Clip, Effect, Interact, Param, ParamData, ParamSet, data_from_value, is_string_param, lock, param_shape, value_of};
use crate::props::{PropertySet, c_str, cstring, suite::PROPERTY_SUITE};

// ------------------------------------------------------------------ shared host state

/// Messages plug-ins posted since the last response (returned to FilmCraft with it).
static MESSAGES: Mutex<Vec<PluginMessage>> = Mutex::new(Vec::new());
/// Persistent messages (`setPersistentMessage`) by effect instance handle, until cleared.
static PERSISTENT: Mutex<Option<HashMap<usize, PluginMessage>>> = Mutex::new(None);
/// Most persistent messages kept (one per instance; a plug-in can't make the helper grow).
const MAX_PERSISTENT: usize = 4096;
/// Image property sets handed out by `clipGetImage` and not yet released.
static IMAGES: Mutex<Vec<Box<PropertySet>>> = Mutex::new(Vec::new());
/// The time of the render in progress, for the time-line suite.
pub static TIME: Mutex<(f64, f64, f64)> = Mutex::new((0.0, 0.0, 0.0));

/// While a request from FilmCraft is being handled: plug-in callbacks may only talk to FilmCraft
/// then (a plug-in's own thread calling later must not write into the protocol stream).
pub static IN_REQUEST: AtomicBool = AtomicBool::new(false);
/// While a push button is handled: a user is there to answer questions, and `gotoTime` moves
/// FilmCraft's playhead.
pub static INTERACTIVE: AtomicBool = AtomicBool::new(false);
/// Where the plug-in moved the time line during the button press, if it did.
pub static GOTO: Mutex<Option<f64>> = Mutex::new(None);
/// The user cancelled the plug-in's work (its progress): `progressUpdate` answers "no" and
/// `abort` 1 until the request ends.
pub static CANCELLED: AtomicBool = AtomicBool::new(false);

/// The app evaluates every parameter at any time, without telling its keyframe times
/// (`Host::set_values_at_any_time`): values at other times are asked for also without them.
pub static ANY_TIME: AtomicBool = AtomicBool::new(false);

/// Most messages buffered between two responses (each response takes the first
/// `MAX_MESSAGES`).
const MAX_BUFFERED: usize = 256;

/// Keyframes the plug-in sets or deletes while they count (`Some`): while it is told about
/// FilmCraft's edits, during a button press, an overlay event or a sync. Outside those windows
/// (rendering, time changes) a keyframe it sets only changes the value it reads, as before.
static KEY_OPS: Mutex<Option<Vec<KeyOp>>> = Mutex::new(None);

/// Keyframe operations count from now on ([`take_key_ops`] ends the window).
pub fn record_key_ops() {
    *lock(&KEY_OPS) = Some(Vec::new());
}

/// The keyframe operations since [`record_key_ops`]; they don't count any more afterwards.
pub fn take_key_ops() -> Vec<KeyOp> {
    lock(&KEY_OPS).take().unwrap_or_default()
}

fn recording_key_ops() -> bool {
    lock(&KEY_OPS).is_some()
}

fn record_key_op(op: KeyOp) {
    if let Some(ops) = lock(&KEY_OPS).as_mut()
        && ops.len() < MAX_KEY_OPS
    {
        ops.push(op);
    }
}

pub fn post_message(kind: MessageKind, text: &str) {
    let m = PluginMessage::new(kind, text);
    // Plug-ins may post the same message every frame: the front-end logs what it takes
    // (`take_messages`) its own way.
    if kind == MessageKind::Log {
        log::info!("plug-in log: {}", m.text);
        return;
    }
    log::debug!("plug-in {:?}: {}", m.kind, m.text);
    if m.text.is_empty() {
        return;
    }
    let mut all = lock(&MESSAGES);
    if all.len() < MAX_BUFFERED {
        all.push(m);
    }
}

/// The messages posted since the last call, within the caps.
pub fn take_messages() -> Vec<PluginMessage> {
    sanitise_messages(std::mem::take(&mut *lock(&MESSAGES)))
}

/// The persistent message of the instance whose effect handle is `effect`.
pub fn persistent(effect: *const c_void) -> Option<PluginMessage> {
    lock(&PERSISTENT).as_ref()?.get(&(effect as usize)).cloned()
}

/// Forgets the persistent message of a destroyed instance.
pub fn forget_persistent(effect: *const c_void) {
    if let Some(m) = lock(&PERSISTENT).as_mut() {
        m.remove(&(effect as usize));
    }
}

/// The start of a request: no cancel, no move of the time line yet.
pub fn begin_request(interactive: bool) {
    CANCELLED.store(false, Ordering::Relaxed);
    *lock(&GOTO) = None;
    INTERACTIVE.store(interactive, Ordering::Relaxed);
    IN_REQUEST.store(true, Ordering::Release);
}

/// The end of a request: progress still open is closed (FilmCraft ends it with the response).
pub fn end_request() {
    *lock(&KEY_OPS) = None;
    IN_REQUEST.store(false, Ordering::Release);
    INTERACTIVE.store(false, Ordering::Relaxed);
    *lock(&PROGRESS) = Progress::default();
}

/// Drops images a plug-in forgot to release once its render is over.
pub fn release_all_images() {
    lock(&IMAGES).clear();
}

// ------------------------------------------------------------------ frames on demand

type Fetch = dyn FnMut(&str, f64) -> Option<crate::objects::ClipImage>;

struct FetchPtr(*mut Fetch);
// SAFETY: the pointer is only dereferenced under `FETCHER`'s lock, while `with_fetcher` keeps the
// closure alive.
unsafe impl Send for FetchPtr {}

static FETCHER: Mutex<Option<FetchPtr>> = Mutex::new(None);

/// Runs `body` with `fetch` answering requests for frames the render didn't bring.
pub fn with_fetcher<R>(fetch: &mut dyn FnMut(&str, f64) -> Option<crate::objects::ClipImage>, body: impl FnOnce() -> R) -> R {
    let ptr: *mut (dyn FnMut(&str, f64) -> Option<crate::objects::ClipImage> + '_) = fetch;
    // SAFETY: only the lifetime is erased; `Reset` clears the pointer before `fetch` goes out of
    // scope, also when `body` unwinds.
    let ptr: *mut Fetch = unsafe { std::mem::transmute(ptr) };
    *lock(&FETCHER) = Some(FetchPtr(ptr));
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            *lock(&FETCHER) = None;
        }
    }
    let _reset = Reset;
    body()
}

/// A frame of `c` at a time the render didn't bring: asked from FilmCraft (temporal plug-ins),
/// kept with the clip's other frames.
pub fn bring_frame(c: &Clip, time: f64) {
    if !c.has_time(time)
        && let Some(img) = fetch(&c.name, time)
    {
        lock(&c.others).push((time, img));
    }
}

fn fetch(clip: &str, time: f64) -> Option<crate::objects::ClipImage> {
    let mut fetcher = lock(&FETCHER);
    let f = fetcher.as_mut()?;
    // SAFETY: set by `with_fetcher`, whose closure outlives this call (see `FetchPtr`).
    unsafe { (*f.0)(clip, time) }
}

// ------------------------------------------------------------------ host descriptor

struct Host {
    props: Box<PropertySet>,
    ofx: OfxHost,
}
// SAFETY: `ofx.host` points at `props`, which lives as long as the `Host` (a static); the
// property set is internally synchronised.
unsafe impl Sync for Host {}
// SAFETY: as above.
unsafe impl Send for Host {}

static HOST: OnceLock<Host> = OnceLock::new();

/// Who the host says it is (`kOfxPropName`, `kOfxPropLabel`, `kOfxPropVersion…`).
#[derive(Clone, Debug)]
pub struct Identity {
    /// Reverse-domain name (`org.filmcraft.FilmCraft`). Some plug-ins only run in hosts they know.
    pub name: String,
    pub label: String,
    /// `major.minor.patch`.
    pub version: String,
}

static IDENTITY: OnceLock<Identity> = OnceLock::new();

/// Sets who the host says it is, before the first plug-in is loaded (later calls are ignored).
pub fn set_identity(identity: Identity) {
    let _ = IDENTITY.set(identity);
}

/// The `OfxHost` given to every plug-in. `cuda` advertises CUDA rendering, `opencl` OpenCL
/// buffer rendering (OpenCL images are not hosted), `opengl` the OpenGL render suite (the
/// context is opened when a plug-in first renders with it).
pub fn host(cuda: bool, opencl: bool, opengl: bool) -> *const OfxHost {
    let h = HOST.get_or_init(|| {
        let p = PropertySet::new();
        p.set_str("OfxPropType", "OfxTypeImageEffectHost");
        // (the front-end says who the host is; a plain OFX host when it didn't)
        let id = IDENTITY.get_or_init(|| Identity { name: "org.openfx.ofx-core".into(), label: "OFX host".into(), version: env!("CARGO_PKG_VERSION").into() });
        p.set_str("OfxPropName", &id.name);
        p.set_str("OfxPropLabel", &id.label);
        p.set_ints("OfxPropAPIVersion", &[1, 5]);
        let v: Vec<i32> = id.version.split('.').filter_map(|s| s.parse().ok()).collect();
        p.set_ints("OfxPropVersion", &v);
        p.set_str("OfxPropVersionLabel", &id.version);
        p.set_int("OfxImageEffectHostPropIsBackground", 0);
        // Overlays are drawn on the Program monitor: Draw Suite ones (OFX 1.5) as recorded
        // primitives, OpenGL ones (V1) into an offscreen framebuffer.
        p.set_int("OfxImageEffectPropSupportsOverlays", 1);
        p.set_int("OfxImageEffectPropSupportsMultiResolution", 1);
        p.set_int("OfxImageEffectPropSupportsTiles", 1);
        p.set_int("OfxImageEffectPropTemporalClipAccess", 1);
        p.set_strs("OfxImageEffectPropSupportedComponents", &["OfxImageComponentRGBA", "OfxImageComponentRGB"]);
        p.set_strs("OfxImageEffectPropSupportedContexts", &["OfxImageEffectContextFilter", "OfxImageEffectContextGeneral", "OfxImageEffectContextGenerator"]);
        // Pictures are float; the helper converts them for plug-ins that want fewer bits.
        p.set_strs("OfxImageEffectPropSupportedPixelDepths", &["OfxBitDepthFloat", "OfxBitDepthHalf", "OfxBitDepthShort", "OfxBitDepthByte"]);
        p.set_int("OfxImageEffectPropMultipleClipDepths", 0);
        p.set_int("OfxImageEffectPropSupportsMultipleClipPARs", 0);
        p.set_int("OfxImageEffectPropSetableFrameRate", 0);
        p.set_int("OfxImageEffectPropSetableFielding", 0);
        p.set_int("OfxImageEffectInstancePropSequentialRender", 0);
        // Parameter interacts are drawn in Effect Controls (with the Draw Suite, or OpenGL); the
        // parameter keeps its own row too.
        p.set_int("OfxParamHostPropSupportsCustomInteract", 1);
        // Keyframes FilmCraft animates are reported; those a plug-in sets or deletes while told
        // about an edit, in a button press or an overlay event are written to the project.
        p.set_int("OfxParamHostPropSupportsKeyFrames", 1);
        p.set_int("OfxParamHostPropSupportsStringAnimation", 0);
        p.set_int("OfxParamHostPropSupportsCustomAnimation", 0);
        p.set_int("OfxParamHostPropSupportsChoiceAnimation", 0);
        p.set_int("OfxParamHostPropSupportsStrChoiceAnimation", 0);
        p.set_int("OfxParamHostPropSupportsBooleanAnimation", 0);
        // (not shown by any front-end yet: plug-ins then offer another control, or none)
        p.set_int("OfxParamHostPropSupportsStrChoice", 0);
        // curves animate: a keyframe holds one set of control points
        p.set_int("OfxParamHostPropSupportsParametricAnimation", 1);
        p.set_int("OfxParamHostPropMaxParameters", -1);
        p.set_int("OfxParamHostPropMaxPages", 16);
        p.set_ints("OfxParamHostPropPageRowColumnCount", &[0, 0]);
        p.set_str("OfxImageEffectPropOpenGLRenderSupported", if opengl { "true" } else { "false" });
        // textures are float, or what a plug-in asks `clipLoadTexture` for
        p.set_strs("OfxOpenGLPropPixelDepth", &["OfxBitDepthFloat", "OfxBitDepthHalf", "OfxBitDepthShort", "OfxBitDepthByte"]);
        p.set_str("OfxImageEffectPropCudaRenderSupported", if cuda { "true" } else { "false" });
        p.set_str("OfxImageEffectPropCudaStreamSupported", if cuda { "true" } else { "false" });
        p.set_str("OfxImageEffectPropMetalRenderSupported", "false");
        p.set_str("OfxImageEffectPropOpenCLRenderSupported", if opencl { "true" } else { "false" });
        p.set_str("OfxImageEffectPropOpenCLSupported", "false");
        p.set_int("OfxImageEffectPropRenderQualityDraft", 0);
        p.set_str("OfxImageEffectHostPropNativeOrigin", "kOfxImageEffectHostPropNativeOriginBottomLeft");
        // OFX 1.5 colour management: the native config's core colourspaces (FilmCraft converts
        // its working pictures into the one a plug-in prefers; see `host::colour_*`).
        p.set_str("OfxImageEffectPropColourManagementStyle", ofx_protocol::ColourStyle::Core.ofx_name());
        p.set_strs("OfxImageEffectPropColourManagementAvailableConfigs", &[ofx_protocol::NATIVE_CONFIG]);
        let ofx = OfxHost { host: p.handle(), fetchSuite: fetch_suite };
        Host { props: p, ofx }
    });
    let _ = &h.props;
    &h.ofx
}

unsafe extern "C" fn fetch_suite(_host: OfxPropertySetHandle, name: *const c_char, version: c_int) -> *const c_void {
    // SAFETY: suite names are NUL-terminated literals.
    let Some(name) = (unsafe { c_str(name) }) else { return std::ptr::null() };
    let p: *const c_void = match (name, version) {
        ("OfxPropertySuite", 1) => &PROPERTY_SUITE as *const _ as *const c_void,
        ("OfxImageEffectSuite", 1) => &IMAGE_EFFECT_SUITE as *const _ as *const c_void,
        ("OfxParameterSuite", 1) => &PARAMETER_SUITE as *const _ as *const c_void,
        ("OfxMemorySuite", 1) => &MEMORY_SUITE as *const _ as *const c_void,
        ("OfxMultiThreadSuite", 1) => &MULTI_THREAD_SUITE as *const _ as *const c_void,
        // V2 starts with V1's member, so one table serves both.
        ("OfxMessageSuite", 1 | 2) => &MESSAGE_SUITE as *const _ as *const c_void,
        ("OfxProgressSuite", 1) => &PROGRESS_SUITE_V1 as *const _ as *const c_void,
        ("OfxProgressSuite", 2) => &PROGRESS_SUITE_V2 as *const _ as *const c_void,
        ("OfxTimeLineSuite", 1) => &TIME_LINE_SUITE as *const _ as *const c_void,
        ("OfxInteractSuite", 1) => &INTERACT_SUITE as *const _ as *const c_void,
        ("OfxDialogSuite", 1) => &DIALOG_SUITE as *const _ as *const c_void,
        ("OfxParametricParameterSuite", 1) => &PARAMETRIC_SUITE as *const _ as *const c_void,
        ("OfxDrawSuite", 1) => crate::draw::suite(),
        ("OfxImageEffectOpenGLRenderSuite", 1) => &crate::gl::SUITE as *const _ as *const c_void,
        _ => {
            log::debug!("plug-in asked for suite {name} v{version}, which FilmCraft doesn't provide");
            std::ptr::null()
        }
    };
    p
}

/// Writes `v` to a plug-in's return location, if it isn't NULL.
fn out<T>(p: *mut T, v: T) -> bool {
    if p.is_null() {
        return false;
    }
    // SAFETY: OFX return locations are valid for one write of their type.
    unsafe { p.write(v) };
    true
}

// ------------------------------------------------------------------ image effect suite

static IMAGE_EFFECT_SUITE: OfxImageEffectSuiteV1 = OfxImageEffectSuiteV1 {
    getPropertySet: effect_get_property_set,
    getParamSet: effect_get_param_set,
    clipDefine: clip_define,
    clipGetHandle: clip_get_handle,
    clipGetPropertySet: clip_get_property_set,
    clipGetImage: clip_get_image,
    clipReleaseImage: clip_release_image,
    clipGetRegionOfDefinition: clip_get_rod,
    abort: effect_abort,
    imageMemoryAlloc: image_memory_alloc,
    imageMemoryFree: image_memory_free,
    imageMemoryLock: image_memory_lock,
    imageMemoryUnlock: image_memory_unlock,
};

unsafe extern "C" fn effect_get_property_set(e: OfxImageEffectHandle, p: *mut OfxPropertySetHandle) -> OfxStatus {
    guard(|| match Effect::from_handle(e) {
        Some(e) if out(p, e.props.handle()) => kOfxStatOK,
        Some(_) => kOfxStatErrValue,
        None => kOfxStatErrBadHandle,
    })
}

unsafe extern "C" fn effect_get_param_set(e: OfxImageEffectHandle, p: *mut OfxParamSetHandle) -> OfxStatus {
    guard(|| match Effect::from_handle(e) {
        Some(e) if out(p, e.params.handle()) => kOfxStatOK,
        Some(_) => kOfxStatErrValue,
        None => kOfxStatErrBadHandle,
    })
}

unsafe extern "C" fn clip_define(e: OfxImageEffectHandle, name: *const c_char, p: *mut OfxPropertySetHandle) -> OfxStatus {
    // SAFETY: NUL-terminated name.
    let name = unsafe { c_str(name) }.map(str::to_string);
    guard(|| {
        let (Some(e), Some(name)) = (Effect::from_handle(e), name) else { return kOfxStatErrBadHandle };
        let props = e.define_clip(&name);
        out(p, props as OfxPropertySetHandle);
        kOfxStatOK
    })
}

unsafe extern "C" fn clip_get_handle(e: OfxImageEffectHandle, name: *const c_char, clip: *mut OfxImageClipHandle, p: *mut OfxPropertySetHandle) -> OfxStatus {
    // SAFETY: NUL-terminated name.
    let name = unsafe { c_str(name) }.map(str::to_string);
    guard(|| {
        let (Some(e), Some(name)) = (Effect::from_handle(e), name) else { return kOfxStatErrBadHandle };
        let Some(c) = e.clip(&name) else { return kOfxStatErrUnknown };
        out(clip, c as OfxImageClipHandle);
        if let Some(c) = Clip::from_handle(c as *const c_void) {
            out(p, c.props.handle());
        }
        kOfxStatOK
    })
}

unsafe extern "C" fn clip_get_property_set(c: OfxImageClipHandle, p: *mut OfxPropertySetHandle) -> OfxStatus {
    guard(|| match Clip::from_handle(c) {
        Some(c) if out(p, c.props.handle()) => kOfxStatOK,
        Some(_) => kOfxStatErrValue,
        None => kOfxStatErrBadHandle,
    })
}

unsafe extern "C" fn clip_get_image(c: OfxImageClipHandle, time: OfxTime, _region: *const OfxRectD, p: *mut OfxPropertySetHandle) -> OfxStatus {
    guard(|| {
        let Some(c) = Clip::from_handle(c) else { return kOfxStatErrBadHandle };
        bring_frame(c, time);
        let Some(img) = c.take_image(time) else { return kOfxStatFailed };
        out(p, img.handle());
        lock(&IMAGES).push(img);
        kOfxStatOK
    })
}

unsafe extern "C" fn clip_release_image(img: OfxPropertySetHandle) -> OfxStatus {
    guard(|| {
        let mut all = lock(&IMAGES);
        match all.iter().position(|i| i.handle() == img) {
            Some(i) => {
                all.swap_remove(i);
                kOfxStatOK
            }
            None => kOfxStatErrBadHandle,
        }
    })
}

unsafe extern "C" fn clip_get_rod(c: OfxImageClipHandle, _time: OfxTime, bounds: *mut OfxRectD) -> OfxStatus {
    guard(|| {
        let Some(c) = Clip::from_handle(c) else { return kOfxStatErrBadHandle };
        // An input's frame during a render (canonical coordinates); nothing for an optional
        // input that isn't connected; else the project's frame.
        let rod = *lock(&c.rod);
        let b = match rod {
            Some(r) => r,
            None if c.props.int("OfxImageClipPropConnected") == Some(0) => [0.0; 4],
            None => {
                let size = crate::host::project_size();
                [0.0, 0.0, size.0, size.1]
            }
        };
        out(bounds, OfxRectD { x1: b[0], y1: b[1], x2: b[2], y2: b[3] });
        kOfxStatOK
    })
}

/// 1 once the user cancelled the plug-in's work (its progress), until the request ends.
unsafe extern "C" fn effect_abort(_e: OfxImageEffectHandle) -> c_int {
    c_int::from(CANCELLED.load(Ordering::Relaxed))
}

// Image memory: plain host allocations behind a handle.
struct Block {
    ptr: *mut u8,
    layout: std::alloc::Layout,
}
// SAFETY: the block is only an address and a layout; the plug-in synchronises its use.
unsafe impl Send for Block {}

static BLOCKS: Mutex<Vec<Box<Block>>> = Mutex::new(Vec::new());

fn alloc_block(n: usize) -> Option<Box<Block>> {
    let layout = std::alloc::Layout::from_size_align(n.max(1), 64).ok()?;
    // SAFETY: `layout` has a non-zero size.
    let ptr = unsafe { std::alloc::alloc(layout) };
    if ptr.is_null() {
        return None;
    }
    Some(Box::new(Block { ptr, layout }))
}

fn free_block(b: Box<Block>) {
    // SAFETY: `b.ptr` was allocated with `b.layout` in `alloc_block` and is freed once.
    unsafe { std::alloc::dealloc(b.ptr, b.layout) };
}

unsafe extern "C" fn image_memory_alloc(_e: OfxImageEffectHandle, n: usize, h: *mut OfxImageMemoryHandle) -> OfxStatus {
    guard(|| {
        let Some(b) = alloc_block(n) else { return kOfxStatErrMemory };
        let addr = b.as_ref() as *const Block as usize;
        handles::register(addr, Kind::Memory);
        out(h, addr as OfxImageMemoryHandle);
        lock(&BLOCKS).push(b);
        kOfxStatOK
    })
}

unsafe extern "C" fn image_memory_free(h: OfxImageMemoryHandle) -> OfxStatus {
    guard(|| {
        let mut all = lock(&BLOCKS);
        let Some(i) = all.iter().position(|b| std::ptr::eq(b.as_ref(), h as *const Block)) else { return kOfxStatErrBadHandle };
        handles::unregister(h as usize);
        free_block(all.swap_remove(i));
        kOfxStatOK
    })
}

unsafe extern "C" fn image_memory_lock(h: OfxImageMemoryHandle, p: *mut *mut c_void) -> OfxStatus {
    guard(|| {
        let all = lock(&BLOCKS);
        match all.iter().find(|b| std::ptr::eq(b.as_ref(), h as *const Block)) {
            Some(b) => {
                out(p, b.ptr as *mut c_void);
                kOfxStatOK
            }
            None => kOfxStatErrBadHandle,
        }
    })
}

unsafe extern "C" fn image_memory_unlock(h: OfxImageMemoryHandle) -> OfxStatus {
    if handles::is_live(h as usize, Kind::Memory) { kOfxStatOK } else { kOfxStatErrBadHandle }
}

// ------------------------------------------------------------------ memory suite

/// Plain allocations, keyed by address so `memoryFree` knows the layout.
static ALLOCS: Mutex<Option<HashMap<usize, std::alloc::Layout>>> = Mutex::new(None);

unsafe extern "C" fn memory_alloc(_h: *mut c_void, n: usize, p: *mut *mut c_void) -> OfxStatus {
    guard(|| {
        let Some(b) = alloc_block(n) else { return kOfxStatErrMemory };
        let b = *b;
        lock(&ALLOCS).get_or_insert_with(HashMap::new).insert(b.ptr as usize, b.layout);
        out(p, b.ptr as *mut c_void);
        kOfxStatOK
    })
}

unsafe extern "C" fn memory_free(p: *mut c_void) -> OfxStatus {
    guard(|| {
        let Some(layout) = lock(&ALLOCS).as_mut().and_then(|m| m.remove(&(p as usize))) else { return kOfxStatErrBadHandle };
        free_block(Box::new(Block { ptr: p as *mut u8, layout }));
        kOfxStatOK
    })
}

static MEMORY_SUITE: OfxMemorySuiteV1 = OfxMemorySuiteV1 { memoryAlloc: memory_alloc, memoryFree: memory_free };

// ------------------------------------------------------------------ multi-thread suite

thread_local! {
    static THREAD_INDEX: Cell<Option<u32>> = const { Cell::new(None) };
}

unsafe extern "C" fn multi_thread(f: Option<OfxThreadFunctionV1>, n: c_uint, arg: *mut c_void) -> OfxStatus {
    let Some(f) = f else { return kOfxStatErrValue };
    let n = n.clamp(1, 256);
    let arg = arg as usize;
    let run = move |i: u32| {
        THREAD_INDEX.with(|t| t.set(Some(i)));
        // SAFETY: OFX: `f` is the plug-in's thread function, called once per index with the
        // plug-in's own argument.
        unsafe { f(i, n, arg as *mut c_void) };
        THREAD_INDEX.with(|t| t.set(None));
    };
    if n == 1 {
        run(0);
        return kOfxStatOK;
    }
    let ok = std::thread::scope(|s| {
        let threads: Vec<_> = (0..n).map(|i| std::thread::Builder::new().name(format!("ofx-{i}")).spawn_scoped(s, move || run(i))).collect();
        threads.into_iter().all(|t| t.is_ok_and(|t| t.join().is_ok()))
    });
    if ok { kOfxStatOK } else { kOfxStatFailed }
}

unsafe extern "C" fn multi_thread_num_cpus(n: *mut c_uint) -> OfxStatus {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    out(n, c_uint::try_from(cpus).unwrap_or(1));
    kOfxStatOK
}

unsafe extern "C" fn multi_thread_index(i: *mut c_uint) -> OfxStatus {
    out(i, THREAD_INDEX.with(Cell::get).unwrap_or(0));
    kOfxStatOK
}

unsafe extern "C" fn multi_thread_is_spawned() -> c_int {
    c_int::from(THREAD_INDEX.with(Cell::get).is_some())
}

/// OFX mutexes are recursive.
#[derive(Default)]
struct RecursiveMutex {
    state: Mutex<(Option<ThreadId>, u32)>,
    free: Condvar,
}

impl RecursiveMutex {
    fn lock(&self) {
        let me = std::thread::current().id();
        let mut s = lock(&self.state);
        loop {
            match s.0 {
                None => {
                    *s = (Some(me), 1);
                    return;
                }
                Some(t) if t == me => {
                    s.1 = s.1.saturating_add(1);
                    return;
                }
                Some(_) => s = self.free.wait(s).unwrap_or_else(std::sync::PoisonError::into_inner),
            }
        }
    }
    fn try_lock(&self) -> bool {
        let me = std::thread::current().id();
        let mut s = lock(&self.state);
        match s.0 {
            None => {
                *s = (Some(me), 1);
                true
            }
            Some(t) if t == me => {
                s.1 = s.1.saturating_add(1);
                true
            }
            Some(_) => false,
        }
    }
    fn unlock(&self) -> bool {
        let me = std::thread::current().id();
        let mut s = lock(&self.state);
        if s.0 != Some(me) {
            return false;
        }
        s.1 = s.1.saturating_sub(1);
        if s.1 == 0 {
            s.0 = None;
            self.free.notify_one();
        }
        true
    }
}

fn mutex<'a>(h: OfxMutexHandle) -> Option<&'a RecursiveMutex> {
    if !handles::is_live(h as usize, Kind::Mutex) {
        return None;
    }
    // SAFETY: registered mutex handles are leaked boxes, freed only in `mutex_destroy` after
    // unregistering.
    Some(unsafe { &*(h as *const RecursiveMutex) })
}

unsafe extern "C" fn mutex_create(h: *mut OfxMutexHandle, count: c_int) -> OfxStatus {
    guard(|| {
        let m = Box::into_raw(Box::new(RecursiveMutex::default()));
        handles::register(m as usize, Kind::Mutex);
        // SAFETY: just created from a box.
        let m_ref = unsafe { &*m };
        for _ in 0..count.clamp(0, 64) {
            m_ref.lock();
        }
        if !out(h, m as OfxMutexHandle) {
            handles::unregister(m as usize);
            // SAFETY: `m` came from `Box::into_raw` above and was never handed out.
            drop(unsafe { Box::from_raw(m) });
            return kOfxStatErrValue;
        }
        kOfxStatOK
    })
}

unsafe extern "C" fn mutex_destroy(h: OfxMutexHandle) -> OfxStatus {
    guard(|| {
        if mutex(h).is_none() {
            return kOfxStatErrBadHandle;
        }
        handles::unregister(h as usize);
        // SAFETY: a live mutex handle is a `Box::into_raw` from `mutex_create`, now unregistered so
        // it is freed once.
        drop(unsafe { Box::from_raw(h as *mut RecursiveMutex) });
        kOfxStatOK
    })
}

unsafe extern "C" fn mutex_lock(h: OfxMutexHandle) -> OfxStatus {
    match mutex(h) {
        Some(m) => {
            m.lock();
            kOfxStatOK
        }
        None => kOfxStatErrBadHandle,
    }
}

unsafe extern "C" fn mutex_unlock(h: OfxMutexHandle) -> OfxStatus {
    match mutex(h) {
        Some(m) if m.unlock() => kOfxStatOK,
        Some(_) => kOfxStatErrValue,
        None => kOfxStatErrBadHandle,
    }
}

unsafe extern "C" fn mutex_try_lock(h: OfxMutexHandle) -> OfxStatus {
    match mutex(h) {
        Some(m) if m.try_lock() => kOfxStatOK,
        Some(_) => kOfxStatFailed,
        None => kOfxStatErrBadHandle,
    }
}

static MULTI_THREAD_SUITE: OfxMultiThreadSuiteV1 = OfxMultiThreadSuiteV1 {
    multiThread: multi_thread,
    multiThreadNumCPUs: multi_thread_num_cpus,
    multiThreadIndex: multi_thread_index,
    multiThreadIsSpawnedThread: multi_thread_is_spawned,
    mutexCreate: mutex_create,
    mutexDestroy: mutex_destroy,
    mutexLock: mutex_lock,
    mutexUnLock: mutex_unlock,
    mutexTryLock: mutex_try_lock,
};

// ------------------------------------------------------------------ message, progress, time line

/// Most bytes of a string argument read into a message (the protocol keeps fewer).
const MAX_ARG_BYTES: usize = 8192;
/// Most arguments one message format consumes.
const MAX_ARGS: usize = 16;

/// Reads a C string for a message: lossy UTF-8, at most [`MAX_ARG_BYTES`].
///
/// # Safety
/// `p` is NULL or a NUL-terminated string.
unsafe fn message_str(p: *const c_char) -> String {
    if p.is_null() {
        return "(null)".to_string();
    }
    // SAFETY: the caller guarantees a NUL-terminated string.
    let bytes = unsafe { std::ffi::CStr::from_ptr(p) }.to_bytes();
    String::from_utf8_lossy(bytes.get(..bytes.len().min(MAX_ARG_BYTES)).unwrap_or_default()).into_owned()
}

/// Formats a printf-style message: `%s`, `%d` / `%i`, `%u`, `%x` / `%X`, `%c`, `%f` / `%e` /
/// `%g` (with an optional `.precision`, and `l` / `ll` / `z` lengths) and `%%`. Anything else
/// after a `%` (flags, widths: `50% done`) is kept as written and consumes no argument, so a
/// message that isn't a format reads no arguments it wasn't given.
///
/// # Safety
/// `format` is NULL or a NUL-terminated string, and the variadic arguments match its
/// conversions.
// (a C long is an i64 already on Linux and macOS, an i32 on Windows)
#[allow(clippy::useless_conversion)]
unsafe fn format_message(format: *const c_char, args: &mut std::ffi::VaList<'_>) -> String {
    // SAFETY: NUL-terminated format string (or NULL).
    let f = unsafe { message_str(format) };
    let b = f.as_bytes();
    let mut out = String::new();
    let mut used = 0usize;
    let mut i = 0usize;
    while i < b.len() && out.len() < MAX_ARG_BYTES {
        let rest = f.get(i..).unwrap_or_default();
        let Some(pct) = rest.find('%') else {
            out.push_str(rest);
            break;
        };
        out.push_str(rest.get(..pct).unwrap_or_default());
        i += pct + 1;
        if b.get(i) == Some(&b'%') {
            out.push('%');
            i += 1;
            continue;
        }
        // .precision
        let mut j = i;
        let mut precision = None;
        if b.get(j) == Some(&b'.') {
            let start = j + 1;
            let mut end = start;
            while b.get(end).is_some_and(u8::is_ascii_digit) && end < start + 3 {
                end += 1;
            }
            precision = f.get(start..end).and_then(|d| d.parse::<usize>().ok()).or(Some(0));
            j = end;
        }
        // length
        let mut long = 0;
        while long < 2 && matches!(b.get(j), Some(b'l') | Some(b'z')) {
            if b.get(j) == Some(&b'z') {
                long = 2;
            } else {
                long += 1;
            }
            j += 1;
        }
        let conv = b.get(j).copied();
        let known = matches!(conv, Some(b's' | b'd' | b'i' | b'u' | b'x' | b'X' | b'c' | b'f' | b'F' | b'e' | b'E' | b'g' | b'G'));
        if !known || used >= MAX_ARGS {
            out.push('%');
            continue;
        }
        used += 1;
        i = j + 1;
        match conv {
            Some(b's') => {
                // SAFETY: the format promises a string argument here.
                let s: *const c_char = unsafe { args.next_arg::<*const c_char>() };
                // SAFETY: a NUL-terminated string (or NULL), per the format.
                let s = unsafe { message_str(s) };
                match precision {
                    Some(p) => out.extend(s.chars().take(p)),
                    None => out.push_str(&s),
                }
            }
            Some(b'd' | b'i') => {
                let v: i64 = match long {
                    // SAFETY: the format promises an int (C promotes shorter integers to it).
                    0 => i64::from(unsafe { args.next_arg::<std::ffi::c_int>() }),
                    // SAFETY: the format promises a long.
                    1 => unsafe { args.next_arg::<std::ffi::c_long>() }.into(),
                    // SAFETY: the format promises a long long (or a size_t).
                    _ => unsafe { args.next_arg::<i64>() },
                };
                out.push_str(&v.to_string());
            }
            Some(c @ (b'u' | b'x' | b'X')) => {
                let v: u64 = match long {
                    // SAFETY: the format promises an unsigned int.
                    0 => u64::from(unsafe { args.next_arg::<std::ffi::c_uint>() }),
                    // SAFETY: the format promises an unsigned long.
                    1 => unsafe { args.next_arg::<std::ffi::c_ulong>() }.into(),
                    // SAFETY: the format promises an unsigned long long (or a size_t).
                    _ => unsafe { args.next_arg::<u64>() },
                };
                out.push_str(&match c {
                    b'x' => format!("{v:x}"),
                    b'X' => format!("{v:X}"),
                    _ => v.to_string(),
                });
            }
            Some(b'c') => {
                // SAFETY: the format promises a char, which C passes as an int.
                let v = unsafe { args.next_arg::<std::ffi::c_int>() };
                out.push(u32::try_from(v).ok().and_then(char::from_u32).unwrap_or('?'));
            }
            Some(c) => {
                // SAFETY: the format promises a double (C passes a float as one).
                let v = unsafe { args.next_arg::<f64>() };
                let p = precision.unwrap_or(6).min(17);
                out.push_str(&match c {
                    b'e' | b'E' => format!("{v:.p$e}"),
                    b'g' | b'G' => format!("{v}"),
                    _ => format!("{v:.p$}"),
                });
            }
            None => {}
        }
    }
    out
}

unsafe extern "C" fn message(_h: *mut c_void, kind: *const c_char, _id: *const c_char, format: *const c_char, mut args: ...) -> OfxStatus {
    // SAFETY: NUL-terminated strings; the variadic arguments match `format`.
    let (kind, text) = unsafe { (MessageKind::from_ofx(&message_str(kind)), format_message(format, &mut args)) };
    guard(|| {
        if kind != MessageKind::Question {
            post_message(kind, &text);
            return kOfxStatOK;
        }
        // A question is asked during a button press, where a user is there to answer it (FilmCraft
        // shows it with Yes / No); otherwise it is "no" and goes to the messages.
        if INTERACTIVE.load(Ordering::Relaxed) && IN_REQUEST.load(Ordering::Acquire) {
            let text = PluginMessage::new(kind, &text).text;
            return if crate::frontend::ask_question(&text) { kOfxStatReplyYes } else { kOfxStatReplyNo };
        }
        post_message(MessageKind::Message, &format!("Question (answered No): {text}"));
        kOfxStatReplyNo
    })
}

unsafe extern "C" fn set_persistent_message(h: *mut c_void, kind: *const c_char, _id: *const c_char, format: *const c_char, mut args: ...) -> OfxStatus {
    // SAFETY: as in `message`.
    let (kind, text) = unsafe { (MessageKind::from_ofx(&message_str(kind)), format_message(format, &mut args)) };
    guard(|| {
        let m = PluginMessage::new(kind, &text);
        log::debug!("plug-in persistent {:?}: {}", m.kind, m.text);
        if Effect::from_handle(h).is_none() {
            return kOfxStatErrBadHandle;
        }
        let mut all = lock(&PERSISTENT);
        let map = all.get_or_insert_with(HashMap::new);
        if map.len() >= MAX_PERSISTENT && !map.contains_key(&(h as usize)) {
            return kOfxStatFailed;
        }
        map.insert(h as usize, m);
        kOfxStatOK
    })
}

unsafe extern "C" fn clear_persistent_message(h: *mut c_void) -> OfxStatus {
    guard(|| {
        forget_persistent(h);
        kOfxStatOK
    })
}

static MESSAGE_SUITE: OfxMessageSuiteV2 =
    OfxMessageSuiteV2 { message, setPersistentMessage: set_persistent_message, clearPersistentMessage: clear_persistent_message };

/// The plug-in's progress in the request being handled.
#[derive(Default)]
struct Progress {
    /// When `progressStart` was called (`None`: no progress open).
    started: Option<Instant>,
    label: String,
    /// FilmCraft was told (the work ran past `PROGRESS_AFTER_MS`).
    shown: bool,
    last_sent: Option<Instant>,
}

static PROGRESS: Mutex<Progress> = Mutex::new(Progress { started: None, label: String::new(), shown: false, last_sent: None });

/// Tells FilmCraft about progress (only while a request is handled); notes a cancel.
fn send_progress(ev: ProgressEvent) {
    if !IN_REQUEST.load(Ordering::Acquire) {
        return;
    }
    if crate::frontend::ask_progress(ev) == Some(true) {
        CANCELLED.store(true, Ordering::Relaxed);
    }
}

fn progress_start(label: *const c_char) -> OfxStatus {
    // SAFETY: NULL or a NUL-terminated label.
    let label = PluginMessage::new(MessageKind::Message, &unsafe { message_str(label) }).text;
    let mut p = lock(&PROGRESS);
    if p.shown {
        // a second start without an end: the bar is reused
        p.label = label;
        return kOfxStatOK;
    }
    *p = Progress { started: Some(Instant::now()), label, shown: false, last_sent: None };
    kOfxStatOK
}

unsafe extern "C" fn progress_start_v1(_h: *mut c_void, label: *const c_char) -> OfxStatus {
    guard(|| progress_start(label))
}
unsafe extern "C" fn progress_start_v2(_h: *mut c_void, label: *const c_char, _id: *const c_char) -> OfxStatus {
    guard(|| progress_start(label))
}
unsafe extern "C" fn progress_update(_h: *mut c_void, fraction: f64) -> OfxStatus {
    guard(|| {
        let now = Instant::now();
        let fraction = if fraction.is_finite() { fraction.clamp(0.0, 1.0) } else { 0.0 };
        let mut events = Vec::new();
        {
            let mut p = lock(&PROGRESS);
            let started = *p.started.get_or_insert(now);
            if now.duration_since(started) >= Duration::from_millis(PROGRESS_AFTER_MS) {
                if !p.shown {
                    p.shown = true;
                    events.push(ProgressEvent::Start { label: p.label.clone() });
                }
                if p.last_sent.is_none_or(|t| now.duration_since(t) >= Duration::from_millis(PROGRESS_INTERVAL_MS)) {
                    p.last_sent = Some(now);
                    events.push(ProgressEvent::Update { fraction });
                }
            }
        }
        // (the lock isn't held while FilmCraft answers)
        for ev in events {
            send_progress(ev);
        }
        if CANCELLED.load(Ordering::Relaxed) { kOfxStatReplyNo } else { kOfxStatOK }
    })
}
unsafe extern "C" fn progress_end(_h: *mut c_void) -> OfxStatus {
    guard(|| {
        let shown = std::mem::take(&mut *lock(&PROGRESS)).shown;
        if shown {
            send_progress(ProgressEvent::End);
        }
        kOfxStatOK
    })
}

static PROGRESS_SUITE_V1: OfxProgressSuiteV1 =
    OfxProgressSuiteV1 { progressStart: progress_start_v1, progressUpdate: progress_update, progressEnd: progress_end };
static PROGRESS_SUITE_V2: OfxProgressSuiteV2 =
    OfxProgressSuiteV2 { progressStart: progress_start_v2, progressUpdate: progress_update, progressEnd: progress_end };

unsafe extern "C" fn get_time(_h: *mut c_void, t: *mut f64) -> OfxStatus {
    out(t, lock(&TIME).0);
    kOfxStatOK
}
/// During a button press the time line moves (FilmCraft moves its playhead there when the press
/// is over, within the clip); at other times it can't.
unsafe extern "C" fn goto_time(_h: *mut c_void, t: f64) -> OfxStatus {
    guard(|| {
        if !INTERACTIVE.load(Ordering::Relaxed) {
            return kOfxStatErrUnsupported;
        }
        if !t.is_finite() || t.abs() > 1e9 {
            return kOfxStatErrValue;
        }
        lock(&TIME).0 = t;
        *lock(&GOTO) = Some(t);
        kOfxStatOK
    })
}
unsafe extern "C" fn get_time_bounds(_h: *mut c_void, first: *mut f64, last: *mut f64) -> OfxStatus {
    let (_, a, b) = *lock(&TIME);
    out(first, a);
    out(last, b);
    kOfxStatOK
}

static TIME_LINE_SUITE: OfxTimeLineSuiteV1 = OfxTimeLineSuiteV1 { getTime: get_time, gotoTime: goto_time, getTimeBounds: get_time_bounds };

/// Overlays draw through the Draw Suite into a recording: there is no buffer to swap.
unsafe extern "C" fn interact_swap(h: OfxInteractHandle) -> OfxStatus {
    if Interact::from_handle(h).is_some() { kOfxStatOK } else { kOfxStatErrBadHandle }
}
/// Noted: the helper draws the overlay again after the event during which it was asked for.
unsafe extern "C" fn interact_redraw(h: OfxInteractHandle) -> OfxStatus {
    guard(|| match Interact::from_handle(h) {
        Some(i) => {
            i.redraw.store(true, std::sync::atomic::Ordering::Relaxed);
            kOfxStatOK
        }
        None => kOfxStatErrBadHandle,
    })
}
unsafe extern "C" fn interact_props(h: OfxInteractHandle, p: *mut OfxPropertySetHandle) -> OfxStatus {
    guard(|| match Interact::from_handle(h) {
        Some(i) if out(p, i.props.handle()) => kOfxStatOK,
        Some(_) => kOfxStatErrValue,
        None => kOfxStatErrBadHandle,
    })
}

static INTERACT_SUITE: OfxInteractSuiteV1 =
    OfxInteractSuiteV1 { interactSwapBuffers: interact_swap, interactRedraw: interact_redraw, interactGetPropertySet: interact_props };

/// Plug-in dialogs (Neat Video's profile window…) need a UI thread FilmCraft doesn't lend the
/// helper yet, so requests are declined, which the suite allows.
/// Dialog requests made while a button press is handled; the helper sends `kOfxActionDialog`
/// for each once the plug-in's instance-changed action returns. `None`: not accepting requests
/// (outside a button press there is no user to show a window to).
pub static DIALOGS: Mutex<Option<Vec<usize>>> = Mutex::new(None);

unsafe extern "C" fn request_dialog(user_data: *mut c_void) -> OfxStatus {
    guard(|| match lock(&DIALOGS).as_mut() {
        Some(pending) if pending.len() < 16 => {
            pending.push(user_data as usize);
            kOfxStatOK
        }
        _ => kOfxStatFailed,
    })
}
unsafe extern "C" fn notify_redraw_pending() -> OfxStatus {
    kOfxStatOK
}

static DIALOG_SUITE: OfxDialogSuiteV1 = OfxDialogSuiteV1 { RequestDialog: request_dialog, NotifyRedrawPending: notify_redraw_pending };

// ------------------------------------------------------------------ parameter suite

static PARAMETER_SUITE: OfxParameterSuiteV1 = OfxParameterSuiteV1 {
    paramDefine: param_define,
    paramGetHandle: param_get_handle,
    paramSetGetPropertySet: param_set_get_property_set,
    paramGetPropertySet: param_get_property_set,
    paramGetValue: param_get_value,
    paramGetValueAtTime: param_get_value_at_time,
    paramGetDerivative: param_get_derivative,
    paramGetIntegral: param_get_integral,
    paramSetValue: param_set_value,
    paramSetValueAtTime: param_set_value_at_time,
    paramGetNumKeys: param_get_num_keys,
    paramGetKeyTime: param_get_key_time,
    paramGetKeyIndex: param_get_key_index,
    paramDeleteKey: param_delete_key,
    paramDeleteAllKeys: param_delete_all_keys,
    paramCopy: param_copy,
    paramEditBegin: param_edit_begin,
    paramEditEnd: param_edit_end,
};

unsafe extern "C" fn param_define(set: OfxParamSetHandle, kind: *const c_char, name: *const c_char, p: *mut OfxPropertySetHandle) -> OfxStatus {
    // SAFETY: NUL-terminated strings.
    let (kind, name) = unsafe { (c_str(kind).map(str::to_string), c_str(name).map(str::to_string)) };
    guard(|| {
        let (Some(set), Some(kind), Some(name)) = (ParamSet::from_handle(set), kind, name) else { return kOfxStatErrBadHandle };
        match set.define(&kind, &name) {
            Ok(props) => {
                out(p, props as OfxPropertySetHandle);
                kOfxStatOK
            }
            Err(e) => e,
        }
    })
}

unsafe extern "C" fn param_get_handle(set: OfxParamSetHandle, name: *const c_char, param: *mut OfxParamHandle, p: *mut OfxPropertySetHandle) -> OfxStatus {
    // SAFETY: NUL-terminated name.
    let name = unsafe { c_str(name) }.map(str::to_string);
    guard(|| {
        let (Some(set), Some(name)) = (ParamSet::from_handle(set), name) else { return kOfxStatErrBadHandle };
        let Some((h, props)) = set.find(&name) else { return kOfxStatErrUnknown };
        out(param, h as OfxParamHandle);
        out(p, props as OfxPropertySetHandle);
        kOfxStatOK
    })
}

unsafe extern "C" fn param_set_get_property_set(set: OfxParamSetHandle, p: *mut OfxPropertySetHandle) -> OfxStatus {
    guard(|| match ParamSet::from_handle(set) {
        Some(s) if out(p, s.props.handle()) => kOfxStatOK,
        Some(_) => kOfxStatErrValue,
        None => kOfxStatErrBadHandle,
    })
}

unsafe extern "C" fn param_get_property_set(param: OfxParamHandle, p: *mut OfxPropertySetHandle) -> OfxStatus {
    guard(|| match Param::from_handle(param) {
        Some(x) if out(p, x.props.handle()) => kOfxStatOK,
        Some(_) => kOfxStatErrValue,
        None => kOfxStatErrBadHandle,
    })
}

/// Writes the parameter's value to the pointers that follow in `args`.
///
/// # Safety
/// `args` holds one pointer per component of `param`'s type, as OFX specifies.
unsafe fn read_value_into(param: &Param, args: &mut std::ffi::VaList<'_>) -> OfxStatus {
    let value = lock(&param.value).clone();
    if let ParamData::Str(s) = value {
        // SAFETY: string parameters take one `char **`.
        let p: *mut *const c_char = unsafe { args.next_arg::<*mut *const c_char>() };
        // Point at the stored value so the pointer outlives this call; a later set replaces it.
        let stored = lock(&param.value);
        if let ParamData::Str(live) = &*stored {
            out(p, live.as_ptr());
        } else {
            out(p, s.as_ptr());
        }
        return kOfxStatOK;
    }
    // SAFETY: forwarded from the caller.
    unsafe { write_numbers_into(param, &value, args) }
}

/// Writes numeric `value` to the pointers that follow in `args`.
///
/// # Safety
/// As [`read_value_into`].
unsafe fn write_numbers_into(param: &Param, value: &ParamData, args: &mut std::ffi::VaList<'_>) -> OfxStatus {
    match value {
        ParamData::Ints(v) => {
            let (n, _) = param_shape(&param.kind).unwrap_or((v.len(), false));
            for i in 0..n {
                // SAFETY: the caller guarantees one `int *` per component.
                let p: *mut c_int = unsafe { args.next_arg::<*mut c_int>() };
                out(p, v.get(i).copied().unwrap_or(0));
            }
        }
        ParamData::Doubles(v) => {
            let (n, _) = param_shape(&param.kind).unwrap_or((v.len(), true));
            for i in 0..n {
                // SAFETY: the caller guarantees one `double *` per component.
                let p: *mut f64 = unsafe { args.next_arg::<*mut f64>() };
                out(p, v.get(i).copied().unwrap_or(0.0));
            }
        }
        ParamData::Str(_) | ParamData::None => return kOfxStatErrUnsupported,
    }
    kOfxStatOK
}

unsafe extern "C" fn param_get_value(param: OfxParamHandle, mut args: ...) -> OfxStatus {
    let Some(p) = Param::from_handle(param) else { return kOfxStatErrBadHandle };
    // SAFETY: OFX passes the return pointers for the parameter's type.
    unsafe { read_value_into(p, &mut args) }
}

/// FilmCraft's values of an animated parameter at `times` (`None` where the current value
/// applies: the request's own time, a parameter without keyframes, a string, or a time
/// FilmCraft couldn't evaluate). Never panics into the plug-in.
fn values_at_times(param: &Param, times: &[f64]) -> Vec<Option<ParamData>> {
    let none = || vec![None; times.len()];
    if is_string_param(&param.kind) {
        return none();
    }
    // FilmCraft's keyframes are evaluated by FilmCraft; keyframes the plug-in set during this
    // request read back as it set them
    let from_host = param.host_keys.load(Ordering::Relaxed) && (ANY_TIME.load(Ordering::Relaxed) || !lock(&param.keys).is_empty());
    let overrides = lock(&param.overrides).clone();
    let mut out = if from_host {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            animation::values_at(&param.name, times, &mut crate::frontend::ask_params)
                .into_iter()
                .map(|v| v.and_then(|v| data_from_value(&param.kind, &v)))
                .collect()
        }))
        .unwrap_or_else(|_| none())
    } else {
        none()
    };
    for (slot, t) in out.iter_mut().zip(times) {
        if let Some((_, d)) = overrides.iter().find(|(o, _)| animation::same_time(*o, *t)) {
            *slot = Some(d.clone());
        }
    }
    out
}

/// The parameter's components as doubles at each of `times` (the current value where FilmCraft
/// has none).
fn doubles_at_times(param: &Param, times: &[f64]) -> Vec<Vec<f64>> {
    let current = match lock(&param.value).clone() {
        ParamData::Doubles(v) => v,
        ParamData::Ints(v) => v.into_iter().map(f64::from).collect(),
        _ => Vec::new(),
    };
    values_at_times(param, times)
        .into_iter()
        .map(|v| match v {
            Some(ParamData::Doubles(d)) => d,
            Some(ParamData::Ints(i)) => i.into_iter().map(f64::from).collect(),
            _ => current.clone(),
        })
        .collect()
}

/// The value at `time`: FilmCraft's for an animated parameter at another time than the
/// request's, else the current one.
unsafe extern "C" fn param_get_value_at_time(param: OfxParamHandle, time: OfxTime, mut args: ...) -> OfxStatus {
    let Some(p) = Param::from_handle(param) else { return kOfxStatErrBadHandle };
    match values_at_times(p, &[time]).pop().flatten() {
        // SAFETY: OFX passes the return pointers for the parameter's type.
        Some(v) => unsafe { write_numbers_into(p, &v, &mut args) },
        // SAFETY: as in `param_get_value`.
        None => unsafe { read_value_into(p, &mut args) },
    }
}

/// Central difference over FilmCraft's values; 0 for a parameter without keyframes.
unsafe extern "C" fn param_get_derivative(param: OfxParamHandle, time: OfxTime, mut args: ...) -> OfxStatus {
    let Some(p) = Param::from_handle(param) else { return kOfxStatErrBadHandle };
    let Some((n, true)) = param_shape(&p.kind) else { return kOfxStatErrUnsupported };
    let derivative: Vec<f64> = if time.is_finite() && !lock(&p.keys).is_empty() {
        let (times, span) = animation::derivative_times(time);
        let v = doubles_at_times(p, &times);
        let at = |k: usize, i: usize| v.get(k).and_then(|x| x.get(i)).copied().unwrap_or(0.0);
        (0..n).map(|i| (at(1, i) - at(0, i)) / span).map(|d| if d.is_finite() { d } else { 0.0 }).collect()
    } else {
        vec![0.0; n]
    };
    for i in 0..n {
        // SAFETY: one `double *` per component.
        let d: *mut f64 = unsafe { args.next_arg::<*mut f64>() };
        out(d, derivative.get(i).copied().unwrap_or(0.0));
    }
    kOfxStatOK
}

/// Quadrature over FilmCraft's values, split at the keyframes ([`animation::integral_nodes`]);
/// value × duration for a parameter without keyframes.
unsafe extern "C" fn param_get_integral(param: OfxParamHandle, t1: OfxTime, t2: OfxTime, mut args: ...) -> OfxStatus {
    let Some(p) = Param::from_handle(param) else { return kOfxStatErrBadHandle };
    let Some((n, true)) = param_shape(&p.kind) else { return kOfxStatErrUnsupported };
    let keys = lock(&p.keys).clone();
    let Some(nodes) = animation::integral_nodes(t1, t2, &keys) else { return kOfxStatErrValue };
    let current = doubles_at_times(p, &[f64::NAN]).pop().unwrap_or_default();
    let integral: Vec<f64> = if keys.is_empty() {
        (0..n).map(|i| current.get(i).copied().unwrap_or(0.0) * (t2 - t1)).collect()
    } else {
        let times: Vec<f64> = nodes.iter().map(|(t, _)| *t).collect();
        let values = doubles_at_times(p, &times);
        (0..n).map(|i| nodes.iter().zip(&values).map(|((_, w), v)| w * v.get(i).copied().unwrap_or(0.0)).sum()).collect()
    };
    for i in 0..n {
        // SAFETY: one `double *` per component.
        let d: *mut f64 = unsafe { args.next_arg::<*mut f64>() };
        let v = integral.get(i).copied().unwrap_or(0.0);
        out(d, if v.is_finite() { v } else { 0.0 });
    }
    kOfxStatOK
}

/// Reads a new value from `args` (passed by value, C default promotions applied).
///
/// # Safety
/// `args` holds the values for `param`'s type, as OFX specifies.
unsafe fn read_value_from(param: &Param, args: &mut std::ffi::VaList<'_>) -> Result<ParamData, OfxStatus> {
    if let Some((n, doubles)) = param_shape(&param.kind) {
        return Ok(if doubles {
            // SAFETY: the caller guarantees `n` doubles.
            ParamData::Doubles((0..n).map(|_| unsafe { args.next_arg::<f64>() }).collect())
        } else {
            // SAFETY: the caller guarantees `n` ints.
            ParamData::Ints((0..n).map(|_| unsafe { args.next_arg::<c_int>() }).collect())
        });
    }
    if is_string_param(&param.kind) {
        // SAFETY: one `char *`, NUL-terminated.
        let s = unsafe { c_str(args.next_arg::<*const c_char>()) }.unwrap_or_default();
        return Ok(ParamData::Str(cstring(s)));
    }
    Err(kOfxStatErrUnsupported)
}

unsafe extern "C" fn param_set_value(param: OfxParamHandle, mut args: ...) -> OfxStatus {
    let Some(p) = Param::from_handle(param) else { return kOfxStatErrBadHandle };
    // SAFETY: OFX passes the values for the parameter's type.
    match unsafe { read_value_from(p, &mut args) } {
        Ok(v) => {
            *lock(&p.value) = v;
            kOfxStatOK
        }
        Err(e) => e,
    }
}

unsafe extern "C" fn param_set_value_at_time(param: OfxParamHandle, time: OfxTime, mut args: ...) -> OfxStatus {
    let Some(p) = Param::from_handle(param) else { return kOfxStatErrBadHandle };
    // SAFETY: as in `param_set_value`.
    match unsafe { read_value_from(p, &mut args) } {
        Ok(v) => guard(|| set_value_at_time(p, time, v)),
        Err(e) => e,
    }
}

/// `paramSetValueAtTime`: while keyframe operations count ([`record_key_ops`]) and the parameter
/// animates, a keyframe at `time`, reported to FilmCraft; later reads at `time` see it, and the
/// value now changes when `time` is the request's or the parameter had no keyframes (one
/// keyframe holds everywhere). Otherwise the value now, as `paramSetValue` (a parameter that
/// doesn't animate has one value).
fn set_value_at_time(p: &Param, time: f64, v: ParamData) -> OfxStatus {
    if !recording_key_ops() || !p.animates() || !time.is_finite() || time.abs() > 1e9 || param_shape(&p.kind).is_none() {
        *lock(&p.value) = v;
        return kOfxStatOK;
    }
    let first = {
        let mut keys = lock(&p.keys);
        let first = keys.is_empty();
        if !keys.iter().any(|k| animation::same_time(*k, time)) {
            if keys.len() >= MAX_KEYS_PER_PARAM {
                return kOfxStatErrMemory;
            }
            keys.push(time);
            keys.sort_by(f64::total_cmp);
        }
        first
    };
    p.props.set_int("OfxParamPropIsAnimating", 1);
    if first || animation::request_time().is_some_and(|now| animation::same_time(now, time)) {
        *lock(&p.value) = v.clone();
    }
    {
        let mut overrides = lock(&p.overrides);
        overrides.retain(|(t, _)| !animation::same_time(*t, time));
        if overrides.len() < MAX_KEYS_PER_PARAM {
            overrides.push((time, v.clone()));
        }
    }
    if let Some(value) = value_of(&p.kind, &v) {
        record_key_op(KeyOp::Set { param: p.name.clone(), time, value });
    }
    kOfxStatOK
}

/// Keyframes are FilmCraft's (sent with each request, OFX time).
unsafe extern "C" fn param_get_num_keys(param: OfxParamHandle, n: *mut c_uint) -> OfxStatus {
    guard(|| {
        let Some(p) = Param::from_handle(param) else { return kOfxStatErrBadHandle };
        out(n, c_uint::try_from(lock(&p.keys).len()).unwrap_or(c_uint::MAX));
        kOfxStatOK
    })
}
unsafe extern "C" fn param_get_key_time(param: OfxParamHandle, nth: c_uint, t: *mut OfxTime) -> OfxStatus {
    guard(|| {
        let Some(p) = Param::from_handle(param) else { return kOfxStatErrBadHandle };
        match usize::try_from(nth).ok().and_then(|i| lock(&p.keys).get(i).copied()) {
            Some(k) => {
                out(t, k);
                kOfxStatOK
            }
            None => kOfxStatErrBadIndex,
        }
    })
}
unsafe extern "C" fn param_get_key_index(param: OfxParamHandle, t: OfxTime, dir: c_int, i: *mut c_int) -> OfxStatus {
    guard(|| {
        let Some(p) = Param::from_handle(param) else { return kOfxStatErrBadHandle };
        match animation::key_index(&lock(&p.keys), t, dir).and_then(|k| c_int::try_from(k).ok()) {
            Some(k) => {
                out(i, k);
                kOfxStatOK
            }
            None => kOfxStatFailed,
        }
    })
}
/// Deletes the keyframe at `t` (reported to FilmCraft while keyframe operations count);
/// `kOfxStatErrBadIndex` when there is none there.
unsafe extern "C" fn param_delete_key(param: OfxParamHandle, t: OfxTime) -> OfxStatus {
    guard(|| {
        let Some(p) = Param::from_handle(param) else { return kOfxStatErrBadHandle };
        let time = {
            let mut keys = lock(&p.keys);
            let Some(i) = animation::key_index(&keys, t, 0) else { return kOfxStatErrBadIndex };
            let time = keys.remove(i);
            if keys.is_empty() {
                p.props.set_int("OfxParamPropIsAnimating", 0);
            }
            time
        };
        lock(&p.overrides).retain(|(o, _)| !animation::same_time(*o, time));
        record_key_op(KeyOp::Delete { param: p.name.clone(), time });
        kOfxStatOK
    })
}

/// Deletes every keyframe (reported to FilmCraft while keyframe operations count); the value
/// stays the one at the request's time.
unsafe extern "C" fn param_delete_all_keys(param: OfxParamHandle) -> OfxStatus {
    guard(|| {
        let Some(p) = Param::from_handle(param) else { return kOfxStatErrBadHandle };
        let had = {
            let mut keys = lock(&p.keys);
            let had = !keys.is_empty();
            keys.clear();
            had
        };
        p.props.set_int("OfxParamPropIsAnimating", 0);
        lock(&p.overrides).clear();
        if had {
            record_key_op(KeyOp::DeleteAll { param: p.name.clone() });
        }
        kOfxStatOK
    })
}
unsafe extern "C" fn param_copy(to: OfxParamHandle, from: OfxParamHandle, _offset: OfxTime, _range: *const OfxRangeD) -> OfxStatus {
    guard(|| {
        let (Some(to), Some(from)) = (Param::from_handle(to), Param::from_handle(from)) else { return kOfxStatErrBadHandle };
        if to.kind != from.kind {
            return kOfxStatErrValue;
        }
        let v = lock(&from.value).clone();
        *lock(&to.value) = v;
        kOfxStatOK
    })
}
unsafe extern "C" fn param_edit_begin(_set: OfxParamSetHandle, _name: *const c_char) -> OfxStatus {
    kOfxStatOK
}
unsafe extern "C" fn param_edit_end(_set: OfxParamSetHandle) -> OfxStatus {
    kOfxStatOK
}

// ------------------------------------------------------------------ parametric parameter suite

/// Runs `f` on curve `index` of a parametric parameter, growing the curve list as needed.
fn with_curve(param: OfxParamHandle, index: c_int, f: impl FnOnce(&mut Vec<(f64, f64)>) -> OfxStatus) -> OfxStatus {
    guard(|| {
        let Some(p) = Param::from_any_handle(param) else { return kOfxStatErrBadHandle };
        let Ok(i) = usize::try_from(index) else { return kOfxStatErrBadIndex };
        if i >= 64 {
            return kOfxStatErrBadIndex;
        }
        let mut curves = lock(&p.curves);
        if curves.len() <= i {
            curves.resize(i + 1, Vec::new());
        }
        let Some(c) = curves.get_mut(i) else { return kOfxStatErrBadIndex };
        f(c)
    })
}

/// The curve through the control points as FilmCraft's curve editor draws it (Lumetri's
/// `filmcraft_render::effects::curve_lut`): monotone cubic Hermite (Fritsch-Carlson), so two
/// points give a straight line and the curve never overshoots its points; flat beyond the ends,
/// one point is a constant, and no points is the identity.
#[cfg(test)]
fn curve_value(c: &[(f64, f64)], x: f64) -> f64 {
    Spline::new(c).eval(x)
}

/// A curve's points and tangents, ready to evaluate.
struct Spline {
    pts: Vec<(f64, f64)>,
    t: Vec<f64>,
}

impl Spline {
    fn new(c: &[(f64, f64)]) -> Spline {
        let mut pts: Vec<(f64, f64)> = c.iter().copied().filter(|p| p.0.is_finite() && p.1.is_finite()).collect();
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        pts.dedup_by(|a, b| (a.0 - b.0).abs() < 1e-12);
        let m = pts.len();
        // secant slopes, then tangents: the mean of the neighbouring secants, 0 at a peak
        let d: Vec<f64> = pts.windows(2).map(|w| (w[1].1 - w[0].1) / (w[1].0 - w[0].0).max(1e-12)).collect();
        let mut t: Vec<f64> = (0..m)
            .map(|i| match (i.checked_sub(1).and_then(|j| d.get(j)).copied(), d.get(i).copied()) {
                (Some(a), Some(b)) if a * b <= 0.0 => 0.0,
                (Some(a), Some(b)) => (a + b) / 2.0,
                (Some(a), None) | (None, Some(a)) => a,
                (None, None) => 0.0,
            })
            .collect();
        for (i, di) in d.iter().copied().enumerate() {
            let (Some(ti), Some(tn)) = (t.get(i).copied(), t.get(i + 1).copied()) else { break };
            let (ti, tn) = if di.abs() < 1e-12 {
                (0.0, 0.0)
            } else {
                let (a, b) = (ti / di, tn / di);
                let h = a * a + b * b;
                if h > 9.0 {
                    let k = 3.0 / h.sqrt();
                    (k * a * di, k * b * di)
                } else {
                    (ti, tn)
                }
            };
            t[i] = ti;
            t[i + 1] = tn;
        }
        Spline { pts, t }
    }

    fn eval(&self, x: f64) -> f64 {
        let (Some(&first), Some(&last)) = (self.pts.first(), self.pts.last()) else { return x };
        if self.pts.len() == 1 || x <= first.0 {
            return first.1;
        }
        if x >= last.0 {
            return last.1;
        }
        let i = self.pts.partition_point(|p| p.0 <= x).saturating_sub(1);
        let (Some(p0), Some(p1), Some(t0), Some(t1)) = (self.pts.get(i), self.pts.get(i + 1), self.t.get(i), self.t.get(i + 1)) else { return last.1 };
        let hh = p1.0 - p0.0;
        let u = (x - p0.0) / hh;
        let (h00, h10, h01, h11) = (2.0 * u * u * u - 3.0 * u * u + 1.0, u * u * u - 2.0 * u * u + u, -2.0 * u * u * u + 3.0 * u * u, u * u * u - u * u);
        h00 * p0.1 + h10 * hh * t0 + h01 * p1.1 + h11 * hh * t1
    }
}

thread_local! {
    /// Splines of the curves a render thread evaluated last (plug-ins ask per pixel, often
    /// alternating between a few curves), by their control points.
    static SPLINES: std::cell::RefCell<Vec<(Vec<(f64, f64)>, Spline)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// [`curve_value`] without building the spline again for every pixel.
fn cached_curve_value(c: &[(f64, f64)], x: f64) -> f64 {
    SPLINES.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((_, s)) = cache.iter().find(|(pts, _)| pts.as_slice() == c) {
            return s.eval(x);
        }
        let s = Spline::new(c);
        let v = s.eval(x);
        if cache.len() >= 8 {
            cache.remove(0);
        }
        cache.push((c.to_vec(), s));
        v
    })
}

fn sort_curve(c: &mut [(f64, f64)]) {
    c.sort_by(|a, b| a.0.total_cmp(&b.0));
}

/// The curves of an animated parametric parameter at OFX time `t` when that isn't the request's
/// own time: FilmCraft's (each keyframe holds one set of control points). `None`: the current
/// curves apply (they don't animate, `t` is now, or FilmCraft has no answer).
fn curves_at(p: &Param, t: f64) -> Option<Vec<Vec<(f64, f64)>>> {
    if !p.host_keys.load(Ordering::Relaxed) || !t.is_finite() {
        return None;
    }
    let now = animation::request_time()?;
    if animation::same_time(now, t) || (!ANY_TIME.load(Ordering::Relaxed) && lock(&p.keys).is_empty()) {
        return None;
    }
    // plug-ins ask per pixel: the last curves fetched on this thread are kept for the request
    let key = (p as *const Param as usize, t.to_bits(), animation::generation());
    if let Some(c) = CURVES_AT.with(|c| c.borrow().as_ref().filter(|(k, _)| *k == key).map(|(_, c)| c.clone())) {
        return c;
    }
    let fetched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| animation::values_at(&p.name, &[t], &mut crate::frontend::ask_params)))
        .ok()
        .and_then(|mut v| v.pop().flatten())
        .and_then(|v| match v {
            ParamValue::Curves { curves } => Some(sanitise_curves(&curves).into_iter().map(|c| c.into_iter().map(|q| (q[0], q[1])).collect()).collect()),
            _ => None,
        });
    CURVES_AT.with(|c| *c.borrow_mut() = Some((key, fetched.clone())));
    fetched
}

/// Curves at a time [`curves_at`] fetched last on this thread: (parameter, time, request), and
/// the curves (`None`: the current ones apply).
type CurvesAt = Option<((usize, u64, u64), Option<Vec<Vec<(f64, f64)>>>)>;

thread_local! {
    static CURVES_AT: std::cell::RefCell<CurvesAt> = const { std::cell::RefCell::new(None) };
}

/// Runs `f` on curve `index` at time `t`: FilmCraft's points at that time for animated curves
/// ([`curves_at`]), else the current ones ([`with_curve`]).
fn with_curve_at(param: OfxParamHandle, index: c_int, t: f64, f: impl FnOnce(&mut Vec<(f64, f64)>) -> OfxStatus) -> OfxStatus {
    let Some(mut curves) = guard_value(|| Param::from_any_handle(param).and_then(|p| curves_at(p, t))) else {
        return with_curve(param, index, f);
    };
    guard(|| {
        let Some(c) = usize::try_from(index).ok().and_then(|i| curves.get_mut(i)) else { return kOfxStatErrBadIndex };
        f(c)
    })
}

/// [`guard`] for a closure with a value: `None` when it panics.
fn guard_value<T>(f: impl FnOnce() -> Option<T>) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok().flatten()
}

unsafe extern "C" fn pp_get_value(param: OfxParamHandle, curve: c_int, t: OfxTime, x: f64, v: *mut f64) -> OfxStatus {
    with_curve_at(param, curve, t, |c| {
        out(v, cached_curve_value(c, x));
        kOfxStatOK
    })
}
unsafe extern "C" fn pp_get_n(param: OfxParamHandle, curve: c_int, t: f64, n: *mut c_int) -> OfxStatus {
    with_curve_at(param, curve, t, |c| {
        out(n, c_int::try_from(c.len()).unwrap_or(c_int::MAX));
        kOfxStatOK
    })
}
unsafe extern "C" fn pp_get_nth(param: OfxParamHandle, curve: c_int, t: f64, nth: c_int, key: *mut f64, value: *mut f64) -> OfxStatus {
    with_curve_at(param, curve, t, |c| {
        let Some(&(k, v)) = usize::try_from(nth).ok().and_then(|i| c.get(i)) else { return kOfxStatErrBadIndex };
        out(key, k);
        out(value, v);
        kOfxStatOK
    })
}
unsafe extern "C" fn pp_set_nth(param: OfxParamHandle, curve: c_int, _t: f64, nth: c_int, key: f64, value: f64, _add_key: bool) -> OfxStatus {
    with_curve(param, curve, |c| {
        let Some(slot) = usize::try_from(nth).ok().and_then(|i| c.get_mut(i)) else { return kOfxStatErrBadIndex };
        *slot = (key, value);
        sort_curve(c);
        kOfxStatOK
    })
}
unsafe extern "C" fn pp_add(param: OfxParamHandle, curve: c_int, _t: f64, key: f64, value: f64, _add_key: bool) -> OfxStatus {
    with_curve(param, curve, |c| {
        if !key.is_finite() || !value.is_finite() {
            return kOfxStatErrValue;
        }
        if let Some(p) = c.iter_mut().find(|p| (p.0 - key).abs() < 1e-9) {
            p.1 = value;
        } else if c.len() < 1024 {
            c.push((key, value));
            sort_curve(c);
        }
        kOfxStatOK
    })
}
unsafe extern "C" fn pp_delete(param: OfxParamHandle, curve: c_int, nth: c_int) -> OfxStatus {
    with_curve(param, curve, |c| match usize::try_from(nth).ok().filter(|i| *i < c.len()) {
        Some(i) => {
            c.remove(i);
            kOfxStatOK
        }
        None => kOfxStatErrBadIndex,
    })
}
unsafe extern "C" fn pp_delete_all(param: OfxParamHandle, curve: c_int) -> OfxStatus {
    with_curve(param, curve, |c| {
        c.clear();
        kOfxStatOK
    })
}

static PARAMETRIC_SUITE: OfxParametricParameterSuiteV1 = OfxParametricParameterSuiteV1 {
    parametricParamGetValue: pp_get_value,
    parametricParamGetNControlPoints: pp_get_n,
    parametricParamGetNthControlPoint: pp_get_nth,
    parametricParamSetNthControlPoint: pp_set_nth,
    parametricParamAddControlPoint: pp_add,
    parametricParamDeleteControlPoint: pp_delete,
    parametricParamDeleteAllControlPoints: pp_delete_all,
};

#[cfg(test)]
mod tests {
    use super::{cached_curve_value, curve_value};

    #[test]
    fn curves_interpolate_and_clamp() {
        // two points: a straight line; flat beyond the ends; no points: the identity
        let line = [(0.0, 0.2), (1.0, 0.6)];
        assert!((curve_value(&line, 0.25) - 0.3).abs() < 1e-12);
        assert_eq!(curve_value(&line, -1.0), 0.2);
        assert_eq!(curve_value(&line, 2.0), 0.6);
        assert_eq!(curve_value(&[], 0.3), 0.3);
        assert_eq!(curve_value(&[(0.4, 0.7)], 0.1), 0.7);
        assert_eq!(curve_value(&[(0.5, 0.5), (0.5, 0.7)], 0.5), 0.5);
        // a peak: smooth, through its points, never above them (monotone pieces)
        let c = [(0.0, 0.0), (0.5, 1.0), (1.0, 0.0)];
        assert_eq!(curve_value(&c, 0.5), 1.0);
        for i in 0..=100 {
            let v = curve_value(&c, f64::from(i) / 100.0);
            assert!((0.0..=1.0).contains(&v), "{v}");
            assert_eq!(cached_curve_value(&c, f64::from(i) / 100.0), v);
        }
        assert!(curve_value(&c, 0.25) > 0.5, "cubic, not linear");
        assert!(curve_value(&[(f64::NAN, 1.0), (0.0, 0.0), (1.0, 1.0)], 0.5).is_finite());
    }
}

#[cfg(test)]
mod message_tests {
    use std::ffi::{c_char, c_int, c_long};

    use super::format_message;

    /// Formats like the message suite does, for a test.
    unsafe extern "C" fn fmt(out: *mut String, format: *const c_char, mut args: ...) {
        // SAFETY: the tests pass arguments matching their formats, and a live `out`.
        unsafe { *out = format_message(format, &mut args) };
    }

    #[test]
    fn messages_format_the_common_conversions_and_keep_the_rest() {
        let mut s = String::new();
        // SAFETY: the arguments match the format's conversions.
        unsafe {
            fmt(
                &mut s,
                c"%s has %d of %.2f (%x, %c, %ld, %u)".as_ptr(),
                c"clip".as_ptr(),
                -3 as c_int,
                1.5f64,
                255 as c_int,
                'A' as c_int,
                7 as c_long,
                9 as c_int,
            )
        };
        assert_eq!(s, "clip has -3 of 1.50 (ff, A, 7, 9)");
        // SAFETY: no conversions, no arguments.
        unsafe { fmt(&mut s, c"100% done, 50%% left, %5d stays".as_ptr()) };
        assert_eq!(s, "100% done, 50% left, %5d stays", "flags and widths read no argument");
        // SAFETY: one string argument, NULL.
        unsafe { fmt(&mut s, c"name: %s".as_ptr(), std::ptr::null::<c_char>()) };
        assert_eq!(s, "name: (null)");
        // SAFETY: one double.
        unsafe { fmt(&mut s, c"%g and %.3s".as_ptr(), 0.25f64, c"abcdef".as_ptr()) };
        assert_eq!(s, "0.25 and abc");
        // SAFETY: a NULL format has no conversions.
        unsafe { fmt(&mut s, std::ptr::null()) };
        assert_eq!(s, "(null)");
        // a huge string argument is cut
        let huge = std::ffi::CString::new("x".repeat(1 << 20)).unwrap();
        // SAFETY: one string argument.
        unsafe { fmt(&mut s, c"%s".as_ptr(), huge.as_ptr()) };
        assert!(s.len() <= super::MAX_ARG_BYTES + 16);
        // a trailing percent, invalid UTF-8
        // SAFETY: no conversions.
        unsafe { fmt(&mut s, c"end %".as_ptr()) };
        assert_eq!(s, "end %");
        // SAFETY: no conversions.
        unsafe { fmt(&mut s, c"bad \xff byte".as_ptr()) };
        assert_eq!(s, "bad \u{fffd} byte");
    }
}

#[cfg(test)]
mod key_tests {
    use ofx_protocol::{KeyOp, MAX_KEY_OPS, ParamValue};

    use super::*;

    #[test]
    fn keyframes_a_plug_in_sets_count_only_while_recorded() {
        let _one = lock(&crate::animation::ONE_REQUEST);
        let e = Effect::descriptor("test");
        e.params.define("OfxParamTypeDouble", "gain").unwrap();
        e.params.define("OfxParamTypeDouble", "fixed").unwrap();
        let get = |name: &str| Param::from_handle(e.params.find(name).unwrap().0.cast()).unwrap();
        let (gain, fixed) = (get("gain"), get("fixed"));
        fixed.props.set_int("OfxParamPropAnimates", 0);
        let d = |v: f64| ParamData::Doubles(vec![v]);
        // outside a recorded window a keyframe only sets the value
        assert_eq!(set_value_at_time(gain, 5.0, d(2.0)), kOfxStatOK);
        assert!(lock(&gain.keys).is_empty() && *lock(&gain.value) == d(2.0));
        assert!(take_key_ops().is_empty());
        record_key_ops();
        // the first keyframe holds everywhere: the value now changes; a later one doesn't
        assert_eq!(set_value_at_time(gain, 5.0, d(3.0)), kOfxStatOK);
        assert_eq!(set_value_at_time(gain, 10.0, d(4.0)), kOfxStatOK);
        assert_eq!(*lock(&gain.keys), vec![5.0, 10.0]);
        assert_eq!(*lock(&gain.value), d(3.0));
        assert_eq!(gain.props.int("OfxParamPropIsAnimating"), Some(1));
        // reads at those times see them
        assert_eq!(values_at_times(gain, &[10.0, 7.0]), vec![Some(d(4.0)), None]);
        // a parameter that doesn't animate takes the value; hostile times too
        assert_eq!(set_value_at_time(fixed, 3.0, d(7.0)), kOfxStatOK);
        assert_eq!(set_value_at_time(gain, f64::NAN, d(9.0)), kOfxStatOK);
        assert!(lock(&fixed.keys).is_empty() && *lock(&fixed.value) == d(7.0));
        let h = gain.handle() as OfxParamHandle;
        // SAFETY: a live parameter handle; the suite checks it again.
        unsafe {
            assert_eq!(param_delete_key(h, 5.0), kOfxStatOK);
            assert_eq!(param_delete_key(h, 6.0), kOfxStatErrBadIndex, "no keyframe there");
            assert_eq!(param_delete_all_keys(h), kOfxStatOK);
            assert_eq!(param_delete_all_keys(h), kOfxStatOK, "nothing left: no operation");
            assert_eq!(param_delete_key(std::ptr::null_mut(), 1.0), kOfxStatErrBadHandle);
        }
        assert!(lock(&gain.keys).is_empty());
        let ops = take_key_ops();
        let set = |time: f64, v: f64| KeyOp::Set { param: "gain".into(), time, value: ParamValue::Double(vec![v]) };
        assert_eq!(ops, vec![set(5.0, 3.0), set(10.0, 4.0), KeyOp::Delete { param: "gain".into(), time: 5.0 }, KeyOp::DeleteAll { param: "gain".into() }]);
        assert!(!recording_key_ops(), "taking ends the window");
        // a flood is capped
        record_key_ops();
        for i in 0..(MAX_KEY_OPS + 500) {
            let _ = set_value_at_time(gain, (i % 2000) as f64, d(1.0));
        }
        assert!(take_key_ops().len() <= MAX_KEY_OPS);
        assert!(lock(&gain.keys).len() <= MAX_KEYS_PER_PARAM);
    }
}
