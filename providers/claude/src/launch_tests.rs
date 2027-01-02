//! The arguments and folders a launch gets, up to Git inside the real sandbox.

use std::process::Command;

use akort_daemon_containment::containment::{ensure_agent_socket_dir, probe_containment_available};
use akort_daemon_kernel::test_support::{self as ts, TempDir};
use akort_providers::launch_env::ENV_CHECKOUT_RW_DIRS;
use akort_providers::pool::{ProbeOutcome, ProbeTarget};

use super::*;

const LIMIT: Duration = Duration::from_secs(60);

fn bridge() -> McpBridge {
    McpBridge {
        command: "/bin/true".into(),
        args: Vec::new(),
    }
}

fn args(spec: &LaunchSpec, resume: Option<&str>) -> Vec<String> {
    let config = ClaudeConfig::default();
    launch_args(
        &config,
        &bridge(),
        Path::new("/socks/a1"),
        spec,
        None,
        resume,
        "sess",
    )
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let at = args.iter().position(|arg| arg == name)?;
    args.get(at + 1).map(String::as_str)
}

#[test]
fn new_and_resumed_sessions_ask_the_host_and_allow_only_akorts_own_tools() {
    let mut variants = 0;
    for resume in [None, Some("sess")] {
        let args = args(&LaunchSpec::default(), resume);
        assert_eq!(flag(&args, "--permission-mode"), Some("manual"));
        assert_eq!(flag(&args, "--permission-prompt-tool"), Some("stdio"));
        assert_eq!(flag(&args, "--allowedTools"), Some("mcp__akort"));
        assert_eq!(flag(&args, "--add-dir"), Some("/socks/a1/attachments"));
        assert_eq!(flag(&args, "--effort"), None);
        let denied = flag(&args, "--disallowedTools").unwrap();
        assert!(denied.split(',').any(|tool| tool == "AskUserQuestion"));
        let session = if resume.is_some() {
            "--resume"
        } else {
            "--session-id"
        };
        assert_eq!(flag(&args, session), Some("sess"));
        variants += 1;
    }
    assert_eq!(variants, 2);
    println!("variants: {variants}");
}

#[test]
fn a_known_effort_reaches_the_command_and_any_other_is_refused() {
    let spec = |level: &str| LaunchSpec {
        effort: Some(level.into()),
        ..LaunchSpec::default()
    };
    for level in EFFORT_LEVELS {
        let spec = spec(level);
        ensure_known_effort(&spec).unwrap();
        assert_eq!(flag(&args(&spec, None), "--effort"), Some(*level));
    }
    for level in ["", "High", "ultra"] {
        let refused = ensure_known_effort(&spec(level));
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("low, medium, high, xhigh, max")),
            "{refused:?}"
        );
    }
}

/// A short root, so the socket paths fit.
struct Rig {
    root: TempDir,
    state: PathBuf,
    worktree: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akcw-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(root.join("s")).unwrap();
        let root = TempDir(root.canonicalize().unwrap());
        let (state, worktree) = (root.0.join("s"), root.0.join("w"));
        Self {
            root,
            state,
            worktree,
        }
    }

    fn cli(&self, binary: &Path, containment: ContainmentPolicy) -> ClaudeCli {
        let config = ClaudeConfig {
            binary: binary.to_owned(),
            state_dir: Some(self.state.clone()),
            containment,
            mcp_bridge: Some(bridge()),
            ..ClaudeConfig::default()
        };
        ClaudeCli::new(Arc::new(ProcfsHost), config)
    }

    fn spec(&self, rw_dirs: &str) -> LaunchSpec {
        LaunchSpec {
            cwd: self.worktree.clone(),
            env: [(ENV_CHECKOUT_RW_DIRS.to_owned(), rw_dirs.to_owned())].into(),
            ..LaunchSpec::default()
        }
    }

    /// Serves `a1`'s MCP socket until dropped.
    fn socket(&self) -> std::os::unix::net::UnixListener {
        let dir = ensure_agent_socket_dir(&self.state, "a1").unwrap();
        std::os::unix::net::UnixListener::bind(dir.join(MCP_SOCKET_FILE)).unwrap()
    }
}

async fn spawn(cli: &ClaudeCli, spec: &LaunchSpec) -> Result<SessionLaunch, PoolError> {
    let key = ts::key("a1", "claude", "acct");
    let binding = SessionBinding::fresh(Prepared::default());
    tokio::time::timeout(LIMIT, cli.spawn(&key, spec, &binding))
        .await
        .expect("the launch neither started nor failed")
}

