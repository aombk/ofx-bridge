//! The process EffectCraft talks to: it finds and describes plug-ins, and passes each `render` and
//! `padding` on to a **worker** process for the effect's OFX binary, without ever loading a
//! plug-in itself.
//!
//! A worker is this program run as `--ofx-worker <binary>`: the same helper protocol (it opens
//! the frame exchange file itself, so pixels never go through the router), serving that binary's
//! effects only. The router relays its callbacks (`input_at`, `layer_input`, `params_at`) to
//! EffectCraft and the answers back. A worker that crashes, exits or hangs ends only that
//! request, with an `error` naming the plug-in; the next request for that binary starts a new
//! one, and the other workers carry on.
//!
//! **Nested renders.** While a worker waits for an answer, EffectCraft may send another `render`
//! or `padding` (it needs an effect of this helper to make the answer). The router passes it to
//! an idle worker of that effect's binary, starting one when the binary's workers are all
//! waiting (one per nesting level, at most [`MAX_DEPTH`] deep), so a plug-in is never entered
//! again while it is inside its own render.

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use effectcraft_helper_host::protocol::{MAGIC, MAX_LINE, PROTOCOL_VERSION, RemoteEffect, Reply, Request, reply_line};
use effectcraft_helper_host::serve::Provider;

use crate::OfxProvider;
use crate::mode::{self, Mode};

/// Interactive or final renders, decided when EffectCraft starts the router ([`mode::decide`]);
/// workers are told in [`mode::VAR`].
static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();

/// The argument a worker is started with, followed by its binary.
pub const WORKER_ARG: &str = "--ofx-worker";
/// How deep nested renders may go (the protocol's limit).
const MAX_DEPTH: u32 = 16;
/// Crashes in a row after which a binary is left alone for [`HOLD_OFF`].
const CRASHES_IN_A_ROW: u32 = 3;
const HOLD_OFF: Duration = Duration::from_secs(30);
/// A binary's extra workers (started for nested renders) end after this long unused.
const EXTRA_IDLE: Duration = Duration::from_secs(300);

/// EffectCraft's timeout for one render step (`EFFECTCRAFT_HELPER_TIMEOUT`, default 120 s): a
/// worker that takes longer is stopped a little before, so only its effect fails.
fn render_timeout() -> Duration {
    within(env_secs("EFFECTCRAFT_HELPER_TIMEOUT").unwrap_or(120))
}

/// The same for starting a worker (`EFFECTCRAFT_HELPER_LOAD_TIMEOUT`, default 600 s).
fn start_timeout() -> Duration {
    within(env_secs("EFFECTCRAFT_HELPER_LOAD_TIMEOUT").unwrap_or(600))
}

fn env_secs(var: &str) -> Option<u64> {
    std::env::var(var).ok()?.trim().parse().ok().filter(|s| *s > 0)
}

/// 90 % of `secs` seconds.
fn within(secs: u64) -> Duration {
    Duration::from_secs(secs).mul_f64(0.9)
}

/// A line from a worker.
enum Line {
    /// A protocol reply (the JSON after [`MAGIC`]).
    Reply(String),
    /// Its stdout closed.
    Closed,
}

struct Worker {
    binary: String,
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<Line>,
    /// The first line of its crash report on stderr, when it wrote one.
    crash: Arc<Mutex<Option<String>>>,
    /// Serving a request (waiting for an answer to its own question, maybe).
    busy: bool,
    /// Instances it has rendered: it keeps what the plug-in set itself for them.
    instances: HashSet<u64>,
    /// `destroy`s to pass on once it is idle.
    destroyed: Vec<u64>,
    last_used: Instant,
}

/// Why a worker didn't answer.
enum Gone {
    /// It exited or closed its output.
    Exited(String),
    /// It took longer than the timeout and was stopped.
    Hung(Duration),
    /// It answered nonsense.
    Garbled(String),
}

