//! The wire protocol between FilmCraft and `filmcraft-ofx-host`, the helper process that loads
//! OpenFX plug-ins ([ADR 0002](../../docs/adr/0002-ofx-plugin-host.md)).
//!
//! Plug-ins are native code from third parties, so FilmCraft never loads them itself: one helper
//! process per plug-in binary does, and a crash or hang there costs a frame, not the session.
//! FilmCraft writes [`Request`]s to the helper's stdin and reads one [`Response`] per request from
//! its stdout. Each message is a JSON header plus zero or more binary blobs (pixels), framed by
//! [`write_message`] / [`read_message`]. GPU images travel as OS handles to shared GPU memory
//! ([`ImageMemory::Gpu`]) instead of blobs.
//!
//! Everything read from the other side is untrusted: lengths are capped and every size is
//! checked before it allocates.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable))]

mod wire;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use wire::{MAX_BLOB_BYTES, MAX_BLOBS, MAX_HEADER_BYTES, Message, WireError, read_message, write_message};

/// Bumped on every incompatible change; the helper refuses a different version in [`Request::Hello`].
pub const PROTOCOL_VERSION: u32 = 16;

/// Pretty JSON of a message, for logs and `filmcraft-ofx-host --describe`.
pub fn to_json_pretty<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(value)
}

/// FilmCraft → helper.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Request {
    /// First message on a connection.
    Hello {
        protocol: u32,
    },
    /// Load the binary and describe every image-effect plug-in in it (`kOfxActionLoad`,
    /// `kOfxActionDescribe`, `kOfxImageEffectActionDescribeInContext`). A plug-in is described
    /// in the first effect context it offers (`Filter`, `General`, `Generator`) and also in
    /// `Transition` when it offers that, so its identifier can appear twice in
    /// [`Response::Described`], once per context.
    Describe {
        binary: String,
    },
    /// Create an instance of `plugin` (an OFX identifier) in `context` (`Filter`, `General`…),
    /// one it was described in.
    CreateInstance {
        plugin: String,
        context: String,
        project: ProjectInfo,
        /// The colour management FilmCraft negotiated with the plug-in (OFX 1.5,
        /// `ofxColour.h`); `None`: none (the plug-in described none, or none FilmCraft offers).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        colour: Option<InstanceColour>,
    },
    /// Render one frame. Input images are the blobs or GPU buffers named by each [`ImageDesc`].
    Render(RenderRequest),
    /// The output's region of definition for a render with these values and inputs
    /// (`kOfxImageEffectActionGetRegionOfDefinition`), asked before the render so FilmCraft can
    /// make the output large enough. The helper sets the values only for the action and puts
    /// the ones it had back, so the render that follows tells the plug-in about the edits as
    /// usual. Answered [`Response::Region`].
    Region(RegionRequest),
    /// The colourspaces a colour-managed instance prefers on its clips with these values
    /// (`kOfxImageEffectActionGetClipPreferences`, `OfxImageClipPropPreferredColourspaces_<clip>`),
    /// asked before a render so FilmCraft can send pictures in one of them. Like
    /// [`Request::Region`], the values are set for the action alone. Answered
    /// [`Response::Colour`].
    Colour(ColourRequest),
    /// The frames of each input clip `instance` needs to render `time`
    /// (`kOfxImageEffectActionGetFramesNeeded`), for plug-ins with temporal clip access.
    FramesNeeded {
        instance: u64,
        time: f64,
    },
    /// The user pressed push button `param` of `instance`: the helper stores `params` (FilmCraft's
    /// values at `time`), tells the plug-in (`kOfxActionInstanceChanged`, then any dialog it
    /// asks for), and answers [`Response::ParamsChanged`].
    PressButton {
        instance: u64,
        param: String,
        time: f64,
        render_scale: [f64; 2],
        params: BTreeMap<String, ParamValue>,
        /// Keyframe times of the animated parameters, as in [`RenderRequest::keys`].
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        keys: BTreeMap<String, Vec<f64>>,
    },
    /// Answers [`Response::NeedParams`] during a render or a button press: FilmCraft's values
    /// of the animated parameters at each time asked for, in order (an empty map for a time
    /// FilmCraft can't evaluate; fewer entries than times asked for when it can't evaluate
    /// any). The helper keeps each until the request ends.
    Params {
        values: Vec<BTreeMap<String, ParamValue>>,
    },
    /// An overlay (on-screen handles) event for `instance`: draw it, or a pen or key event
    /// ([`OverlayRequest`]). The helper answers [`Response::Overlay`].
    Overlay(OverlayRequest),
    /// An event for the interact of parameter `param` (`kOfxParamPropInteractV1`, a custom
    /// parameter UI drawn in Effect Controls): draw it, or a pen, key or focus event. The helper
    /// answers [`Response::Overlay`].
    ParamInteract(ParamInteractRequest),
    /// Answers [`Response::NeedFrame`] during a render: the clip's image at that time, or `None`
    /// when FilmCraft can't provide it (the plug-in then gets the nearest frame it has).
    Frame {
        image: Option<ImageDesc>,
    },
    /// Answers [`Response::Ask`] during a button press: the user's answer to the plug-in's
    /// question (`kOfxMessageQuestion`), `false` for No or when nobody can answer.
    Answer {
        yes: bool,
    },
    /// Answers [`Response::Progress`]: whether the user cancelled the work (the plug-in's
    /// `progressUpdate` then returns `kOfxStatReplyNo` and its `abort` 1).
    ProgressReply {
        cancel: bool,
    },
    /// Before FilmCraft saves the project: the helper stores `params` (FilmCraft's values for
    /// one effect instance, at `time`), runs `kOfxActionSyncPrivateData`, and answers
    /// [`Response::ParamsChanged`] with the parameters the plug-in wrote (often secret ones).
    SyncPrivateData {
        instance: u64,
        time: f64,
        params: BTreeMap<String, ParamValue>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        keys: BTreeMap<String, Vec<f64>>,
    },
    /// FilmCraft purged its own caches (or closed a project): `kOfxActionPurgeCaches` on every
    /// instance of the helper. Answered [`Response::Done`].
    PurgeCaches,
    /// `instance`'s controls became visible (`editing`: `kOfxActionBeginInstanceEdit`) or hidden
    /// (`kOfxActionEndInstanceEdit`) in Effect Controls. Answered [`Response::Done`].
    Edit {
        instance: u64,
        editing: bool,
    },
    DestroyInstance {
        instance: u64,
    },
    /// Unload every plug-in (`kOfxActionUnload`) and exit.
    Shutdown,
}