#[tokio::test]
async fn unusable_checkout_folders_refuse_the_launch() {
    let rig = Rig::new();
    std::fs::create_dir_all(&rig.worktree).unwrap();
    let _socket = rig.socket();
    let no_sandbox = ContainmentPolicy::new()
        .with_bwrap_binary(rig.root.0.join("no-such-bwrap"))
        .with_allow_uncontained_local_workers(true);
    let cli = rig.cli(Path::new("/bin/true"), no_sandbox);
    let missing = serde_json::to_string(&[rig.root.0.join("missing")]).unwrap();
    for value in ["not json", r#"{"a":1}"#, r#"["relative"]"#, &missing] {
        let refused = spawn(&cli, &rig.spec(value)).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains(ENV_CHECKOUT_RW_DIRS)),
            "{value}: {refused:?}"
        );
    }
}

/// The host's real sandbox, or `None` with a note where it does not work.
fn real_sandbox() -> Option<ContainmentPolicy> {
    let policy = ContainmentPolicy::new();
    match probe_containment_available(&policy) {
        Ok(_) => Some(policy),
        Err(error) => {
            akort_daemon_kernel::test_support::without_rig(format!(
                "no working sandbox on this host: {error}"
            ));
            None
        }
    }
}

#[tokio::test]
async fn the_state_folder_is_never_mounted_as_a_checkout_folder() {
    let Some(policy) = real_sandbox() else { return };
    let rig = Rig::new();
    std::fs::create_dir_all(&rig.worktree).unwrap();
    let _socket = rig.socket();
    let cli = rig.cli(Path::new("/bin/true"), policy);
    let state = serde_json::to_string(&[&rig.state]).unwrap();
    let refused = spawn(&cli, &rig.spec(&state)).await;
    assert!(refused.is_err(), "{refused:?}");
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

#[tokio::test]
async fn git_works_in_a_linked_worktree_inside_the_real_sandbox() {
    let Some(policy) = real_sandbox() else { return };
    let rig = Rig::new();
    let repo = rig.root.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
    let worktree = rig.worktree.to_str().unwrap();
    git(&repo, &["worktree", "add", "-q", "-b", "side", worktree]);
    let _socket = rig.socket();

    let bin = rig.root.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let claude = bin.join("claude");
    let script = r#"#!/bin/sh
cd "$AKORT_WORKTREE" || exit 1
g() { git -c user.name=t -c user.email=t@example.invalid "$@"; }
{ g status --short && echo hi >file && g add file && g commit -q -m inside && g log --format=%s && echo all-done; } >out 2>&1
mv out result
cat >/dev/null
"#;
    // Written by a shell: a file open for writing here could leak into a concurrent fork and fail with `ETXTBSY`.
    let written = Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" >"$1" && chmod 755 "$1""#, "sh"])
        .arg(&claude)
        .arg(script)
        .status()
        .unwrap();
    assert!(written.success());

    let cli = rig.cli(&claude, policy.with_extra_ro_path(&bin));
    let shared = serde_json::to_string(&[repo.join(".git")]).unwrap();
    let launch = spawn(&cli, &rig.spec(&shared)).await.unwrap();
    // Without the egress socket the sandbox hides the socket folder.
    assert!(cli.attachments_readable(&launch).is_err());
    let result = rig.worktree.join("result");
    tokio::time::timeout(LIMIT, async {
        while !result.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the script inside the sandbox finished");
    let said = std::fs::read_to_string(&result).unwrap();
    assert!(said.contains("inside\nfirst\nall-done"), "{said}");
    cli.terminate(&launch).await.unwrap();
    git(&repo, &["rev-parse", "--verify", "-q", "side~1"]);
}

#[tokio::test]
async fn an_account_with_its_own_endpoint_is_probed_there() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = vec![0; 1024];
        let read = tokio::io::AsyncReadExt::read(&mut stream, &mut request)
            .await
            .unwrap();
        let answer = "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n";
        stream.write_all(answer.as_bytes()).await.unwrap();
        String::from_utf8_lossy(&request[..read]).into_owned()
    });
    let cli = ClaudeCli::new(Arc::new(ProcfsHost), ClaudeConfig::default());
    let target = ProbeTarget {
        account_key: "acct".into(),
        endpoint: Some(akort_daemon_kernel::state::AccountEndpoint { url, secret: None }),
        epoch: 0,
    };
    assert_eq!(cli.probe(&target).await, ProbeOutcome::Reachable);
    let request = tokio::time::timeout(LIMIT, server).await.unwrap().unwrap();
    assert!(request.starts_with("GET /v1/models "), "{request}");
}

