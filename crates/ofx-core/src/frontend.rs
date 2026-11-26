//! The app on the other side: what the host asks it while a request is handled. Each app
//! (FilmCraft, EffectCraft…) has a thin protocol front-end implementing [`Frontend`]; plug-in
//! callbacks reach it through [`with_frontend`], which the front-end wraps around each request.
//!
//! The front-end is borrowed for the request only (an app's render callbacks usually live on its
//! stack), so the pointer kept while it runs has its lifetime erased: this module is FFI plumbing
//! like the suites and opts into `unsafe` for that alone.

#![allow(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use ofx_protocol::{ImageDesc, ParamValue, ProgressEvent};

use crate::objects::lock;

/// A frame the app sent on demand ([`Frontend::frame`]).
pub enum Frame {
    /// In memory the host maps itself (FilmCraft's shared memory).
    Desc(ImageDesc),
    /// Pixels handed over: premultiplied RGBA `f32`, rows bottom-up, tightly packed, covering
    /// `bounds` (`[x1, y1, x2, y2]` in pixels).
    Pixels { bounds: [i32; 4], pixels: Vec<u8> },
}

/// What the host may ask the app in the middle of a request.
pub trait Frontend {
    /// `clip` at OFX time `time` (a temporal plug-in asking for a frame the request didn't
    /// bring). `None` when the app can't give it.
    fn frame(&mut self, clip: &str, time: f64) -> Option<Frame>;
    /// The app's values of the animated parameters at `times` (OFX time), one map per time, by
    /// OFX name. `None` when it can't answer.
    fn params(&mut self, times: &[f64]) -> Option<Vec<BTreeMap<String, ParamValue>>>;
    /// A plug-in's question during a button press: whether the user said yes.
    fn question(&mut self, _text: &str) -> bool {
        false
    }
    /// The plug-in's progress: whether the user cancelled (`None` when the app can't be told).
    fn progress(&mut self, _ev: ProgressEvent) -> Option<bool> {
        None
    }
}

struct FrontendPtr(*mut (dyn Frontend + 'static));
// SAFETY: the pointer is only dereferenced under `FRONTEND`'s lock, so calls from plug-in threads
// are serialised, and `with_frontend` keeps the front-end alive (its own thread is inside `body`,
// waiting for the plug-in) until the pointer is cleared.
unsafe impl Send for FrontendPtr {}

static FRONTEND: Mutex<Option<FrontendPtr>> = Mutex::new(None);

/// Runs `body` with `frontend` answering the host's questions. Requests don't nest: a call
/// inside another's `body` replaces the outer front-end until it returns, then restores it.
pub fn with_frontend<R>(frontend: &mut dyn Frontend, body: impl FnOnce() -> R) -> R {
    let ptr: *mut (dyn Frontend + '_) = frontend;
    // SAFETY: only the lifetime is erased; `Restore` puts the previous pointer back before
    // `frontend` goes out of scope, also when `body` unwinds.
    let ptr: *mut (dyn Frontend + 'static) = unsafe { std::mem::transmute(ptr) };
    let previous = lock(&FRONTEND).replace(FrontendPtr(ptr));
    struct Restore(Option<FrontendPtr>);
    impl Drop for Restore {
        fn drop(&mut self) {
            *lock(&FRONTEND) = self.0.take();
        }
    }
    let _restore = Restore(previous);
    body()
}

fn call<R>(f: impl FnOnce(&mut dyn Frontend) -> R) -> Option<R> {
    let guard = lock(&FRONTEND);
    let p = guard.as_ref()?;
    // SAFETY: set by `with_frontend`, which outlives this call (see `FrontendPtr`); the lock is
    // held for the whole call.
    Some(f(unsafe { &mut *p.0 }))
}

/// [`Frontend::frame`] of the current front-end.
pub fn ask_frame(clip: &str, time: f64) -> Option<Frame> {
    call(|f| f.frame(clip, time)).flatten()
}

/// [`Frontend::params`] of the current front-end.
pub fn ask_params(times: &[f64]) -> Option<Vec<BTreeMap<String, ParamValue>>> {
    if times.is_empty() || times.len() > ofx_protocol::MAX_PARAM_TIMES {
        return None;
    }
    call(|f| f.params(times)).flatten()
}

/// [`Frontend::question`] of the current front-end (`false` without one).
pub fn ask_question(text: &str) -> bool {
    call(|f| f.question(text)).unwrap_or(false)
}

/// [`Frontend::progress`] of the current front-end.
pub fn ask_progress(ev: ProgressEvent) -> Option<bool> {
    call(|f| f.progress(ev)).flatten()
}