/// Helper → FilmCraft, one per request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Response {
    Hello {
        protocol: u32,
        host: String,
        /// GPU APIs the helper renders with.
        gpu: Vec<GpuApi>,
        /// Those of `gpu` that can import FilmCraft's exported GPU memory ([`ImageMemory::Gpu`]).
        /// Informational: FilmCraft sends GPU images only for these; frames for the others go
        /// through shared memory and the helper uploads them.
        #[serde(default)]
        gpu_import: Vec<GpuApi>,
    },
    Described {
        plugins: Vec<PluginInfo>,
        skipped: Vec<SkippedPlugin>,
    },
    InstanceCreated {
        instance: u64,
        /// What a General-context plug-in answered `kOfxImageEffectActionGetTimeDomain` with:
        /// the frames it can produce, `[first, last]` in OFX time (frames from the clip start).
        /// `None` for other contexts and plug-ins that don't say.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        time_domain: Option<[f64; 2]>,
    },
    /// Sent during a button press when the plug-in asks a question (`kOfxMessageQuestion`).
    /// FilmCraft shows it with Yes / No and answers [`Request::Answer`].
    Ask {
        text: String,
    },
    /// Sent during a request when the plug-in reports progress (`OfxProgressSuite`) on work that
    /// has run longer than [`PROGRESS_AFTER_MS`]; updates at most every
    /// [`PROGRESS_INTERVAL_MS`]. FilmCraft shows it and answers [`Request::ProgressReply`].
    Progress(ProgressEvent),
    /// Sent during a render, before the render's own response, when a plug-in asks for a frame
    /// of `clip` at `time` that the request didn't include. FilmCraft answers with
    /// [`Request::Frame`] and keeps waiting for the render's response.
    NeedFrame {
        clip: String,
        time: f64,
    },
    /// Sent during a render or a button press when a plug-in asks for animated parameters at
    /// times other than the request's (`paramGetValueAtTime`, derivatives, integrals): OFX
    /// times, at most [`MAX_PARAM_TIMES`]. FilmCraft answers [`Request::Params`].
    NeedParams {
        times: Vec<f64>,
    },
    /// The parameters a plug-in changed itself while handling [`Request::PressButton`], with
    /// their new values (OFX names), and the parameter states after it ([`Response::Rendered`]).
    ParamsChanged {
        values: BTreeMap<String, ParamValue>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        state: BTreeMap<String, ParamState>,
        /// Messages the plug-in posted meanwhile.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        messages: Vec<PluginMessage>,
        /// The instance's persistent message afterwards (`setPersistentMessage`; `None`: none).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        persistent: Option<PluginMessage>,
        /// Where the plug-in moved the time line (`OfxTimeLineSuiteV1::gotoTime`, OFX time) during
        /// a button press: FilmCraft moves its playhead there.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goto_time: Option<f64>,
        /// Keyframes the plug-in set or deleted meanwhile ([`KeyOp`]).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        keys: Vec<KeyOp>,
    },
    /// What an overlay event did: whether the plug-in took it, the parameters it changed meanwhile
    /// (OFX names), and the overlay drawn afterwards when anything may have changed (always for
    /// [`OverlayEvent::Draw`]).
    Overlay {
        handled: bool,
        changed: BTreeMap<String, ParamValue>,
        drawing: Option<Drawing>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        messages: Vec<PluginMessage>,
        /// Keyframes the plug-in set or deleted meanwhile ([`KeyOp`]).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        keys: Vec<KeyOp>,
        /// What an interact drew with OpenGL along with `drawing` (an `…OverlayInteractV1`
        /// overlay, a parameter interact that draws with OpenGL): its pixels follow as blob 0,
        /// [`pack_rgba`]-packed. `None` with a `drawing`: it drew nothing with OpenGL.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<OverlayPixels>,
        /// The helper's GPU APIs changed while handling the request ([`GpuStatus`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gpu_update: Option<GpuStatus>,
    },
    /// The output's region of definition in pixels at the request's render scale (rounded
    /// outwards; the origin is the clip frame's bottom-left corner), `None` when the plug-in
    /// leaves it to the host (the inputs' region) or answers nonsense.
    Region {
        rod: Option<[i32; 4]>,
    },
    /// Each clip's preferred colourspaces, most preferred first ([`sanitise_preferred`]; clips
    /// without a preference are missing).
    Colour {
        preferred: BTreeMap<String, Vec<String>>,
    },
    /// Inclusive frame ranges per clip name (OFX time, frames from the clip start).
    FramesNeeded {
        ranges: BTreeMap<String, Vec<[f64; 2]>>,
    },
    /// The output image follows as blob 0 for [`ImageMemory::Blob`] output; GPU output is
    /// already in the shared buffer.
    Rendered {
        gpu: Option<GpuApi>,
        /// Messages the plug-in posted while rendering (`OfxMessageSuiteV2::message`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        messages: Vec<PluginMessage>,
        /// The instance's persistent message after the render (`None`: none).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        persistent: Option<PluginMessage>,
        /// Values the plug-in set itself while it was told about FilmCraft's edits before this
        /// render (`kOfxActionInstanceChanged` with `kOfxChangeUserEdited`; never changes made
        /// while rendering or in reaction to animation), OFX names.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        changed: BTreeMap<String, ParamValue>,
        /// Parameters whose enabled / secret state, label, hint or choice options differ from the
        /// description now (plug-ins change them as values change). Complete: a parameter
        /// missing is as described.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        state: BTreeMap<String, ParamState>,
        /// Keyframes the plug-in set or deleted while it was told about FilmCraft's edits (the
        /// same rule as `changed`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        keys: Vec<KeyOp>,
        /// For a colour-managed render ([`RenderRequest::colour`]): the colourspace of the output
        /// as the plug-in answered `kOfxImageEffectActionGetOutputColourspace`, cross-references
        /// (`OfxColourspace_<clip>`) resolved to that clip's colourspace; the first input's when
        /// the plug-in leaves it to the host.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_colourspace: Option<String>,
        /// The clips' preferred colourspaces as of this render (the plug-in may have been asked
        /// again: an input connected, another pixel aspect), as in [`Response::Colour`].
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        preferred: BTreeMap<String, Vec<String>>,
        /// The helper's GPU APIs changed while rendering ([`GpuStatus`]): it opened OpenGL,
        /// which it does on first use, or found it can't.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gpu_update: Option<GpuStatus>,
    },
    Done,
    Error {
        message: String,
    },
}

// ------------------------------------------------------------------ messages and progress

/// What kind of message a plug-in posted (`kOfxMessage*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MessageKind {
    Message,
    /// For the log only (`kOfxMessageLog`).
    Log,
    Warning,
    Error,
    Fatal,
    Question,
}

impl MessageKind {
    /// From the OFX string (`OfxMessageWarning`…); unknown kinds are plain messages.
    pub fn from_ofx(s: &str) -> MessageKind {
        match s.trim_start_matches("OfxMessage") {
            "Log" => MessageKind::Log,
            "Warning" => MessageKind::Warning,
            "Error" => MessageKind::Error,
            "Fatal" => MessageKind::Fatal,
            "Question" => MessageKind::Question,
            _ => MessageKind::Message,
        }
    }
}

/// One message a plug-in posted, its text at most [`MAX_MESSAGE_TEXT`] bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginMessage {
    pub kind: MessageKind,
    pub text: String,
}

/// Most messages one response carries (a plug-in posting more loses the rest), and bytes of text
/// per message.
pub const MAX_MESSAGES: usize = 64;
pub const MAX_MESSAGE_TEXT: usize = 2048;

