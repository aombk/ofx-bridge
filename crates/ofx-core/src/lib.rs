//! `ofx-core`: an OpenFX 1.5 image-effect plug-in host as a library.
//!
//! It loads plug-in binaries, describes their plug-ins ([`ofx_protocol::PluginInfo`]), creates
//! instances and renders them ([`host::Host`]) with the OFX suites (property, parameter, image
//! effect, memory, multithread, message, progress, time line, interact, Draw Suite, OpenGL
//! render), CUDA, OpenCL and OpenGL rendering, colour management (OFX 1.5) and conversion to the
//! bit depth a plug-in renders at. Its vocabulary is [`ofx_protocol`]: requests and answers are
//! the messages of FilmCraft's helper protocol, used here as plain data.
//!
//! An app reaches it through a thin protocol front-end of its own (a helper program): FilmCraft's
//! `filmcraft-ofx-host`, EffectCraft's `effectcraft-helper-ofx`. The front-end turns the app's
//! requests into [`host::Host`] calls and answers the host's questions during a request (frames
//! at other times, parameter values at other times, a plug-in's question, progress) through
//! [`frontend::Frontend`].
//!
//! Plug-ins are third-party native code that may print to stdout, crash or hang: the front-end
//! runs in a process of its own, so that costs the app a frame and a restart of the helper,
//! never its session. `unsafe` is confined to the FFI modules (`#![allow(unsafe_code)]` in each),
//! every block with a `// SAFETY:` comment, and every suite function runs under [`guard`] so no
//! panic unwinds into a plug-in.

// Host objects are boxed on purpose: their addresses are the handles plug-ins hold, so they must
// not move when the collections holding them grow. OFX constants keep their C names.
#![allow(clippy::vec_box, clippy::boxed_local, non_upper_case_globals)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable))]

mod animation;
pub mod crash;
mod cuda;
pub mod depth;
mod device;
mod draw;
mod ffi;
pub mod frontend;
mod gl;
mod handles;
pub mod host;
pub mod objects;
mod opencl;
mod props;
pub mod region;
pub mod shm;
pub mod stdio;
pub mod suites;

use std::panic::{AssertUnwindSafe, catch_unwind};

pub use frontend::{Frame, Frontend, with_frontend};
pub use host::Host;
pub use suites::{Identity, set_identity};

use crate::ffi::{OfxStatus, kOfxStatErrUnknown};

/// Runs a suite function body; a panic becomes `kOfxStatErrUnknown` instead of unwinding into C.
pub fn guard(f: impl FnOnce() -> OfxStatus) -> OfxStatus {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(kOfxStatErrUnknown)
}