impl Worker {
    fn start(binary: &str, frames: &str) -> Result<Worker, String> {
        let exe = std::env::current_exe().map_err(|e| format!("can't find this program: {e}"))?;
        let mut cmd = Command::new(exe);
        cmd.arg(WORKER_ARG).arg(binary).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(m) = MODE.get() {
            cmd.env(mode::VAR, m.name());
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd.spawn().map_err(|e| format!("can't start a worker: {e}"))?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("a worker's pipes are unavailable".into());
        };
        let (tx, lines) = channel();
        let label = Path::new(binary).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // Read on a thread: some plug-ins hand the pipe to processes of their own, so its end
        // can't be relied on to see a worker exit (the exit is watched too).
        let l2 = label.clone();
        let reader = std::thread::Builder::new().name(format!("ofx-worker {label}")).spawn(move || {
            let label = l2;
            let mut r = BufReader::with_capacity(1 << 16, stdout);
            loop {
                let mut buf = Vec::new();
                match (&mut r).take(MAX_LINE).read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(Line::Closed);
                        return;
                    }
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf);
                        match line.find(MAGIC) {
                            Some(at) => {
                                if tx.send(Line::Reply(line[at + MAGIC.len()..].trim_end().to_string())).is_err() {
                                    return;
                                }
                            }
                            None => eprintln!("[ofx-worker {label}] {}", line.trim_end()),
                        }
                    }
                }
            }
        });
        // Its stderr goes on to EffectCraft's log, whatever it holds; the head of a crash report
        // is kept for the error message.
        let crash = Arc::new(Mutex::new(None));
        let keep = crash.clone();
        let errors = std::thread::Builder::new().name(format!("ofx-worker-err {label}")).spawn(move || {
            let mut r = BufReader::new(stderr);
            let mut err = std::io::stderr();
            loop {
                let mut buf = Vec::new();
                match (&mut r).take(1 << 20).read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        let _ = err.write_all(&buf);
                        let line = String::from_utf8_lossy(&buf);
                        if let Some(head) = line.trim_end().strip_prefix(ofx_core::crash::CRASH_PREFIX).and_then(|l| l.strip_prefix(" exception "))
                            && let Ok(mut c) = keep.lock()
                            && c.is_none()
                        {
                            *c = Some(head.to_string());
                        }
                    }
                }
            }
        });
        if let Err(e) = reader.and(errors) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("can't start a reader thread: {e}"));
        }
        let mut w = Worker {
            binary: binary.to_string(),
            child,
            stdin,
            lines,
            crash,
            busy: false,
            instances: HashSet::new(),
            destroyed: Vec::new(),
            last_used: Instant::now(),
        };
        let handshake = (|| {
            let timeout = start_timeout();
            w.send(&request_text(&Request::Hello { version: PROTOCOL_VERSION, frames: frames.to_string() })?)?;
            match w.reply(timeout) {
                Ok((_, Reply::Hello { .. })) => {}
                Ok((_, Reply::Error { message })) => return Err(message),
                Ok((json, _)) => return Err(format!("unexpected answer to hello: {json}")),
                Err(g) => return Err(g.to_string()),
            }
            w.send(&request_text(&Request::Describe)?)?;
            match w.reply(timeout) {
                Ok((_, Reply::Effects { .. })) => Ok(()),
                Ok((json, _)) => Err(format!("unexpected answer to describe: {json}")),
                Err(g) => Err(g.to_string()),
            }
        })();
        if let Err(e) = handshake {
            w.kill();
            return Err(format!("the worker for {binary} didn't start: {e}"));
        }
        log::info!("started a worker for {binary} (process {})", w.child.id());
        Ok(w)
    }

    /// Writes one request line (with its newline).
    fn send(&mut self, line: &str) -> Result<(), String> {
        self.stdin.write_all(line.as_bytes()).and_then(|_| self.stdin.flush()).map_err(|e| format!("can't write to the worker: {e}"))
    }

    /// The next reply, as its JSON text and parsed.
    fn reply(&mut self, timeout: Duration) -> Result<(String, Reply), Gone> {
        let start = Instant::now();
        let mut exited: Option<Instant> = None;
        loop {
            match self.lines.recv_timeout(Duration::from_millis(50)) {
                Ok(Line::Reply(json)) => {
                    return match serde_json::from_str::<Reply>(&json) {
                        Ok(r) => Ok((json, r)),
                        Err(e) => Err(Gone::Garbled(format!("{e}: {}", json.chars().take(200).collect::<String>()))),
                    };
                }
                Ok(Line::Closed) | Err(RecvTimeoutError::Disconnected) => {
                    // the exit status, when it comes
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < deadline {
                        if let Ok(Some(st)) = self.child.try_wait() {
                            return Err(Gone::Exited(self.exit_note(st)));
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    return Err(Gone::Exited("it closed its output".into()));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            if exited.is_none()
                && let Ok(Some(_)) = self.child.try_wait()
            {
                exited = Some(Instant::now());
            }
            // after an exit, a moment for the last of its output
            if let Some(at) = exited
                && at.elapsed() > Duration::from_millis(500)
                && let Ok(Some(st)) = self.child.try_wait()
            {
                return Err(Gone::Exited(self.exit_note(st)));
            }
            if start.elapsed() > timeout {
                return Err(Gone::Hung(timeout));
            }
        }
    }

    /// How it ended, with where it crashed when it said so.
    fn exit_note(&self, st: std::process::ExitStatus) -> String {
        let how = describe_exit(st);
        // the report may still be on its way through the pipe
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            if let Some(at) = self.crash.lock().ok().and_then(|c| c.clone()) {
                // "0xC0000005 in Nano.ofx+0x1234 reading 0x0": the code is said already
                let at = at.split_once(" in ").map_or(at.as_str(), |(_, rest)| rest).to_string();
                return format!("{how} in {at}");
            }
            if Instant::now() > deadline || st.success() {
                return how;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Asks it to exit; stops it when it doesn't within `grace`.
    fn shutdown(&mut self, grace: Duration) {
        let _ = self.send("{\"op\":\"shutdown\"}\n");
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.kill();
    }
}

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Gone::Exited(how) => write!(f, "{how}"),
            Gone::Hung(t) => write!(f, "it didn't answer within {} s and was stopped", t.as_secs()),
            Gone::Garbled(e) => write!(f, "it answered nonsense ({e})"),
        }
    }
}

/// How a worker ended, in words (Windows exception codes named).
fn describe_exit(st: std::process::ExitStatus) -> String {
    match st.code() {
        Some(0) => "it exited".into(),
        #[allow(clippy::cast_sign_loss)]
        Some(c) if cfg!(windows) && c < 0 => {
            let code = c as u32;
            let what = match code {
                0xC000_0005 => " (access violation)",
                0xC000_00FD => " (stack overflow)",
                0xC000_0409 => " (stack buffer overrun / fail-fast)",
                0xC000_001D => " (illegal instruction)",
                0xC000_0094 => " (integer division by zero)",
                0x8000_0003 => " (breakpoint)",
                _ => "",
            };
            format!("it crashed with 0x{code:08X}{what}")
        }
        Some(c) => format!("it exited with code {c}"),
        None => format!("it was ended ({st})"),
    }
}

fn request_text(r: &Request) -> Result<String, String> {
    serde_json::to_string(r).map(|s| s + "\n").map_err(|e| e.to_string())
}

/// The frame exchange file as workers open it. On Unix EffectCraft removes its name once the
/// helper has answered `hello`, so the router keeps it open and workers started later open it
/// through the router (`/proc/<pid>/fd/<n>` on Linux, a second name elsewhere).
struct Frames {
    for_workers: String,
    _file: Option<std::fs::File>,
    /// A name of our own, removed at exit.
    link: Option<PathBuf>,
}

impl Frames {
    fn open(path: &str) -> Result<Frames, String> {
        let file = std::fs::OpenOptions::new().read(true).write(true).open(path).map_err(|e| format!("can't open the frame exchange file: {e}"))?;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let for_workers = format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd());
            Ok(Frames { for_workers, _file: Some(file), link: None })
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let link = PathBuf::from(format!("{path}.ofx-{}", std::process::id()));
            let _ = std::fs::remove_file(&link);
            std::fs::hard_link(path, &link).map_err(|e| format!("can't share the frame exchange file with workers: {e}"))?;
            Ok(Frames { for_workers: link.to_string_lossy().into_owned(), _file: Some(file), link: Some(link) })
        }
        #[cfg(not(unix))]
        {
            drop(file);
            Ok(Frames { for_workers: path.to_string(), _file: None, link: None })
        }
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        if let Some(l) = &self.link {
            let _ = std::fs::remove_file(l);
        }
    }
}

