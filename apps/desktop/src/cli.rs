use std::path::PathBuf;

use akort_client::BackendMode;
use akort_gpui::session::VIEW_STEMS;

pub const USAGE: &str = "usage: akort-desktop [--backend shadow|unix:///path/to/akortd.sock|grpc://loopback:port|grpcs://host:port|coord+wss://relay/path] [--token-file <path>] [--t3-history <absolute-bridge.cjs>] [--t3-thread <id>] [--dev] [--size WxH] [--view <stem>] [--screenshot <path.png>]\n\ngrpcs:// and coord+wss:// reach a paired host only: they need the pins and device identity pairing stores, and fail closed without them.";

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub backend: BackendMode,
    pub token_file: Option<PathBuf>,
    pub t3_history: Option<PathBuf>,
    pub t3_thread: Option<String>,
    pub dev: bool,
    pub size: (u32, u32),
    pub view: Option<String>,
    pub screenshot: Option<PathBuf>,
}

/// Resolves the default local daemon state directory: `$AKORT_STATE_DIR`, else `$XDG_STATE_HOME/akort`, else `$HOME/.local/state/akort`.
#[cfg(unix)]
pub fn default_state_dir() -> PathBuf {
    resolve_state_dir(|key| std::env::var(key).ok())
}

#[cfg(any(unix, test))]
fn resolve_state_dir(get_env: impl Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(dir) = get_env("AKORT_STATE_DIR").filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = get_env("XDG_STATE_HOME").filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(xdg).join("akort");
    }
    if let Some(home) = get_env("HOME").filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("akort");
    }
    std::env::temp_dir().join("akort")
}

fn default_backend() -> BackendMode {
    #[cfg(unix)]
    {
        BackendMode::local_unix(&default_state_dir())
    }
    #[cfg(not(unix))]
    {
        BackendMode::Shadow
    }
}

/// Rejects malformed endpoints, unknown names and incompatible capture inputs.
pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut parsed = Args {
        backend: default_backend(),
        token_file: None,
        t3_history: None,
        t3_thread: None,
        dev: false,
        size: (1440, 900),
        view: None,
        screenshot: None,
    };
    while let Some(flag) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--backend" => {
                parsed.backend =
                    BackendMode::parse(&value("--backend")?).map_err(|e| e.to_string())?;
            }
            "--token-file" => parsed.token_file = Some(PathBuf::from(value("--token-file")?)),
            "--t3-history" => {
                let path = PathBuf::from(value("--t3-history")?);
                if !path.is_absolute()
                    || !path.is_file()
                    || path.extension().and_then(|e| e.to_str()) != Some("cjs")
                {
                    return Err("--t3-history must name an existing absolute .cjs file".to_owned());
                }
                parsed.t3_history = Some(path);
            }
            "--t3-thread" => {
                let id = value("--t3-thread")?;
                if id.trim().is_empty() || id.len() > 4096 || id.chars().any(char::is_control) {
                    return Err("--t3-thread needs a valid thread ID".to_owned());
                }
                parsed.t3_thread = Some(id);
            }
            "--dev" => parsed.dev = true,
            "--size" => parsed.size = parse_size(&value("--size")?)?,
            "--view" => {
                let view = value("--view")?;
                if !VIEW_STEMS.contains(&view.as_str()) {
                    return Err(format!("unknown view `{view}`"));
                }
                parsed.view = Some(view);
            }
            "--screenshot" => {
                let path = PathBuf::from(value("--screenshot")?);
                if path.extension().and_then(|e| e.to_str()) != Some("png") {
                    return Err("--screenshot must name a .png file".to_owned());
                }
                parsed.screenshot = Some(path);
            }
            "-h" | "--help" => return Err(USAGE.to_owned()),
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if parsed.t3_thread.is_some() && parsed.t3_history.is_none() {
        return Err("--t3-thread requires --t3-history".to_owned());
    }
    Ok(parsed)
}

