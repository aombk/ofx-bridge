//! The host objects behind OFX handles: image effects (descriptors and instances), their
//! parameter sets, parameters and clips. Each is boxed and registered in [`crate::handles`].

use std::ffi::{CString, c_void};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::depth::{Components, Depth};
use crate::ffi::*;
use crate::handles::{self, Kind};
use crate::props::{PropertySet, Value, cstring};

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Generates `handle()` / `from_handle()` and handle registration for a boxed host type.
macro_rules! handle_type {
    ($t:ty, $kind:expr) => {
        impl $t {
            #[allow(dead_code)]
            pub fn handle(&self) -> *mut c_void {
                self as *const $t as *mut c_void
            }
            pub fn from_handle<'a>(h: *const c_void) -> Option<&'a $t> {
                if !handles::is_live(h as usize, $kind) {
                    return None;
                }
                // SAFETY: registered addresses belong to live boxed objects of this type (see
                // `boxed` / `Drop`); the reference is used within one suite call.
                #[allow(unsafe_code)]
                Some(unsafe { &*(h as *const $t) })
            }
            fn boxed(self) -> Box<$t> {
                let b = Box::new(self);
                handles::register(b.as_ref() as *const $t as usize, $kind);
                b
            }
        }
        impl Drop for $t {
            fn drop(&mut self) {
                handles::unregister(self as *const $t as usize);
            }
        }
    };
}

// ------------------------------------------------------------------ effects

pub struct Effect {
    pub props: Box<PropertySet>,
    pub params: Box<ParamSet>,
    pub clips: Mutex<Vec<Box<Clip>>>,
}
handle_type!(Effect, Kind::Effect);

impl Effect {
    /// A fresh descriptor, before `kOfxActionDescribe`.
    pub fn descriptor(file_path: &str) -> Box<Effect> {
        let props = PropertySet::new();
        props.set_str("OfxPropType", "OfxTypeImageEffect");
        for (k, v) in [
            ("OfxPropLabel", ""),
            ("OfxPropShortLabel", ""),
            ("OfxPropLongLabel", ""),
            ("OfxImageEffectPluginPropGrouping", ""),
            ("OfxPropPluginDescription", ""),
        ] {
            props.set_str(k, v);
        }
        props.set_str("OfxPluginPropFilePath", file_path);
        props.set("OfxImageEffectPropSupportedContexts", Value::Str(Vec::new()));
        props.set("OfxImageEffectPropSupportedPixelDepths", Value::Str(Vec::new()));
        props.set_int("OfxImageEffectPluginPropSingleInstance", 0);
        props.set_str("OfxImageEffectPluginRenderThreadSafety", "OfxImageEffectRenderInstanceSafe");
        props.set_int("OfxImageEffectPluginPropHostFrameThreading", 0);
        props.set_ptr("OfxImageEffectPluginPropOverlayInteractV1", std::ptr::null());
        props.set_ptr("OfxImageEffectPluginPropOverlayInteractV2", std::ptr::null());
        props.set_int("OfxImageEffectPropSupportsMultiResolution", 1);
        props.set_int("OfxImageEffectPropSupportsTiles", 1);
        props.set_int("OfxImageEffectPropTemporalClipAccess", 0);
        props.set_int("OfxImageEffectPluginPropFieldRenderTwiceAlways", 1);
        props.set_int("OfxImageEffectPropMultipleClipDepths", 0);
        props.set_int("OfxImageEffectPropSupportsMultipleClipPARs", 0);
        props.set("OfxImageEffectPropClipPreferencesSlaveParam", Value::Str(Vec::new()));
        for k in [
            "OfxImageEffectPropOpenGLRenderSupported",
            "OfxImageEffectPropCudaRenderSupported",
            "OfxImageEffectPropCudaStreamSupported",
            "OfxImageEffectPropMetalRenderSupported",
            "OfxImageEffectPropOpenCLRenderSupported",
            "OfxImageEffectPropOpenCLSupported",
        ] {
            props.set_str(k, "false");
        }
        props.set_str("OfxImageEffectPropCPURenderSupported", "true");
        Effect { props, params: ParamSet::new(), clips: Mutex::new(Vec::new()) }.boxed()
    }

