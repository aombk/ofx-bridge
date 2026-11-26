//! `filmcraft-ofx-host`: FilmCraft's OpenFX plug-in host, as a front-end of the shared OFX core
//! ([`ofx_core`]).
//!
//! FilmCraft starts one of these per plug-in binary and talks to it over stdin / stdout with
//! [`ofx_protocol`] messages. Plug-ins are third-party native code that may print to
//! stdout, crash or hang; in here that costs FilmCraft a frame and a restart of this process,
//! never the session (FilmCraft's ADR 0002).
//!
//! `filmcraft-ofx-host --describe <binary>` prints the description as JSON and exits, for
//! debugging a plug-in by hand.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable))]

mod io;
mod parent;

use std::panic::{AssertUnwindSafe, catch_unwind};

use ofx_core::{host, objects, stdio, suites};
use ofx_protocol::{ImageMemory, PROTOCOL_VERSION, Request, Response, WireError};

struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.level() <= log::max_level()
    }
    fn log(&self, r: &log::Record<'_>) {
        eprintln!("[ofx-host {}] {}", r.level(), r.args());
    }
    fn flush(&self) {}
}

/// Who the host says it is to plug-ins. Some plug-ins only run in hosts they know;
/// `FILMCRAFT_OFX_HOST_NAME` lets a user try one under another host's name.
fn identity() -> ofx_core::Identity {
    let name = std::env::var("FILMCRAFT_OFX_HOST_NAME").unwrap_or_else(|_| "org.filmcraft.FilmCraft".into());
    ofx_core::Identity { name, label: "FilmCraft".into(), version: env!("CARGO_PKG_VERSION").into() }
}

fn main() {
    let _ = log::set_logger(&StderrLog);
    ofx_core::set_identity(identity());
    log::set_max_level(if std::env::var_os("FILMCRAFT_OFX_DEBUG").is_some() { log::LevelFilter::Debug } else { log::LevelFilter::Info });
    let args: Vec<String> = std::env::args().collect();
    if let (Some("--describe"), Some(binary)) = (args.get(1).map(String::as_str), args.get(2)) {
        stdio::fast_exit(describe_to_stdout(binary));
    }
    // Keep stdout for the protocol; whatever the plug-ins print goes to stderr.
    match stdio::protocol_streams() {
        Ok((input, output)) => io::install(input, output),
        Err(e) => {
            log::error!("can't set up the protocol pipes: {e}");
            stdio::fast_exit(2);
        }
    };
    parent::watch();
    let mut host = host::Host::new();
    loop {
        let msg = match io::read() {
            Ok(m) => m,
            Err(WireError::Closed) => break,
            Err(e) => {
                log::error!("bad request: {e}");
                break;
            }
        };
        let shutdown = matches!(msg.header, Request::Shutdown);
        // a user is there to answer questions (and the time line moves) only during a button press
        suites::begin_request(matches!(msg.header, Request::PressButton { .. }));
        let (response, blob) = catch_unwind(AssertUnwindSafe(|| ofx_core::with_frontend(&mut io::Pipe, || handle(&mut host, msg.header, &msg.blobs))))
            .unwrap_or_else(|_| (Response::Error { message: "the helper panicked".into() }, Vec::new()));
        suites::end_request();
        let blobs: Vec<&[u8]> = if blob.is_empty() { Vec::new() } else { vec![blob.as_slice()] };
        parent::hide_console();
        if let Err(e) = io::write(&response, &blobs) {
            log::error!("can't answer: {e}");
            break;
        }
        if shutdown {
            break;
        }
    }
    host.shutdown();
    stdio::fast_exit(0);
}