impl PluginMessage {
    /// A message with its text made safe to show: control characters (but line breaks and tabs)
    /// become spaces, surrounding white space goes, and it is cut to [`MAX_MESSAGE_TEXT`] bytes
    /// at a character boundary.
    pub fn new(kind: MessageKind, text: &str) -> PluginMessage {
        let mut t: String = text.chars().take(MAX_MESSAGE_TEXT).map(|c| if c.is_control() && c != '\n' && c != '\t' { ' ' } else { c }).collect();
        truncate_text(&mut t, MAX_MESSAGE_TEXT);
        PluginMessage { kind, text: t.trim().to_string() }
    }

    /// What the receiving side keeps of what the other sent.
    pub fn sanitised(self) -> PluginMessage {
        PluginMessage::new(self.kind, &self.text)
    }
}

/// Messages within the caps ([`MAX_MESSAGES`], [`PluginMessage::sanitised`]), empty ones dropped.
pub fn sanitise_messages(messages: Vec<PluginMessage>) -> Vec<PluginMessage> {
    messages.into_iter().take(MAX_MESSAGES).map(PluginMessage::sanitised).filter(|m| !m.text.is_empty()).collect()
}

/// Progress a plug-in reports (`OfxProgressSuiteV1` / `V2`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ProgressEvent {
    /// `progressStart`, with the plug-in's label (at most [`MAX_MESSAGE_TEXT`] bytes).
    Start { label: String },
    /// `progressUpdate`: done so far, 0..1.
    Update { fraction: f64 },
    /// `progressEnd`.
    End,
}

/// Progress is only sent for work that has run this long (short work isn't worth a progress
/// bar), and updates at most this often.
pub const PROGRESS_AFTER_MS: u64 = 500;
pub const PROGRESS_INTERVAL_MS: u64 = 100;

/// A plug-in in the binary that FilmCraft can't host, and why.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkippedPlugin {
    pub identifier: String,
    pub reason: String,
}

/// Sequence facts plug-ins ask the host for (`kOfxImageEffectPropProjectSize`, frame rate…).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInfo {
    pub width: u32,
    pub height: u32,
    pub pixel_aspect: f64,
    pub frame_rate: f64,
    /// Length of the effect's clip, in frames.
    pub duration: f64,
}

/// The GPU APIs OFX defines for rendering ([`ofxGPURender.h`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GpuApi {
    Cuda,
    OpenCl,
    Metal,
    OpenGl,
}

/// What [`Response::Hello`] says about the helper's GPU APIs, sent again
/// (`Response::Rendered::gpu_update`, `Response::Overlay::gpu_update`) when it changes: the
/// helper opens OpenGL only when a plug-in first needs it, and learns then whether OpenGL can
/// import FilmCraft's GPU memory, or that it can't be opened at all.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuStatus {
    pub gpu: Vec<GpuApi>,
    #[serde(default)]
    pub gpu_import: Vec<GpuApi>,
}

/// How a plug-in answers an OFX "supported" property: `false`, `true` or `needed`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Support {
    #[default]
    No,
    Yes,
    Needed,
}

impl Support {
    pub fn from_ofx(value: &str) -> Self {
        match value {
            "true" => Support::Yes,
            "needed" => Support::Needed,
            _ => Support::No,
        }
    }
    pub fn available(self) -> bool {
        self != Support::No
    }
}

/// What a plug-in describes about itself.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInfo {
    /// Reverse-domain identifier, unique across vendors (`com.vendor.Blur`).
    pub identifier: String,
    pub version_major: u32,
    pub version_minor: u32,
    pub label: String,
    /// Menu path, `/`-separated (`kOfxImageEffectPluginPropGrouping`).
    pub grouping: String,
    pub description: String,
    /// Contexts the plug-in supports (`Filter`, `General`, `Generator`, `Transition`…).
    pub contexts: Vec<String>,
    /// The context FilmCraft will create instances in. In `Transition` the inputs are
    /// `SourceFrom` and `SourceTo` and FilmCraft sets the plug-in's `Transition` parameter to the
    /// progress (0 → 1); in `Retimer` the input is `Source` and FilmCraft sets the plug-in's
    /// `SourceTime` parameter to the frame of it the clip shows now (fractional); in the others
    /// the input is `Source`.
    pub context: String,
    pub clips: Vec<ClipInfo>,
    pub params: Vec<ParamInfo>,
    pub cpu: Support,
    pub gpu: BTreeMap<GpuApi, Support>,
    pub cuda_stream: Support,
    /// Reads frames other than the current one (`kOfxImageEffectPropTemporalClipAccess`).
    pub temporal_clip_access: bool,
    pub supports_tiles: bool,
    pub supports_multi_resolution: bool,
    pub pixel_depths: Vec<String>,
    /// The depth the helper renders the plug-in at (`OfxBitDepthFloat`, `…Half`, `…Short` or
    /// `…Byte`; empty in caches written before it existed). Informational: pictures always
    /// travel as 32-bit float and the helper converts them.
    #[serde(default)]
    pub render_depth: String,
    /// The plug-in's on-screen overlay (`kOfxImageEffectPluginPropOverlayInteractV1` / `V2`).
    #[serde(default)]
    pub overlay: OverlayKind,
    /// The colour management the plug-in offers (`kOfxImageEffectPropColourManagementStyle`,
    /// `…AvailableConfigs`).
    #[serde(default)]
    pub colour: PluginColour,
}

// ------------------------------------------------------------------ colour management

/// The identifier of the OFX 1.5 native colour management config (`kOfxConfigIdentifier`), the
/// one whose colourspace names FilmCraft knows.
pub const NATIVE_CONFIG: &str = "ofx-native-v1.5_aces-v1.3_ocio-v2.3";
/// Longest colourspace name kept; longer ones are dropped (a cut name would be another name).
pub const MAX_COLOURSPACE_NAME: usize = 256;
/// Most names kept in one list (preferred colourspaces, available configs).
pub const MAX_COLOURSPACES: usize = 64;
/// Most clips whose colourspaces travel in one message.
pub const MAX_COLOUR_CLIPS: usize = 32;

/// A colour management style (`kOfxImageEffectColourManagement*`), in the order OFX ranks them:
/// None < Basic < Core < Full < OCIO.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ColourStyle {
    #[default]
    None,
    Basic,
    Core,
    Full,
    Ocio,
}

impl ColourStyle {
    /// From `kOfxImageEffectPropColourManagementStyle` (anything unknown is `None`).
    pub fn from_ofx(s: &str) -> ColourStyle {
        match s {
            "OfxImageEffectColourManagementBasic" => ColourStyle::Basic,
            "OfxImageEffectColourManagementCore" => ColourStyle::Core,
            "OfxImageEffectColourManagementFull" => ColourStyle::Full,
            "OfxImageEffectColourManagementOCIO" => ColourStyle::Ocio,
            _ => ColourStyle::None,
        }
    }
    /// The serialised name (`none`, `basic`, `core`, `full`, `ocio`).
    pub fn id(self) -> &'static str {
        match self {
            ColourStyle::None => "none",
            ColourStyle::Basic => "basic",
            ColourStyle::Core => "core",
            ColourStyle::Full => "full",
            ColourStyle::Ocio => "ocio",
        }
    }
    pub fn ofx_name(self) -> &'static str {
        match self {
            ColourStyle::None => "OfxImageEffectColourManagementNone",
            ColourStyle::Basic => "OfxImageEffectColourManagementBasic",
            ColourStyle::Core => "OfxImageEffectColourManagementCore",
            ColourStyle::Full => "OfxImageEffectColourManagementFull",
            ColourStyle::Ocio => "OfxImageEffectColourManagementOCIO",
        }
    }
}