    /// A copy of a descriptor's properties, parameters and clips (the in-context descriptor
    /// starts from the plug-in descriptor; an instance starts from the in-context one).
    pub fn copy_of(desc: &Effect) -> Box<Effect> {
        let props = PropertySet::new();
        props.copy_from(&desc.props);
        let params = ParamSet::new();
        params.props.copy_from(&desc.params.props);
        for p in lock(&desc.params.params).iter() {
            lock(&params.params).push(Param::copy_of(p));
        }
        let clips = lock(&desc.clips).iter().map(|c| Clip::copy_of(c)).collect();
        Effect { props, params, clips: Mutex::new(clips) }.boxed()
    }

    pub fn clip(&self, name: &str) -> Option<*const Clip> {
        lock(&self.clips).iter().find(|c| c.name == name).map(|c| c.as_ref() as *const Clip)
    }

    pub fn define_clip(&self, name: &str) -> *const PropertySet {
        let mut clips = lock(&self.clips);
        if let Some(c) = clips.iter().find(|c| c.name == name) {
            return c.props.as_ref();
        }
        let clip = Clip::new(name);
        let props = clip.props.as_ref() as *const PropertySet;
        clips.push(clip);
        props
    }
}

// ------------------------------------------------------------------ parameters

pub struct ParamSet {
    pub props: Box<PropertySet>,
    pub params: Mutex<Vec<Box<Param>>>,
}
handle_type!(ParamSet, Kind::ParamSet);

impl ParamSet {
    fn new() -> Box<ParamSet> {
        ParamSet { props: PropertySet::new(), params: Mutex::new(Vec::new()) }.boxed()
    }
    pub fn find(&self, name: &str) -> Option<(*const Param, *const PropertySet)> {
        lock(&self.params).iter().find(|p| p.name == name).map(|p| (p.as_ref() as *const Param, p.props.as_ref() as *const PropertySet))
    }
    pub fn define(&self, kind: &str, name: &str) -> Result<*const PropertySet, OfxStatus> {
        let mut params = lock(&self.params);
        if params.iter().any(|p| p.name == name) {
            return Err(kOfxStatErrExists);
        }
        let p = Param::new(kind, name);
        let props = p.props.as_ref() as *const PropertySet;
        params.push(p);
        Ok(props)
    }
}

/// A parameter's current value (instances only; descriptors keep defaults in properties).
#[derive(Clone, Debug, PartialEq)]
pub enum ParamData {
    None,
    Ints(Vec<i32>),
    Doubles(Vec<f64>),
    Str(CString),
}

pub struct Param {
    pub name: String,
    pub kind: String,
    pub props: Box<PropertySet>,
    pub value: Mutex<ParamData>,
    /// Parametric parameters: control points `(key, value)` per curve, sorted by key.
    pub curves: Mutex<Vec<Vec<(f64, f64)>>>,
    /// Keyframe times (OFX time, ascending) FilmCraft sent with the last request; empty when
    /// the parameter doesn't animate.
    pub keys: Mutex<Vec<f64>>,
    /// Values the plug-in set at other times during this request (`paramSetValueAtTime`), which
    /// later reads at those times see; cleared with every request.
    pub overrides: Mutex<Vec<(f64, ParamData)>>,
    /// `keys` came from FilmCraft (it evaluates the parameter at other times), not from the
    /// plug-in's own keyframes of this request.
    pub host_keys: std::sync::atomic::AtomicBool,
}
handle_type!(Param, Kind::Param);

/// Parameter descriptors are addressed by their property set (OFX passes `paramDefine`'s
/// property handle where the parametric suite wants a parameter), so each parameter's property
/// set address maps back to it.
static PARAM_BY_PROPS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

impl Param {
    /// The parameter behind a parameter handle or a parameter's property-set handle.
    pub fn from_any_handle<'a>(h: *const c_void) -> Option<&'a Param> {
        Param::from_handle(h).or_else(|| {
            let addr = lock(&PARAM_BY_PROPS).iter().find(|(props, _)| *props == h as usize).map(|(_, p)| *p)?;
            Param::from_handle(addr as *const c_void)
        })
    }
}

