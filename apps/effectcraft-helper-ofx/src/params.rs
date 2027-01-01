//! OFX parameters as plug-in API 2 parameters, and back.
//!
//! [`manifest`] describes an OFX plug-in to EffectCraft: one API 2 parameter per OFX parameter
//! it can show ([`Slot`] says how each maps back), a `layer` parameter per extra input clip, and
//! the controls a context needs (a transition's target layer, a retimer's speed). [`values`]
//! turns EffectCraft's flattened values back into OFX values by OFX name.

use std::collections::{BTreeMap, HashMap, HashSet};

use effectcraft_effects::plugin::{PluginManifest, PluginParam, PluginParamKind};
use ofx_protocol::{ParamInfo, ParamKind, ParamValue, PluginInfo};

use crate::pixels::Geometry;

/// The project size assumed for defaults given in canonical coordinates (EffectCraft's point
/// defaults are fractions of the layer, and a layer's size is known only when it renders).
const ASSUMED_SIZE: [f64; 2] = [1920.0, 1080.0];
/// Bounds of sliders whose OFX range is unbounded (EffectCraft needs finite ones).
const UNBOUNDED: f64 = 1e9;
/// Most parameters an API 2 manifest may have.
pub const MAX_PARAMS: usize = 1024;

/// How EffectCraft hosts an OFX plug-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Context {
    /// Filter or General: processes the layer (`Source`), extra inputs are layer parameters.
    Effect,
    /// Generator: replaces the layer's pixels.
    Generator,
    /// Transition: from the layer (`SourceFrom`) to the layer chosen in [`TRANSITION_TO`]
    /// (`SourceTo`), as far as the plug-in's `Transition` parameter (0 → 1) says.
    Transition,
    /// Retimer: shows the layer's frame at `time × speed + offset` (the plug-in's `SourceTime`),
    /// which the plug-in makes from the frames around it.
    Retimer,
}

impl Context {
    /// From the context FilmCraft's host described the plug-in in.
    pub fn of(info: &PluginInfo) -> Option<Context> {
        match info.context.as_str() {
            "Filter" | "General" => Some(Context::Effect),
            "Generator" => Some(Context::Generator),
            "Transition" => Some(Context::Transition),
            "Retimer" => Some(Context::Retimer),
            _ => None,
        }
    }
    /// The input clip of `info` that is the layer itself: `Source` (`SourceFrom` in a
    /// transition), or the plug-in's first input when it names none so ([`ofx_core::host::main_input`]).
    pub fn main_clip(self, info: &PluginInfo) -> Option<String> {
        if self == Context::Generator {
            return None;
        }
        ofx_core::host::main_input(&info.context, info.clips.iter().map(|c| (c.name.as_str(), c.is_mask)))
    }
}

/// The layer parameter of a transition: the layer it goes to.
pub const TRANSITION_TO: &str = "transition_to";
/// A retimer's speed (percent) and offset (frames).
pub const RETIME_SPEED: &str = "retime_speed";
pub const RETIME_OFFSET: &str = "retime_offset";
/// A retimer's host-set parameter (`kOfxImageEffectRetimerParamName`).
pub const RETIMER_PARAM: &str = "SourceTime";
/// The one hidden parameter that keeps all of a plug-in's secret parameters (its own state), as
/// a JSON object `{"<OFX name>": <value>, …}`.
pub const SECRET_STATE: &str = "ofx_secret_state";
/// The text parameter that says which parameters EffectCraft's limit left out.
pub const NOT_SHOWN: &str = "ofx_not_shown";

/// What one API 2 parameter stands for.
#[derive(Clone, Debug, PartialEq)]
pub enum Slot {
    /// Component `comp` of a double parameter of `dim` components (each its own slider).
    Double {
        ofx: String,
        comp: usize,
        dim: usize,
    },
    /// Component `comp` of an integer parameter of `dim` components.
    Int {
        ofx: String,
        comp: usize,
        dim: usize,
    },
    Bool {
        ofx: String,
    },
    Choice {
        ofx: String,
    },
    /// A 2D position (`OfxParamDoubleTypeXY…`): EffectCraft's point, in buffer pixels, becomes
    /// canonical coordinates (or fractions of the project when `normalised`).
    Xy {
        ofx: String,
        normalised: bool,
        /// A position (`…Absolute`), measured from the bottom in OFX and from the top in
        /// EffectCraft. A size or an offset (`OfxParamDoubleTypeXY`) isn't turned.
        absolute: bool,
    },
    /// A 3D position (`OfxParamDoubleTypeXYZ…`): x, y as [`Slot::Xy`], z as is.
    Xyz {
        ofx: String,
    },
    /// RGB (`dim` 3) or RGBA.
    Colour {
        ofx: String,
        dim: usize,
    },
    /// A string, custom or secret parameter, as EffectCraft text: strings as they are, other
    /// kinds as JSON (`[1.5]`, `true`…) in a hidden string.
    Text {
        ofx: String,
        json: bool,
    },
    /// A push button as a checkbox: each change of its value presses the button once.
    Button {
        ofx: String,
    },
    /// All secret parameters, as one JSON object by OFX name ([`SECRET_STATE`]).
    Secrets {
        names: Vec<String>,
    },
    /// The note on parameters left out ([`NOT_SHOWN`]): no OFX value.
    Note,
    /// An input clip, fed from the layer chosen.
    Layer {
        clip: String,
    },
    RetimeSpeed,
    RetimeOffset,
}