/// What a plug-in describes about colour management.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginColour {
    pub style: ColourStyle,
    /// Native configs it knows ([`sanitise_colourspaces`]); OFX says plug-ins must list them,
    /// but plug-ins (the SDK's own example) often don't.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub configs: Vec<String>,
}

/// The colour management of one instance (set on it before `kOfxActionCreateInstance`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceColour {
    /// The style in use (`kOfxImageEffectPropColourManagementStyle`): Basic or Core.
    pub style: ColourStyle,
    /// `kOfxImageEffectPropColourManagementConfig`.
    pub config: String,
    /// `kOfxImageEffectPropDisplayColourspace`: the colourspace of FilmCraft's viewers.
    pub display: String,
}

/// A colour-managed render: the colourspace of each input's picture
/// (`kOfxImageClipPropColourspace` on the clip and its images; clips missing have none, as masks
/// and alpha-only clips must) and the host's preferred output colourspaces, passed to
/// `kOfxImageEffectActionGetOutputColourspace`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderColour {
    pub clips: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output: Vec<String>,
}

/// What [`Request::Colour`] asks about: a render's instance, time and values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColourRequest {
    pub instance: u64,
    pub time: f64,
    pub params: BTreeMap<String, ParamValue>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keys: BTreeMap<String, Vec<f64>>,
}

/// One colourspace name as the other side gave it, or `None` when it can't be one: empty, longer
/// than [`MAX_COLOURSPACE_NAME`], or with control characters. Surrounding spaces are trimmed.
pub fn sane_colourspace(s: &str) -> Option<&str> {
    let s = s.trim();
    (!s.is_empty() && s.len() <= MAX_COLOURSPACE_NAME && !s.chars().any(char::is_control)).then_some(s)
}

/// A list of colourspace (or config) names cleaned with [`sane_colourspace`], first occurrences
/// kept in order, at most [`MAX_COLOURSPACES`].
pub fn sanitise_colourspaces<S: AsRef<str>>(list: &[S]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in list {
        if out.len() >= MAX_COLOURSPACES {
            break;
        }
        if let Some(s) = sane_colourspace(s.as_ref())
            && !out.iter().any(|o| o == s)
        {
            out.push(s.to_string());
        }
    }
    out
}

/// [`sanitise_colourspaces`] for every clip's list, at most [`MAX_COLOUR_CLIPS`] clips (with sane
/// names), empty lists dropped.
pub fn sanitise_preferred(map: BTreeMap<String, Vec<String>>) -> BTreeMap<String, Vec<String>> {
    map.into_iter()
        .filter(|(clip, _)| sane_colourspace(clip) == Some(clip.as_str()))
        .map(|(clip, list)| {
            let list = sanitise_colourspaces(&list);
            (clip, list)
        })
        .filter(|(_, list)| !list.is_empty())
        .take(MAX_COLOUR_CLIPS)
        .collect()
}

/// What kind of overlay a plug-in has: a Draw Suite one (OFX 1.5, `…OverlayInteractV2`), whose
/// primitives are recorded, or an OpenGL one (`…V1` only), drawn into an offscreen OpenGL
/// framebuffer in the overlay helper and sent as pixels ([`OverlayPixels`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OverlayKind {
    #[default]
    None,
    /// Draws through the OFX Draw Suite.
    Draw,
    /// Draws with OpenGL (no Draw Suite overlay).
    OpenGl,
}

impl PluginInfo {
    /// The best GPU API both sides support, in FilmCraft's order of preference (CUDA, Metal,
    /// OpenCL, OpenGL last), except that an API the plug-in says it needs (`"needed"`) comes
    /// first: a plug-in that needs OpenGL prefers it.
    pub fn pick_gpu(&self, host: &[GpuApi]) -> Option<GpuApi> {
        const ORDER: [GpuApi; 4] = [GpuApi::Cuda, GpuApi::Metal, GpuApi::OpenCl, GpuApi::OpenGl];
        let has =
            |api: &GpuApi, needed: bool| host.contains(api) && self.gpu.get(api).is_some_and(|s| if needed { *s == Support::Needed } else { s.available() });
        ORDER.into_iter().find(|api| has(api, true)).or_else(|| ORDER.into_iter().find(|api| has(api, false)))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipInfo {
    /// `Source`, `Output`, or a plug-in-defined name.
    pub name: String,
    /// What the plug-in calls the clip (`kOfxPropLabel`; the name when it gives none).
    #[serde(default)]
    pub label: String,
    pub optional: bool,
    pub is_mask: bool,
    pub temporal_access: bool,
    pub components: Vec<String>,
}

/// One parameter, in the plug-in's declaration order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParamInfo {
    /// The OFX script name: stable, used as FilmCraft's parameter id.
    pub name: String,
    pub label: String,
    pub hint: String,
    /// Enclosing group (twirl), if any.
    pub parent: Option<String>,
    pub animates: bool,
    pub secret: bool,
    pub enabled: bool,
    pub kind: ParamKind,
    /// The parameter's own interact (`kOfxParamPropInteractV1`): a custom UI the plug-in draws,
    /// shown in Effect Controls under the parameter's row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interact: Option<InteractInfo>,
}

/// The size a parameter's interact asks for, in screen pixels (`kOfxParamPropInteractPreferedSize`,
/// `…MinimumSize`, `…SizeAspect`; aspect 0: any).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InteractInfo {
    pub preferred: [f64; 2],
    pub minimum: [f64; 2],
    pub aspect: f64,
}

/// The largest side a parameter interact gets, in screen pixels.
pub const MAX_INTERACT_SIDE: f64 = 4096.0;

