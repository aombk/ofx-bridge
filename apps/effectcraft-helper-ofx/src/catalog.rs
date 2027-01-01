//! Finding OFX plug-in binaries and describing them.
//!
//! Binaries are looked for in the standard OFX folder, in the folders of `OFX_PLUGIN_PATH` and
//! `EFFECTCRAFT_OFX_PATH`, and in what EffectCraft hands over with `load` (remembered in
//! `ofx-helper.json` in the helper's state folder, with whether to search the standard folder,
//! so they are found again at the next launch). Each binary is
//! described once in a throw-away copy of this program (`--describe`), so a plug-in that crashes
//! or hangs while it loads costs nothing but its own effects; the description is kept, by the
//! binary's size and modification time, in `ofx-descriptions.json` in the helper's state folder
//! (`EFFECTCRAFT_HELPER_STATE_DIR`). The helper never loads a binary itself: a worker process
//! of its own loads it when one of its effects first renders ([`crate::router`]).

use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ofx_protocol::{PluginInfo, SkippedPlugin};
use serde::{Deserialize, Serialize};

/// The description cache's format; older caches are ignored.
const CACHE_VERSION: u32 = 2;
const CACHE_FILE: &str = "ofx-descriptions.json";
const SETTINGS_FILE: &str = "ofx-helper.json";
/// How long one binary may take to describe.
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(120);
/// Folder depth searched below each root (vendors nest their bundles).
const MAX_DEPTH: usize = 6;
/// Most binaries one scan takes.
const MAX_BINARIES: usize = 4096;

/// What describing a binary found.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Description {
    pub plugins: Vec<PluginInfo>,
    #[serde(default)]
    pub skipped: Vec<SkippedPlugin>,
    /// Describing failed (crash, hang, not an OFX binary).
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    size: u64,
    modified: u64,
    description: Description,
}

#[derive(Default, Serialize, Deserialize)]
struct Cache {
    version: u32,
    binaries: BTreeMap<String, Entry>,
}

/// What the helper keeps in its state folder besides descriptions.
#[derive(Serialize, Deserialize)]
struct Settings {
    /// Files and folders EffectCraft handed over (`load`), searched on every scan.
    #[serde(default)]
    folders: Vec<PathBuf>,
    /// Whether the standard OFX folder is searched.
    #[serde(default = "yes")]
    standard_folder: bool,
    /// The GPU APIs plug-ins may render with (`cuda`, `opencl`, `opengl`, comma-separated, or
    /// `cpu`); all when missing (`OFX_GPU` in the environment also says).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gpu: Option<String>,
}

fn yes() -> bool {
    true
}

pub struct Catalog {
    state: Option<PathBuf>,
    cache: Cache,
    settings: Settings,
}

/// The standard OFX plug-in folder of this OS.
fn standard_folder() -> Option<PathBuf> {
    if cfg!(windows) {
        let common = std::env::var_os("CommonProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files\Common Files"));
        Some(common.join("OFX").join("Plugins"))
    } else if cfg!(target_os = "macos") {
        Some(PathBuf::from("/Library/OFX/Plugins"))
    } else {
        Some(PathBuf::from("/usr/OFX/Plugins"))
    }
}

/// The folder inside a bundle's `Contents` that holds this platform's binary.
fn arch_folder() -> &'static str {
    if cfg!(windows) {
        "Win64"
    } else if cfg!(target_os = "macos") {
        "MacOS"
    } else if cfg!(target_arch = "aarch64") {
        "Linux-aarch64"
    } else {
        "Linux-x86-64"
    }
}

/// Every OFX binary in `root`: a binary itself, a `.ofx.bundle`, or a folder searched below.
pub fn binaries_in(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk(root, 0, &mut out);
    out.sort();
    out.dedup();
    out
}

fn is_binary(p: &Path) -> bool {
    p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ofx"))
}

fn walk(p: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if out.len() >= MAX_BINARIES {
        return;
    }
    if is_binary(p) {
        out.push(p.to_path_buf());
        return;
    }
    if !p.is_dir() || depth > MAX_DEPTH {
        return;
    }
    let is_bundle = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.to_ascii_lowercase().ends_with(".ofx.bundle"));
    if is_bundle {
        let arch = p.join("Contents").join(arch_folder());
        if let Ok(rd) = std::fs::read_dir(&arch) {
            let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| is_binary(p)).collect();
            v.sort();
            out.extend(v);
        }
        return;
    }
    let Ok(rd) = std::fs::read_dir(p) else { return };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for e in entries {
        walk(&e, depth + 1, out);
    }
}

