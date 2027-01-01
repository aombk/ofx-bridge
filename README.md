# ofx-bridge

OpenFX (OFX) image-effect plug-ins in [EffectCraft](https://github.com/storytold/effectcraft),
as a third-party add-on: **`effectcraft-helper-ofx`**, an *external effect helper* that speaks
EffectCraft's helper protocol (version 1, `docs/external-helpers.md` in EffectCraft) and hosts
OFX plug-ins outside EffectCraft, each binary in a worker process of its own. Nothing in EffectCraft changes; it is not part of EffectCraft
and isn't supported by its maintainers or by any plug-in vendor.

Status: early, tested only on Windows 10 with an NVIDIA RTX 4060 Ti. With EffectCraft 0.27.0,
`effectcraft-cli` lists the installed plug-ins and renders ia lineGen, ia pixelCam and Dehancer Pro
at their defaults; the detailed results below are from late-November 2026 builds. Reports from Linux and
macOS are welcome.

The OFX host itself was written for FilmCraft (`apps/filmcraft-ofx-host` on a local `ofx-hosting`
branch, not in upstream FilmCraft), and moved here as a library, **`ofx-core`**, with a thin protocol front-end per app:

```
EffectCraft ──(pipe: JSON lines)──▶ effectcraft-helper-ofx ──(pipe, same protocol)──▶ worker: effectcraft-helper-ofx --ofx-worker A.ofx ──▶ ofx-core ──▶ A.ofx
     │                               (router: describes,     ──(pipe)──▶ worker … B.ofx ──▶ ofx-core ──▶ B.ofx
     │                                loads no plug-in)                       │                  └─▶ CUDA / OpenCL / OpenGL
     └───────────────(frame exchange file: f32 RGBA, read and written by the workers)───────┘
FilmCraft ──(its own protocol, shared memory, GPU memory)──▶ filmcraft-ofx-host ──▶ ofx-core
```

The process EffectCraft starts (the **router**) finds and describes plug-ins but never loads one.
Each OFX binary runs in a **worker**: the same program started as `--ofx-worker <binary>`,
speaking the same protocol. The router passes each `render` / `padding` to the effect's worker
and relays its questions (`input_at`, `layer_input`, `params_at`) and EffectCraft's answers;
pixels don't pass through the router, the worker reads and writes the exchange file itself at
the offsets EffectCraft names. A worker is started when one of its binary's effects first renders.

## Install

### Into an installed EffectCraft (Windows)

1. Get the package: `.\package.ps1` (PowerShell 7 or Windows PowerShell; Rust 1.99 or newer and
   the Visual Studio C++ build tools) builds release and writes
   `dist\effectcraft-helper-ofx-<version>-windows-x64.zip` with the program, this README, the
   licences and `NOTICE`, and `….zip.sha256` beside it. Check a zip you were given:
   `Get-FileHash -Algorithm SHA256 <zip>` must match the `.sha256` file (or `sha256sum -c`).
2. Unzip it and copy **`effectcraft-helper-ofx.exe`** into **`%APPDATA%\EffectCraft\helpers`**
   (create `helpers`): EffectCraft's settings folder, `C:\Users\<you>\AppData\Roaming\EffectCraft`.
   No administrator rights needed. Checked with EffectCraft `225ab2f0`: Scan for Effect Helpers
   found and ran `%APPDATA%\EffectCraft\helpers\effectcraft-helper-ofx.exe`, and the helper keeps
   its own files in the same settings folder.
   - Portable EffectCraft (`portable.txt` next to `effectcraft.exe`): `EffectCraftData\helpers`
     next to `effectcraft.exe`. `EFFECTCRAFT_CONFIG_DIR` moves the settings folder, and its
     `helpers` with it.
   - Also searched: `helpers` next to `effectcraft.exe`, and the folders in
     `EFFECTCRAFT_HELPER_PATH`.
   - macOS `~/Library/Application Support/EffectCraft/helpers`, Linux
     `$XDG_CONFIG_HOME/effectcraft/helpers` (EffectCraft's documented settings folders; not
     packaged or checked here: build from source).
3. Install your plug-ins' OFX versions with their installers (Windows:
   `C:\Program Files\Common Files\OFX\Plugins`; macOS `/Library/OFX/Plugins`; Linux
   `/usr/OFX/Plugins`). Other folders: `OFX_PLUGIN_PATH` / `EFFECTCRAFT_OFX_PATH`, or
   Effect ▸ Load Plug-ins Through Helper….
