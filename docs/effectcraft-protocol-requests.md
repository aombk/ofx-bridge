# What `effectcraft-helper-ofx` would need from EffectCraft's helper protocol

Things the helper can't do over protocol v1 (EffectCraft `225ab2f0`,
`docs/external-helpers.md`, `crates/helper-host/src/protocol.rs`), what it does instead, and the
smallest protocol change that would fix each. GPU frames are a proposal of their own:
[gpu-sharing-proposal.md](gpu-sharing-proposal.md).

## 1. Writing values and keyframes back (plug-in-set values are lost)

**Today.** Replies are only answers (`hello`, `effects`, `padding`, `done`, `error`, `pong`) and
callbacks during a render (`input_at`, `layer_input`, `params_at`). Nothing lets a helper change
an instance's properties. So whatever a plug-in sets itself stays in the helper's worker only and
is lost when the worker or EffectCraft restarts, and never reaches the project:

- values set in reaction to a button: ia glitch / ia lineGen **rnd** and **init**, ia pixelCam
  **All clips → Render** (it sets Mode on every instance), a **bake to keys** button (keyframes);
- values a plug-in sets when its instance is created (ia glitch rolls a random **seed** in
  `createInstance`): EffectCraft sends every project value at the first render, so the project's
  default (seed 7) replaces the rolled one. The helper keeps it that way on purpose: keeping the
  plug-in's value instead would make the same project render differently in every session (and
  after a worker restart in the middle of an export).

The helper already knows exactly what changed: `ofx-core`'s `press_button` and `render` return the
values the plug-in set (`Changes::values`, `Rendered::changed`) and its keyframe operations
(`KeyOp`: set / delete key at time) — FilmCraft's own integration writes them to its project as
undoable edits.

**Request.** A reply a helper may send while it serves a `render` (before `done`), for that
request's `instance`:

```json
{"op":"set_params","values":[{"param":"seed","value":4711},
                             {"param":"qualityMode","value":1}],
 "keys":[{"param":"targetU","time":1.5,"value":0.42},
         {"param":"targetU","delete_all":true}],
 "reason":"plug-in"}
```

- `param` is the manifest parameter id; `value` is in plug-in API 2 terms (number, bool, popup
  index, `[x, y]` buffer pixels for points like `flat`, string for text / hidden); `time` is layer
  time in seconds.
- EffectCraft applies them after the render as **one undoable edit** ("OpenFX plug-in changed
  values"), marks the project dirty, and renders again if the frame depends on them. It answers
  nothing (or `{"op":"ok"}`), so a helper that never sends it behaves as today.
- For values set when the instance is created, EffectCraft would ideally tell the helper whether
  the instance is **new** (just applied, no saved values): e.g. `"new": true` on the first
  `render` / `padding` of an instance created by `effect.apply`, never on one loaded from a
  project. The helper would then send `set_params` with what the plug-in set at creation instead
  of overwriting it, and a reopened project would render the same.

## 2. Interactive or final renders, draft quality

**Today.** A `render` doesn't say whether it is for the viewer, a RAM preview, the render queue
or a CLI export, nor whether draft quality is fine. OFX plug-ins read
`kOfxImageEffectPropInteractiveRenderStatus`, `…SequentialRenderStatus` and
`…RenderQualityDraft` to choose quality (ia pixelCam's Quality **Auto**: Render samples unless
interactive or draft). The helper decides per helper process (`EFFECTCRAFT_OFX_RENDER_MODE`, else
final when `effectcraft-cli` started it, else interactive), and adds draft for reduced-resolution
interactive frames and sequential for a final frame right after the instance's last one. In the
desktop app the render queue therefore gets **interactive** renders unless EffectCraft is started
with `EFFECTCRAFT_OFX_RENDER_MODE=final`. The render queue also renders frames out of order
(seen: 600, 605, 604, 602, 603, 601), so "sequential" rarely holds.

**Request.** Optional fields on `render` (and `padding`), defaulting to today's behaviour:

```json
{"op":"render", …, "purpose":"viewer" | "preview" | "export",
 "draft": false, "sequence": {"first": 0.0, "last": 4.96, "step": 0.04}}
```

`purpose` maps to interactive (`viewer`, `preview`) or not (`export`); `draft` from the
render queue's Quality Draft or the viewer's adaptive resolution; `sequence` when frames of a
range are rendered for one output, in order (OFX `kOfxImageEffectPropFrameRange` of
`BeginSequenceRender`).

## 3. Log levels of helper output

**Today.** EffectCraft logs every stderr line of a helper at **info**
(`crates/helper-host/src/client.rs`, `log::info!("helper {label}: …")`). The desktop app shows
info for `effectcraft*` targets, but `effectcraft-cli`'s default filter is `warn`, so a helper's
warnings and errors never appear there without `RUST_LOG=info`. The helper therefore also writes
its warnings and errors to `ofx-helper.log` in its state folder, and puts what a user must see in
the effect's ⚠ (render errors) or in the scan's `errors` (parameters over the limit).

**Request.** Log a helper's stderr lines that start with `[… WARN]` / `[… ERROR]` (or a
documented prefix such as `warning: ` / `error: `) at warn / error. Or a reply
`{"op":"log","level":"warn","message":"…"}` allowed at any time.

## 4. Smaller things

- **Keyframe times**: `params_at` gives values at any time but not where the keys are, so
  `getNumKeys` / `getKeyTime` report none, and the helper has to ask `params_at` for the last
  render's time to tell animation from edits (one extra round trip when values changed). A
  `keys` field on `render` (`{"<param id>": [times…]}`) would make both exact.
- **Parameter limit**: 1024 per manifest (API 2). Plug-ins with very large parameter sets (String
  Theory Caustic Light: 4500) lose the rest; the helper leaves out hidden and separator
  parameters first and lists what's missing in a ⚠ text parameter. Groups / pages as a manifest
  structure (not parameters) and a higher cap for helper effects would help.
- **Live parameter state**: a plug-in hiding, disabling or relabelling parameters (or changing a
  choice's options) can't be shown: manifests are fixed at registration. A `param_state` reply
  (`{"param":"…","enabled":false,"visible":true,"label":"…"}`) would carry it.
- **Projects saved with earlier helper manifests** keep their stored properties as they were
  saved: EffectCraft doesn't add parameters a newer manifest has (they read as 0 / off / the
  first option, not as the manifest default) nor drop ones it lost. Reconciling a loaded
  instance with the registered manifest (add missing parameters at their defaults) would let a
  project pick up a helper's new parameters without re-applying the effect.