/// A plug-in as an EffectCraft effect: its manifest, and what each parameter stands for.
#[derive(Clone, Debug)]
pub struct Described {
    pub manifest: PluginManifest,
    /// One per manifest parameter, in order.
    pub slots: Vec<Slot>,
    /// OFX parameters and clips that EffectCraft can't show, for the logs and the README's table.
    pub hidden: Vec<String>,
    /// Parameters left out because EffectCraft takes at most [`MAX_PARAMS`] (labels): the
    /// plug-in keeps its own values for them.
    pub dropped: Vec<String>,
}

/// An EffectCraft effect id for an OFX plug-in (`ofx.` + the identifier; another context than
/// the plug-in's effect one gets a suffix).
pub fn effect_id(info: &PluginInfo, context: Context, effect_context_too: bool) -> String {
    let id: String = info.identifier.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect();
    let suffix = match context {
        Context::Transition if effect_context_too => ".transition",
        Context::Retimer if effect_context_too => ".retimer",
        _ => "",
    };
    format!("ofx.{id}{suffix}")
}

/// A parameter id EffectCraft accepts (letters, digits, `_`), unique among `taken`.
fn param_id(name: &str, taken: &mut HashSet<String>) -> String {
    let mut id: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    if id.is_empty() {
        id.push('p');
    }
    let mut unique = id.clone();
    let mut n = 2;
    while !taken.insert(unique.clone()) {
        unique = format!("{id}_{n}");
        n += 1;
    }
    unique
}

/// The group path of a parameter (`Advanced/Edges`), from the labels of its enclosing groups.
fn group_path(p: &ParamInfo, groups: &HashMap<&str, (&str, Option<&str>)>) -> String {
    let mut path = Vec::new();
    let mut at = p.parent.as_deref();
    while let Some(name) = at {
        let Some((label, parent)) = groups.get(name) else {
            break;
        };
        if path.len() >= 16 {
            break;
        }
        path.push(*label);
        at = *parent;
    }
    path.reverse();
    path.join("/")
}

fn finite_or(v: Option<&f64>, d: f64) -> f64 {
    v.copied().filter(|x| x.is_finite()).unwrap_or(d)
}

/// A slider for one component: hard limits from OFX's range (bounded), the slider from its
/// display range, the default inside both.
fn slider(default: f64, min: Option<f64>, max: Option<f64>, dmin: Option<f64>, dmax: Option<f64>, decimals: u8, integer: bool) -> PluginParamKind {
    let bound = |v: Option<f64>, d: f64| v.filter(|x| x.is_finite() && x.abs() < UNBOUNDED).unwrap_or(d);
    let (mut lo, mut hi) = (bound(min, -UNBOUNDED), bound(max, UNBOUNDED));
    if lo > hi {
        std::mem::swap(&mut lo, &mut hi);
    }
    let default = if default.is_finite() { default.clamp(lo, hi) } else { lo.max(0.0).min(hi) };
    let (mut slo, mut shi) = (bound(dmin, lo).clamp(lo, hi), bound(dmax, hi).clamp(lo, hi));
    if slo > shi {
        std::mem::swap(&mut slo, &mut shi);
    }
    // an unbounded slider with no display range: something around the default
    if slo <= -UNBOUNDED && shi >= UNBOUNDED {
        let span = default.abs().max(1.0) * 10.0;
        (slo, shi) = (default - span, default + span);
    }
    PluginParamKind::Slider {
        default,
        min: lo,
        max: hi,
        slider_min: Some(slo.min(default)),
        slider_max: Some(shi.max(default)),
        decimals: decimals.min(6),
        integer,
    }
}

fn is_xy(double_type: &str) -> bool {
    matches!(double_type, "OfxParamDoubleTypeXY" | "OfxParamDoubleTypeXYAbsolute" | "OfxParamDoubleTypeNormalisedXY" | "OfxParamDoubleTypeNormalisedXYAbsolute")
}

fn is_xyz(double_type: &str) -> bool {
    matches!(double_type, "OfxParamDoubleTypeXYZ" | "OfxParamDoubleTypeXYZAbsolute")
}

const AXES: [&str; 4] = ["X", "Y", "Z", "W"];