fn parse_size(value: &str) -> Result<(u32, u32), String> {
    let (w, h) = value
        .split_once('x')
        .ok_or_else(|| format!("--size must be WxH, got `{value}`"))?;
    let parse = |s: &str| {
        s.parse::<u32>()
            .ok()
            .filter(|n| (320..=8192).contains(n))
            .ok_or_else(|| format!("--size dimensions must be 320..=8192, got `{value}`"))
    };
    Ok((parse(w)?, parse(h)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Args, String> {
        parse(list.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn defaults_are_local_unix_prod_1440x900() {
        let a = args(&[]).unwrap();
        #[cfg(unix)]
        assert_eq!(a.backend, BackendMode::local_unix(&default_state_dir()));
        #[cfg(not(unix))]
        assert_eq!(a.backend, BackendMode::Shadow);
        assert_eq!(a.token_file, None);
        assert!(!a.dev);
        assert_eq!(a.size, (1440, 900));
    }

    #[test]
    fn explicit_shadow_backend_is_opt_in() {
        let a = args(&["--backend", "shadow"]).unwrap();
        assert_eq!(a.backend, BackendMode::Shadow);
    }

    #[test]
    fn state_dir_precedence_prefers_akort_then_xdg_then_home() {
        let from_akort = resolve_state_dir(|k| match k {
            "AKORT_STATE_DIR" => Some("/custom/akort".to_owned()),
            "XDG_STATE_HOME" => Some("/xdg/state".to_owned()),
            "HOME" => Some("/home/alice".to_owned()),
            _ => None,
        });
        assert_eq!(from_akort, PathBuf::from("/custom/akort"));

        let from_xdg = resolve_state_dir(|k| match k {
            "XDG_STATE_HOME" => Some("/xdg/state".to_owned()),
            "HOME" => Some("/home/alice".to_owned()),
            _ => None,
        });
        assert_eq!(from_xdg, PathBuf::from("/xdg/state/akort"));

        let from_home = resolve_state_dir(|k| match k {
            "HOME" => Some("/home/alice".to_owned()),
            _ => None,
        });
        assert_eq!(from_home, PathBuf::from("/home/alice/.local/state/akort"));
    }

    #[test]
    fn unix_backend_and_token_file_parse() {
        let a = args(&[
            "--backend",
            "unix:///var/run/akort/akortd.sock",
            "--token-file",
            "/var/run/akort/session.token",
        ])
        .unwrap();
        assert_eq!(
            a.backend,
            BackendMode::Unix {
                path: PathBuf::from("/var/run/akort/akortd.sock"),
            }
        );
        assert_eq!(
            a.token_file,
            Some(PathBuf::from("/var/run/akort/session.token"))
        );
    }

    #[test]
    fn capture_flags_parse() {
        let a = args(&[
            "--backend",
            "grpc://127.0.0.1:50051",
            "--dev",
            "--size",
            "2560x1440",
            "--view",
            "w2-4k",
            "--screenshot",
            "/tmp/x.png",
        ])
        .unwrap();
        assert!(matches!(a.backend, BackendMode::Grpc { .. }));
        assert!(a.dev);
        assert_eq!(a.size, (2560, 1440));
        assert_eq!(a.view.as_deref(), Some("w2-4k"));
    }

    #[test]
    fn accepts_inline_agent_chat_and_all_view_stems() {
        let inline = args(&["--view", "131-inline-agent-chat"]).unwrap();
        assert_eq!(inline.view.as_deref(), Some("131-inline-agent-chat"));
        assert_eq!(VIEW_STEMS.len(), 35);
        for w2 in [
            "w2-tree",
            "w2-new-thread-popover",
            "w2-context-handoff",
            "w2-account-popover",
            "w2-environments-3mode",
            "w2-portrait",
            "w2-4k",
        ] {
            assert!(VIEW_STEMS.contains(&w2), "missing Wave 2 stem `{w2}`");
        }
        for stem in VIEW_STEMS {
            let parsed = args(&["--view", stem]).unwrap();
            assert_eq!(parsed.view.as_deref(), Some(stem));
        }
    }

    #[test]
    fn rejects_bad_input() {
        assert!(args(&["--backend", "http://x"]).is_err());
        assert!(args(&["--backend", "grpc://mac-studio.tailnet:50051"]).is_err());
        assert!(matches!(
            args(&["--backend", "grpcs://mac-studio.tailnet:7443"])
                .unwrap()
                .backend,
            BackendMode::GrpcTls { pins: None, .. }
        ));
        assert!(matches!(
            args(&["--backend", "coord+wss://relay.example.org/v3/tunnel"])
                .unwrap()
                .backend,
            BackendMode::Coord { peer: None, .. }
        ));
        assert!(args(&["--backend", "unix://"]).is_err());
        assert!(args(&["--backend", "unix://@abstract"]).is_err());
        assert!(args(&["--mode", "guided"]).is_err());
        assert!(args(&["--mode", "dense"]).is_err());
        assert!(args(&["--size", "1440"]).is_err());
        assert!(args(&["--view", "999-nope"]).is_err());
        assert!(args(&["--screenshot", "/tmp/x.jpg"]).is_err());
        assert!(args(&["--wat"]).is_err());
    }
}