/// How many values a parameter of `kind` holds, and whether they are doubles.
pub fn param_shape(kind: &str) -> Option<(usize, bool)> {
    Some(match kind {
        "OfxParamTypeInteger" | "OfxParamTypeBoolean" | "OfxParamTypeChoice" => (1, false),
        "OfxParamTypeInteger2D" => (2, false),
        "OfxParamTypeInteger3D" => (3, false),
        "OfxParamTypeDouble" => (1, true),
        "OfxParamTypeDouble2D" => (2, true),
        "OfxParamTypeDouble3D" | "OfxParamTypeRGB" => (3, true),
        "OfxParamTypeRGBA" => (4, true),
        _ => return None,
    })
}

/// A parameter's value as FilmCraft receives it (`None` for parametric parameters, whose curves
/// are kept apart, and parameters without a value).
pub fn value_of(kind: &str, data: &ParamData) -> Option<ofx_protocol::ParamValue> {
    use ofx_protocol::ParamValue;
    Some(match (data, kind) {
        (ParamData::Ints(v), "OfxParamTypeBoolean") => ParamValue::Bool(v.first().is_some_and(|x| *x != 0)),
        (ParamData::Ints(v), _) => ParamValue::Int(v.iter().map(|x| i64::from(*x)).collect()),
        (ParamData::Doubles(v), _) => ParamValue::Double(v.clone()),
        (ParamData::Str(s), _) => ParamValue::String(s.to_string_lossy().into_owned()),
        (ParamData::None, _) => return None,
    })
}

/// FilmCraft's value for a parameter of `kind`, or `None` when the shapes don't match.
pub fn data_from_value(kind: &str, v: &ofx_protocol::ParamValue) -> Option<ParamData> {
    use ofx_protocol::ParamValue;
    let int = |x: i64| x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    Some(match (v, param_shape(kind)) {
        (ParamValue::Bool(b), Some((1, false))) => ParamData::Ints(vec![i32::from(*b)]),
        (ParamValue::Int(v), Some((n, false))) => ParamData::Ints(v.iter().take(n).map(|x| int(*x)).collect()),
        (ParamValue::Double(v), Some((n, true))) => ParamData::Doubles(v.iter().take(n).copied().collect()),
        (ParamValue::Int(v), Some((n, true))) => ParamData::Doubles(v.iter().take(n).map(|x| *x as f64).collect()),
        // (`as` saturates, and NaN becomes 0)
        (ParamValue::Double(v), Some((n, false))) => ParamData::Ints(v.iter().take(n).map(|x| *x as i32).collect()),
        (ParamValue::String(s), None) if is_string_param(kind) => ParamData::Str(cstring(s)),
        _ => return None,
    })
}

pub fn is_string_param(kind: &str) -> bool {
    matches!(kind, "OfxParamTypeString" | "OfxParamTypeCustom" | "OfxParamTypeStrChoice")
}