/// Describes `info` (hosted in `context`) as an API 2 manifest with effect id `id`.
pub fn manifest(info: &PluginInfo, context: Context, id: String) -> Described {
    let mut params = Vec::new();
    let mut slots = Vec::new();
    let mut hidden = Vec::new();
    let mut taken = HashSet::new();
    let groups: HashMap<&str, (&str, Option<&str>)> =
        info.params.iter().filter(|p| matches!(p.kind, ParamKind::Group { .. })).map(|p| (p.name.as_str(), (p.label.as_str(), p.parent.as_deref()))).collect();
    let push = |params: &mut Vec<PluginParam>, slots: &mut Vec<Slot>, id: String, name: String, group: String, kind: PluginParamKind, slot: Slot| {
        params.push(PluginParam { id, name, group, kind });
        slots.push(slot);
    };
    let mut secrets = serde_json::Map::new();
    let mut secret_names = Vec::new();

    // Inputs first, as hosts show them: the transition's target, then extra clips.
    if context == Context::Transition {
        let id = param_id(TRANSITION_TO, &mut taken);
        push(&mut params, &mut slots, id, "Transition To".into(), String::new(), PluginParamKind::Layer, Slot::Layer { clip: "SourceTo".into() });
    }
    if context == Context::Retimer {
        let id = param_id(RETIME_SPEED, &mut taken);
        let speed = slider(100.0, Some(-10_000.0), Some(10_000.0), Some(-200.0), Some(400.0), 1, false);
        push(&mut params, &mut slots, id, "Speed (%)".into(), String::new(), speed, Slot::RetimeSpeed);
        let id = param_id(RETIME_OFFSET, &mut taken);
        let offset = slider(0.0, None, None, Some(-100.0), Some(100.0), 2, false);
        push(&mut params, &mut slots, id, "Offset (frames)".into(), String::new(), offset, Slot::RetimeOffset);
    }
    let main = context.main_clip(info);
    for c in &info.clips {
        if c.name == "Output" || Some(&c.name) == main.as_ref() || (context == Context::Transition && c.name == "SourceTo") {
            continue;
        }
        let id = param_id(&format!("clip_{}", c.name), &mut taken);
        let label = if c.label.is_empty() { c.name.clone() } else { c.label.clone() };
        push(&mut params, &mut slots, id, label, String::new(), PluginParamKind::Layer, Slot::Layer { clip: c.name.clone() });
    }

    for p in &info.params {
        let group = group_path(p, &groups);
        let ofx = p.name.clone();
        // the host sets a retimer's source time as time passes
        if context == Context::Retimer && ofx == RETIMER_PARAM {
            continue;
        }
        if p.interact.is_some() {
            hidden.push(format!("{} (the control the plug-in draws for it; its value is shown)", p.label));
        }
        // Secret parameters are the plug-in's own state: kept, all of them in one hidden
        // parameter (a plug-in may have hundreds; EffectCraft takes at most MAX_PARAMS).
        if p.secret && !matches!(p.kind, ParamKind::Group { .. } | ParamKind::Page { .. } | ParamKind::PushButton | ParamKind::Parametric { .. }) {
            if let Some(v) = default_value(&p.kind).and_then(|v| serde_json::to_value(v).ok()) {
                // Its id stays taken, so the ids after it are the ones earlier versions of the
                // helper gave (projects keep values by id).
                let _ = param_id(&ofx, &mut taken);
                secrets.insert(ofx.clone(), v);
                secret_names.push(ofx);
            }
            continue;
        }
        match &p.kind {
            ParamKind::Double { dim, default, min, max, display_min, display_max, digits, double_type, normalised_default } => {
                let dim = usize::from(*dim).clamp(1, 3);
                if dim == 2 && is_xy(double_type) {
                    let d = [finite_or(default.first(), 0.5), finite_or(default.get(1), 0.5)];
                    let normalised = double_type.contains("Normalised");
                    let f = if normalised || *normalised_default { d } else { [d[0] / ASSUMED_SIZE[0], d[1] / ASSUMED_SIZE[1]] };
                    // OFX y goes up, EffectCraft's down: that turns positions, not sizes
                    let absolute = double_type.ends_with("Absolute");
                    let kind = PluginParamKind::Point { default: [f[0], if absolute { 1.0 - f[1] } else { f[1] }] };
                    let id = param_id(&ofx, &mut taken);
                    push(&mut params, &mut slots, id, p.label.clone(), group, kind, Slot::Xy { ofx, normalised, absolute });
                } else if dim == 3 && is_xyz(double_type) {
                    let d = [finite_or(default.first(), 0.0), finite_or(default.get(1), 0.0), finite_or(default.get(2), 0.0)];
                    let kind = PluginParamKind::Point3 { default: [d[0], ASSUMED_SIZE[1] - d[1], d[2]] };
                    let id = param_id(&ofx, &mut taken);
                    push(&mut params, &mut slots, id, p.label.clone(), group, kind, Slot::Xyz { ofx });
                } else if dim == 1 && double_type == "OfxParamDoubleTypeAngle" {
                    let id = param_id(&ofx, &mut taken);
                    let kind = PluginParamKind::Angle { default: finite_or(default.first(), 0.0) };
                    push(&mut params, &mut slots, id, p.label.clone(), group, kind, Slot::Double { ofx, comp: 0, dim: 1 });
                } else {
                    // a normalised default of a width or a height is a fraction of the project's
                    let unit = match double_type.as_str() {
                        "OfxParamDoubleTypeX" | "OfxParamDoubleTypeXAbsolute" if *normalised_default => ASSUMED_SIZE[0],
                        "OfxParamDoubleTypeY" | "OfxParamDoubleTypeYAbsolute" if *normalised_default => ASSUMED_SIZE[1],
                        _ => 1.0,
                    };
                    for comp in 0..dim {
                        let kind = slider(
                            finite_or(default.get(comp), 0.0) * unit,
                            min.get(comp).copied(),
                            max.get(comp).copied(),
                            display_min.get(comp).copied(),
                            display_max.get(comp).copied(),
                            *digits,
                            false,
                        );
                        let (name, idn) =
                            if dim == 1 { (p.label.clone(), ofx.clone()) } else { (format!("{} {}", p.label, AXES[comp]), format!("{ofx}_{}", AXES[comp])) };
                        let id = param_id(&idn, &mut taken);
                        push(&mut params, &mut slots, id, name, group.clone(), kind, Slot::Double { ofx: ofx.clone(), comp, dim });
                    }
                }
            }
            ParamKind::Integer { dim, default, min, max, display_min, display_max } => {
                let dim = usize::from(*dim).clamp(1, 3);
                let f = |v: &Vec<i64>, i: usize| v.get(i).map(|x| *x as f64);
                for comp in 0..dim {
                    let kind = slider(f(default, comp).unwrap_or(0.0), f(min, comp), f(max, comp), f(display_min, comp), f(display_max, comp), 0, true);
                    let (name, idn) =
                        if dim == 1 { (p.label.clone(), ofx.clone()) } else { (format!("{} {}", p.label, AXES[comp]), format!("{ofx}_{}", AXES[comp])) };
                    let id = param_id(&idn, &mut taken);
                    push(&mut params, &mut slots, id, name, group.clone(), kind, Slot::Int { ofx: ofx.clone(), comp, dim });
                }
            }
            ParamKind::Boolean { default } => {
                let id = param_id(&ofx, &mut taken);
                push(&mut params, &mut slots, id, p.label.clone(), group, PluginParamKind::Checkbox { default: *default }, Slot::Bool { ofx });
            }
            ParamKind::Choice { options, default } => {
                if options.is_empty() {
                    hidden.push(format!("{} (a choice without options)", p.label));
                    continue;
                }
                let default = u32::try_from((*default).clamp(0, options.len() as i64 - 1)).unwrap_or(0);
                let id = param_id(&ofx, &mut taken);
                push(&mut params, &mut slots, id, p.label.clone(), group, PluginParamKind::Popup { options: options.clone(), default }, Slot::Choice { ofx });
            }
            ParamKind::Colour { dim, default } => {
                let dim = usize::from(*dim).clamp(3, 4);
                let d = [
                    finite_or(default.first(), 1.0),
                    finite_or(default.get(1), 1.0),
                    finite_or(default.get(2), 1.0),
                    if dim == 4 { finite_or(default.get(3), 1.0) } else { 1.0 },
                ];
                let id = param_id(&ofx, &mut taken);
                push(&mut params, &mut slots, id, p.label.clone(), group, PluginParamKind::Color { default: d }, Slot::Colour { ofx, dim });
            }
            ParamKind::String { default, mode, .. } => {
                if mode == "OfxParamStringIsLabel" {
                    hidden.push(format!("{} (a label)", p.label));
                    continue;
                }
                let id = param_id(&ofx, &mut taken);
                push(&mut params, &mut slots, id, p.label.clone(), group, PluginParamKind::Text { default: default.clone() }, Slot::Text { ofx, json: false });
            }
            ParamKind::Custom { default, .. } => {
                let id = param_id(&ofx, &mut taken);
                push(
                    &mut params,
                    &mut slots,
                    id,
                    p.label.clone(),
                    group,
                    PluginParamKind::Hidden { default: default.clone() },
                    Slot::Text { ofx, json: false },
                );
            }
            ParamKind::PushButton => {
                let id = param_id(&ofx, &mut taken);
                let name = format!("{} (toggle to press)", p.label);
                push(&mut params, &mut slots, id, name, group, PluginParamKind::Checkbox { default: false }, Slot::Button { ofx });
            }
            ParamKind::Group { .. } | ParamKind::Page { .. } => {}
            ParamKind::Parametric { .. } => hidden.push(format!("{} (a curve: the plug-in's default curve applies)", p.label)),
            ParamKind::Unsupported { ofx_type } => hidden.push(format!("{} ({ofx_type})", p.label)),
        }
    }
    if !secret_names.is_empty() {
        let id = param_id(SECRET_STATE, &mut taken);
        let default = serde_json::Value::Object(secrets).to_string();
        let name = "OpenFX plug-in state".to_string();
        push(&mut params, &mut slots, id, name, String::new(), PluginParamKind::Hidden { default }, Slot::Secrets { names: secret_names });
    }
    let dropped = fit(&mut params, &mut slots, &mut taken);
    if !dropped.is_empty() {
        hidden.push(format!("{} parameters over EffectCraft's limit of {MAX_PARAMS} ({})", dropped.len(), some(&dropped, 20)));
    }
    let grouping = info.grouping.split('/').map(str::trim).find(|s| !s.is_empty()).unwrap_or("");
    let category = if grouping.is_empty() { "OpenFX".to_string() } else { format!("OpenFX: {grouping}") };
    let suffix = match context {
        Context::Transition => " (Transition)",
        Context::Retimer => " (Retimer)",
        _ => "",
    };
    let label = if info.label.trim().is_empty() { info.identifier.clone() } else { info.label.trim().to_string() };
    let manifest = PluginManifest {
        api: 2,
        id,
        name: format!("{label}{suffix}"),
        category,
        version: format!("{}.{}", info.version_major, info.version_minor),
        author: grouping.to_string(),
        description: info.description.chars().take(4096).collect(),
        params,
    };
    Described { manifest, slots, hidden, dropped }
}

