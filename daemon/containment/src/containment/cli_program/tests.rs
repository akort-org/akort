use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::process::Output;

use super::*;
use crate::containment::mounts::cli_scope;
use crate::containment::{
    ContainmentMode, ContainmentPolicy, SpawnIo, WorkerSandboxSpec, collect_sandbox_env,
    ensure_agent_socket_dir, hidden_program, is_os_ro_mounted, launch_contained, os_ro_mounts,
    planned_bwrap_mount_args, probe_containment_available, validate_spec,
};

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    work: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akp-{}", &id[id.len() - 8..]));
        let fx = Self {
            home: root.join("home"),
            work: root.join("work"),
            state: root.join("home/.local/state/akort"),
            root,
        };
        for dir in [&fx.work, &fx.state] {
            std::fs::create_dir_all(dir).unwrap();
        }
        fx
    }

    fn script(&self, path: &str, body: &str) -> PathBuf {
        let path = self.home.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A shell writes it: a file open for writing here could leak into a concurrent fork and fail with `ETXTBSY`.
        let written = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$2" >"$1" && chmod 755 "$1""#, "sh"])
            .arg(&path)
            .arg(body)
            .status();
        assert!(written.unwrap().success());
        path
    }

    fn link(&self, target: impl AsRef<Path>, link: &str) -> PathBuf {
        let link = self.home.join(link);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(target, &link).unwrap();
        link
    }

    fn spec(&self, program: impl Into<PathBuf>, path: &str) -> WorkerSandboxSpec {
        let sockets = ensure_agent_socket_dir(&self.state, "agent-w1").unwrap();
        WorkerSandboxSpec::new("agent-w1", &self.work, sockets)
            .with_extra_env("HOME", self.home.display().to_string())
            .with_extra_env("PATH", path)
            .with_cli_program(program)
    }

    fn mounts(&self, program: impl Into<PathBuf>, path: &str) -> Vec<Mount> {
        let program = program.into();
        let spec = self.spec(&program, path);
        let paths = validate_spec(&ContainmentPolicy::new(), &spec).unwrap();
        let mut planned = os_ro_mounts();
        planned.push(Mount::Bind(paths.worktree.clone()));
        let env = collect_sandbox_env(&spec, &paths);
        cli_mounts(&cli_scope(&planned, &spec, &paths, &env), &program).unwrap()
    }

    fn refusal(&self, program: &Path) -> String {
        let spec = self.spec(program, "/usr/bin:/bin");
        let policy = ContainmentPolicy::new();
        let refused = planned_bwrap_mount_args(&policy, &spec).unwrap_err();
        assert!(matches!(refused, ContainmentError::InvalidSpec(_)));
        assert!(hidden_program(&policy, &spec, program).is_err());
        refused.to_string()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// `None` where bubblewrap cannot run.
async fn run(spec: &WorkerSandboxSpec, program: &Path) -> Option<Output> {
    let policy = ContainmentPolicy::new();
    if let Err(error) = probe_containment_available(&policy) {
        akort_daemon_kernel::test_support::without_rig(format!("bwrap sandbox: {error}"));
        return None;
    }
    assert_eq!(hidden_program(&policy, spec, program).unwrap(), None);
    let launched = launch_contained(&policy, spec, program, &["arg"], SpawnIo::piped()).unwrap();
    assert_eq!(launched.mode, ContainmentMode::Contained);
    let exit = launched.child.wait_with_output();
    let limit = std::time::Duration::from_secs(30);
    Some(tokio::time::timeout(limit, exit).await.unwrap().unwrap())
}

fn printed(output: &Output) -> &str {
    assert!(output.status.success(), "{output:?}");
    std::str::from_utf8(&output.stdout).unwrap()
}

fn link_mount(target: &str, link: PathBuf) -> Mount {
    Mount::Symlink {
        target: target.into(),
        link,
    }
}

#[tokio::test]
async fn a_home_cli_behind_a_link_runs_and_stays_read_only() {
    let fx = Fixture::new();
    let body = "#!/bin/sh\n\
        for f in \"$0\" \"$(readlink -f \"$0\")\"; do\n\
        if (echo broken >>\"$f\") 2>/dev/null; then echo WRITABLE; fi; done\n\
        if rm -f \"$(readlink -f \"$0\")\" 2>/dev/null; then echo REMOVED; fi\n\
        ls -A \"$HOME\" \"$HOME/.local/share/claude/versions\"\n\
        echo ran $1\n";
    let file = fx.script(".local/share/claude/versions/2.1.0", body);
    fx.script(".local/share/claude/versions/2.0.0", body);
    fx.script(".claude/.credentials.json", "secret");
    let link = fx.link("../share/claude/versions/2.1.0", ".local/bin/claude");
    assert_eq!(
        fx.mounts(&link, "/usr/bin"),
        [
            link_mount("../share/claude/versions/2.1.0", link.clone()),
            Mount::RoBind(file.clone()),
        ]
    );
    for (program, path) in [
        (link.as_path(), "/usr/bin:/bin".to_owned()),
        (
            Path::new("claude"),
            format!("{}:/usr/bin:/bin", link.parent().unwrap().display()),
        ),
    ] {
        let spec = fx.spec(program, &path);
        let Some(output) = run(&spec, program).await else {
            return;
        };
        let out = printed(&output);
        assert!(out.ends_with("ran arg\n"), "{out}");
        for unwanted in ["WRITABLE", "REMOVED", ".claude", "2.0.0"] {
            assert!(!out.lines().any(|line| line == unwanted), "{out}");
        }
    }
    assert_eq!(std::fs::read_to_string(file).unwrap(), body);
}

#[tokio::test]
async fn an_npm_cli_runs_with_its_package_and_its_own_interpreter() {
    let fx = Fixture::new();
    // `node` stands in as a shell script; the kernel accepts one as `env`'s target.
    let node = fx.script(
        ".nvm/versions/node/v20/bin/node",
        "#!/bin/sh\ncat \"$(dirname \"$(readlink -f \"$1\")\")/../lib/part.js\"\n",
    );
    let package = ".nvm/versions/node/v20/lib/node_modules/@openai/codex";
    fx.script(&format!("{package}/bin/codex.js"), "#!/usr/bin/env node\n");
    fx.script(&format!("{package}/lib/part.js"), "part\n");
    let target = "../lib/node_modules/@openai/codex/bin/codex.js";
    let link = fx.link(target, ".nvm/versions/node/v20/bin/codex");
    let path = format!("{}:/usr/bin:/bin", link.parent().unwrap().display());
    assert_eq!(
        fx.mounts("codex", &path),
        [
            link_mount(target, link),
            Mount::RoBind(fx.home.join(package)),
            Mount::RoBind(node),
        ]
    );
    let spec = fx.spec("codex", &path);
    if let Some(output) = run(&spec, Path::new("codex")).await {
        assert_eq!(printed(&output), "part\n");
    }
}

#[tokio::test]
async fn a_pnpm_wrapper_runs_with_the_store_it_links_into() {
    let fx = Fixture::new();
    let pnpm = ".local/share/pnpm";
    let package = format!("{pnpm}/global/5/.pnpm/codex@1/node_modules/codex");
    fx.script(
        &format!("{package}/bin/codex.sh"),
        "#!/bin/sh\necho store\n",
    );
    let modules = format!("{pnpm}/global/5/node_modules/codex");
    let target = "../.pnpm/codex@1/node_modules/codex";
    let link = fx.link(target, &modules);
    let wrapper = fx.script(
        &format!("{pnpm}/codex"),
        "#!/bin/sh\nbasedir=$(dirname \"$0\")\nif [ -x \"$basedir/node\" ]; then\n  exec \"$basedir/node\"  \"$basedir/global/5/node_modules/codex/bin/codex.sh\" \"$@\"\nelse\n  exec sh  \"$basedir/global/5/node_modules/codex/bin/codex.sh\" \"$@\"\nfi\n",
    );
    assert_eq!(
        fx.mounts(&wrapper, "/usr/bin:/bin"),
        [
            Mount::RoBind(wrapper.clone()),
            link_mount(target, link),
            Mount::RoBind(fx.home.join(pnpm).join("global/5/.pnpm")),
        ]
    );
    let spec = fx.spec(&wrapper, "/usr/bin:/bin");
    if let Some(output) = run(&spec, &wrapper).await {
        assert_eq!(printed(&output), "store\n");
    }
}

#[test]
fn install_roots_are_narrow() {
    for (file, root) in [
        ("/h/.local/bin/claude", "/h/.local/bin/claude"),
        ("/h/n/lib/node_modules/a/cli.js", "/h/n/lib/node_modules/a"),
        (
            "/h/n/lib/node_modules/@s/a/node_modules/b/x",
            "/h/n/lib/node_modules/@s/a",
        ),
        (
            "/h/.bun/install/global/node_modules/@s/a/cli.js",
            "/h/.bun/install/global/node_modules",
        ),
        (
            "/h/pnpm/store/v10/links/@s/a/1/hash/node_modules/@s/a/cli.js",
            "/h/pnpm/store/v10/links",
        ),
    ] {
        assert_eq!(install_root(Path::new(file)), Path::new(root), "{file}");
    }
}

const OWN_OPT: &str = "AKORT_TEST_OWN_OPT";

/// Runs `test` again where `/opt` is `opt`.
fn rerun_with_opt(test: &str, opt: &Path) {
    let outer = |program: &OsStr| {
        let mut outer = std::process::Command::new("/usr/bin/bwrap");
        outer.args(["--dev-bind", "/", "/", "--bind"]).arg(opt);
        outer.args(["/opt", "--"]).arg(program);
        outer
    };
    let possible = outer(OsStr::new("/bin/true")).status();
    if !Path::new("/opt").is_dir() || !possible.is_ok_and(|status| status.success()) {
        akort_daemon_kernel::test_support::without_rig("bwrap sandbox: cannot replace /opt here");
        return;
    }
    let output = outer(std::env::current_exe().unwrap().as_os_str())
        .args(["--exact", "--nocapture"])
        .arg(format!("containment::cli_program::tests::{test}"))
        .env(OWN_OPT, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    eprint!("{stderr}");
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{stderr}"
    );
}

#[tokio::test]
async fn a_wrapper_runs_its_cli_under_opt_read_only_without_exposing_other_opt_files() {
    let fx = Fixture::new();
    if std::env::var_os(OWN_OPT).is_none() {
        fx.script(
            "opt/claude-code/bin/claude",
            "#!/bin/sh\nif (echo broken >>\"$0\") 2>/dev/null; then echo WRITABLE; fi\nif test -e /opt/other/secret; then echo LEAKED; fi\necho \"ran $0 $1\"\n",
        );
        std::fs::create_dir_all(fx.home.join("opt/other")).unwrap();
        std::fs::write(fx.home.join("opt/other/secret"), "top-secret").unwrap();
        rerun_with_opt(
            "a_wrapper_runs_its_cli_under_opt_read_only_without_exposing_other_opt_files",
            &fx.home.join("opt"),
        );
        return;
    }
    let cli = Path::new("/opt/claude-code/bin/claude");
    let wrapper = fx.script(
        "bin/claude",
        "#!/bin/sh\nexec /opt/claude-code/bin/claude \"$@\"\n",
    );
    assert!(!os_ro_mounts().contains(&Mount::RoBind("/opt".into())));
    assert!(!is_os_ro_mounted(cli, &fx.state));
    for program in [cli, &wrapper] {
        let spec = fx.spec(program, "/usr/bin:/bin");
        if let Some(output) = run(&spec, program).await {
            assert_eq!(printed(&output), format!("ran {} arg\n", cli.display()));
        }
    }
}

#[test]
fn wrapper_refuses_non_executable_traversal_home_root_and_git_worktrees() {
    let fx = Fixture::new();
    let claude_json = fx.home.join(".claude.json");
    std::fs::write(&claude_json, "{\"oauthAccount\":{}}").unwrap();
    assert!(exposes_private_dir(&claude_json, std::slice::from_ref(&fx.home)).is_some());

    // Executable directly at $HOME/.claude.json is refused through grant().
    let home_exec = fx.script(".claude-exec", "#!/bin/sh\n");
    assert!(fx.refusal(&home_exec).contains("directly inside user home"));

    // Symlink directly at $HOME/.claude-link -> real bin is also refused through grant().
    let real_bin = fx.script(".local/share/tool/bin/run", "#!/bin/sh\n");
    let home_link = fx.link(&real_bin, ".claude-link");
    assert!(fx.refusal(&home_link).contains("directly inside user home"));

    // Lexical traversal `$basedir/../../docs/notes.txt` cannot escape wrapper basedir even for a non-home-root file.
    let data_file = fx.home.join("docs/notes.txt");
    std::fs::create_dir_all(data_file.parent().unwrap()).unwrap();
    std::fs::write(&data_file, "plain data").unwrap();
    let traversal_wrap = fx.script(
        ".local/bin/escape",
        "#!/bin/sh\nexec /bin/sh \"$basedir/../../docs/notes.txt\"\n",
    );
    let traversal_mounts = fx.mounts(&traversal_wrap, "/usr/bin:/bin");
    assert!(
        !traversal_mounts.contains(&Mount::RoBind(data_file.clone())),
        "traversal wrapper must never mount files outside basedir: {traversal_mounts:?}"
    );

    // Non-executable shebang target is ignored (never mounted).
    let bad_shebang = fx.script(
        ".local/bin/bad-shebang",
        &format!("#!{}\n", data_file.display()),
    );
    let shebang_mounts = fx.mounts(&bad_shebang, "/usr/bin:/bin");
    assert!(
        !shebang_mounts.contains(&Mount::RoBind(data_file.clone())),
        "non-executable shebang must never be mounted: {shebang_mounts:?}"
    );

    // Non-executable data file in exec position is ignored.
    let wrapper = fx.script(
        ".local/bin/wrap",
        &format!(
            "#!/bin/sh\nexec {} \"{}\"\n",
            data_file.display(),
            claude_json.display()
        ),
    );
    let mounts = fx.mounts(&wrapper, "/usr/bin");
    assert!(
        !mounts.contains(&Mount::RoBind(data_file))
            && !mounts.contains(&Mount::RoBind(claude_json)),
        "wrapper must never mount non-executable targets or $HOME dotfiles: {mounts:?}"
    );

    // A CLI sitting inside another project's git repository/worktree is refused for auto-mount.
    let other_repo = fx.home.join("other-project");
    std::fs::create_dir_all(other_repo.join(".git")).unwrap();
    let repo_cli = fx.script("other-project/bin/claude", "#!/bin/sh\n");
    assert!(
        fx.refusal(&repo_cli).contains("git repository/worktree"),
        "CLI in another git repo must be refused"
    );
}

#[test]
fn a_cli_in_the_state_dir_or_a_private_folder_is_refused() {
    let fx = Fixture::new();
    let in_state = fx.script(".local/state/akort/claude", "#!/bin/sh\n");
    let to_state = fx.link(&in_state, ".local/bin/to-state");
    for program in [&in_state, &to_state] {
        let reason = fx.refusal(program);
        assert!(reason.contains("overlaps daemon state dir"), "{reason}");
    }
    for private in [
        ".claude/local",
        ".codex/bin",
        ".gemini",
        ".config/x",
        ".ssh",
    ] {
        let file = fx.script(&format!("{private}/claude"), "#!/bin/sh\n");
        let link = fx.link(&file, &format!(".local/bin/{}", private.replace('/', "-")));
        for program in [&file, &link] {
            let reason = fx.refusal(program);
            assert!(reason.contains("private folder"), "{reason}");
        }
    }
}

#[test]
fn a_folder_that_holds_a_home_or_a_moved_login_is_refused() {
    let fx = Fixture::new();
    let homes = [fx.home.clone()];
    let exposes = |path: &Path| exposes_private_dir(path, &homes).is_some();
    assert!(exposes(&fx.root) && exposes(&fx.home));
    assert!(exposes(&fx.home.join(".local/share")));
    assert!(!exposes(&fx.home.join(".local/bin/claude")));
    let moved = fx.home.join("moved");
    std::fs::create_dir(&moved).unwrap();
    fx.link(&moved, ".claude");
    assert!(exposes(&moved.join("claude")));
}

#[test]
fn a_file_the_agent_can_write_mounts_nothing_else() {
    let fx = Fixture::new();
    let secret = fx.script("notes/secret", "#!/bin/sh\n");
    let link = fx.work.join("linked");
    symlink(&secret, &link).unwrap();
    let reason = fx.refusal(&link);
    assert!(reason.contains("the agent can write"), "{reason}");

    let wrapper = fx.work.join("claude");
    let body = format!("#!{0}\nexec {0}\n", secret.display());
    std::fs::write(&wrapper, body).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(fx.mounts(&wrapper, "/usr/bin"), []);
}

#[test]
fn a_package_around_the_worktree_never_hides_it() {
    let mut fx = Fixture::new();
    let program = fx.script("lib/node_modules/a/cli", "#!/bin/sh\n");
    fx.work = fx.home.join("lib/node_modules/a/work");
    std::fs::create_dir(&fx.work).unwrap();
    let spec = fx.spec(&program, "/usr/bin");
    let args = planned_bwrap_mount_args(&ContainmentPolicy::new(), &spec).unwrap();
    let at = |path: &Path| args.iter().position(|arg| arg == path.as_os_str()).unwrap();
    assert!(at(&fx.home.join("lib/node_modules/a")) < at(&fx.work));
}

#[test]
fn wrapper_lines_name_what_they_exec() {
    let dir = Path::new("/d");
    let exec = |path: &str| Target::Executable(path.into());
    let script = |path: &str| Target::Script(path.into());
    for (line, targets) in [
        ("exec /opt/c/claude \"$@\"", vec![exec("/opt/c/claude")]),
        (
            "A=1 exec '/a b/node' \"$basedir/x.js\"",
            vec![exec("/a b/node"), script("/d/x.js")],
        ),
        (
            "exec node \"${basedir}/x.js\"",
            vec![Target::Name("node".into()), script("/d/x.js")],
        ),
        ("exec \"$@\"", vec![]),
        ("# exec /a", vec![]),
        ("echo /a", vec![]),
    ] {
        assert_eq!(exec_targets(line, dir), targets, "{line}");
    }
}