impl InteractInfo {
    /// Sizes within 1..[`MAX_INTERACT_SIDE`] (others become 10, or the minimum), the preferred
    /// size at least the minimum, an aspect that is finite and positive (else 0).
    pub fn sanitised(self) -> InteractInfo {
        let side = |v: f64, d: f64| if v.is_finite() && v >= 1.0 { v.min(MAX_INTERACT_SIDE) } else { d };
        let minimum = [side(self.minimum[0], 10.0), side(self.minimum[1], 10.0)];
        let preferred = [side(self.preferred[0], minimum[0]).max(minimum[0]), side(self.preferred[1], minimum[1]).max(minimum[1])];
        let aspect = if self.aspect.is_finite() && self.aspect > 0.0 { self.aspect.clamp(1e-3, 1e3) } else { 0.0 };
        InteractInfo { preferred, minimum, aspect }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ParamKind {
    /// `dim` 1, 2 or 3 (`OfxParamTypeDouble`, `Double2D`, `Double3D`). `double_type` is the
    /// OFX hint (`OfxParamDoubleTypeAngle`, `…XY` for positions…).
    Double {
        dim: u8,
        default: Vec<f64>,
        min: Vec<f64>,
        max: Vec<f64>,
        display_min: Vec<f64>,
        display_max: Vec<f64>,
        digits: u8,
        double_type: String,
        /// The default is in normalised coordinates (`kOfxParamPropDefaultCoordinateSystem` is
        /// `kOfxParamCoordinatesNormalised`): fractions of the project, origin bottom-left.
        #[serde(default)]
        normalised_default: bool,
    },
    Integer {
        dim: u8,
        default: Vec<i64>,
        min: Vec<i64>,
        max: Vec<i64>,
        display_min: Vec<i64>,
        display_max: Vec<i64>,
    },
    Boolean {
        default: bool,
    },
    Choice {
        options: Vec<String>,
        default: i64,
    },
    /// `dim` 3 (RGB) or 4 (RGBA).
    Colour {
        dim: u8,
        default: Vec<f64>,
    },
    String {
        default: String,
        /// `OfxParamStringIsSingleLine`, `…IsMultiLine`, `…IsFilePath`, `…IsDirectoryPath`,
        /// `…IsLabel` or `…IsRichTextFormat`.
        mode: String,
        /// A file or folder path must exist already (`kOfxParamPropStringFilePathExists`).
        #[serde(default = "yes")]
        file_exists: bool,
    },
    /// `OfxParamTypeCustom`: a string only the plug-in understands (often serialised data).
    /// `interpolates`: it gave an interpolation function (`kOfxParamPropCustomInterpCallbackV1`),
    /// which FilmCraft doesn't call (custom parameters don't animate in FilmCraft).
    Custom {
        default: String,
        #[serde(default)]
        interpolates: bool,
    },
    PushButton,
    /// A twirl of parameters; its members name it as their `parent`. Groups nest.
    Group {
        /// Shown open at first (`kOfxParamPropGroupOpen`).
        #[serde(default = "yes")]
        open: bool,
    },
    /// A page of the plug-in's own parameter layout: the parameters (and groups) on it.
    Page {
        #[serde(default)]
        children: Vec<String>,
    },
    /// `OfxParamTypeParametric`: `dim` curves over the input range `range`, each a list of
    /// control points `[x, y]` sorted by x. `defaults` are the points the plug-in set while
    /// describing; `labels` (`kOfxParamPropDimensionLabel`) and `colours` (RGB 0..1,
    /// `kOfxParamPropParametricUIColour`) are per curve, empty when the plug-in gives none.
    Parametric {
        dim: u8,
        range: [f64; 2],
        defaults: Vec<Vec<[f64; 2]>>,
        labels: Vec<String>,
        colours: Vec<[f32; 3]>,
    },
    /// Other types (`OfxParamTypeStrChoice`, `OfxParamTypeBytes`…): kept so the plug-in sees
    /// them, not shown.
    Unsupported {
        ofx_type: String,
    },
}

/// A parameter's live state, where it differs from its description: always whether it is
/// enabled and secret, and the label, hint and choice options when the plug-in changed them
/// (`kOfxPropLabel`, `kOfxParamPropHint`, `kOfxParamPropChoiceOption`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParamState {
    pub enabled: bool,
    pub secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
}

/// Most bytes of a live label or hint, options of a choice, and bytes per option, that either
/// side keeps.
pub const MAX_LABEL_TEXT: usize = 1024;
pub const MAX_CHOICE_OPTIONS: usize = 1024;
pub const MAX_OPTION_TEXT: usize = 256;

/// `s` without control characters (they become spaces; `keep_lines` keeps line breaks),
/// trimmed and cut to `max` bytes at a character boundary.
pub fn clean_text(s: &str, max: usize, keep_lines: bool) -> String {
    let t: String = s
        .chars()
        .take(max)
        .map(|c| {
            if c == '\n' && keep_lines {
                c
            } else if c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let mut t = t.trim().to_string();
    truncate_text(&mut t, max);
    t
}

impl ParamState {
    /// What the receiving side keeps of what the other sent: texts cleaned and capped
    /// ([`MAX_LABEL_TEXT`], [`MAX_CHOICE_OPTIONS`], [`MAX_OPTION_TEXT`]).
    pub fn sanitised(self) -> ParamState {
        ParamState {
            enabled: self.enabled,
            secret: self.secret,
            label: self.label.map(|l| clean_text(&l, MAX_LABEL_TEXT, false)),
            hint: self.hint.map(|h| clean_text(&h, MAX_LABEL_TEXT, true)),
            options: self.options.map(|o| o.iter().take(MAX_CHOICE_OPTIONS).map(|o| clean_text(o, MAX_OPTION_TEXT, false)).collect()),
        }
    }
}

/// A keyframe a plug-in set or deleted itself (`paramSetValueAtTime`, `paramDeleteKey`,
/// `paramDeleteAllKeys`) while it was told about an edit, during a button press or an overlay
/// event. Times are OFX time; values as FilmCraft sends them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum KeyOp {
    Set { param: String, time: f64, value: ParamValue },
    Delete { param: String, time: f64 },
    DeleteAll { param: String },
}

/// Most keyframe operations one response carries (a plug-in doing more loses the rest).
pub const MAX_KEY_OPS: usize = 4096;

impl KeyOp {
    /// The OFX parameter it is about.
    pub fn param(&self) -> &str {
        match self {
            KeyOp::Set { param, .. } | KeyOp::Delete { param, .. } | KeyOp::DeleteAll { param } => param,
        }
    }
}

/// Keyframe operations within the caps: at most [`MAX_KEY_OPS`], times finite and within a
/// billion frames, curves sanitised ([`sanitise_curves`]), parameter names not empty.
pub fn sanitise_key_ops(ops: Vec<KeyOp>) -> Vec<KeyOp> {
    let time_ok = |t: f64| t.is_finite() && t.abs() < 1e9;
    ops.into_iter()
        .filter(|op| !op.param().is_empty() && op.param().len() <= 1024)
        .filter_map(|op| match op {
            KeyOp::Set { param, time, value } if time_ok(time) => {
                let value = match value {
                    ParamValue::Curves { curves } => ParamValue::Curves { curves: sanitise_curves(&curves) },
                    v => v,
                };
                Some(KeyOp::Set { param, time, value })
            }
            KeyOp::Delete { param, time } if time_ok(time) => Some(KeyOp::Delete { param, time }),
            KeyOp::DeleteAll { param } => Some(KeyOp::DeleteAll { param }),
            _ => None,
        })
        .take(MAX_KEY_OPS)
        .collect()
}

/// Most times one [`Response::NeedParams`] asks for.
pub const MAX_PARAM_TIMES: usize = 1024;
/// Most keyframe times sent per parameter, and per request.
pub const MAX_KEYS_PER_PARAM: usize = 4096;
pub const MAX_KEYS_PER_REQUEST: usize = 65536;
/// Most parameter states one response reports.
pub const MAX_PARAM_STATES: usize = 4096;

/// Keyframe times as both sides keep them: finite, ascending, without duplicates (closer than
/// 1e-9 frames), at most [`MAX_KEYS_PER_PARAM`].
pub fn clean_key_times(times: &[f64]) -> Vec<f64> {
    let mut v: Vec<f64> = times.iter().copied().filter(|t| t.is_finite()).collect();
    v.sort_by(f64::total_cmp);
    v.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
    v.truncate(MAX_KEYS_PER_PARAM);
    v
}

fn yes() -> bool {
    true
}

/// A parameter value at the render time.
///
/// Untagged: a value's JSON shape says its type (`true`, `[1, 2]`, `[0.5]`, `"text"`). Curves are
/// an object, `{"curves": [[[x, y], …], …]}`, so they can never be read as one of the others (an
/// empty curve list would otherwise be the integer list `[]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ParamValue {
    Bool(bool),
    Int(Vec<i64>),
    Double(Vec<f64>),
    String(String),
    /// A parametric parameter: each curve's control points `[x, y]`, which replace the curve's
    /// (at most [`MAX_CURVES`] curves of [`MAX_CURVE_POINTS`] points are used).
    Curves {
        curves: Vec<Vec<[f64; 2]>>,
    },
}

/// Most curves a parametric parameter has, and control points per curve, that either side uses.
pub const MAX_CURVES: usize = 64;
pub const MAX_CURVE_POINTS: usize = 1024;

/// Curves made safe to use: at most [`MAX_CURVES`] of at most [`MAX_CURVE_POINTS`] finite points
/// each, sorted by x.
pub fn sanitise_curves(curves: &[Vec<[f64; 2]>]) -> Vec<Vec<[f64; 2]>> {
    curves
        .iter()
        .take(MAX_CURVES)
        .map(|c| {
            let mut c: Vec<[f64; 2]> = c.iter().filter(|p| p[0].is_finite() && p[1].is_finite()).take(MAX_CURVE_POINTS).copied().collect();
            c.sort_by(|a, b| a[0].total_cmp(&b[0]));
            c
        })
        .collect()
}

/// One render of one instance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderRequest {
    pub instance: u64,
    /// In frames from the clip start, as OFX counts time.
    pub time: f64,
    pub render_scale: [f64; 2],
    /// Pixels to fill, `[x1, y1, x2, y2]`.
    pub window: [i32; 4],
    pub params: BTreeMap<String, ParamValue>,
    /// Keyframe times (OFX time, ascending) of each animated parameter, by OFX name, for
    /// `paramGetNumKeys` and friends; a parameter here asked for at another time makes the
    /// helper send [`Response::NeedParams`]. Parameters missing don't animate.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keys: BTreeMap<String, Vec<f64>>,
    /// Images by clip name (`Source`…), at `time`. An optional clip is connected for this render
    /// exactly when it has an image here.
    pub inputs: BTreeMap<String, ImageDesc>,
    /// Images of input clips at other times, for plug-ins with temporal clip access. A plug-in
    /// asking for a time that isn't here gets the nearest one sent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_frames: Vec<TimedImage>,
    pub output: ImageDesc,
    /// Render on this GPU API, or on the CPU when `None`.
    pub gpu: Option<GpuApi>,
    /// Width over height of the pictures' pixels (`kOfxImagePropPixelAspectRatio`): the clip's,
    /// as FilmCraft's working pictures keep the media's storage pixels. Canonical x coordinates
    /// are pixels × this ÷ the render scale.
    #[serde(default = "square", skip_serializing_if = "is_square")]
    pub pixel_aspect: f64,
    /// The colourspaces of the pictures, for a plug-in with colour management (`None`: none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<RenderColour>,
    /// The OFX time `inputs` belong to when it isn't `time`: a retimer's `Source` image is the
    /// frame of the clip's media its source time shows (the `Source` clip's OFX time counts
    /// frames of the media from the clip's source in point), not the render time's. `None`:
    /// `time`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_time: Option<f64>,
    /// What kind of render this is (`kOfxPropIsInteractive`,
    /// `kOfxImageEffectPropInteractiveRenderStatus`, `…SequentialRenderStatus`,
    /// `…RenderQualityDraft`). `None`: an interactive render, not sequential, not draft
    /// ([`RenderStatus::default`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<RenderStatus>,
    /// Parameters in `params` whose value changed because time moved (their animation), not
    /// because of an edit: the plug-in hears of them with `kOfxChangeTime` instead of
    /// `kOfxChangeUserEdited`, as for parameters with `keys`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub time_changed: Vec<String>,
}