#[test]
fn no_file_of_settings_counts_and_the_projects_instructions_still_do() {
    let project = TempDir::new("claude-texts");
    std::fs::create_dir_all(project.0.join(".claude")).unwrap();
    let spec = LaunchSpec {
        cwd: project.0.clone(),
        ..LaunchSpec::default()
    };
    let folder = project.0.to_string_lossy().into_owned();
    let agents = project.0.join("AGENTS.md").to_string_lossy().into_owned();
    let mut variants = 0;
    for (text, handed_in) in [
        (None, None),
        (Some("AGENTS.md"), Some(agents.as_str())),
        (Some(".claude/CLAUDE.md"), None),
        (Some("CLAUDE.md"), None),
    ] {
        if let Some(text) = text {
            std::fs::write(project.0.join(text), "instructions").unwrap();
        }
        for resume in [None, Some("sess")] {
            let args = args(&spec, resume);
            let sources: Vec<_> = args.iter().filter(|arg| arg.contains("sources")).collect();
            assert_eq!(sources, ["--setting-sources="], "{text:?}");
            let mut pairs = args.windows(2);
            assert!(pairs.any(|pair| pair[0] == "--add-dir" && pair[1] == folder));
            let file = flag(&args, "--append-system-prompt-file");
            assert_eq!(file, handed_in, "{text:?}");
            variants += 1;
        }
    }
    assert_eq!(variants, 8);
    println!("variants: {variants}");
}

/// A project with `text` at `place` as `make` puts it there; answers what is handed in.
fn handed_in(place: &str, make: impl FnOnce(&Path, &Path)) -> Vec<String> {
    let (project, outside) = (TempDir::new("claude-text"), TempDir::new("claude-else"));
    for dir in [&project.0, &outside.0] {
        std::fs::create_dir_all(dir.join("kept/rules")).unwrap();
        for text in ["kept/CLAUDE.md", "kept/rules/a.md"] {
            std::fs::write(dir.join(text), "instructions").unwrap();
        }
    }
    let place = project.0.join(place);
    std::fs::create_dir_all(place.parent().unwrap()).unwrap();
    make(&place, &outside.0.join("kept"));
    let root = project.0.to_string_lossy().into_owned();
    let args = project_texts(&project.0).into_iter();
    args.map(|arg| arg.replace(&root, "project")).collect()
}

#[test]
fn only_files_inside_the_project_are_handed_in() {
    use std::os::unix::fs::symlink;
    const ADDED: [&str; 2] = ["--add-dir", "project"];
    const AGENTS: [&str; 2] = ["--append-system-prompt-file", "project/AGENTS.md"];
    let mut variants = 0;
    let mut check = |case: &str, got: Vec<String>, expected: &[&str]| {
        assert_eq!(got, expected, "{case}");
        variants += 1;
    };
    // Where a link stands, and what it leads to below the folder "kept", inside and outside.
    for (place, target) in [
        ("CLAUDE.md", "CLAUDE.md"),
        (".claude/CLAUDE.md", "CLAUDE.md"),
        (".claude", ""),
        (".claude/rules", "rules"),
        (".claude/rules/deep/a.md", "rules/a.md"),
    ] {
        let outside = handed_in(place, |at, kept| symlink(kept.join(target), at).unwrap());
        check(&format!("{place} leads outside"), outside, &[]);
        let inside = handed_in(place, |at, _| {
            let depth = "../".repeat(place.matches('/').count());
            symlink(format!("{depth}kept/{target}"), at).unwrap();
        });
        check(&format!("{place} leads inside"), inside, &ADDED);
    }
    let agents = |make: fn(&Path, &Path)| handed_in("AGENTS.md", make);
    let both = [ADDED, AGENTS].concat();
    check("missing", agents(|_, _| ()), &ADDED);
    check(
        "a folder",
        agents(|at, _| std::fs::create_dir(at).unwrap()),
        &ADDED,
    );
    let pipe = agents(|at, _| {
        let made = Command::new("mkfifo").arg(at).status();
        assert!(made.unwrap().success());
    });
    check("a pipe", pipe, &ADDED);
    let large = agents(|at, _| {
        let file = std::fs::File::create(at).unwrap();
        file.set_len(MAX_TEXT_BYTES + 1).unwrap();
    });
    check("too large", large, &ADDED);
    let outside = agents(|at, kept| symlink(kept.join("CLAUDE.md"), at).unwrap());
    check("AGENTS.md leads outside", outside, &ADDED);
    let inside = agents(|at, _| symlink("kept/CLAUDE.md", at).unwrap());
    check("AGENTS.md leads inside", inside, &both);
    let circle = handed_in(".claude/rules/a", |at, _| symlink("..", at).unwrap());
    check("a circle", circle, &[]);
    assert_eq!(variants, 17);
    println!("variants: {variants}");
}

#[test]
fn a_folder_of_rules_that_cannot_be_listed_is_not_handed_in() {
    use std::os::unix::fs::PermissionsExt;
    let project = TempDir::new("claude-unlisted");
    let rules = project.0.join(".claude/rules");
    std::fs::create_dir_all(&rules).unwrap();
    let mode = |mode| std::fs::set_permissions(&rules, PermissionsExt::from_mode(mode)).unwrap();
    assert_eq!(project_texts(&project.0).len(), 2);
    mode(0o300);
    let (listed, texts) = (rules.read_dir().is_ok(), project_texts(&project.0));
    mode(0o700);
    if listed {
        eprintln!("SKIP: this user can list every folder");
        return;
    }
    assert_eq!(texts, Vec::<String>::new());
}
