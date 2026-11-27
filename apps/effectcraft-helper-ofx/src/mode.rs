//! What kind of renders EffectCraft asks for: interactive (a viewer) or final (an export).
//!
//! EffectCraft's helper protocol (version 1) doesn't say: a `render` carries no viewer / render
//! queue / draft flag. So the router decides once, when EffectCraft starts it:
//!
//! 1. `EFFECTCRAFT_OFX_RENDER_MODE=interactive|final` when set;
//! 2. else **final** when the program that started the helper is EffectCraft's headless CLI
//!    (`effectcraft-cli`): it has no viewer, every frame it renders is output (`render`,
//!    `render-frame`, the render queue, `comp.saveFrameAs`);
//! 3. else **interactive** (the desktop app: its viewer and its render queue alike).
//!
//! Workers get the decision in the same variable. Per render, [`status`] adds what the request
//! itself shows: a frame at reduced resolution (scale < 1) in interactive mode is a draft, and in
//! final mode a frame right after the one this instance rendered last is sequential.

use ofx_protocol::RenderStatus;

pub const VAR: &str = "EFFECTCRAFT_OFX_RENDER_MODE";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Interactive,
    Final,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Interactive => "interactive",
            Mode::Final => "final",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "interactive" | "viewer" | "preview" => Some(Mode::Interactive),
            "final" | "render" | "export" => Some(Mode::Final),
            _ => None,
        }
    }
}

/// The router's decision ([`VAR`], else the program that started it), and why.
pub fn decide(var: Option<&str>, parent: Option<&str>) -> (Mode, String) {
    if let Some(v) = var.filter(|v| !v.trim().is_empty()) {
        return match Mode::parse(v) {
            Some(m) => (m, format!("{VAR}={v}")),
            None => (Mode::Interactive, format!("{VAR}={v} isn't interactive or final")),
        };
    }
    match parent {
        Some(p) if p.to_ascii_lowercase().trim_end_matches(".exe") == "effectcraft-cli" => (Mode::Final, format!("started by {p}, which has no viewer")),
        Some(p) => (Mode::Interactive, format!("started by {p}")),
        None => (Mode::Interactive, "the program that started the helper is unknown".into()),
    }
}

/// A worker's mode: what the router put in [`VAR`] (interactive when nothing).
pub fn current() -> Mode {
    static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| std::env::var(VAR).ok().as_deref().and_then(Mode::parse).unwrap_or(Mode::Interactive))
}

/// The status flags of one render at OFX time `now` and render `scale`, `last`: the OFX time
/// this instance rendered last.
pub fn status(mode: Mode, scale: f64, now: f64, last: Option<f64>) -> RenderStatus {
    match mode {
        Mode::Interactive => RenderStatus { interactive: true, sequential: false, draft: scale < 0.999 },
        Mode::Final => RenderStatus { interactive: false, sequential: last.is_some_and(|l| (now - l - 1.0).abs() < 1e-6), draft: false },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mode_comes_from_the_variable_else_from_who_started_the_helper() {
        assert_eq!(decide(Some("final"), Some("effectcraft.exe")).0, Mode::Final);
        assert_eq!(decide(Some(" Interactive "), Some("effectcraft-cli.exe")).0, Mode::Interactive);
        assert_eq!(decide(Some("bogus"), Some("effectcraft-cli.exe")).0, Mode::Interactive);
        assert_eq!(decide(None, Some("effectcraft-cli.exe")).0, Mode::Final);
        assert_eq!(decide(Some(""), Some("effectcraft-cli")).0, Mode::Final);
        assert_eq!(decide(None, Some("effectcraft.exe")).0, Mode::Interactive);
        assert_eq!(decide(None, None).0, Mode::Interactive);
    }

    #[test]
    fn statuses() {
        let s = status(Mode::Interactive, 1.0, 5.0, Some(4.0));
        assert_eq!(s, RenderStatus { interactive: true, sequential: false, draft: false });
        assert!(status(Mode::Interactive, 0.5, 5.0, None).draft);
        let f = status(Mode::Final, 0.5, 5.0, Some(4.0));
        assert_eq!(f, RenderStatus { interactive: false, sequential: true, draft: false });
        assert!(!status(Mode::Final, 1.0, 5.0, Some(5.0)).sequential);
        assert!(!status(Mode::Final, 1.0, 5.0, None).sequential);
    }
}