/// A binary's (size, modification time in seconds): a changed one is described again.
fn stamp(p: &Path) -> Option<(u64, u64)> {
    let m = std::fs::metadata(p).ok()?;
    let modified = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    Some((m.len(), modified))
}

impl Catalog {
    pub fn new() -> Catalog {
        let state = std::env::var_os("EFFECTCRAFT_HELPER_STATE_DIR").map(PathBuf::from).filter(|p| !p.as_os_str().is_empty());
        let cache = state
            .as_ref()
            .and_then(|s| std::fs::read(s.join(CACHE_FILE)).ok())
            .and_then(|b| serde_json::from_slice::<Cache>(&b).ok())
            .filter(|c| c.version == CACHE_VERSION)
            .unwrap_or(Cache { version: CACHE_VERSION, binaries: BTreeMap::new() });
        let settings = state
            .as_ref()
            .and_then(|s| std::fs::read(s.join(SETTINGS_FILE)).ok())
            .and_then(|b| serde_json::from_slice::<Settings>(&b).ok())
            .unwrap_or(Settings { folders: Vec::new(), standard_folder: true, gpu: None });
        Catalog { state, cache, settings }
    }

    /// The GPU APIs the settings name (`None`: the environment's, or all).
    pub fn gpu(&self) -> Option<String> {
        self.settings.gpu.clone()
    }

    /// The folders (and files) searched: the standard folder, `OFX_PLUGIN_PATH`,
    /// `EFFECTCRAFT_OFX_PATH` and what `load` added.
    pub fn roots(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = Vec::new();
        if self.settings.standard_folder {
            v.extend(standard_folder());
        }
        for var in ["OFX_PLUGIN_PATH", "EFFECTCRAFT_OFX_PATH"] {
            if let Some(p) = std::env::var_os(var) {
                v.extend(std::env::split_paths(&p).filter(|p| !p.as_os_str().is_empty()));
            }
        }
        v.extend(self.settings.folders.iter().cloned());
        v
    }

    /// Every binary in the roots with its description (described now when it is new or changed).
    pub fn scan(&mut self) -> Vec<(String, Description)> {
        let mut binaries: Vec<PathBuf> = self.roots().iter().flat_map(|r| binaries_in(r)).collect();
        binaries.sort();
        binaries.dedup();
        let out = binaries.iter().map(|b| (b.to_string_lossy().into_owned(), self.describe(b))).collect();
        self.save();
        out
    }

    /// Adds a file or folder EffectCraft handed over; its binaries with their descriptions.
    pub fn add(&mut self, path: &Path) -> Result<Vec<(String, Description)>, String> {
        if !path.exists() {
            return Err(format!("{} does not exist", path.display()));
        }
        let binaries = binaries_in(path);
        if binaries.is_empty() {
            return Err(format!("no OFX plug-in in {}", path.display()));
        }
        if !self.settings.folders.iter().any(|p| p == path) {
            self.settings.folders.push(path.to_path_buf());
            self.save_settings();
        }
        let out = binaries.iter().map(|b| (b.to_string_lossy().into_owned(), self.describe(b))).collect();
        self.save();
        Ok(out)
    }

    /// One binary with its description (a worker's: from the cache the helper wrote, else
    /// described now; nothing is saved, the helper owns the cache).
    pub fn one(&mut self, binary: &Path) -> (String, Description) {
        (binary.to_string_lossy().into_owned(), self.describe(binary))
    }

    /// `binary`'s description, from the cache when the binary is unchanged.
    fn describe(&mut self, binary: &Path) -> Description {
        let key = binary.to_string_lossy().into_owned();
        let Some((size, modified)) = stamp(binary) else {
            return Description { error: Some(format!("can't read {key}")), ..Description::default() };
        };
        if let Some(e) = self.cache.binaries.get(&key)
            && e.size == size
            && e.modified == modified
        {
            return e.description.clone();
        }
        let t = Instant::now();
        let description = describe_in_child(binary);
        log::info!(
            "described {key} in {:.1} s: {} plug-ins{}",
            t.elapsed().as_secs_f64(),
            description.plugins.len(),
            description.error.as_deref().map(|e| format!(" ({e})")).unwrap_or_default()
        );
        // (a failure is tried again next time: it may have been a hang, or a licence not ready)
        if description.error.is_none() {
            self.cache.binaries.insert(key, Entry { size, modified, description: description.clone() });
        }
        description
    }

    fn save(&self) {
        self.write(CACHE_FILE, serde_json::to_vec(&self.cache));
    }