/// A binary that crashed its workers.
struct Trouble {
    in_a_row: u32,
    last: Instant,
}

struct Router<R: BufRead, W: Write> {
    provider: OfxProvider,
    input: R,
    output: W,
    frames: Option<Frames>,
    /// By an id of their own (ids aren't reused, so a worker stopped during a nested render
    /// doesn't shift the others).
    workers: BTreeMap<u64, Worker>,
    next_worker: u64,
    trouble: BTreeMap<String, Trouble>,
    depth: u32,
}

/// Serves EffectCraft on stdin / stdout until it says `shutdown` or closes the pipe.
pub fn run() -> i32 {
    let (m, why) = mode::decide(std::env::var(mode::VAR).ok().as_deref(), ofx_core::stdio::parent_program().as_deref());
    log::info!("plug-ins are told renders are {} ({why})", m.name());
    let _ = MODE.set(m);
    if let Err(e) = ofx_core::stdio::contain_children() {
        log::warn!("workers may outlive the helper if it is killed: {e}");
    }
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut r = Router {
        provider: OfxProvider::new(),
        input: BufReader::with_capacity(1 << 20, stdin.lock()),
        output: std::io::BufWriter::new(stdout.lock()),
        frames: None,
        workers: BTreeMap::new(),
        next_worker: 0,
        trouble: BTreeMap::new(),
        depth: 0,
    };
    let result = r.serve();
    for w in r.workers.values_mut() {
        w.shutdown(Duration::from_secs(2));
    }
    match result {
        Ok(()) => 0,
        Err(e) => {
            log::error!("{e}");
            1
        }
    }
}