impl Param {
    fn new(kind: &str, name: &str) -> Box<Param> {
        let props = PropertySet::new();
        props.set_str("OfxPropType", "OfxTypeParameter");
        props.set_str("OfxParamPropType", kind);
        props.set_str("OfxPropName", name);
        props.set_str("OfxPropLabel", name);
        props.set_str("OfxPropShortLabel", name);
        props.set_str("OfxPropLongLabel", name);
        props.set_str("OfxParamPropScriptName", name);
        props.set_str("OfxParamPropHint", "");
        props.set_str("OfxParamPropParent", "");
        props.set_int("OfxParamPropSecret", 0);
        props.set_int("OfxParamPropEnabled", 1);
        props.set_int("OfxParamPropCanUndo", 1);
        props.set_int("OfxParamPropEvaluateOnChange", 1);
        props.set_int("OfxParamPropPersistant", 1);
        props.set_str("OfxParamPropCacheInvalidation", "OfxParamInvalidateValueChange");
        props.set_ptr("OfxParamPropDataPtr", std::ptr::null());
        props.set_ptr("OfxParamPropInteractV1", std::ptr::null());
        // a parameter interact's size (the host sets `…InteractSize` to what it gives)
        props.set_doubles("OfxParamPropInteractSize", &[0.0, 0.0]);
        props.set_double("OfxParamPropInteractSizeAspect", 1.0);
        props.set_doubles("OfxParamPropInteractMinimumSize", &[10.0, 10.0]);
        props.set_ints("OfxParamPropInteractPreferedSize", &[10, 10]);
        let animates = matches!(
            kind,
            "OfxParamTypeInteger"
                | "OfxParamTypeInteger2D"
                | "OfxParamTypeInteger3D"
                | "OfxParamTypeDouble"
                | "OfxParamTypeDouble2D"
                | "OfxParamTypeDouble3D"
                | "OfxParamTypeRGB"
                | "OfxParamTypeRGBA"
                | "OfxParamTypeParametric"
        );
        props.set_int("OfxParamPropAnimates", i32::from(animates));
        props.set_int("OfxParamPropIsAnimating", 0);
        props.set_int("OfxParamPropIsAutoKeying", 0);
        if let Some((n, doubles)) = param_shape(kind) {
            if doubles {
                props.set_doubles("OfxParamPropDefault", &vec![0.0; n]);
                props.set_doubles("OfxParamPropMin", &vec![-f64::MAX; n]);
                props.set_doubles("OfxParamPropMax", &vec![f64::MAX; n]);
                props.set_doubles("OfxParamPropDisplayMin", &vec![-f64::MAX; n]);
                props.set_doubles("OfxParamPropDisplayMax", &vec![f64::MAX; n]);
                props.set_double("OfxParamPropIncrement", 1.0);
                props.set_int("OfxParamPropDigits", 2);
                props.set_str("OfxParamPropDoubleType", "OfxParamDoubleTypePlain");
                props.set_str("OfxParamPropDefaultCoordinateSystem", "OfxParamCoordinatesCanonical");
                if kind == "OfxParamTypeDouble" || kind == "OfxParamTypeDouble2D" || kind == "OfxParamTypeDouble3D" {
                    props.set_int("OfxParamPropShowTimeMarker", 0);
                }
            } else {
                props.set_ints("OfxParamPropDefault", &vec![0; n]);
                props.set_ints("OfxParamPropMin", &vec![i32::MIN; n]);
                props.set_ints("OfxParamPropMax", &vec![i32::MAX; n]);
                props.set_ints("OfxParamPropDisplayMin", &vec![i32::MIN; n]);
                props.set_ints("OfxParamPropDisplayMax", &vec![i32::MAX; n]);
            }
            if n > 1 {
                let labels: Vec<&str> = ["X", "Y", "Z", "W"].into_iter().take(n).collect();
                props.set_strs("OfxParamPropDimensionLabel", &labels);
            }
        }
        if kind == "OfxParamTypeChoice" || kind == "OfxParamTypeStrChoice" {
            props.set("OfxParamPropChoiceOption", Value::Str(Vec::new()));
            props.set("OfxParamPropChoiceOrder", Value::Int(Vec::new()));
        }
        if kind == "OfxParamTypeCustom" {
            props.set_ptr("OfxParamPropCustomCallbackV1", std::ptr::null());
        }
        if is_string_param(kind) {
            props.set_str("OfxParamPropDefault", "");
            props.set_str("OfxParamPropStringMode", "OfxParamStringIsSingleLine");
            props.set_int("OfxParamPropStringFilePathExists", 1);
        }
        if kind == "OfxParamTypeGroup" {
            props.set_int("OfxParamPropGroupOpen", 1);
        }
        if kind == "OfxParamTypePage" {
            props.set("OfxParamPropPageChild", Value::Str(Vec::new()));
        }
        if kind == "OfxParamTypeParametric" {
            props.set_int("OfxParamPropParametricDimension", 1);
            props.set_doubles("OfxParamPropParametricRange", &[0.0, 1.0]);
        }
        let props_addr = props.as_ref() as *const PropertySet as usize;
        let p = Param {
            name: name.to_string(),
            kind: kind.to_string(),
            props,
            value: Mutex::new(ParamData::None),
            curves: Mutex::new(Vec::new()),
            keys: Mutex::new(Vec::new()),
            overrides: Mutex::new(Vec::new()),
            host_keys: std::sync::atomic::AtomicBool::new(false),
        }
        .boxed();
        let mut map = lock(&PARAM_BY_PROPS);
        map.retain(|(_, param)| handles::is_live(*param, Kind::Param));
        map.push((props_addr, p.as_ref() as *const Param as usize));
        drop(map);
        p
    }