    fn save_settings(&self) {
        self.write(SETTINGS_FILE, serde_json::to_vec_pretty(&self.settings));
    }

    fn write(&self, name: &str, bytes: serde_json::Result<Vec<u8>>) {
        let Some(dir) = &self.state else { return };
        let _ = std::fs::create_dir_all(dir);
        match bytes {
            Ok(b) => {
                // written aside, then renamed: a helper stopped mid-write leaves the old file
                let tmp = dir.join(format!("{name}.tmp"));
                if std::fs::write(&tmp, b).and_then(|_| std::fs::rename(&tmp, dir.join(name))).is_err() {
                    log::warn!("can't save {name} in {}", dir.display());
                }
            }
            Err(e) => log::warn!("can't save {name}: {e}"),
        }
    }
}

/// Describes `binary` in a copy of this program, so a crash or a hang there costs nothing else.
fn describe_in_child(binary: &Path) -> Description {
    let failed = |e: String| Description { error: Some(e), ..Description::default() };
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return failed(format!("can't find this program: {e}")),
    };
    let mut cmd = Command::new(exe);
    cmd.arg("--describe").arg(binary).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console flashes up for the child
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return failed(format!("can't start the describing helper: {e}")),
    };
    let Some(stdout) = child.stdout.take() else {
        return failed("no output from the describing helper".into());
    };
    // The description is one line. It is read on a thread (a large one can't fill the pipe
    // while this one waits), and the child is ended once it is in: some plug-ins keep the
    // process from exiting (Red Giant's loader), or keep its stdout open from a process of their
    // own, so neither the exit nor the end of the pipe can be waited for.
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut line = Vec::new();
        let _ = std::io::BufReader::new(stdout).read_until(b'\n', &mut line);
        let _ = tx.send(line);
    });
    let start = Instant::now();
    let mut exited: Option<(std::process::ExitStatus, Instant)> = None;
    let line = loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(line) => break Some(line),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if exited.is_none()
            && let Ok(Some(status)) = child.try_wait()
        {
            exited = Some((status, Instant::now()));
        }
        // after an exit, a moment for the last of the output; else the time limit
        let late = exited.is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(2));
        if late || start.elapsed() > DESCRIBE_TIMEOUT {
            break None;
        }
    };
    // The pipe closed without a description: the child is ending, so its exit says why (a crash
    // is not "took too long").
    let ending = Instant::now();
    while exited.is_none() && line.as_ref().is_some_and(Vec::is_empty) && ending.elapsed() < Duration::from_secs(2) {
        match child.try_wait() {
            Ok(Some(status)) => exited = Some((status, Instant::now())),
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    match (line, exited) {
        (Some(line), _) if !line.is_empty() => serde_json::from_slice::<Description>(&line).unwrap_or_else(|e| failed(format!("bad description: {e}"))),
        (_, Some((status, _))) => failed(format!("the plug-in stopped the describing helper ({status})")),
        (Some(_), None) => failed("the describing helper ended without a description".into()),
        _ => failed(format!("describing took longer than {} s", DESCRIBE_TIMEOUT.as_secs())),
    }
}

/// The child's side of [`describe_in_child`]: describes `binary` and writes the JSON to the
/// protocol stream (plug-ins' own printing goes to stderr). Returns the exit code.
pub fn describe_main(binary: &str) -> i32 {
    use std::io::Write;
    let mut out = match ofx_core::stdio::protocol_streams() {
        Ok((_, out)) => out,
        Err(e) => {
            log::error!("{e}");
            return 2;
        }
    };
    let mut host = ofx_core::Host::new();
    let d = match host.describe(binary) {
        Ok((plugins, skipped)) => Description { plugins, skipped, error: None },
        Err(e) => Description { error: Some(e), ..Description::default() },
    };
    let ok = d.error.is_none();
    match serde_json::to_vec(&d) {
        Ok(b) => {
            // one line: the parent reads it and ends this process
            if out.write_all(&b).and_then(|_| out.write_all(b"\n")).and_then(|_| out.flush()).is_err() {
                return 2;
            }
        }
        Err(e) => {
            log::error!("{e}");
            return 2;
        }
    }
    if ok { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_describing_helper_that_ends_early_is_not_a_timeout() {
        // the copy of this program is the test program here, which refuses `--describe` and exits
        let error = describe_in_child(Path::new("none.ofx")).error.unwrap_or_default();
        assert!(error.starts_with("the plug-in stopped the describing helper"), "{error}");
    }
}
