//! `effectcraft-helper-ofx`: OpenFX plug-ins in EffectCraft, through EffectCraft's external
//! effect helper protocol (version 1), on the shared OFX core ([`ofx_core`]).
//!
//! EffectCraft starts it with `--effectcraft-helper` and talks to it over stdin / stdout. That
//! process ([`router`]) finds and describes plug-ins but never loads one: each OFX binary runs in
//! a worker process of its own (this program with `--ofx-worker <binary>`, speaking the same
//! protocol through [`effectcraft_helper_host::serve`]), so a plug-in that crashes or hangs stops
//! only its own effects, never EffectCraft or the other plug-ins. Other uses, for people:
//!
//! - `effectcraft-helper-ofx --list` prints the effects it finds;
//! - `effectcraft-helper-ofx --describe <binary>` prints one binary's description as JSON (the
//!   helper describes each new binary this way, in a copy of itself).

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable))]

mod catalog;
mod colour;
mod effect;
mod mode;
mod params;
mod pixels;
mod router;
mod wserve;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use effectcraft_effects::plugin::EffectPlugin;
use effectcraft_helper_host::protocol::HELPER_ARG;
use effectcraft_helper_host::serve::Provider;

use crate::catalog::{Catalog, Description};
use crate::effect::{EffectDef, OfxEffect};
use crate::params::Context;

/// The log: stderr, which EffectCraft writes to its own log (at its info level: the desktop
/// app's session log shows it, `effectcraft-cli` only with `RUST_LOG=info`), and warnings and
/// errors also to `ofx-helper.log` in the helper's state folder, which is always written.
struct StderrLog;

/// The warnings file, opened at the first warning (`None` inside: no state folder).
static WARNINGS: std::sync::Mutex<Option<Option<std::fs::File>>> = std::sync::Mutex::new(None);
/// The warnings file is started again past this size.
const WARNINGS_MAX: u64 = 4 << 20;

fn warnings_file() -> Option<std::fs::File> {
    let dir = std::env::var_os("EFFECTCRAFT_HELPER_STATE_DIR").map(PathBuf::from).filter(|p| !p.as_os_str().is_empty())?;
    let path = dir.join("ofx-helper.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > WARNINGS_MAX) {
        let _ = std::fs::rename(&path, dir.join("ofx-helper.1.log"));
    }
    std::fs::OpenOptions::new().create(true).append(true).open(path).ok()
}

impl log::Log for StderrLog {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.level() <= log::max_level()
    }
    fn log(&self, r: &log::Record<'_>) {
        if !self.enabled(r.metadata()) {
            return;
        }
        eprintln!("[ofx-helper {}] {}", r.level(), r.args());
        if r.level() <= log::Level::Warn
            && let Ok(mut w) = WARNINGS.lock()
        {
            use std::io::Write;
            let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            if let Some(f) = w.get_or_insert_with(warnings_file) {
                let _ = writeln!(f, "{secs} [{}] {} {}", std::process::id(), r.level(), r.args());
            }
        }
    }
    fn flush(&self) {}
}

/// Who the host says it is to plug-ins. `EFFECTCRAFT_OFX_HOST_NAME` lets a user try a plug-in
/// that only runs in hosts it knows under another host's name.
fn identity() -> ofx_core::Identity {
    let name = std::env::var("EFFECTCRAFT_OFX_HOST_NAME").unwrap_or_else(|_| "org.effectcraft.EffectCraft".into());
    ofx_core::Identity { name, label: "EffectCraft".into(), version: env!("CARGO_PKG_VERSION").into() }
}

/// The effects of the binaries described, and errors worth reporting.
pub(crate) struct OfxProvider {
    pub(crate) catalog: Catalog,
    /// By effect id.
    pub(crate) effects: BTreeMap<String, Arc<EffectDef>>,
    /// A worker's one binary (`None`: every binary in the folders).
    only: Option<PathBuf>,
}

impl OfxProvider {
    pub(crate) fn new() -> OfxProvider {
        OfxProvider { catalog: Catalog::new(), effects: BTreeMap::new(), only: None }
    }