fn handle(host: &mut host::Host, req: Request, blobs: &[Vec<u8>]) -> (Response, Vec<u8>) {
    let err = |message: String| (Response::Error { message }, Vec::new());
    match req {
        Request::Hello { protocol } if protocol == PROTOCOL_VERSION => (
            Response::Hello {
                protocol: PROTOCOL_VERSION,
                host: format!("filmcraft-ofx-host {}", env!("CARGO_PKG_VERSION")),
                gpu: host.gpu_apis(),
                gpu_import: host.gpu_import(),
            },
            Vec::new(),
        ),
        Request::Hello { protocol } => err(format!("protocol {protocol} asked for, this helper speaks {PROTOCOL_VERSION}")),
        Request::Describe { binary } => match host.describe(&binary) {
            Ok((plugins, skipped)) => (Response::Described { plugins, skipped }, Vec::new()),
            Err(e) => err(e),
        },
        Request::CreateInstance { plugin, context, project, colour } => match host.create_instance(&plugin, &context, project, colour) {
            Ok((instance, time_domain)) => (Response::InstanceCreated { instance, time_domain }, Vec::new()),
            Err(e) => err(e),
        },
        Request::Render(r) => {
            let result = host.render(&r, blobs);
            let messages = suites::take_messages();
            match result {
                Ok(done) => {
                    let blob = if matches!(r.output.memory, ImageMemory::Blob { .. }) { done.pixels } else { Vec::new() };
                    let persistent = host.persistent(r.instance);
                    (
                        Response::Rendered {
                            gpu: done.gpu,
                            messages,
                            persistent,
                            changed: done.changed,
                            state: done.state,
                            keys: done.keys,
                            output_colourspace: done.output_colourspace,
                            preferred: done.preferred,
                            gpu_update: host.take_gpu_update(),
                        },
                        blob,
                    )
                }
                Err(e) if messages.is_empty() => err(e),
                Err(e) => err(format!("{e}: {}", messages.iter().map(|m| m.text.as_str()).collect::<Vec<_>>().join("; "))),
            }
        }
        Request::PressButton { instance, param, time, render_scale, params, keys } => {
            let result = host.press_button(instance, &param, time, render_scale, &params, &keys);
            let messages = suites::take_messages();
            let goto_time = objects::lock(&suites::GOTO).take();
            match result {
                Ok(c) => {
                    let persistent = host.persistent(instance);
                    (Response::ParamsChanged { values: c.values, state: c.state, messages, persistent, goto_time, keys: c.keys }, Vec::new())
                }
                Err(e) => err(e),
            }
        }
        Request::SyncPrivateData { instance, time, params, keys } => {
            let result = host.sync_private_data(instance, time, &params, &keys);
            let messages = suites::take_messages();
            match result {
                Ok(c) => {
                    let persistent = host.persistent(instance);
                    (Response::ParamsChanged { values: c.values, state: c.state, messages, persistent, goto_time: None, keys: c.keys }, Vec::new())
                }
                Err(e) => err(e),
            }
        }
        Request::PurgeCaches => {
            host.purge_caches();
            let _ = suites::take_messages();
            (Response::Done, Vec::new())
        }
        Request::Edit { instance, editing } => {
            let result = host.edit(instance, editing);
            let _ = suites::take_messages();
            match result {
                Ok(()) => (Response::Done, Vec::new()),
                Err(e) => err(e),
            }
        }
        Request::Overlay(r) => {
            let result = host.overlay(&r);
            overlay_response(host, result)
        }
        Request::ParamInteract(r) => {
            let result = host.param_interact(&r);
            overlay_response(host, result)
        }
        Request::Region(r) => {
            let result = host.region(&r);
            // (what a plug-in posts while it is asked for its region shows with the render)
            match result {
                Ok(rod) => (Response::Region { rod }, Vec::new()),
                Err(e) => err(e),
            }
        }
        Request::Colour(r) => match host.colour(&r) {
            Ok(preferred) => (Response::Colour { preferred }, Vec::new()),
            Err(e) => err(e),
        },
        Request::FramesNeeded { instance, time } => match host.frames_needed(instance, time) {
            Ok(ranges) => (Response::FramesNeeded { ranges }, Vec::new()),
            Err(e) => err(e),
        },
        Request::DestroyInstance { instance } => match host.destroy_instance(instance) {
            Ok(()) => (Response::Done, Vec::new()),
            Err(e) => err(e.to_string()),
        },
        Request::Shutdown => (Response::Done, Vec::new()),
        // (frames and values are only read while a request waits for them, in `io::ask_frame`
        // and `io::ask_params`)
        Request::Frame { .. } => err("a frame arrived outside a render".into()),
        Request::Params { .. } => err("parameter values arrived outside a request".into()),
        Request::Answer { .. } => err("an answer arrived outside a button press".into()),
        Request::ProgressReply { .. } => err("a progress reply arrived outside a request".into()),
    }
}

/// An interact's answer: what it drew with OpenGL (if it did) follows as blob 0.
fn overlay_response(host: &mut host::Host, result: Result<host::InteractResult, String>) -> (Response, Vec<u8>) {
    let messages = suites::take_messages();
    let gpu_update = host.take_gpu_update();
    match result {
        Ok(o) => {
            let (image, blob) = match o.image {
                Some((pixels, packed)) => (Some(pixels), packed),
                None => (None, Vec::new()),
            };
            (Response::Overlay { handled: o.handled, changed: o.changed, drawing: o.drawing, messages, keys: o.keys, image, gpu_update }, blob)
        }
        Err(e) => (Response::Error { message: e }, Vec::new()),
    }
}

fn describe_to_stdout(binary: &str) -> i32 {
    let mut host = host::Host::new();
    match host.describe(binary) {
        Ok((plugins, skipped)) => {
            let json = serde_json_pretty(&Response::Described { plugins, skipped });
            println!("{json}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn serde_json_pretty(r: &Response) -> String {
    ofx_protocol::to_json_pretty(r).unwrap_or_else(|e| format!("{{\"error\": \"{e}\"}}"))
}