    fn copy_of(desc: &Param) -> Box<Param> {
        let p = Param::new(&desc.kind, &desc.name);
        p.props.copy_from(&desc.props);
        *lock(&p.value) = p.default_value();
        *lock(&p.curves) = lock(&desc.curves).clone();
        p
    }

    /// Whether the plug-in lets this parameter animate (`kOfxParamPropAnimates`).
    pub fn animates(&self) -> bool {
        self.props.int("OfxParamPropAnimates") == Some(1)
    }

    pub fn default_value(&self) -> ParamData {
        if let Some((n, doubles)) = param_shape(&self.kind) {
            if doubles {
                let mut v = self.props.doubles("OfxParamPropDefault");
                v.resize(n, 0.0);
                return ParamData::Doubles(v);
            }
            let mut v = self.props.ints("OfxParamPropDefault");
            v.resize(n, 0);
            return ParamData::Ints(v);
        }
        if is_string_param(&self.kind) {
            return ParamData::Str(cstring(&self.props.string("OfxParamPropDefault").unwrap_or_default()));
        }
        ParamData::None
    }
}

// ------------------------------------------------------------------ interacts

/// An overlay interact: the descriptor a plug-in's overlay is described with, or the instance
/// attached to one effect instance. Its address is the `OfxInteractHandle`.
pub struct Interact {
    pub props: Box<PropertySet>,
    /// The plug-in called `interactRedraw` since the last draw.
    pub redraw: std::sync::atomic::AtomicBool,
}
handle_type!(Interact, Kind::Interact);

impl Interact {
    /// A new interact; an instance knows its `effect` (`kOfxPropEffectInstance`).
    pub fn new(effect: Option<&Effect>) -> Box<Interact> {
        let props = PropertySet::new();
        props.set_str("OfxPropType", "OfxTypeInteract");
        props.set_ptr("OfxPropEffectInstance", effect.map_or(std::ptr::null(), |e| e.handle()));
        props.set_ptr("OfxPropInstanceData", std::ptr::null());
        props.set_doubles("OfxInteractPropPixelScale", &[1.0, 1.0]);
        props.set_doubles("OfxInteractPropBackgroundColour", &[0.0, 0.0, 0.0]);
        props.set_doubles("OfxInteractPropSuggestedColour", &[1.0, 1.0, 1.0]);
        props.set_int("OfxInteractPropBitDepth", 8);
        props.set_int("OfxInteractPropHasAlpha", 1);
        props.set("OfxInteractPropSlaveToParam", Value::Str(Vec::new()));
        props.set_ints("OfxInteractPropViewportSize", &[1920, 1080]);
        Interact { props, redraw: std::sync::atomic::AtomicBool::new(false) }.boxed()
    }
}

// ------------------------------------------------------------------ clips and images

/// The image a clip shows during one render: memory owned by the render in progress.
#[derive(Clone, Copy, Debug)]
pub struct ClipImage {
    /// CPU address or CUDA device pointer of the bottom-left pixel, or the OpenCL buffer.
    pub data: usize,
    /// The pixels the image holds; beyond the clip's frame when the plug-in asked for more (the
    /// helper pads with transparent pixels).
    pub bounds: [i32; 4],
    /// The clip's frame, in pixels (`kOfxImagePropRegionOfDefinition`).
    pub rod: [i32; 4],
    pub row_bytes: i32,
    pub render_scale: [f64; 2],
    /// The plug-in's depth (the helper converts FilmCraft's float pictures to it).
    pub depth: Depth,
    pub comps: Components,
    /// Width over height of its pixels (`kOfxImagePropPixelAspectRatio`).
    pub pixel_aspect: f64,
}