4. In EffectCraft, **Effect ▸ Scan for Effect Helpers** (or start it with `EFFECTCRAFT_HELPERS=1`).
   The effects appear in Effects & Presets under **OpenFX: _vendor_**, with ids `ofx.<OFX
   identifier>`.

**Update:** quit EffectCraft (a running helper keeps its program in use), replace the `.exe`,
start EffectCraft and scan again. **Uninstall:** delete the `.exe`, and the helper's files in the
settings folder (`ofx-descriptions.json`, `ofx-helper.json`, `ofx-helper.log`, below).

### From source

`cargo build --release` → `target/release/effectcraft-helper-ofx(.exe)`; put it where step 2
says.

`effectcraft-helper-ofx --list` prints the effects it finds; `--describe <binary>` prints one
binary's description as JSON.

### Settings and files

The helper keeps its files in the folder EffectCraft gives it (`EFFECTCRAFT_HELPER_STATE_DIR`):

| File | What |
|---|---|
| `ofx-descriptions.json` | Each binary's description, by path, size and modification time. Each new or changed binary is described once in a throw-away copy of the helper, so a plug-in that crashes or hangs while it loads costs only its own effects. |
| `ofx-helper.json` | `{"folders": [...], "standard_folder": true, "gpu": "cuda,opencl,opengl"}`: folders handed over with Load Plug-ins Through Helper (searched again at every launch), whether the standard folder is searched, and the GPU APIs plug-ins may use (`cpu`: none). |
| `ofx-helper.log` | Warnings and errors of the helper and its workers (plug-in error messages, crashes, parameters left out), always written: EffectCraft logs a helper's output at info level, which `effectcraft-cli` hides unless `RUST_LOG=info`. Started again past 4 MB (`ofx-helper.1.log`). |

| Variable | What |
|---|---|
| `EFFECTCRAFT_OFX_LINEAR=1` | The project uses Linearize Working Space: pixel values are linear light (see Colour). |
| `EFFECTCRAFT_OFX_PATH`, `OFX_PLUGIN_PATH` | More plug-in folders. |
| `OFX_GPU` | `cuda`, `opencl`, `opengl` (comma-separated) or `cpu`, as `gpu` above. |
| `EFFECTCRAFT_OFX_HOST_NAME` | The host name told to plug-ins (default `org.effectcraft.EffectCraft`), for plug-ins that only run in hosts they know. |
| `EFFECTCRAFT_OFX_RENDER_MODE` | `interactive` or `final`: what plug-ins are told about renders (below). Unset: final when `effectcraft-cli` started the helper, else interactive. |
| `EFFECTCRAFT_OFX_DEBUG=1` | Debug log on stderr (EffectCraft's log), with per-frame timings (images, inputs / uploads, plug-in, output / downloads, back into the frame; the router's round trip) and repeated plug-in messages; `trace`: also every property a plug-in reads or sets (to find out why one fails). |

**Interactive or final.** EffectCraft's protocol doesn't say whether a frame is for the viewer or
an export, but plug-ins choose quality by it (`kOfxImageEffectPropInteractiveRenderStatus`,
`…RenderQualityDraft`, `…SequentialRenderStatus`; ia pixelCam's Quality **Auto** uses its Render
samples only for final renders). The helper decides once, when EffectCraft starts it:
`EFFECTCRAFT_OFX_RENDER_MODE`, else **final** when the program that started it is
`effectcraft-cli` (it has no viewer: every frame it renders is output), else **interactive** (the
desktop app, its render queue included: start EffectCraft with `EFFECTCRAFT_OFX_RENDER_MODE=final`
for final-quality exports from the app). Interactive frames at reduced resolution (scale < 1) are
drafts; a final frame right after the one the same effect rendered last is sequential (the render
queue renders out of order, so this is rare). Checked with ia renderProbe through `effectcraft-cli`:
interactive 1/0/0, final 0/0/0 with sequential on frames in a row.

## What works

