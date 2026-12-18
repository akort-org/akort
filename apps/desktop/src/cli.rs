use std::path::PathBuf;

use akort_client::BackendMode;
use akort_gpui::session::VIEW_STEMS;

pub const USAGE: &str = "usage: akort-desktop [--backend shadow|unix:///path/to/akortd.sock|npipe://akortd-<SID>|grpc://loopback:port|grpcs://host:port|coord+wss://relay/path] [--state-dir <dir>] [--token-file <path>] [--seed-atlas] [--dev] [--size WxH] [--view <stem>] [--screenshot <path.png>]\n\nWithout --backend the desktop uses local IPC (the akortd.sock in the state dir on Unix, the per-user npipe:// named pipe on Windows) and starts and supervises akortd itself. --seed-atlas asks a daemon it starts to seed demo data. grpcs:// and coord+wss:// reach a paired host only: they need the pins and device identity pairing stores, and fail closed without them.";

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub backend: BackendMode,
    pub state_dir: PathBuf,
    pub token_file: Option<PathBuf>,
    pub seed_atlas: bool,
    pub dev: bool,
    pub size: (u32, u32),
    pub view: Option<String>,
    pub screenshot: Option<PathBuf>,
}

/// The local daemon state directory: `$AKORT_STATE_DIR`, then `%LOCALAPPDATA%\akort` on Windows, then
/// `$XDG_STATE_HOME/akort`, then `$HOME/.local/state/akort`, then `<temp>/akort`.
pub fn default_state_dir() -> PathBuf {
    resolve_state_dir(cfg!(windows), |key| std::env::var(key).ok())
}

fn resolve_state_dir(is_windows: bool, get_env: impl Fn(&str) -> Option<String>) -> PathBuf {
    let set = |key: &str| get_env(key).filter(|value| !value.trim().is_empty());
    if let Some(dir) = set("AKORT_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if is_windows && let Some(local) = set("LOCALAPPDATA") {
        return PathBuf::from(local).join("akort");
    }
    if let Some(xdg) = set("XDG_STATE_HOME") {
        return PathBuf::from(xdg).join("akort");
    }
    if let Some(home) = set("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("akort");
    }
    std::env::temp_dir().join("akort")
}

/// Whether `mode` is this machine's daemon over local IPC, the only mode the desktop supervises.
pub fn is_local_ipc(mode: &BackendMode) -> bool {
    matches!(
        mode,
        BackendMode::Unix { .. } | BackendMode::NamedPipe { .. }
    )
}