pub struct Clip {
    pub name: String,
    pub props: Box<PropertySet>,
    pub image: Mutex<Option<ClipImage>>,
    /// Images at other times (temporal clip access), with their OFX times.
    pub others: Mutex<Vec<(f64, ClipImage)>>,
    /// The render time `image` belongs to.
    pub time: Mutex<f64>,
    /// The clip's region of definition during a render, in canonical coordinates (`None`
    /// outside renders and for an unconnected clip).
    pub rod: Mutex<Option<[f64; 4]>>,
    /// The channels of this clip's images: what it takes, or what the plug-in prefers
    /// (`kOfxImageEffectActionGetClipPreferences`).
    pub comps: Mutex<Components>,
    /// The colourspaces the plug-in prefers on it, most preferred first, as of its last clip
    /// preferences (`OfxImageClipPropPreferredColourspaces_<clip>`, sanitised).
    pub preferred: Mutex<Vec<String>>,
}
handle_type!(Clip, Kind::Clip);

impl Clip {
    fn new(name: &str) -> Box<Clip> {
        let props = PropertySet::new();
        props.set_str("OfxPropType", "OfxTypeClip");
        props.set_str("OfxPropName", name);
        props.set_str("OfxPropLabel", name);
        props.set_str("OfxPropShortLabel", name);
        props.set_str("OfxPropLongLabel", name);
        props.set("OfxImageEffectPropSupportedComponents", Value::Str(Vec::new()));
        props.set_int("OfxImageEffectPropTemporalClipAccess", 0);
        props.set_int("OfxImageClipPropOptional", 0);
        props.set_int("OfxImageClipPropIsMask", 0);
        props.set_str("OfxImageClipPropFieldExtraction", "OfxFieldDoubled");
        props.set_int("OfxImageEffectPropSupportsTiles", 1);
        Clip {
            name: name.to_string(),
            props,
            image: Mutex::new(None),
            others: Mutex::new(Vec::new()),
            time: Mutex::new(0.0),
            rod: Mutex::new(None),
            comps: Mutex::new(Components::Rgba),
            preferred: Mutex::new(Vec::new()),
        }
        .boxed()
    }

    fn copy_of(desc: &Clip) -> Box<Clip> {
        let c = Clip::new(&desc.name);
        c.props.copy_from(&desc.props);
        c
    }

    /// Instance-side clip properties, once the clip is part of an instance.
    pub fn set_instance_props(&self, connected: bool, frame_rate: f64, duration: f64, depth: Depth) {
        let p = &self.props;
        p.set_int("OfxImageClipPropConnected", i32::from(connected));
        for k in ["OfxImageEffectPropPixelDepth", "OfxImageClipPropUnmappedPixelDepth"] {
            p.set_str(k, depth.ofx_name());
        }
        self.set_components(default_components(self.name == "Output", &p.strings("OfxImageEffectPropSupportedComponents")));
        p.set_str("OfxImageClipPropUnmappedComponents", "OfxImageComponentRGBA");
        p.set_str("OfxImageEffectPropPreMultiplication", "OfxImageAlphaPremultiplied");
        p.set_double("OfxImagePropPixelAspectRatio", 1.0);
        for k in ["OfxImageEffectPropFrameRate", "OfxImageEffectPropUnmappedFrameRate"] {
            p.set_double(k, frame_rate);
        }
        for k in ["OfxImageEffectPropFrameRange", "OfxImageEffectPropUnmappedFrameRange"] {
            p.set_doubles(k, &[0.0, duration.max(0.0)]);
        }
        p.set_str("OfxImageClipPropFieldOrder", "OfxFieldNone");
        p.set_int("OfxImageClipPropContinuousSamples", 0);
        p.set_str("OfxImageClipPropColourspace", "");
        // DaVinci Resolve's extension (its name is the macro's own): the image is a thumbnail.
        // Dehancer reads it, and without it posts an error and leaves the picture alone.
        p.set_int(RESOLVE_THUMBNAIL, 0);
    }

    /// The channels images go to the plug-in with (`kOfxImageEffectPropComponents`).
    pub fn set_components(&self, comps: Components) {
        *lock(&self.comps) = comps;
        self.props.set_str("OfxImageEffectPropComponents", comps.ofx_name());
    }

    pub fn components(&self) -> Components {
        *lock(&self.comps)
    }

    pub fn connected(&self) -> bool {
        self.props.int("OfxImageClipPropConnected") == Some(1)
    }

    /// Whether the render has an image of exactly `time`.
    pub fn has_time(&self, time: f64) -> bool {
        lock(&self.image).is_some() && ((*lock(&self.time) - time).abs() < 1e-3 || lock(&self.others).iter().any(|(t, _)| (t - time).abs() < 1e-3))
    }