| OFX | In EffectCraft |
|---|---|
| Filter and General contexts | An effect on the layer (`Source` = the layer with its masks and the effects above). |
| Extra input clips (mattes, masks, backgrounds) | A **layer** parameter per clip, first in the list, named after the clip; the layer comes through `layer_input`, effects and masks applied, on the frame's grid. |
| Generator context | An effect that replaces the layer's pixels (put it on a solid). |
| Transition context | An effect with a **Transition To** layer parameter and the plug-in's own `Transition` (0–1) to animate: from this layer to that one (transparent when none is chosen), like EffectCraft's own transition effects. Id `ofx.<id>.transition` when the plug-in is also an effect. |
| Retimer context | An effect with **Speed (%)** and **Offset (frames)**: the plug-in makes the layer's frame at `time × speed + offset` (its `SourceTime`) from the frames around it. Id `ofx.<id>.retimer` when the plug-in is also an effect. |
| Temporal clip access | The frames a plug-in says it needs (`GetFramesNeeded`, up to 16 nearest) come through `input_at` before it renders; others it asks for while rendering are fetched on demand, also when making them needs other OpenFX effects (nested renders, below). |
| Values at other times (`getValueAtTime`, derivatives, integrals) | EffectCraft's own keyframes and expressions, through `params_at`. |
| Region of definition beyond the layer (glows, shadows) | `padding`: the frame grows by what the plug-in draws past the layer, up to half the layer per side (4096 px at most). |
| Parameters | double / integer → slider (integer: whole numbers; 2D / 3D: one slider per component), angle → angle, boolean → checkbox, choice → popup, 2D position and size (`XY` types) → point (only positions, `…Absolute`, are measured from the bottom as OFX does), 3D position (`XYZ`) → point3, RGB / RGBA → colour, string → text, custom → hidden text. **Secret** parameters (the plug-in's own state: ia glitch has 405) are all kept in **one** hidden parameter, `ofx_secret_state`, a JSON object `{"<OFX name>": value}` (scripts may set it). Group paths are set (`group`); groups and pages cost nothing. EffectCraft takes at most 1024 parameters: over that, hidden custom parameters go first, then separator buttons (`sep…`, or labels without letters), then the plug-in's last ones (never inputs or the state); a text parameter at the top, **⚠ N parameters not shown**, lists them, and so does the scan's `errors` (the plug-in keeps its own values for them). Keyframes, expressions and Effect Controls work as for any effect; a value that moves with its keyframes reaches the plug-in as a time change (`kOfxChangeTime`), only edits as user edits. |
| Push buttons | A checkbox **“<label> (toggle to press)”**: each change of its value (on or off) presses the button once, at the next render. A checkbox on at an effect's first render in a session presses once (toggled before the first render, or saved on: a reopened project presses it again, which redoes what the press did, as the plug-in's own values aren't saved). During the press the plug-in can read its input (a palette captured from the frame). |
| Values the plug-in sets itself (in reaction to an edit, from a button) | Kept in the helper while you don't change that parameter in EffectCraft (only changed values are sent). They aren't written to the project: the protocol has no way to (see [docs/effectcraft-protocol-requests.md](docs/effectcraft-protocol-requests.md)). Values a plug-in sets when created (ia glitch's random seed) give way to the project's, so a project renders the same in every session. |
| GPU (OFX 1.5 CUDA, OpenCL buffers, OpenGL) | Plug-ins that support one render on it: the helper uploads the frame from the exchange file and downloads the result. CUDA first, then OpenCL, then OpenGL (a plug-in that *needs* an API gets it). |
| Bit depths | Plug-ins that don't take float pictures get 8- / 16-bit / half pictures, converted by the helper. |
| Colour management (OFX 1.5) | See below. |
| Messages | Errors a plug-in posts during a failed render are part of EffectCraft's ⚠ message; all messages go to EffectCraft's log (each text once; errors and warnings also to `ofx-helper.log`). |

### Projects saved with an earlier helper

EffectCraft keeps an effect's properties as they were saved and sends only the ones the current
manifest has. A project saved before secret parameters were packed (or before the 1024 limit was
spent this way) still opens and renders the same (checked: ia glitch, `b_glitch_norand`, frame at
1.5 s identical with the old and the new helper): its old per-secret hidden properties are kept
in the file but no longer sent (they only ever held the plug-in's defaults, unless a script set
them: set them again in `ofx_secret_state`), and the packed state, missing there, is its default.
Parameters the new manifest adds (ia glitch's matte controls) aren't added to an effect loaded
from such a project, and read as 0 / off / the first option there rather than the plug-in's
default; apply the effect again to get them. The helper can't migrate this itself: it only ever
sees the manifest's values (see [docs/effectcraft-protocol-requests.md](docs/effectcraft-protocol-requests.md)).

### Checked in EffectCraft

EffectCraft `225ab2f0`, release build, Windows 10 / RTX 4060 Ti, helper installed in the settings
folder (`%APPDATA%\EffectCraft\helpers`), driven over its control channel (`effect.helpers.scan`,
`file.openDemoProject`, `effect.apply` on an adjustment layer over the demo comp, `prop.set`,
`render.frame` at 6 s, 960 × 540, compared with the frame without the effect;
`effect.plugins.list` for errors):

| Plug-in | Set | Result |
|---|---|---|
| Dehancer Pro 7.3.1 | defaults | renders on **CUDA**, film look and grain. Needed a host fix: it reads Resolve's `kOfxImageClipPropThumbnail`, and without it posted an error and passed the picture through. |
| greyscalelabs Nano 1.1.3 | defaults, Show Depth Map, Bypass, input B | **no crash any more, but the output is empty** (transparent; CUDA and CPU alike, no message posted). Host fix: its inputs are named `A` / `B`, not `Source`; it got no image and crashed (access violation reading 0x28), now `A` is the layer. The empty output is unexplained: the plug-in validates a licence (trial, network) and reads Resolve-only properties; it likely only works in Resolve. |
| Topaz Video AI: Enhance | AI model Proteus | renders (CPU path), picture unchanged: “Video AI for DaVinci Resolve requires an active license. Please login using the Topaz Video AI application” (in the log). Not logged in here. |
| Topaz Video AI: Frame Interpolation | Slow Motion 2× | the same (licence). |
| ia glitch | Block and VHS on | renders on **CUDA**, glitched |
| ia lineGen | defaults | renders on **CUDA**, lines drawn |
| ia pixelCam | defaults | renders on **CUDA**, pixel-camera zoom |
| Frischluft Out Of Focus | defaults | renders (CPU path); trial watermark |
| DaVinci Resolve OpenFX Renderer | defaults | **fails**: “render failed (out of memory): Resolve Plugin start process failed 2 command "…\DaVinci Resolve\Resolve.exe" -plugin …”. It renders by starting Resolve itself; Resolve isn't installed here (only `Resolve.exe.BAK`). |
| Red Giant Magic Bullet Looks | defaults | renders (CPU path), unchanged: the look is empty; a look is built in the Looks window, which a parameter can't open here. |
| Red Giant Cosmo II | Skin Sample (the demo's blue), Show Selection | renders (CPU path), shows the selection. With defaults it changes nothing: its skin sample is black and the demo has no skin. |
| Red Giant Magic Bullet Film | Vignette 60 | renders (CPU path), film look and vignette |
| Red Giant Renoiser | Grain Amount 100 | renders (CPU path), grain |

Earlier (EffectCraft `ff41f29c`): String Theory Caustic Light and ia pixelArt render on CUDA, Red
Giant Mojo II and Frischluft Depth Of Field (trial watermark) on the CPU, the OpenFX SDK's Invert
loaded while the app ran. Nano crashing its worker in the first run showed the crash containment
at work: three renders failed with the crash's location, ia glitch rendered right after in the
same helper, and EffectCraft never restarted the helper. Red Giant Universe and Neat Video list no
plug-ins (they accept only hosts they know; `EFFECTCRAFT_OFX_HOST_NAME` exists for that, but using
another product's host name is the user's call).

### Colour

EffectCraft's frames are premultiplied RGBA `f32` in the project's working values. A default
project is not colour managed: its values are display-referred, **sRGB-encoded** (Rec. 709
primaries). With Project Settings ▸ Linearize Working Space they are **linear light**. The helper
protocol doesn't say which, so the helper assumes the default; set `EFFECTCRAFT_OFX_LINEAR=1` when
your project is linear.

- Plug-ins **without** colour management get the working values unchanged (like an editing
  host's sRGB-encoded timeline values, which these plug-ins are tuned on).
- Plug-ins **with** OFX 1.5 colour management are offered the native config's **Core** style
  (Basic to Basic-only plug-ins; none to plug-ins listing only configs other than
  `ofx-native-v1.5_aces-v1.3_ocio-v2.3`). Each input is sent in the first colourspace of the
  plug-in's preferences the helper can make — sRGB-encoded (`srgb_tx`, `srgb_display`,
  `ofx_display_sdr`…), linear (`lin_rec709_srgb`, `ofx_scene_linear`, `scene_linear`…) or raw —
  else in the working values, named as such; the display is `srgb_display`
  (`ofx_display_sdr` in Basic). The output is converted back from the colourspace the plug-in
  says it produced.

### Hot install

- **Describe and load rescan** the plug-in folders; a new or changed binary is described then.
- **New plug-ins while EffectCraft runs:** Effect ▸ **Load Plug-ins Through Helper…** and pick the
  plug-in or its folder (or the whole OFX folder): the helper answers with the effects that are
  new, and EffectCraft registers them at once. Picked folders are remembered for the next launch.
  Checked in EffectCraft: loading `SupportInvert.ofx.bundle` while the app ran registered
  `ofx.net.sf.openfx.invertPlugin` in 0.9 s, and it applied and rendered at once.
- Effect ▸ Scan for Effect Helpers does **not** pick up new plug-ins while the helper runs:
  EffectCraft doesn't start a running helper again (checked: the second scan starts nothing and
  loads nothing). After a restart of the helper (EffectCraft restarts it when the helper itself fails)
  EffectCraft re-describes it but registers nothing new from that; a Load (which lists every
  effect the folders hold) does, and the next launch does.
- An **updated** binary is described again, but a binary already loaded into its worker stays
  loaded until that worker or the helper restarts (OFX binaries can't be unloaded safely); removed
  plug-ins' effects stay registered until EffectCraft restarts (EffectCraft can't unregister
  effects).

## What doesn't work (and why)

What EffectCraft's helper protocol can't carry, compared with FilmCraft's own integration:

| | FilmCraft (`filmcraft-ofx-host`) | EffectCraft (`effectcraft-helper-ofx`) |
|---|---|---|
| Overlays (on-screen controls, OFX interacts, Draw Suite, OpenGL) | drawn on the Program monitor, interactive | **not possible**: the protocol has no drawing or pointer events. Position parameters still get EffectCraft's own point handles. |
| Parameter interacts (custom controls in Effect Controls) | canvas under the row | **not possible**; the parameter's value is shown if it has a type EffectCraft shows. |
| Parametric parameters (curves) | curve editor, animated | **not shown**: no curve type in plug-in API 2; the plug-in's default curve applies. |
| Custom parameters | read-only text | hidden text (kept with the project, not editable). |
| Groups and pages | twirls / pages | flat list; the group path is set (informational in API 2). |
| Push buttons | buttons, plug-in dialogs, questions | checkbox that presses once per change; a plug-in's questions are answered No; a dialog it opens is its own window and blocks the render until it closes (EffectCraft's render timeout applies). |
| Values and keyframes a plug-in sets | written to the project (undoable) | **kept in the helper only** (the protocol can't change EffectCraft's values); lost when the helper restarts. What EffectCraft would need: [docs/effectcraft-protocol-requests.md](docs/effectcraft-protocol-requests.md). |
| Live parameter state (disable / hide / relabel, changing choice options) | follows the plug-in | **not possible**: a manifest is fixed when it is registered. |
| Keyframe times (`getNumKeys`, `getKeyTime`) | exact | none (EffectCraft doesn't send them); values at other times are exact. |
| Progress bars, cancel | Events panel, cancel | log only. |
| GPU zero-copy (plug-in renders straight from the compositor's GPU memory) | yes (Vulkan / DX12 export, CUDA / OpenCL / OpenGL import) | **no**: pixels travel through the CPU exchange file; GPU plug-ins render from a pinned upload (cost below; what EffectCraft would need: [docs/gpu-sharing-proposal.md](docs/gpu-sharing-proposal.md)). |
| Colour | the sequence's working space, many colourspaces converted | sRGB-encoded or linear Rec. 709 only, chosen by an environment variable (the protocol doesn't carry the project's colour settings). |
| Pixel aspect, fields | anamorphic media, progressive | square pixels, progressive. |
| Crash isolation | one helper process per binary | **the same**: one worker process per binary. A plug-in that crashes (or exits, or hangs past 90 % of `EFFECTCRAFT_HELPER_TIMEOUT`) fails that render with an `error` (⚠ on the effect, “the plug-in's worker process (X.ofx) failed: it crashed with 0xC0000005 (access violation) in X.ofx+0x32D50 reading 0x28…”, with a stack trace in EffectCraft's log); the next render starts a new worker, and every other effect keeps rendering; EffectCraft never sees the helper stop, so it doesn't restart it or turn the effect off. A binary that crashes 3 times in a row is left alone for 30 s. What a plug-in set itself (values, see above) is lost with its worker. Describing is isolated per binary too. |
| Nested renders | — | **work**: a frame a plug-in asks for during its render whose layer has another OpenFX effect (same plug-in or not) is rendered by another worker while the first waits (the protocol's nested `render`, up to 16 deep; a binary gets a second worker for that, which ends after 5 idle minutes). |
| Transitions between two clips | transition at a cut | an effect on the outgoing layer with a target layer, animated by hand. |
| Retimers | follow the clip's speed and time remapping | speed and offset parameters (EffectCraft's time remapping of the layer applies before the effect). |

### GPU cost

The protocol moves pixels through a file. Workers **map** it and render the frame in place (no
read and write-back of each frame); the frame's OFX copy (rows flipped) and the output go through
a shared memory region of the worker's own, the same pages every frame, **pinned** for CUDA, so
uploads and downloads are DMA; device buffers are pooled. Per 1080p frame through
`effectcraft-cli` (RTX 4060 Ti, release build, the router's round trip per request, median of 12
frames; `EFFECTCRAFT_OFX_DEBUG=1` prints the stages):

| | before (`serve`'s copies, pageable uploads) | now | now: flip in / upload / plug-in + download / flip out |
|---|---|---|---|
| ia pixelCam, Preview 16 samples | ≈ 123 ms | ≈ 26 ms | 5 / 5.5 / 10 / 5 |
| ia pixelCam, Render 256 samples | ≈ 162 ms | ≈ 79 ms | 4 / 5.5 / 63 / 4 |
| ia glitch, Block + VHS + Time | ≈ 166 ms | ≈ 33 ms | 10 / 8 / 9 / 6 |
| ia lineGen, defaults | ≈ 96 ms | ≈ 29 ms | 5 / 6 / 11 / 4 |
| OpenFX SDK GPUGain (`protocol_gpu` test, debug build) | ≈ 120–165 ms | ≈ 20 ms (CPU path ≈ 12 ms) | |

What's left on the helper's side is two CPU copies (rows into OFX order and back) and two PCIe
copies; EffectCraft's own side (reading the frame back from its compositor, writing and reading
the file) comes on top. Copies are synchronous: v1 never says which frame comes next, so there is
nothing to prefetch. True zero-copy needs EffectCraft to share GPU memory:
[docs/gpu-sharing-proposal.md](docs/gpu-sharing-proposal.md).

## Layout

| Path | What |
|---|---|
| `crates/ofx-core` | The OFX host as a library (from FilmCraft): suites, properties, parameters, CUDA / OpenCL / OpenGL, colour management, overlays, depth conversion. `frontend::Frontend` is what an app answers during a request; `Host` is the API. |
| `crates/ofx-protocol` | The core's data model, which is FilmCraft's helper protocol (`PluginInfo`, `RenderRequest`, …). |
| `apps/effectcraft-helper-ofx` | EffectCraft's front-end: the helper program. `router.rs` (the process EffectCraft talks to: workers, crashes, nested renders), `catalog.rs` (finding and describing binaries), `params.rs` (OFX parameters ⇄ plug-in API 2), `effect.rs` (a worker's instances, padding, renders), `wserve.rs` (a worker's side of the protocol, the exchange file mapped), `mode.rs` (interactive or final renders), `pixels.rs`, `colour.rs`. `tests/plugins/ec_worker_test.cpp`: a test plug-in that crashes, hangs, reads other frames on demand, and reports its render status, change reasons and button presses. `docs/`: what EffectCraft's protocol would need (write-back, render status, log levels, GPU frames). |
| `package.ps1`, `NOTICE`, `licenses/` | The Windows package (see Install) and the third-party notices it carries. `tools/build-test-plugin.ps1`: this repository's test plug-in. |
| `apps/filmcraft-ofx-host` | FilmCraft's front-end on the same core: the `filmcraft-ofx-host` program FilmCraft runs, behaving as on FilmCraft's branch. |

### Moving FilmCraft to the shared core

FilmCraft's branch keeps its own copy for now. To switch it:

1. In FilmCraft's workspace, depend on this repository's crates by git (pinned rev):
   `ofx-protocol` in place of `crates/ofx-protocol` (rename the import `filmcraft_ofx_protocol`
   → `ofx_protocol`, or keep the old name with `package = "ofx-protocol"`), and
   `filmcraft-ofx-host` built from `apps/filmcraft-ofx-host` here (or keep the app in FilmCraft:
   it is `main.rs`, `io.rs` and `parent.rs` on top of `ofx-core`).
2. Delete FilmCraft's `apps/filmcraft-ofx-host/src/{animation,cuda,depth,device,draw,ffi,gl,handles,host,objects,opencl,props,region,shm,stdio,suites}.rs`
   and `crates/ofx-protocol`.
3. Differences from FilmCraft's copy (commit `729812f`): `crate::io` calls are
   `ofx_core::frontend` calls (`io::Pipe` implements `Frontend`; `main` wraps each request in
   `with_frontend`), a `Host` may load several binaries, `Host::set_values_at_any_time`,
   `Host::with_gpu_spec`, `set_identity` (FilmCraft sets `org.filmcraft.FilmCraft`) and `OFX_GPU`
   besides `FILMCRAFT_OFX_GPU`. FilmCraft's behaviour is unchanged.
4. Changes to the host are then made here, once, for both apps.

## Tests

```sh
cargo test -- --test-threads=1          # GPU tests run one at a time
```

- Unit tests: the parameter mapping, pixel layout, colour conversions, frames needed.
- `apps/effectcraft-helper-ofx/tests/it`: end to end through **EffectCraft's own helper host**
  (`effectcraft_helper_host::scan_paths`, `plugin(id).render_v2`, as EffectCraft runs it) and the
  real helper with the OpenFX SDK examples and FilmCraft's test plug-ins: CPU filter (8-bit
  conversion), parameters, padding from the region of definition, transition to a chosen layer,
  retimer from the frames around the source time, generator and its button, values at other
  times through `params_at`, colour preferences, GPU (CUDA) against CPU, a plug-in crashing its
  worker while other effects keep rendering, frames fetched mid-render through the same plug-in,
  another binary, and three levels deep; and the raw protocol (hello, version check,
  describe, load, errors, ping, shutdown, renders through an exchange file, a hung plug-in
  stopped before EffectCraft's timeout).
- Most of the test plug-ins are built by that FilmCraft branch, which isn't public yet, so the
  end-to-end tests can't run from this repository alone (the unit tests can):
  `cargo xtask ofx-test-plugins --out <dir>` there, then
  `OFX_BRIDGE_TEST_PLUGINS=<dir>` (default `../test-plugins` next to this repository). This
  repository's own test plug-in (`EcWorkerTest`) goes into the same folder:
  `tools\build-test-plugin.ps1` (MSVC; the OpenFX SDK's `include` folder, default
  `../third_party/openfx/include`, or `-OfxInclude`).

## License and attributions

MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`), as FilmCraft's code it comes from
(Copyright (c) 2026 ArtCraft Team and the FilmCraft contributors).

- **OpenFX** 1.5 headers (`ofxCore.h`, `ofxImageEffect.h`, `ofxParam.h`, `ofxProperty.h`,
  `ofxInteract.h`, `ofxDrawSuite.h`, `ofxGPURender.h`, `ofxColour.h`, `ofxKeySyms.h` and the other
  suite headers; https://github.com/AcademySoftwareFoundation/openfx): the C structs, suite
  layouts and the action, property, status and key-symbol names and values are transcribed by
  hand in `crates/ofx-core` — Copyright (c) 2025, OpenFX and contributors to the OpenFX project.
  **BSD-3-Clause**, see `LICENSE-OpenFX.txt`.
- **Khronos** OpenGL API Registry (`gl.xml`) and OpenCL headers (`CL/cl.h`, `CL/cl_ext.h`): the
  entry points and constants in `crates/ofx-core/src/gl.rs` and `opencl.rs` — Copyright The
  Khronos Group Inc. **Apache-2.0**, see `LICENSE-APACHE`.
- The CUDA driver API and WGL entry points are declared from their public signatures; drivers are
  loaded at run time and no NVIDIA or Microsoft code or header is included.
- **EffectCraft**'s `effectcraft-helper-host` and `effectcraft-effects` crates (MIT OR
  Apache-2.0) are git dependencies, pinned to the revision tested (`225ab2f0`).
- No plug-in is bundled. Nothing is copied from the unofficial
  [ec-extension-ofx](https://github.com/glumbis/ec-extension-ofx) (read for its lessons only:
  describing binaries apart, remembering load paths).
