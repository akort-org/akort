//! Launches into a memory group, with a stand-in for `systemd-run` that only drops its own arguments.

use std::io::Write;
use std::time::Duration;

use super::*;
use crate::process::ProcfsHost;
use crate::resources::probe::Tools;
use crate::resources::{Placement, Placements};

const AGENT: &str = "agent-w1";
const LIMIT: Duration = Duration::from_secs(20);
/// Drops everything up to and including `-- sh -c SCRIPT sh`.
const PASS: &str =
    r#"while [ "$1" != -- ]; do shift; done; shift 5; unset XDG_RUNTIME_DIR; exec "$@""#;

struct World {
    root: PathBuf,
    sock_dir: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl World {
    /// `systemd_run` is the body of the stand-in; it logs its arguments first.
    fn new(systemd_run: &str) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akp-{}", &id[id.len() - 10..]));
        for dir in ["state", "worktree"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let sock_dir = ensure_agent_socket_dir(&root.join("state"), AGENT).unwrap();
        let world = Self { root, sock_dir };
        let log = world.root.join("argv");
        world.script(
            "systemd-run",
            &format!("printf '%s\\0' \"$@\" >'{}'\n{systemd_run}", log.display()),
        );
        world
    }

    /// Written by another process: a write handle of ours could leak into a parallel spawn and make it "busy".
    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.root.join(name);
        let mut writer = std::process::Command::new("/bin/sh")
            .args(["-c", r#"cat >"$1" && chmod 755 "$1""#, "sh"])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = writer.stdin.take().unwrap();
        write!(stdin, "#!/bin/sh\n{body}\n").unwrap();
        drop(stdin);
        assert!(writer.wait().unwrap().success());
        path
    }

    fn placements(&self) -> Placements {
        let tool = |name: &str| PathBuf::from("/bin").join(name);
        Placements::new(Some(Arc::new(Tools {
            systemd_run: self.root.join("systemd-run"),
            systemctl: tool("systemctl"),
            sh: tool("sh"),
            sed: tool("sed"),
            grep: tool("grep"),
            mkdir: tool("mkdir"),
            cat: tool("cat"),
            sleep: tool("sleep"),
            runtime_dir: self.root.clone(),
        })))
    }

    fn spec(&self) -> WorkerSandboxSpec {
        WorkerSandboxSpec::new(AGENT, self.root.join("worktree"), &self.sock_dir)
    }

    /// The arguments the stand-in was started with; `None` when it never ran.
    fn argv(&self) -> Option<Vec<String>> {
        let log = std::fs::read_to_string(self.root.join("argv")).ok()?;
        Some(log.split_terminator('\0').map(str::to_owned).collect())
    }
}

fn placement() -> Option<Placement> {
    Some(Placement {
        slice: "akort0-p1.slice".to_owned(),
        unit: "akort0-a2-3.scope".to_owned(),
    })
}

fn local_trust(placements: &Placements) -> ContainmentPolicy {
    ContainmentPolicy::new()
        .with_bwrap_binary("/nonexistent/bwrap")
        .with_allow_uncontained_local_workers(true)
        .with_placements(placements.clone())
}

fn launch(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    script: &str,
) -> Result<PendingLaunch, ContainmentError> {
    spawn_contained(policy, spec, "/bin/sh", &["-c", script], SpawnIo::piped())
}

async fn output(launch: PendingLaunch) -> (String, String) {
    let child = launch.ready_async().await.expect("ready").child;
    let output = tokio::time::timeout(LIMIT, child.wait_with_output());
    let output = output.await.expect("in time").expect("output");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (text(&output.stdout), text(&output.stderr))
}

/// Everything after the launcher script's `sh`, which is what runs inside the memory group.
fn inside(argv: &[String]) -> &[String] {
    let end = argv.iter().position(|arg| arg == "--").expect("a `--`");
    assert_eq!(
        (argv[end + 2].as_str(), argv[end + 4].as_str()),
        ("-c", "sh")
    );
    &argv[end + 5..]
}

fn position(argv: &[String], wanted: &Path) -> usize {
    let found = argv.iter().position(|arg| Path::new(arg) == wanted);
    found.unwrap_or_else(|| panic!("no {} in {argv:?}", wanted.display()))
}

#[tokio::test]
async fn a_launch_without_a_permit_is_refused_and_starts_nothing() {
    let world = World::new(PASS);
    let placements = world.placements();
    let policy = local_trust(&placements);
    let refused = launch(&policy, &world.spec(), "true").err().unwrap();
    assert!(
        matches!(&refused, ContainmentError::LaunchRefused { reason } if reason.contains(AGENT)),
        "{refused}"
    );
    assert_eq!(world.argv(), None);

    let outside = ContainmentPolicy {
        placements: None,
        ..policy
    };
    let (said, _) = output(launch(&outside, &world.spec(), "echo ran").unwrap()).await;
    assert_eq!((said.as_str(), world.argv()), ("ran\n", None));
}

#[tokio::test]
async fn a_permit_without_a_group_starts_the_launch_as_before() {
    let world = World::new(PASS);
    let placements = world.placements();
    let grant = placements.grant(AGENT, None).unwrap();
    let launch = launch(&local_trust(&placements), &world.spec(), "echo ran").unwrap();
    assert_eq!(output(launch).await.0, "ran\n");
    assert_eq!((world.argv(), grant.withdraw()), (None, 1));
}

#[tokio::test]
async fn local_trust_keeps_the_pid_and_its_own_stderr() {
    for supervised in [false, true] {
        let world = World::new(PASS);
        let placements = world.placements();
        let _grant = placements.grant(AGENT, placement()).unwrap();
        let supervisor = world.script("shim", r#"exec "$@""#);
        let mut spec = world.spec();
        if supervised {
            spec = spec.with_supervisor([&supervisor]);
        }
        let script = r#"echo "$$ $XDG_RUNTIME_DIR"; echo mine >&2; [ -e /proc/$$/fd/4 ] || [ -e /proc/$$/fd/8 ] || echo clean"#;
        let launch = launch(&local_trust(&placements), &spec, script).unwrap();
        let pid = launch.child().id().unwrap();
        let (said, complained) = output(launch).await;
        assert_eq!(said, format!("{pid} \nclean\n"));
        assert_eq!(complained, "mine\n");

        let argv = world.argv().unwrap();
        for expected in [
            "--slice=akort0-p1.slice",
            "--unit=akort0-a2-3.scope",
            "--description=akort0-a2-3.scope",
        ] {
            assert!(argv.iter().any(|arg| arg == expected), "{argv:?}");
        }
        let inside = inside(&argv);
        assert_eq!((inside[0].as_str(), inside[3].as_str()), ("/bin/sh", "--"));
        let first = match supervised {
            true => supervisor.to_str().unwrap(),
            false => "/bin/sh",
        };
        assert_eq!(inside[4], first);
    }
}

#[tokio::test]
async fn a_sandboxed_launch_puts_the_group_around_supervisor_and_bubblewrap() {
    let policy = ContainmentPolicy::new();
    if let Err(error) = probe_containment_available(&policy) {
        akort_daemon_kernel::test_support::without_rig(format!("bwrap unavailable: {error}"));
        return;
    }
    for supervised in [false, true] {
        let world = World::new(PASS);
        let placements = world.placements();
        let _grant = placements.grant(AGENT, placement()).unwrap();
        let policy = policy.clone().with_placements(placements);
        let supervisor = world.script("shim", r#"exec "$@""#);
        let mut spec = world.spec();
        if supervised {
            spec = spec.with_supervisor([&supervisor]);
        }
        let launch = launch(&policy, &spec, "echo in; echo mine >&2").unwrap();
        assert_eq!(launch.mode(), ContainmentMode::Contained);
        assert_eq!(output(launch).await, ("in\n".into(), "mine\n".into()));

        let argv = world.argv().unwrap();
        let bwrap = position(&argv, &policy.bwrap_binary);
        let step = argv.len() - inside(&argv).len();
        assert_eq!(bwrap, step + 4 + usize::from(supervised));
        if supervised {
            assert_eq!(position(&argv, &supervisor), step + 4);
        }
    }
}

#[tokio::test]
async fn what_systemd_run_complains_about_reaches_the_error() {
    let world = World::new("echo 'Failed to start transient scope unit: no luck' >&2; exit 1");
    let placements = world.placements();
    let _grant = placements.grant(AGENT, placement()).unwrap();
    let mut policies = vec![local_trust(&placements)];
    let sandboxed = ContainmentPolicy::new().with_placements(placements.clone());
    match probe_containment_available(&sandboxed) {
        Ok(_) => policies.push(sandboxed),
        Err(error) => {
            akort_daemon_kernel::test_support::without_rig(format!(
                "bwrap sandbox (the sandboxed half): {error}"
            ));
        }
    }
    let ran = world.root.join("worktree/ran");
    for policy in policies {
        let launch = launch(&policy, &world.spec(), "touch ran").unwrap();
        let refused = launch.ready_async().await.err().unwrap().to_string();
        assert!(
            refused.contains("memory group") && refused.contains("unit: no luck"),
            "{refused}"
        );
        assert!(!ran.exists());
    }
}

#[tokio::test]
async fn dropping_a_launch_stuck_before_its_group_kills_it() {
    let world = World::new("exec /bin/sleep 600");
    let placements = world.placements();
    let _grant = placements.grant(AGENT, placement()).unwrap();
    let launch = launch(&local_trust(&placements), &world.spec(), "true").unwrap();
    let pid = launch.child().id().unwrap();
    let identity = ProcfsHost::start_identity(pid).expect("running");
    drop(launch);
    assert_ne!(ProcfsHost::start_identity(pid), Some(identity));
}

#[tokio::test]
async fn nothing_that_leaves_the_group_is_combined_with_it() {
    let world = World::new(PASS);
    let placements = world.placements();
    let grant = placements.grant(AGENT, placement()).unwrap();
    let policy = local_trust(&placements);
    let (_reader, procs) = std::io::pipe().unwrap();
    let join = ScopeJoin::new(procs.into());
    let joining = world.spec().with_scope_join(Some(join.clone()));
    let refused = launch(&policy, &joining, "true").err().unwrap();
    assert!(
        matches!(refused, ContainmentError::JoinRefused { .. }),
        "{refused}"
    );
    assert_eq!(join.outcome(), Some(JoinOutcome::Refused));

    let prefixed = world.spec().with_launcher_prefix(["/usr/bin/env"]);
    let refused = launch(&policy, &prefixed, "true").err().unwrap();
    assert!(
        matches!(refused, ContainmentError::InvalidSpec(_)),
        "{refused}"
    );
    assert_eq!((world.argv(), grant.withdraw()), (None, 0));
}

#[test]
fn the_group_must_be_reached_before_the_launch_counts_as_ready() {
    let outcome = |bytes: &[u8]| {
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(bytes).unwrap();
        drop(writer);
        let status = LaunchStatus::watch(reader).placing(true);
        status.await_ready(LIMIT).map_err(|error| error.to_string())
    };
    assert_eq!(outcome(&[PLACED, b'R']), Ok(()));
    assert_eq!(outcome(b"a warning\n\x01R"), Ok(()));
    let unplaced = outcome(b"Refused\n  by R\n").unwrap_err();
    assert!(unplaced.contains("exited: Refused by R"), "{unplaced}");
    let unready = outcome(&[PLACED]).unwrap_err();
    assert!(unready.contains("before signalling readiness"), "{unready}");
}