    /// The image nearest `time`: the render time's, or one of the other frames sent.
    pub fn image_at(&self, time: f64) -> Option<ClipImage> {
        let others = lock(&self.others);
        let best = others.iter().min_by(|a, b| (a.0 - time).abs().total_cmp(&(b.0 - time).abs()));
        // outside a render (a button pressed) only the frames fetched on demand
        let Some(current) = *lock(&self.image) else { return best.map(|(_, img)| *img) };
        let now = *lock(&self.time);
        Some(match best {
            Some((t, img)) if (t - time).abs() < (now - time).abs() => *img,
            _ => current,
        })
    }

    /// A new image property set for the current frame, or `None` when the clip has none.
    pub fn take_image(&self, time: f64) -> Option<Box<PropertySet>> {
        let img = self.image_at(time)?;
        let p = PropertySet::new();
        p.set_str("OfxPropType", "OfxTypeImage");
        p.set_str("OfxImageEffectPropPixelDepth", img.depth.ofx_name());
        p.set_str("OfxImageEffectPropComponents", img.comps.ofx_name());
        p.set_str("OfxImageEffectPropPreMultiplication", "OfxImageAlphaPremultiplied");
        p.set_doubles("OfxImageEffectPropRenderScale", &img.render_scale);
        p.set_double("OfxImagePropPixelAspectRatio", img.pixel_aspect);
        // CPU address, CUDA device pointer or OpenCL buffer (`cl_mem`); never an OpenCL image, so
        // `OfxImageEffectPropOpenCLImage` isn't defined: plug-ins that find it (even NULL) take
        // the image for an OpenCL image (greyscalelabs Nano crashed on it).
        p.set_ptr("OfxImagePropData", img.data as *const c_void);
        p.set_ints("OfxImagePropBounds", &img.bounds);
        p.set_ints("OfxImagePropRegionOfDefinition", &img.rod);
        p.set_int("OfxImagePropRowBytes", img.row_bytes);
        // FilmCraft renders whole progressive frames (`kOfxImageClipPropFieldOrder` is none)
        p.set_str("OfxImagePropField", "OfxFieldNone");
        p.set_str("OfxImagePropUniqueIdentifier", &format!("{}@{time}", self.name));
        p.set_int(RESOLVE_THUMBNAIL, 0);
        // colour management: the image is in its clip's colourspace (none on masks)
        if let Some(cs) = self.props.string("OfxImageClipPropColourspace").filter(|s| !s.is_empty()) {
            p.set_str("OfxImageClipPropColourspace", &cs);
        }
        Some(p)
    }
}

/// DaVinci Resolve's `kOfxImageClipPropThumbnail` (on clips and images): never a thumbnail here.
const RESOLVE_THUMBNAIL: &str = "kOfxImageClipPropThumbnail";

/// What a clip that lists `supported` components gets unless the plug-in prefers otherwise:
/// RGBA if it takes it (a clip that lists nothing does), else RGB, else alpha alone (inputs
/// only).
pub fn default_components(output: bool, supported: &[String]) -> Components {
    let has = |c: Components| supported.iter().any(|s| s == c.ofx_name());
    if has(Components::Rgba) {
        Components::Rgba
    } else if has(Components::Rgb) {
        Components::Rgb
    } else if has(Components::Alpha) && !output {
        Components::Alpha
    } else {
        Components::Rgba
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clip_gets_the_fullest_components_it_takes() {
        let s = |v: &[&str]| v.iter().map(|x| format!("OfxImageComponent{x}")).collect::<Vec<_>>();
        for output in [false, true] {
            assert_eq!(default_components(output, &s(&[])), Components::Rgba);
            assert_eq!(default_components(output, &s(&["RGB", "RGBA", "Alpha"])), Components::Rgba);
            assert_eq!(default_components(output, &s(&["Alpha", "RGB"])), Components::Rgb);
        }
        assert_eq!(default_components(false, &s(&["Alpha"])), Components::Alpha);
        assert_eq!(default_components(true, &s(&["Alpha"])), Components::Rgba, "an output is never alpha alone");
    }
}