impl<R: BufRead, W: Write> Router<R, W> {
    fn serve(&mut self) -> Result<(), String> {
        loop {
            let Some((line, req)) = self.next_request()? else { return Ok(()) };
            if matches!(req, Request::Shutdown) {
                return Ok(());
            }
            self.handle(&line, req)?;
            if self.depth == 0 {
                self.end_idle_extras();
            }
        }
    }

    /// The next request, with its line; `None` when the pipe closed.
    fn next_request(&mut self) -> Result<Option<(String, Request)>, String> {
        loop {
            let mut buf = Vec::new();
            let n = (&mut self.input).take(MAX_LINE).read_until(b'\n', &mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(None);
            }
            let line = String::from_utf8_lossy(&buf).trim().to_string();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Request>(&line) {
                Ok(r) => return Ok(Some((line, r))),
                Err(e) => self.send(&Reply::Error { message: format!("bad request: {e}") })?,
            }
        }
    }

    fn send(&mut self, r: &Reply) -> Result<(), String> {
        let line = reply_line(r)?;
        self.send_text(&line)
    }

    /// A reply passed on from a worker (its JSON).
    fn pass_on(&mut self, json: &str) -> Result<(), String> {
        self.send_text(&format!("{MAGIC}{json}\n"))
    }

    fn send_text(&mut self, line: &str) -> Result<(), String> {
        self.output.write_all(line.as_bytes()).and_then(|_| self.output.flush()).map_err(|e| e.to_string())
    }

    fn effects_reply(&mut self, list: Vec<std::sync::Arc<dyn effectcraft_effects::plugin::EffectPlugin>>, errors: Vec<String>) -> Result<(), String> {
        let effects = list.iter().map(|e| RemoteEffect { manifest: e.manifest().clone(), padding: self.provider.wants_padding(e.as_ref()) }).collect();
        self.send(&Reply::Effects { effects, errors })
    }