/// How much a parameter may be left out when there are too many: lowest first, `None` never.
fn expendable(p: &PluginParam, slot: &Slot) -> Option<u8> {
    match slot {
        // inputs, a context's own controls and the plug-in's state
        Slot::Layer { .. } | Slot::RetimeSpeed | Slot::RetimeOffset | Slot::Secrets { .. } | Slot::Note => None,
        // nothing a user sees: custom parameters (hidden text)
        _ if matches!(p.kind, PluginParamKind::Hidden { .. }) => Some(0),
        // push buttons that only draw a line between sections
        Slot::Button { ofx } if is_separator(ofx, &p.name) => Some(1),
        _ => Some(2),
    }
}

/// A push button used as a separator: named `sep…` (`sep_warp`, `sep2`, `separator`), or
/// labelled without a letter or digit (`———`).
fn is_separator(ofx: &str, label: &str) -> bool {
    let lower = ofx.to_ascii_lowercase();
    let named = lower.strip_prefix("sep").is_some_and(|rest| {
        rest.is_empty() || rest.starts_with(['_', '-']) || rest.starts_with(|c: char| c.is_ascii_digit()) || rest.starts_with("arator")
    });
    let label = label.strip_suffix(" (toggle to press)").unwrap_or(label);
    named || !label.chars().any(char::is_alphanumeric)
}