/// The render status flags a plug-in is told (in `kOfxImageEffectActionBeginSequenceRender` and
/// `kOfxImageEffectActionRender`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderStatus {
    /// A user is waiting for the frame (a viewer), rather than a final render (an export).
    pub interactive: bool,
    /// Frames are rendered in order, one after the other (an export of a range).
    pub sequential: bool,
    /// Speed over quality is fine (a draft or reduced-resolution preview).
    pub draft: bool,
}

impl Default for RenderStatus {
    /// What hosts say when they don't know better: interactive, not sequential, not draft.
    fn default() -> RenderStatus {
        RenderStatus { interactive: true, sequential: false, draft: false }
    }
}

fn square() -> f64 {
    1.0
}

fn is_square(v: &f64) -> bool {
    *v == 1.0
}

/// A width over height of pixels that is safe to divide by: finite, within 1/16 … 16, else 1.
pub fn sane_pixel_aspect(v: f64) -> f64 {
    if v.is_finite() && (1.0 / 16.0..=16.0).contains(&v) { v } else { 1.0 }
}

/// What [`Request::Region`] asks about: a render's instance, time, values and input bounds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegionRequest {
    pub instance: u64,
    pub time: f64,
    pub render_scale: [f64; 2],
    #[serde(default = "square", skip_serializing_if = "is_square")]
    pub pixel_aspect: f64,
    pub params: BTreeMap<String, ParamValue>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keys: BTreeMap<String, Vec<f64>>,
    /// Each connected input's bounds in pixels (as [`ImageDesc::bounds`] of the render).
    pub inputs: BTreeMap<String, [i32; 4]>,
}

/// An input clip's image at a time other than the render time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimedImage {
    pub clip: String,
    pub time: f64,
    pub image: ImageDesc,
}

/// Most frames of other times one render sends (a plug-in needing more gets the nearest).
pub const MAX_OTHER_FRAMES: usize = 16;

/// An RGBA 32-bit float image, premultiplied, rows bottom-up as OFX expects.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageDesc {
    /// `[x1, y1, x2, y2]` in pixels.
    pub bounds: [i32; 4],
    pub row_bytes: u64,
    pub memory: ImageMemory,
}

impl ImageDesc {
    pub const BYTES_PER_PIXEL: u64 = 16;