    /// Effects for `binaries`, each once.
    fn add(&mut self, binaries: Vec<(String, Description)>) -> (Vec<Arc<dyn EffectPlugin>>, Vec<String>) {
        let mut listed = HashSet::new();
        let (mut list, mut errors): (Vec<Arc<dyn EffectPlugin>>, Vec<String>) = (Vec::new(), Vec::new());
        for (binary, d) in binaries {
            if let Some(e) = &d.error {
                errors.push(format!("{binary}: {e}"));
            }
            let effect_ids: HashSet<&str> =
                d.plugins.iter().filter(|p| matches!(Context::of(p), Some(Context::Effect | Context::Generator))).map(|p| p.identifier.as_str()).collect();
            for info in &d.plugins {
                let Some(context) = Context::of(info) else {
                    errors.push(format!("{}: the {} context isn't hosted", info.identifier, info.context));
                    continue;
                };
                let id = params::effect_id(info, context, effect_ids.contains(info.identifier.as_str()));
                if let Some(known) = self.effects.get(&id) {
                    if known.binary != binary {
                        errors.push(format!("{binary}: {id} is offered by {} already", known.binary));
                    } else if listed.insert(id) {
                        list.push(Arc::new(OfxEffect { def: known.clone() }));
                    }
                    continue;
                }
                let described = params::manifest(info, context, id.clone());
                if let Err(e) = described.manifest.validate() {
                    errors.push(e);
                    continue;
                }
                if !described.hidden.is_empty() {
                    log::debug!("{id}: not shown: {}", described.hidden.join(", "));
                }
                // said where people look: the scan's errors (the effect has a ⚠ note too)
                if !described.dropped.is_empty() {
                    errors.push(format!(
                        "{id}: {} parameters not shown, over EffectCraft's limit of {} (the plug-in keeps its own values): {}",
                        described.dropped.len(),
                        params::MAX_PARAMS,
                        params::some(&described.dropped, 20)
                    ));
                }
                let def = Arc::new(EffectDef { binary: binary.clone(), info: info.clone(), context, described, main: context.main_clip(info) });
                self.effects.insert(id.clone(), def.clone());
                listed.insert(id);
                list.push(Arc::new(OfxEffect { def }));
            }
        }
        (list, errors)
    }
}

impl Provider for OfxProvider {
    fn name(&self) -> String {
        "OpenFX".into()
    }
    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }
    fn loads(&self) -> Vec<String> {
        vec!["ofx".into(), "bundle".into()]
    }
    fn effects(&mut self) -> (Vec<Arc<dyn EffectPlugin>>, Vec<String>) {
        let binaries = match &self.only {
            Some(binary) => vec![self.catalog.one(binary)],
            // every describe looks for new or changed binaries again
            None => self.catalog.scan(),
        };
        self.add(binaries)
    }
    fn load(&mut self, path: &str) -> Result<(Vec<Arc<dyn EffectPlugin>>, Vec<String>), String> {
        if self.only.is_some() {
            return Err("a worker loads nothing more".into());
        }
        // The file or folder handed over, and whatever else appeared in the folders meanwhile.
        // Every effect is listed, not only the ones new to this process: after a restart this
        // process has described them all, but EffectCraft registers only what a start or a load
        // lists (and keeps what it registered already).
        let mut binaries = self.catalog.add(Path::new(path))?;
        binaries.extend(self.catalog.scan());
        Ok(self.add(binaries))
    }
    fn destroy(&mut self, instance: u64) {
        effect::destroy(instance);
    }
}

fn list() -> i32 {
    let (effects, errors) = OfxProvider::new().effects();
    for e in &effects {
        let m = e.manifest();
        println!("{}\t{}\t{}\t{} parameters\t{}", m.id, m.name, m.category, m.params.len(), e.source());
    }
    for e in &errors {
        eprintln!("{e}");
    }
    0
}

/// A worker: the helper protocol for one binary's effects, plug-ins in this process. The
/// router starts it and passes it requests for those effects only.
fn worker(binary: &str) -> i32 {
    ofx_core::stdio::die_with_parent();
    // a crash says where it happened, on stderr (the router quotes it)
    ofx_core::crash::report_crashes();
    // Keep stdout for the protocol; whatever plug-ins print goes to stderr.
    let (input, output) = match ofx_core::stdio::protocol_streams() {
        Ok(s) => s,
        Err(e) => {
            log::error!("can't set up the protocol pipes: {e}");
            return 2;
        }
    };
    let mut provider = OfxProvider::new();
    provider.only = Some(PathBuf::from(binary));
    effect::set_gpu(provider.catalog.gpu());
    let r = wserve::serve_mapped(&mut provider, input, output);
    effect::shutdown();
    match r {
        Ok(()) => 0,
        Err(e) => {
            log::error!("{e}");
            1
        }
    }
}

fn main() {
    let _ = log::set_logger(&StderrLog);
    log::set_max_level(match std::env::var("EFFECTCRAFT_OFX_DEBUG").as_deref() {
        // every property a plug-in reads or sets, for finding out why one fails
        Ok("trace") => log::LevelFilter::Trace,
        Ok(_) => log::LevelFilter::Debug,
        Err(_) => log::LevelFilter::Info,
    });
    ofx_core::set_identity(identity());
    let args: Vec<String> = std::env::args().collect();
    let code = match (args.get(1).map(String::as_str), args.get(2)) {
        (Some("--describe"), Some(binary)) => catalog::describe_main(binary),
        (Some(router::WORKER_ARG), Some(binary)) => worker(binary),
        (Some("--list"), _) => list(),
        (Some(a), _) if a == HELPER_ARG => router::run(),
        _ => {
            eprintln!("effectcraft-helper-ofx: an EffectCraft effect helper that hosts OpenFX plug-ins.");
            eprintln!("Copy it into the `helpers` folder next to EffectCraft. Options: --list, --describe <binary>.");
            2
        }
    };
    // Without running plug-ins' process-exit code: some hang or crash in it.
    ofx_core::stdio::fast_exit(code);
}