/// Keeps `params` within EffectCraft's [`MAX_PARAMS`]: leaves out the most expendable ones,
/// last first (hidden ones, then separators, then the plug-in's last parameters), and says so
/// in a text parameter at the top. Returns the labels left out.
fn fit(params: &mut Vec<PluginParam>, slots: &mut Vec<Slot>, taken: &mut HashSet<String>) -> Vec<String> {
    if params.len() <= MAX_PARAMS {
        return Vec::new();
    }
    // one place for the note
    let mut over = params.len() - (MAX_PARAMS - 1);
    let mut out = vec![false; params.len()];
    for level in 0..=2u8 {
        for i in (0..params.len()).rev() {
            if over == 0 {
                break;
            }
            if !out[i] && expendable(&params[i], &slots[i]) == Some(level) {
                out[i] = true;
                over -= 1;
            }
        }
    }
    let mut dropped = Vec::new();
    let (mut kept_params, mut kept_slots) = (Vec::with_capacity(MAX_PARAMS), Vec::with_capacity(MAX_PARAMS));
    for ((p, s), gone) in params.drain(..).zip(slots.drain(..)).zip(out) {
        if gone {
            dropped.push(if p.group.is_empty() { p.name } else { format!("{}/{}", p.group, p.name) });
        } else {
            kept_params.push(p);
            kept_slots.push(s);
        }
    }
    let name = format!("⚠ {} parameters not shown (EffectCraft shows at most {MAX_PARAMS})", dropped.len());
    let note = format!("The plug-in keeps its own values for these: {}", some(&dropped, 200));
    let id = param_id(NOT_SHOWN, taken);
    kept_params.insert(0, PluginParam { id, name, group: String::new(), kind: PluginParamKind::Text { default: note } });
    kept_slots.insert(0, Slot::Note);
    *params = kept_params;
    *slots = kept_slots;
    dropped
}

/// The first `n` of `names`, and how many more.
pub fn some(names: &[String], n: usize) -> String {
    let mut s = names.iter().take(n).cloned().collect::<Vec<_>>().join(", ");
    if names.len() > n {
        s.push_str(&format!(" … and {} more", names.len() - n));
    }
    s
}

/// A secret parameter's default (`None`: nothing to keep).
fn default_value(kind: &ParamKind) -> Option<ParamValue> {
    Some(match kind {
        ParamKind::Double { default, .. } | ParamKind::Colour { default, .. } => ParamValue::Double(default.clone()),
        ParamKind::Integer { default, .. } => ParamValue::Int(default.clone()),
        ParamKind::Boolean { default } => ParamValue::Bool(*default),
        ParamKind::Choice { default, .. } => ParamValue::Int(vec![*default]),
        ParamKind::String { default, .. } | ParamKind::Custom { default, .. } => ParamValue::String(default.clone()),
        _ => return None,
    })
}

/// What EffectCraft's values say besides the OFX values: buttons' states, chosen layers, the
/// retimer's speed and offset.
#[derive(Clone, Debug, Default)]
pub struct Values {
    pub ofx: BTreeMap<String, ParamValue>,
    /// Each button's checkbox, by OFX name.
    pub buttons: BTreeMap<String, bool>,
    /// The layer parameter id feeding each clip, when a layer is chosen.
    pub layers: BTreeMap<String, String>,
    pub speed: f64,
    pub offset: f64,
}