    /// A tightly packed image covering `bounds`.
    pub fn packed(bounds: [i32; 4], memory: ImageMemory) -> Self {
        let width = u64::try_from(bounds[2].saturating_sub(bounds[0])).unwrap_or(0);
        ImageDesc { bounds, row_bytes: width.saturating_mul(Self::BYTES_PER_PIXEL), memory }
    }
    pub fn width(&self) -> u32 {
        u32::try_from(self.bounds[2].saturating_sub(self.bounds[0])).unwrap_or(0)
    }
    pub fn height(&self) -> u32 {
        u32::try_from(self.bounds[3].saturating_sub(self.bounds[1])).unwrap_or(0)
    }
    /// Bytes the pixels take, or `None` for a size that doesn't fit or rows shorter than a row
    /// of pixels.
    pub fn byte_len(&self) -> Option<u64> {
        let min_row = u64::from(self.width()).checked_mul(Self::BYTES_PER_PIXEL)?;
        if self.row_bytes < min_row {
            return None;
        }
        self.row_bytes.checked_mul(u64::from(self.height()))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "storage", rename_all = "camelCase")]
pub enum ImageMemory {
    /// Blob `index` of the same message (requests: inputs; responses: the output is blob 0).
    Blob { index: u32 },
    /// `offset` bytes into the named shared memory region of `len` bytes FilmCraft created
    /// (`filmcraft_platform::shared_memory`). Outputs are written there; nothing travels in the
    /// reply.
    Shared { name: String, len: u64, offset: u64 },
    /// GPU memory shared by handle ([`GpuHandle`]).
    Gpu(GpuHandle),
}

/// A GPU buffer FilmCraft allocated and exported; the helper imports it into the plug-in's API.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuHandle {
    /// Names the allocation across requests: the helper imports it once and closes later
    /// duplicates of its handle.
    pub id: u64,
    pub kind: GpuHandleKind,
    /// OS handle value, already duplicated into the helper process (which owns it).
    pub handle: u64,
    /// Size of the whole allocation.
    pub size: u64,
    pub offset: u64,
    /// A dedicated allocation (Vulkan `VkMemoryDedicatedAllocateInfo`, D3D12 committed resource).
    pub dedicated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GpuHandleKind {
    /// NT handle of a shared `ID3D12Resource` (Windows, DX12 backend).
    D3d12Resource,
    /// `VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_WIN32_BIT` (Windows, Vulkan backend).
    VulkanOpaqueWin32,
    /// `VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT` (Linux, Vulkan backend).
    VulkanOpaqueFd,
}

// ------------------------------------------------------------------ overlays

/// One overlay event. Coordinates are OFX canonical: full-resolution pixels of the picture the
/// plug-in renders, origin bottom-left.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlayRequest {
    pub instance: u64,
    /// In frames from the clip start.
    pub time: f64,
    /// Values at `time`, as for a render.
    pub params: BTreeMap<String, ParamValue>,
    /// Canonical units per screen pixel (`kOfxInteractPropPixelScale`), both axes.
    pub pixel_scale: [f64; 2],
    pub event: OverlayEvent,
    /// Keyframe times of the animated parameters, as in [`RenderRequest::keys`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keys: BTreeMap<String, Vec<f64>>,
    /// For an OpenGL overlay: what its framebuffer covers when it draws ([`GlView`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gl: Option<GlView>,
}

/// The offscreen framebuffer an OpenGL overlay draws into: `size` pixels covering `rect`
/// (canonical `[x1, y1, x2, y2]`), so its projection maps canonical coordinates onto the
/// monitor's pixels. Untrusted: [`GlView::sanitised`] caps it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlView {
    pub rect: [f64; 4],
    pub size: [u32; 2],
}

/// Largest side and most pixels of an OpenGL overlay's framebuffer (a bigger view is drawn at a
/// lower resolution, evenly on both axes).
pub const MAX_OVERLAY_SIDE: u32 = 4096;
pub const MAX_OVERLAY_PIXELS: u64 = 8 << 20;

impl GlView {
    /// The view with a finite, ordered, non-empty rectangle within ±1e9 and a size of at least
    /// one pixel, at most [`MAX_OVERLAY_SIDE`] per side and [`MAX_OVERLAY_PIXELS`] in all (scaled
    /// down evenly past that); `None` when the rectangle is unusable.
    pub fn sanitised(self) -> Option<GlView> {
        let [x1, y1, x2, y2] = self.rect;
        if ![x1, y1, x2, y2].iter().all(|v| v.is_finite() && v.abs() <= 1e9) || x2 - x1 <= 1e-9 || y2 - y1 <= 1e-9 {
            return None;
        }
        let (w, h) = (f64::from(self.size[0].max(1)), f64::from(self.size[1].max(1)));
        let side = f64::from(MAX_OVERLAY_SIDE);
        let mut k = (side / w).min(side / h).min(1.0);
        let pixels = w * k * h * k;
        if pixels > MAX_OVERLAY_PIXELS as f64 {
            k *= (MAX_OVERLAY_PIXELS as f64 / pixels).sqrt();
        }
        let fit = |v: f64| (v * k).floor().clamp(1.0, side) as u32;
        Some(GlView { rect: self.rect, size: [fit(w), fit(h)] })
    }
}

/// An interact's OpenGL drawing ([`Response::Overlay::image`]): `width` × `height` pixels of
/// premultiplied RGBA, 8 bits per channel, bottom row first, covering `rect` (canonical, or the
/// canvas's pixels for a parameter interact). Cropped to what isn't transparent.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlayPixels {
    pub rect: [f64; 4],
    pub width: u32,
    pub height: u32,
}

/// The bounds `[x1, y1, x2, y2]` of the pixels of a `width` × `height` RGBA8 picture that
/// aren't fully transparent (any byte not 0), or `None` when all are (or `rgba` is too short).
pub fn opaque_bounds(rgba: &[u8], width: u32, height: u32) -> Option<[u32; 4]> {
    let (w, h) = (width as usize, height as usize);
    let row = w.checked_mul(4)?;
    if w == 0 || h == 0 || rgba.len() < row.checked_mul(h)? {
        return None;
    }
    let (mut x1, mut y1, mut x2, mut y2) = (w, h, 0, 0);
    for (y, r) in rgba.chunks_exact(row).take(h).enumerate() {
        let mut px = r.as_chunks::<4>().0.iter().enumerate().filter(|(_, p)| p.iter().any(|b| *b != 0)).map(|(x, _)| x);
        let Some(first) = px.next() else { continue };
        let last = px.next_back().unwrap_or(first);
        x1 = x1.min(first);
        x2 = x2.max(last + 1);
        y1 = y1.min(y);
        y2 = y2.max(y + 1);
    }
    (x2 > x1 && y2 > y1).then(|| [x1, y1, x2, y2].map(|v| u32::try_from(v).unwrap_or(u32::MAX)))
}