    /// Answers one request (anything but `shutdown`). An `Err` is the pipe to EffectCraft failing.
    fn handle(&mut self, line: &str, req: Request) -> Result<(), String> {
        match req {
            Request::Hello { version, frames } => {
                if version != PROTOCOL_VERSION {
                    return self.send(&Reply::Error { message: format!("this helper speaks protocol {PROTOCOL_VERSION}, not {version}") });
                }
                match Frames::open(&frames) {
                    Ok(f) => self.frames = Some(f),
                    Err(message) => return self.send(&Reply::Error { message }),
                }
                let (name, helper_version, loads) = (self.provider.name(), self.provider.version(), self.provider.loads());
                self.send(&Reply::Hello { version: PROTOCOL_VERSION, name, helper_version, loads })
            }
            Request::Describe => {
                let (list, errors) = self.provider.effects();
                self.effects_reply(list, errors)
            }
            Request::Load { path } => match self.provider.load(&path) {
                Ok((list, errors)) => self.effects_reply(list, errors),
                Err(message) => self.send(&Reply::Error { message }),
            },
            Request::Padding { effect, instance, .. } => self.route(line, &effect, instance),
            Request::Render(r) => self.route(line, &r.effect, r.instance),
            Request::Destroy { instance } => {
                for w in self.workers.values_mut() {
                    if w.instances.remove(&instance) {
                        if w.busy {
                            w.destroyed.push(instance);
                        } else {
                            let _ = w.send(&format!("{{\"op\":\"destroy\",\"instance\":{instance}}}\n"));
                        }
                    }
                }
                Ok(())
            }
            Request::Ping => self.send(&Reply::Pong),
            Request::Image { .. } | Request::Params { .. } => self.send(&Reply::Error { message: "no callback is waiting for an answer".into() }),
            Request::Shutdown => Ok(()),
        }
    }

    /// Passes a `render` or `padding` to a worker of `effect`'s binary and relays the
    /// conversation until it answers. Its failures are the request's `error`.
    fn route(&mut self, line: &str, effect: &str, instance: u64) -> Result<(), String> {
        let Some(def) = self.provider.effects.get(effect).cloned() else {
            return self.send(&Reply::Error { message: format!("unknown effect `{effect}`") });
        };
        let name = def.described.manifest.name.clone();
        if self.depth >= MAX_DEPTH {
            return self.send(&Reply::Error { message: "renders nested too deeply".into() });
        }
        if let Some(t) = self.trouble.get(&def.binary)
            && t.in_a_row >= CRASHES_IN_A_ROW
            && t.last.elapsed() < HOLD_OFF
        {
            let message = format!(
                "{name}: the plug-in crashed {} times in a row; it is tried again in {} s",
                t.in_a_row,
                HOLD_OFF.saturating_sub(t.last.elapsed()).as_secs().max(1)
            );
            return self.send(&Reply::Error { message });
        }
        let id = match self.worker_for(&def.binary, instance) {
            Ok(id) => id,
            Err(e) => {
                self.note_crash(&def.binary);
                return self.send(&Reply::Error { message: format!("{name}: {e}") });
            }
        };
        self.depth += 1;
        let asked = Instant::now();
        let r = self.converse(id, line, instance);
        self.depth -= 1;
        // what the worker's own timings leave out: the protocol (pipes) and reading and writing
        // the frame exchange file
        log::debug!("{name}: the worker answered in {:.1} ms", asked.elapsed().as_secs_f64() * 1000.0);
        match r? {
            Ok(()) => {
                self.trouble.remove(&def.binary);
                Ok(())
            }
            Err(gone) => {
                if let Some(mut w) = self.workers.remove(&id) {
                    w.kill();
                }
                self.note_crash(&def.binary);
                let file = Path::new(&def.binary).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let message = format!(
                    "{name}: the plug-in's worker process ({file}) failed: {gone}. It starts again for the next frame; other OpenFX effects are not affected"
                );
                log::warn!("{message}");
                self.send(&Reply::Error { message })
            }
        }
    }

    fn note_crash(&mut self, binary: &str) {
        let t = self.trouble.entry(binary.to_string()).or_insert(Trouble { in_a_row: 0, last: Instant::now() });
        t.in_a_row += 1;
        t.last = Instant::now();
    }