/// Rejects malformed endpoints, unknown names and incompatible capture inputs.
pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut backend = None;
    let mut state_dir = None;
    let mut parsed = Args {
        backend: BackendMode::Shadow,
        state_dir: PathBuf::new(),
        token_file: None,
        seed_atlas: false,
        dev: false,
        size: (1440, 900),
        view: None,
        screenshot: None,
    };
    while let Some(flag) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--backend" => {
                backend =
                    Some(BackendMode::parse(&value("--backend")?).map_err(|e| e.to_string())?);
            }
            "--state-dir" => {
                let dir = value("--state-dir")?;
                if dir.trim().is_empty() {
                    return Err("--state-dir needs a non-empty path".to_owned());
                }
                state_dir = Some(PathBuf::from(dir));
            }
            "--token-file" => parsed.token_file = Some(PathBuf::from(value("--token-file")?)),
            "--seed-atlas" => parsed.seed_atlas = true,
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
    // An explicit socket lives in its daemon's state dir, which also holds its `session.token`.
    let socket_dir = match &backend {
        Some(BackendMode::Unix { path }) => path.parent().map(PathBuf::from),
        _ => None,
    };
    parsed.state_dir = state_dir.or(socket_dir).unwrap_or_else(default_state_dir);
    parsed.backend = match backend {
        Some(mode) => mode,
        None => BackendMode::local_ipc(&parsed.state_dir).map_err(|e| e.to_string())?,
    };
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
    fn defaults_are_local_ipc_prod_1440x900() {
        let a = args(&[]).unwrap();
        assert_eq!(a.state_dir, default_state_dir());
        assert!(
            is_local_ipc(&a.backend),
            "never Shadow or TCP: {:?}",
            a.backend
        );
        #[cfg(unix)]
        assert_eq!(
            a.backend,
            BackendMode::Unix {
                path: default_state_dir().join("akortd.sock")
            }
        );
        #[cfg(windows)]
        assert!(matches!(a.backend, BackendMode::NamedPipe { .. }));
        assert_eq!(a.token_file, None);
        assert!(!a.seed_atlas, "--seed-atlas is opt-in");
        assert!(!a.dev);
        assert_eq!(a.size, (1440, 900));
    }

    #[test]
    fn explicit_shadow_backend_is_opt_in() {
        let a = args(&["--backend", "shadow"]).unwrap();
        assert_eq!(a.backend, BackendMode::Shadow);
        assert!(!is_local_ipc(&a.backend));
    }

    #[test]
    fn seed_atlas_is_explicit_opt_in() {
        assert!(args(&["--seed-atlas"]).unwrap().seed_atlas);
        assert!(!args(&["--dev"]).unwrap().seed_atlas);
    }

    #[test]
    fn state_dir_flag_drives_the_default_local_ipc_backend() {
        let a = args(&["--state-dir", "/srv/akort-state"]).unwrap();
        assert_eq!(a.state_dir, PathBuf::from("/srv/akort-state"));
        #[cfg(unix)]
        assert_eq!(
            a.backend,
            BackendMode::Unix {
                path: PathBuf::from("/srv/akort-state/akortd.sock")
            }
        );
        assert!(args(&["--state-dir"]).is_err());
        assert!(args(&["--state-dir", " "]).is_err());
    }

    #[test]
    fn explicit_socket_implies_its_state_dir_unless_overridden() {
        let a = args(&["--backend", "unix:///run/akort/akortd.sock"]).unwrap();
        assert_eq!(a.state_dir, PathBuf::from("/run/akort"));
        let b = args(&[
            "--backend",
            "unix:///run/akort/akortd.sock",
            "--state-dir",
            "/elsewhere",
        ])
        .unwrap();
        assert_eq!(b.state_dir, PathBuf::from("/elsewhere"));
        let remote = args(&["--backend", "grpc://127.0.0.1:50051"]).unwrap();
        assert_eq!(remote.state_dir, default_state_dir());
        assert!(!is_local_ipc(&remote.backend));
    }

    #[test]
    fn named_pipe_backend_parses_as_local_ipc() {
        let a = args(&["--backend", "npipe://akortd-S-1-5-21-1-2-3-1001"]).unwrap();
        assert!(matches!(a.backend, BackendMode::NamedPipe { .. }));
        assert!(is_local_ipc(&a.backend));
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn unix_state_dir_precedence_prefers_akort_then_xdg_then_home() {
        let all = [
            ("AKORT_STATE_DIR", "/custom/akort"),
            ("LOCALAPPDATA", "/ignored/on/unix"),
            ("XDG_STATE_HOME", "/xdg/state"),
            ("HOME", "/home/alice"),
        ];
        assert_eq!(
            resolve_state_dir(false, env(&all)),
            PathBuf::from("/custom/akort")
        );
        assert_eq!(
            resolve_state_dir(false, env(&all[1..])),
            PathBuf::from("/xdg/state/akort")
        );
        assert_eq!(
            resolve_state_dir(false, env(&all[3..])),
            PathBuf::from("/home/alice/.local/state/akort")
        );
        assert_eq!(
            resolve_state_dir(false, env(&[("HOME", "  ")])),
            std::env::temp_dir().join("akort")
        );
    }

    #[test]
    fn windows_state_dir_prefers_localappdata_after_akort_state_dir() {
        let local = r"C:\Users\alice\AppData\Local";
        let all = [
            ("AKORT_STATE_DIR", r"D:\akort"),
            ("LOCALAPPDATA", local),
            ("XDG_STATE_HOME", "/xdg/state"),
            ("HOME", "/home/alice"),
        ];
        assert_eq!(
            resolve_state_dir(true, env(&all)),
            PathBuf::from(r"D:\akort")
        );
        assert_eq!(
            resolve_state_dir(true, env(&all[1..])),
            PathBuf::from(local).join("akort")
        );
        assert_eq!(
            resolve_state_dir(true, env(&all[2..])),
            PathBuf::from("/xdg/state/akort")
        );
        assert_eq!(
            resolve_state_dir(true, env(&all[3..])),
            PathBuf::from("/home/alice/.local/state/akort")
        );
        assert_eq!(
            resolve_state_dir(true, env(&[])),
            std::env::temp_dir().join("akort")
        );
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