/// Packs RGBA8 pixels for [`OverlayPixels`]: runs of transparent pixels (all bytes 0) are
/// skipped. Each record is a `u32` count of transparent pixels, a `u32` count of pixels that
/// follow as they are, then those pixels (little-endian counts); the picture ends where the
/// records do (the rest is transparent).
pub fn pack_rgba(rgba: &[u8]) -> Vec<u8> {
    let px: &[[u8; 4]] = rgba.as_chunks::<4>().0;
    let clear = |i: usize| px.get(i).is_some_and(|p| p.iter().all(|b| *b == 0));
    let mut out = Vec::new();
    let mut i = 0;
    while i < px.len() {
        let start = i;
        while i < px.len() && clear(i) {
            i += 1;
        }
        let lit = i;
        while i < px.len() && !clear(i) {
            i += 1;
        }
        if i == lit {
            break;
        }
        out.extend_from_slice(&u32::try_from(lit - start).unwrap_or(u32::MAX).to_le_bytes());
        out.extend_from_slice(&u32::try_from(i - lit).unwrap_or(u32::MAX).to_le_bytes());
        for p in px.get(lit..i).unwrap_or_default() {
            out.extend_from_slice(p);
        }
    }
    out
}

/// Unpacks [`pack_rgba`]'s records into `width` × `height` RGBA8 pixels. Untrusted input: a
/// picture larger than [`MAX_OVERLAY_SIDE`] / [`MAX_OVERLAY_PIXELS`], counts running past the
/// picture or records cut short are errors, never a panic or an allocation beyond the picture.
pub fn unpack_rgba(packed: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || width > MAX_OVERLAY_SIDE || height > MAX_OVERLAY_SIDE || u64::from(width) * u64::from(height) > MAX_OVERLAY_PIXELS {
        return Err(format!("an overlay picture of {width} × {height} pixels"));
    }
    let total = width as usize * height as usize;
    let mut out = vec![0u8; total * 4];
    let word = |i: usize| -> Option<usize> {
        let b: [u8; 4] = packed.get(i..i.checked_add(4)?)?.try_into().ok()?;
        Some(u32::from_le_bytes(b) as usize)
    };
    let (mut at, mut i) = (0usize, 0usize);
    let past = || "overlay pixels run past the picture".to_string();
    while i < packed.len() {
        let (Some(skip), Some(n)) = (word(i), word(i + 4)) else { return Err("overlay pixels cut short".into()) };
        i += 8;
        at = at.checked_add(skip).filter(|a| *a <= total).ok_or_else(past)?;
        let end = at.checked_add(n).filter(|e| *e <= total).ok_or_else(past)?;
        let bytes = n * 4;
        let src = packed.get(i..i.saturating_add(bytes)).filter(|s| s.len() == bytes).ok_or("overlay pixels cut short")?;
        out.get_mut(at * 4..end * 4).ok_or_else(past)?.copy_from_slice(src);
        i += bytes;
        at = end;
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum OverlayEvent {
    /// `kOfxInteractActionDraw`.
    Draw,
    /// `kOfxInteractActionPenDown` / `…Motion` / `…Up`, at `position` (canonical) with `pressure`
    /// 0..1.
    PenDown {
        position: [f64; 2],
        pressure: f64,
    },
    PenMotion {
        position: [f64; 2],
        pressure: f64,
    },
    PenUp {
        position: [f64; 2],
        pressure: f64,
    },
    /// `kOfxInteractActionKeyDown` / `…KeyUp`: `sym` is an OFX key symbol (`ofxKeySyms.h`),
    /// `text` the character typed, if any.
    KeyDown {
        sym: i32,
        text: String,
    },
    KeyUp {
        sym: i32,
        text: String,
    },
    /// `kOfxInteractActionGainFocus` / `…LoseFocus`: the pointer came over the interact (or it
    /// was clicked), or left it.
    GainFocus,
    LoseFocus,
}

/// One event for a parameter's interact ([`Request::ParamInteract`]). Coordinates are the
/// interact's own pixels, origin bottom-left, in a canvas `size` large
/// (`kOfxParamPropInteractSize`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParamInteractRequest {
    pub instance: u64,
    /// The OFX parameter whose interact this is.
    pub param: String,
    pub time: f64,
    /// Values at `time`, as for a render.
    pub params: BTreeMap<String, ParamValue>,
    pub size: [f64; 2],
    pub event: OverlayEvent,
    /// Keyframe times of the animated parameters, as in [`RenderRequest::keys`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keys: BTreeMap<String, Vec<f64>>,
}

/// Most items, points over all items, and bytes of text per item an overlay drawing keeps; a
/// plug-in that draws more is cut off ([`Drawing::truncated`]).
pub const MAX_DRAW_ITEMS: usize = 4096;
pub const MAX_DRAW_POINTS: usize = 65_536;
pub const MAX_DRAW_TEXT: usize = 256;

/// What a plug-in drew through the Draw Suite during one `kOfxInteractActionDraw`, in order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Drawing {
    pub items: Vec<DrawItem>,
    /// The plug-in drew more than the caps allow; the rest was dropped.
    pub truncated: bool,
}

/// One Draw Suite primitive (`OfxDrawSuiteV1::draw` / `drawText`) with the state it was drawn in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DrawItem {
    pub primitive: Primitive,
    /// Canonical coordinates. Text: one point, where it is aligned.
    pub points: Vec<[f64; 2]>,
    /// Straight RGBA 0..1, composited "over".
    pub colour: [f32; 4],
    /// Line width in screen pixels (0: one pixel).
    pub width: f32,
    pub stipple: Stipple,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// `kOfxDrawTextAlignment*` flags (text only).
    #[serde(default)]
    pub align: i32,
}

/// `OfxDrawPrimitive`, plus text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Primitive {
    Lines,
    LineStrip,
    LineLoop,
    /// Filled, axis-aligned, between two corners.
    Rectangle,
    /// Filled (convex, like `GL_POLYGON`).
    Polygon,
    /// Outline inside the box of two corners.
    Ellipse,
    Text,
}

/// `OfxDrawLineStipplePattern`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Stipple {
    #[default]
    Solid,
    Dot,
    Dash,
    AltDash,
    DotDash,
}

impl Drawing {
    /// The drawing within the caps, with only finite coordinates, sane widths and colours, and
    /// text cut at a character boundary: what the receiving side keeps of what the other sent.
    pub fn sanitised(mut self) -> Drawing {
        let mut points = 0usize;
        let mut out = Vec::new();
        for mut item in std::mem::take(&mut self.items) {
            if out.len() >= MAX_DRAW_ITEMS {
                self.truncated = true;
                break;
            }
            item.points.retain(|p| p[0].is_finite() && p[1].is_finite() && p[0].abs() < 1e9 && p[1].abs() < 1e9);
            let room = MAX_DRAW_POINTS.saturating_sub(points);
            if item.points.len() > room {
                item.points.truncate(room);
                self.truncated = true;
            }
            if item.points.is_empty() {
                continue;
            }
            points = points.saturating_add(item.points.len());
            item.width = if item.width.is_finite() { item.width.clamp(0.0, 64.0) } else { 0.0 };
            item.colour = item.colour.map(|c| if c.is_finite() { c.clamp(0.0, 1.0) } else { 1.0 });
            truncate_text(&mut item.text, MAX_DRAW_TEXT);
            out.push(item);
        }
        self.items = out;
        self
    }
}

/// Cuts `s` to at most `max` bytes at a character boundary.
pub fn truncate_text(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

#[cfg(test)]
mod tests;