/// EffectCraft's flattened values (`flat`, `texts`) as OFX values, by OFX name. Points arrive in
/// buffer pixels of the frame `geo` describes.
pub fn values(d: &Described, flat: &[f64], texts: &[String], geo: &Geometry) -> Values {
    let mut out = Values { speed: 100.0, ..Values::default() };
    let mut doubles: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut ints: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    let (mut at, mut text_at) = (0usize, 0usize);
    for (p, slot) in d.manifest.params.iter().zip(&d.slots) {
        let w = p.kind.width();
        let v = flat.get(at..at + w).unwrap_or(&[]);
        at += w;
        let text = if p.kind.is_text() {
            text_at += 1;
            texts.get(text_at - 1).map(String::as_str)
        } else {
            None
        };
        let first = v.first().copied().filter(|x| x.is_finite());
        match slot {
            Slot::Double { ofx, comp, dim } => {
                let e = doubles.entry(ofx.clone()).or_insert_with(|| vec![0.0; *dim]);
                if let (Some(x), Some(c)) = (first, e.get_mut(*comp)) {
                    *c = x;
                }
            }
            Slot::Int { ofx, comp, dim } => {
                let e = ints.entry(ofx.clone()).or_insert_with(|| vec![0; *dim]);
                if let (Some(x), Some(c)) = (first, e.get_mut(*comp)) {
                    *c = x.round() as i64;
                }
            }
            Slot::Bool { ofx } => {
                out.ofx.insert(ofx.clone(), ParamValue::Bool(first.is_some_and(|x| x != 0.0)));
            }
            Slot::Choice { ofx } => {
                out.ofx.insert(ofx.clone(), ParamValue::Int(vec![first.map_or(0, |x| x.round().max(0.0) as i64)]));
            }
            Slot::Xy { ofx, normalised, absolute } => {
                if let [x, y] = v {
                    let c = if *absolute { geo.canonical([*x, *y]) } else { geo.size([*x, *y]) };
                    let c = if *normalised { [c[0] / geo.layer[0].max(1.0), c[1] / geo.layer[1].max(1.0)] } else { c };
                    out.ofx.insert(ofx.clone(), ParamValue::Double(c.to_vec()));
                }
            }
            Slot::Xyz { ofx } => {
                if let [x, y, z] = v {
                    let c = geo.canonical([*x, *y]);
                    out.ofx.insert(ofx.clone(), ParamValue::Double(vec![c[0], c[1], *z]));
                }
            }
            Slot::Colour { ofx, dim } => {
                out.ofx.insert(ofx.clone(), ParamValue::Double(v.iter().take(*dim).copied().collect()));
            }
            Slot::Text { ofx, json } => {
                let s = text.unwrap_or("");
                let value = if *json { serde_json::from_str::<ParamValue>(s).ok() } else { Some(ParamValue::String(s.to_string())) };
                if let Some(value) = value {
                    out.ofx.insert(ofx.clone(), value);
                }
            }
            Slot::Button { ofx } => {
                out.buttons.insert(ofx.clone(), first.is_some_and(|x| x != 0.0));
            }
            Slot::Secrets { names } => {
                // what the object holds for the plug-in's secret parameters (a value that
                // doesn't parse is left out: the plug-in keeps its own)
                if let Ok(serde_json::Value::Object(m)) = serde_json::from_str::<serde_json::Value>(text.unwrap_or("")) {
                    for (k, v) in m {
                        if names.contains(&k)
                            && let Ok(v) = serde_json::from_value::<ParamValue>(v)
                        {
                            out.ofx.insert(k, v);
                        }
                    }
                }
            }
            Slot::Note => {}
            Slot::Layer { clip } => {
                if first.is_some_and(|x| x >= 0.0) {
                    out.layers.insert(clip.clone(), p.id.clone());
                }
            }
            Slot::RetimeSpeed => out.speed = first.unwrap_or(100.0),
            Slot::RetimeOffset => out.offset = first.unwrap_or(0.0),
        }
    }
    out.ofx.extend(doubles.into_iter().map(|(k, v)| (k, ParamValue::Double(v))));
    out.ofx.extend(ints.into_iter().map(|(k, v)| (k, ParamValue::Int(v))));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ofx_protocol::ClipInfo;

    fn param(name: &str, kind: ParamKind) -> ParamInfo {
        ParamInfo {
            name: name.into(),
            label: name.into(),
            hint: String::new(),
            parent: None,
            animates: true,
            secret: false,
            enabled: true,
            kind,
            interact: None,
        }
    }

    fn info(params: Vec<ParamInfo>) -> PluginInfo {
        PluginInfo {
            identifier: "org.test.Plug in".into(),
            label: "Plug".into(),
            grouping: "Vendor/Sub".into(),
            context: "General".into(),
            clips: vec![
                ClipInfo { name: "Source".into(), ..ClipInfo::default() },
                ClipInfo { name: "Matte".into(), label: "Matte".into(), optional: true, ..ClipInfo::default() },
                ClipInfo { name: "Output".into(), ..ClipInfo::default() },
            ],
            params,
            ..PluginInfo::default()
        }
    }

    fn double(dim: u8, double_type: &str, default: Vec<f64>) -> ParamKind {
        ParamKind::Double {
            dim,
            default,
            min: vec![f64::MIN; usize::from(dim)],
            max: vec![f64::MAX; usize::from(dim)],
            display_min: vec![],
            display_max: vec![],
            digits: 2,
            double_type: double_type.into(),
            normalised_default: false,
        }
    }

    #[test]
    fn manifests_validate_and_values_come_back_by_ofx_name() {
        let i = info(vec![
            param("size", double(1, "OfxParamDoubleTypePlain", vec![3.0])),
            param("centre", double(2, "OfxParamDoubleTypeXYAbsolute", vec![960.0, 540.0])),
            param("scale", double(2, "OfxParamDoubleTypeScale", vec![1.0, 2.0])),
            param("on", ParamKind::Boolean { default: true }),
            param("mode", ParamKind::Choice { options: vec!["a".into(), "b".into()], default: 1 }),
            param("tint", ParamKind::Colour { dim: 3, default: vec![1.0, 0.5, 0.0] }),
            param("go", ParamKind::PushButton),
            param("note", ParamKind::String { default: "hi".into(), mode: "OfxParamStringIsSingleLine".into(), file_exists: true }),
            param("bad name!", ParamKind::Integer { dim: 1, default: vec![2], min: vec![0], max: vec![10], display_min: vec![], display_max: vec![] }),
        ]);
        let d = manifest(&i, Context::Effect, effect_id(&i, Context::Effect, false));
        assert_eq!(d.manifest.validate(), Ok(()));
        assert!(d.manifest.id.starts_with("ofx.org.test.Plug_in"));
        assert_eq!(d.manifest.params.len(), d.slots.len());
        assert!(matches!(d.slots.first(), Some(Slot::Layer { clip }) if clip == "Matte"), "extra clips come first");
        // a 1920 × 1080 layer, unpadded, full resolution
        let geo = Geometry { width: 1920, height: 1080, origin: [0.0; 2], scale: 1.0, layer: [1920.0, 1080.0] };
        let flat = [-1.0, 5.0, 100.0, 200.0, 1.5, 2.5, 1.0, 0.0, 0.2, 0.3, 0.4, 1.0, 1.0, 7.0];
        let v = values(&d, &flat, &["text".into()], &geo);
        assert_eq!(v.ofx.get("size"), Some(&ParamValue::Double(vec![5.0])));
        // y flips: 200 px from the top of a 1080 px layer is 880 up
        assert_eq!(v.ofx.get("centre"), Some(&ParamValue::Double(vec![100.0, 880.0])));
        assert_eq!(v.ofx.get("scale"), Some(&ParamValue::Double(vec![1.5, 2.5])));
        assert_eq!(v.ofx.get("on"), Some(&ParamValue::Bool(true)));
        assert_eq!(v.ofx.get("mode"), Some(&ParamValue::Int(vec![0])));
        assert_eq!(v.ofx.get("tint"), Some(&ParamValue::Double(vec![0.2, 0.3, 0.4])));
        assert_eq!(v.ofx.get("note"), Some(&ParamValue::String("text".into())));
        assert_eq!(v.ofx.get("bad name!"), Some(&ParamValue::Int(vec![7])));
        assert_eq!(v.buttons.get("go"), Some(&true));
        assert!(v.layers.is_empty(), "no layer chosen");
    }

    #[test]
    fn a_normalised_width_is_a_fraction_of_the_project() {
        let radius = ParamKind::Double {
            dim: 1,
            default: vec![0.25],
            min: vec![],
            max: vec![],
            display_min: vec![0.0],
            display_max: vec![1.0],
            digits: 2,
            double_type: "OfxParamDoubleTypeX".into(),
            normalised_default: true,
        };
        let i = info(vec![param("radius", radius)]);
        let d = manifest(&i, Context::Effect, effect_id(&i, Context::Effect, false));
        let p = d.manifest.params.iter().find(|p| p.id == "radius").expect("radius");
        assert!(matches!(p.kind, PluginParamKind::Slider { default, .. } if default == ASSUMED_SIZE[0] / 4.0), "{:?}", p.kind);
    }

    fn secret(name: &str, kind: ParamKind) -> ParamInfo {
        ParamInfo { secret: true, ..param(name, kind) }
    }

    #[test]
    fn secret_parameters_are_one_hidden_json_object_and_other_ids_stay() {
        let i = info(vec![
            secret("a", ParamKind::Boolean { default: true }),
            param("a_2", ParamKind::Boolean { default: false }),
            secret("note", ParamKind::String { default: "x".into(), mode: "OfxParamStringIsSingleLine".into(), file_exists: false }),
            secret("n", ParamKind::Integer { dim: 1, default: vec![3], min: vec![], max: vec![], display_min: vec![], display_max: vec![] }),
            secret("c_d", ParamKind::Boolean { default: false }),
            param("c d", ParamKind::Boolean { default: false }),
        ]);
        let d = manifest(&i, Context::Effect, effect_id(&i, Context::Effect, false));
        assert_eq!(d.manifest.validate(), Ok(()));
        let ids: Vec<&str> = d.manifest.params.iter().map(|p| p.id.as_str()).collect();
        // `c d` is `c_d_2` as before: the secret `c_d` still takes `c_d`
        assert_eq!(ids, ["clip_Matte", "a_2", "c_d_2", SECRET_STATE]);
        let PluginParamKind::Hidden { default } = &d.manifest.params[3].kind else { panic!("hidden") };
        let geo = Geometry { width: 4, height: 4, origin: [0.0; 2], scale: 1.0, layer: [4.0, 4.0] };
        let v = values(&d, &[-1.0, 0.0, 0.0], std::slice::from_ref(default), &geo);
        assert_eq!(v.ofx.get("a"), Some(&ParamValue::Bool(true)));
        assert_eq!(v.ofx.get("note"), Some(&ParamValue::String("x".into())));
        assert_eq!(v.ofx.get("n"), Some(&ParamValue::Int(vec![3])));
        // set by a script: only the secret parameters' names count, bad values are left out
        let v = values(&d, &[-1.0, 0.0, 0.0], &[r#"{"a": false, "a_2": true, "n": {"x": 1}}"#.into()], &geo);
        assert_eq!(v.ofx.get("a"), Some(&ParamValue::Bool(false)));
        assert_eq!(v.ofx.get("a_2"), Some(&ParamValue::Bool(false)), "not a secret: its checkbox says");
        assert!(!v.ofx.contains_key("n"));
    }

    #[test]
    fn too_many_parameters_leave_out_hidden_ones_and_separators_first_and_say_so() {
        let mut ps = vec![param("sep_top", ParamKind::PushButton)];
        for n in 0..1100 {
            ps.push(secret(&format!("s{n}"), ParamKind::Boolean { default: false }));
        }
        ps.push(param("blob", ParamKind::Custom { default: "{}".into(), interpolates: false }));
        for n in 0..(MAX_PARAMS + 1) {
            ps.push(param(&format!("v{n}"), ParamKind::Boolean { default: false }));
        }
        let i = info(ps);
        let d = manifest(&i, Context::Effect, effect_id(&i, Context::Effect, false));
        assert_eq!(d.manifest.validate(), Ok(()));
        assert_eq!(d.manifest.params.len(), MAX_PARAMS);
        let has = |id: &str| d.manifest.params.iter().any(|p| p.id == id);
        // inputs and the plug-in's state stay; the custom one goes, then the separator, then the last
        assert!(has("clip_Matte") && has(SECRET_STATE) && has("v0") && has(NOT_SHOWN));
        assert!(!has("blob") && !has("sep_top"));
        // the input, the separator, the custom one, 1025 others and the state, with the note:
        // 1030 → 1024 (sep_top, blob and the last four go)
        assert_eq!(d.dropped.len(), 6, "{:?}", d.dropped);
        assert!(!has("v1024") && !has("v1021") && has("v1020"));
        assert_eq!(d.manifest.params[0].id, NOT_SHOWN);
        assert!(d.manifest.params[0].name.starts_with("⚠ 6 parameters not shown"));
        assert_eq!(d.slots[0], Slot::Note);
        assert_eq!(d.manifest.params.len(), d.slots.len());
    }

    #[test]
    fn a_two_dimensional_size_is_not_turned_upside_down() {
        let i = info(vec![
            param("size", double(2, "OfxParamDoubleTypeXY", vec![480.0, 270.0])),
            param("centre", double(2, "OfxParamDoubleTypeXYAbsolute", vec![480.0, 270.0])),
        ]);
        let d = manifest(&i, Context::Effect, effect_id(&i, Context::Effect, false));
        // the starting values: a quarter of the layer high, and a quarter of the way up it
        let default = |name: &str| d.manifest.params.iter().find(|p| p.id == name).map(|p| p.kind.clone());
        assert!(matches!(default("size"), Some(PluginParamKind::Point { default }) if default == [0.25, 0.25]));
        assert!(matches!(default("centre"), Some(PluginParamKind::Point { default }) if default == [0.25, 0.75]));
        // padded by 10 pixels at half resolution: 100 x 30 buffer pixels past the layer's corner
        let geo = Geometry { width: 980, height: 560, origin: [10.0; 2], scale: 0.5, layer: [1920.0, 1080.0] };
        let v = values(&d, &[-1.0, 110.0, 40.0, 110.0, 40.0], &[], &geo);
        assert_eq!(v.ofx.get("size"), Some(&ParamValue::Double(vec![200.0, 60.0])));
        assert_eq!(v.ofx.get("centre"), Some(&ParamValue::Double(vec![200.0, 1020.0])));
    }

    #[test]
    fn separators() {
        assert!(is_separator("sep_warp", "Warp"));
        assert!(is_separator("sep2", "x"));
        assert!(is_separator("line", "——— (toggle to press)"));
        assert!(!is_separator("seed", "Seed"));
        assert!(!is_separator("sepia", "Sepia"));
        assert!(!is_separator("rnd", "rnd (toggle to press)"));
    }

    #[test]
    fn transitions_and_retimers_get_their_controls() {
        let mut i = info(vec![param("Transition", double(1, "OfxParamDoubleTypePlain", vec![0.0])), param("SourceTime", double(1, "", vec![0.0]))]);
        i.clips = vec![
            ClipInfo { name: "SourceFrom".into(), ..ClipInfo::default() },
            ClipInfo { name: "SourceTo".into(), ..ClipInfo::default() },
            ClipInfo { name: "Output".into(), ..ClipInfo::default() },
        ];
        let d = manifest(&i, Context::Transition, effect_id(&i, Context::Transition, true));
        assert!(d.manifest.id.ends_with(".transition"));
        assert_eq!(d.manifest.validate(), Ok(()));
        assert_eq!(d.slots.iter().filter(|s| matches!(s, Slot::Layer { clip } if clip == "SourceTo")).count(), 1);
        let r = manifest(&i, Context::Retimer, effect_id(&i, Context::Retimer, false));
        assert!(r.slots.contains(&Slot::RetimeSpeed) && !r.manifest.params.iter().any(|p| p.id == RETIMER_PARAM));
    }
}