    /// An idle worker of `binary` (one that knows `instance` first), started when there is none.
    fn worker_for(&mut self, binary: &str, instance: u64) -> Result<u64, String> {
        let idle = |w: &&Worker| w.binary == binary && !w.busy;
        let pick =
            self.workers.iter().filter(|(_, w)| idle(w)).find(|(_, w)| w.instances.contains(&instance)).or_else(|| self.workers.iter().find(|(_, w)| idle(w)));
        if let Some((id, _)) = pick {
            return Ok(*id);
        }
        let frames = self.frames.as_ref().ok_or("no frame exchange file (hello first)")?.for_workers.clone();
        let w = Worker::start(binary, &frames)?;
        let id = self.next_worker;
        self.next_worker += 1;
        self.workers.insert(id, w);
        Ok(id)
    }

    /// Relays one request to worker `id` and its conversation with EffectCraft. The outer
    /// `Result` is the pipe to EffectCraft; the inner one the worker.
    fn converse(&mut self, id: u64, line: &str, instance: u64) -> Result<Result<(), Gone>, String> {
        let timeout = render_timeout();
        {
            let Some(w) = self.workers.get_mut(&id) else { return Ok(Err(Gone::Exited("it is gone".into()))) };
            w.busy = true;
            w.last_used = Instant::now();
            let mut text = String::new();
            for i in std::mem::take(&mut w.destroyed) {
                text.push_str(&format!("{{\"op\":\"destroy\",\"instance\":{i}}}\n"));
            }
            text.push_str(line);
            text.push('\n');
            if let Err(e) = w.send(&text) {
                return Ok(Err(Gone::Exited(e)));
            }
        }
        loop {
            let Some(w) = self.workers.get_mut(&id) else { return Ok(Err(Gone::Exited("it is gone".into()))) };
            let (json, reply) = match w.reply(timeout) {
                Ok(r) => r,
                Err(g) => return Ok(Err(g)),
            };
            match reply {
                Reply::InputAt { .. } | Reply::LayerInput { .. } | Reply::ParamsAt { .. } => {
                    self.pass_on(&json)?;
                    let answer = self.answer()?;
                    let Some(w) = self.workers.get_mut(&id) else { return Ok(Err(Gone::Exited("it is gone".into()))) };
                    if let Err(e) = w.send(&(answer + "\n")) {
                        return Ok(Err(Gone::Exited(e)));
                    }
                }
                Reply::Done | Reply::Error { .. } | Reply::Padding { .. } => {
                    w.busy = false;
                    w.last_used = Instant::now();
                    w.instances.insert(instance);
                    self.pass_on(&json)?;
                    return Ok(Ok(()));
                }
                _ => return Ok(Err(Gone::Garbled(format!("unexpected reply: {}", json.chars().take(200).collect::<String>())))),
            }
        }
    }

    /// EffectCraft's answer to a callback (its line), serving what it sends meanwhile: nested
    /// renders, destroys.
    fn answer(&mut self) -> Result<String, String> {
        loop {
            let (line, req) = self.next_request()?.ok_or("EffectCraft closed the pipe")?;
            match req {
                Request::Image { .. } | Request::Params { .. } => return Ok(line),
                Request::Shutdown => return Err("EffectCraft asked the helper to shut down".into()),
                other => self.handle(&line, other)?,
            }
        }
    }

    /// Ends extra workers (a binary's second and later, started for nested renders) that haven't
    /// been used for a while.
    fn end_idle_extras(&mut self) {
        let mut seen = HashSet::new();
        let mut end = Vec::new();
        for (id, w) in &self.workers {
            // the first (oldest) worker of each binary stays
            if seen.insert(w.binary.clone()) {
                continue;
            }
            if !w.busy && w.last_used.elapsed() > EXTRA_IDLE {
                end.push(*id);
            }
        }
        for id in end {
            if let Some(mut w) = self.workers.remove(&id) {
                w.shutdown(Duration::from_millis(500));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exits_are_described() {
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            let s = describe_exit(std::process::ExitStatus::from_raw(0xC000_0005));
            assert!(s.contains("0xC0000005") && s.contains("access violation"), "{s}");
            assert_eq!(describe_exit(std::process::ExitStatus::from_raw(3)), "it exited with code 3");
        }
        assert!(within(100) < Duration::from_secs(100));
    }
}
