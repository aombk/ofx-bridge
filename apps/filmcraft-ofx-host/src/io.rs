//! The protocol streams, shared by the request loop and by plug-in callbacks that need a frame
//! FilmCraft didn't send ([`ask_frame`]): a temporal plug-in asks during its render, the helper
//! sends `NeedFrame` and reads FilmCraft's `Frame` answer before the render goes on.

use std::fs::File;
use std::io::{BufReader, BufWriter, Stdin};
use std::sync::Mutex;

use std::collections::BTreeMap;

use ofx_core::objects::lock;
use ofx_protocol::{ImageDesc, MAX_PARAM_TIMES, Message, ParamValue, ProgressEvent, Request, Response, WireError, read_message, write_message};

/// FilmCraft at the other end of the pipe, as the core's [`ofx_core::Frontend`].
pub struct Pipe;

impl ofx_core::Frontend for Pipe {
    fn frame(&mut self, clip: &str, time: f64) -> Option<ofx_core::Frame> {
        ask_frame(clip, time).map(ofx_core::Frame::Desc)
    }
    fn params(&mut self, times: &[f64]) -> Option<Vec<BTreeMap<String, ParamValue>>> {
        ask_params(times)
    }
    fn question(&mut self, text: &str) -> bool {
        ask_question(text)
    }
    fn progress(&mut self, ev: ProgressEvent) -> Option<bool> {
        ask_progress(ev)
    }
}

struct Io {
    input: BufReader<Stdin>,
    output: BufWriter<File>,
}

static IO: Mutex<Option<Io>> = Mutex::new(None);

pub fn install(input: BufReader<Stdin>, output: BufWriter<File>) {
    *lock(&IO) = Some(Io { input, output });
}

pub fn read() -> Result<Message<Request>, WireError> {
    match lock(&IO).as_mut() {
        Some(io) => read_message(&mut io.input),
        None => Err(WireError::Closed),
    }
}

pub fn write(resp: &Response, blobs: &[&[u8]]) -> Result<(), WireError> {
    match lock(&IO).as_mut() {
        Some(io) => write_message(&mut io.output, resp, blobs),
        None => Err(WireError::Closed),
    }
}

/// Asks FilmCraft for `clip` at `time` in the middle of a render. `None` when it can't (or the
/// answer isn't a frame, which is logged).
pub fn ask_frame(clip: &str, time: f64) -> Option<ImageDesc> {
    let mut guard = lock(&IO);
    let io = guard.as_mut()?;
    write_message(&mut io.output, &Response::NeedFrame { clip: clip.to_string(), time }, &[]).ok()?;
    match read_message::<Request, _>(&mut io.input) {
        Ok(Message { header: Request::Frame { image }, .. }) => image,
        Ok(other) => {
            log::error!("expected a frame, got {:?}", other.header);
            None
        }
        Err(e) => {
            log::error!("reading a frame: {e}");
            None
        }
    }
}

/// Asks FilmCraft for its values of the animated parameters at `times` (OFX time, at most
/// [`MAX_PARAM_TIMES`]) in the middle of a request. One map per time, in order; `None` when it
/// can't answer.
pub fn ask_params(times: &[f64]) -> Option<Vec<BTreeMap<String, ParamValue>>> {
    if times.is_empty() || times.len() > MAX_PARAM_TIMES {
        return None;
    }
    let mut guard = lock(&IO);
    let io = guard.as_mut()?;
    write_message(&mut io.output, &Response::NeedParams { times: times.to_vec() }, &[]).ok()?;
    match read_message::<Request, _>(&mut io.input) {
        Ok(Message { header: Request::Params { values }, .. }) => Some(values),
        Ok(other) => {
            log::error!("expected parameter values, got {:?}", other.header);
            None
        }
        Err(e) => {
            log::error!("reading parameter values: {e}");
            None
        }
    }
}

/// Asks FilmCraft the plug-in's question during a button press: whether the user said yes
/// (`false` when FilmCraft can't answer).
pub fn ask_question(text: &str) -> bool {
    let mut guard = lock(&IO);
    let Some(io) = guard.as_mut() else { return false };
    if write_message(&mut io.output, &Response::Ask { text: text.to_string() }, &[]).is_err() {
        return false;
    }
    match read_message::<Request, _>(&mut io.input) {
        Ok(Message { header: Request::Answer { yes }, .. }) => yes,
        Ok(other) => {
            log::error!("expected an answer, got {:?}", other.header);
            false
        }
        Err(e) => {
            log::error!("reading an answer: {e}");
            false
        }
    }
}

/// Tells FilmCraft about the plug-in's progress: whether the user cancelled (`None` when
/// FilmCraft can't be told).
pub fn ask_progress(ev: ProgressEvent) -> Option<bool> {
    let mut guard = lock(&IO);
    let io = guard.as_mut()?;
    write_message(&mut io.output, &Response::Progress(ev), &[]).ok()?;
    match read_message::<Request, _>(&mut io.input) {
        Ok(Message { header: Request::ProgressReply { cancel }, .. }) => Some(cancel),
        Ok(other) => {
            log::error!("expected a progress reply, got {:?}", other.header);
            None
        }
        Err(e) => {
            log::error!("reading a progress reply: {e}");
            None
        }
    }
}
