use std::os::unix::net::UnixListener;
use std::process::Command;

use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
use akort_providers::pool::{PoolError, RuntimeAdapter, TerminateOutcome};

use super::*;
use crate::test_support::{ACCOUNT, World, has_bwrap, key, write_executable};
use crate::{AcpRuntime, HOST_FILE, HostRecord, dir_of};

/// Tries every socket it is given, then shows what it was started with.
const PROBE: &str = r#"#!/usr/bin/env python3
import json, os, socket, sys
def reach(path):
    try:
        socket.socket(socket.AF_UNIX).connect(path)
        return True
    except OSError:
        return False
print(json.dumps({
    "reached": [reach(path) for path in sys.argv[2:]],
    "keyring": os.listdir(sys.argv[1]),
    "bus": os.environ.get("DBUS_SESSION_BUS_ADDRESS"),
    "control": os.environ.get("GNOME_KEYRING_CONTROL"),
    "cwd": os.getcwd(),
}))
"#;

fn isolation() -> KeyringIsolation {
    KeyringIsolation::Bwrap("/usr/bin/bwrap".into())
}

fn command(binary: &Path, args: &[&Path]) -> LocalLoginCommand {
    LocalLoginCommand {
        binary: binary.to_path_buf(),
        args: args.iter().map(|arg| arg.display().to_string()).collect(),
    }
}

#[test]
fn the_bus_and_the_keyring_are_out_of_reach_but_other_sockets_are_not() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    let (run, home) = (world.run_user(), world.user_home());
    let keyring = run.join("keyring");
    std::fs::create_dir(&keyring).unwrap();
    let paths = [run.join("bus"), keyring.join("control"), run.join("agent")];
    let _open = paths
        .each_ref()
        .map(|path| UnixListener::bind(path).unwrap());
    let probe = world.bin().join("probe");
    write_executable(&probe, PROBE);
    let args = [&keyring, &paths[0], &paths[1], &paths[2]].map(PathBuf::as_path);
    let bare = command(&probe, &args);
    let wrapped = isolation().wrap(bare.clone(), &home, &run).unwrap();
    let run = |command: &LocalLoginCommand| -> serde_json::Value {
        let output = Command::new(&command.binary)
            .args(&command.args)
            .env(BUS_VARIABLE, format!("unix:path={}", paths[0].display()))
            .env(KEYRING_VARIABLE, &keyring)
            .current_dir(world.root.join("work"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let open = run(&bare);
    assert_eq!(open["reached"], serde_json::json!([true, true, true]));
    let closed = run(&wrapped);
    assert_eq!(closed["reached"], serde_json::json!([false, false, true]));
    assert_eq!(closed["keyring"], serde_json::json!([]));
    assert_eq!(closed["control"], serde_json::Value::Null);
    assert_eq!(closed["cwd"], open["cwd"]);
    let missing = home.join(MISSING_BUS);
    assert_eq!(closed["bus"], format!("unix:path={}", missing.display()));
    assert!(!missing.exists());
}

#[test]
fn the_variable_is_set_even_where_there_is_nothing_to_cover() {
    let world = World::new();
    let home = Path::new("/state/a b,c;d%");
    let wrapped = isolation()
        .wrap(command(Path::new("/bin/x"), &[]), home, &world.run_user())
        .unwrap();
    assert_eq!(
        wrapped.args,
        [
            "--dev-bind",
            "/",
            "/",
            "--setenv",
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/state/a%20b%2cc%3bd%25/.no-session-bus",
            "--unsetenv",
            "GNOME_KEYRING_CONTROL",
            "--",
            "/bin/x"
        ]
    );
}

#[test]
fn what_cannot_be_covered_for_certain_is_refused() {
    let world = World::new();
    let (run, home) = (world.run_user(), world.user_home());
    let refused = || {
        let bare = command(Path::new("/bin/x"), &[]);
        isolation().wrap(bare, &home, &run).unwrap_err()
    };
    let bus = run.join("bus");
    std::os::unix::fs::symlink(world.root.join("elsewhere"), &bus).unwrap();
    assert!(refused().contains("bus cannot be closed off"));
    std::fs::remove_file(&bus).unwrap();
    std::fs::write(run.join("keyring"), "").unwrap();
    assert!(refused().contains("keyring cannot be closed off"));
    std::fs::remove_file(run.join("keyring")).unwrap();
    std::fs::write(home.join(MISSING_BUS), "").unwrap();
    assert!(refused().contains("must not exist"));
}

#[test]
fn a_missing_or_broken_bubblewrap_is_unavailable_whatever_the_owner_allows() {
    let world = World::new();
    let broken = world.bin().join("bwrap");
    write_executable(&broken, "#!/bin/sh\necho 'bwrap: no luck' >&2\nexit 1\n");
    for (binary, expected) in [
        (PathBuf::from("/nonexistent/bwrap"), "not found"),
        (broken, "no luck"),
    ] {
        let policy = ContainmentPolicy::new()
            .with_allow_uncontained_local_workers(true)
            .with_bwrap_binary(binary);
        let KeyringIsolation::Unavailable(reason) = KeyringIsolation::detect(&policy) else {
            panic!("{expected}: found usable");
        };
        assert!(reason.contains(expected), "{reason}");
    }
}

#[tokio::test]
async fn a_bubblewrap_that_fails_at_launch_starts_nothing() {
    let world = World::new();
    world.register(ACCOUNT).await;
    let agent = world.agent(true);
    let failing = world.bin().join("bwrap");
    for (body, expected) in [
        ("echo 'bwrap: no luck' >&2; exit 1", "bwrap: no luck"),
        ("echo 'sekret' >&2; exit 1", "named no agent"),
        ("exit 0", "named no agent"),
    ] {
        write_executable(&failing, &format!("#!/bin/sh\n{body}\n"));
        let mut launch = world.managed_launch(agent.clone());
        launch.keyring = KeyringIsolation::Bwrap(failing.clone());
        let host = std::sync::Arc::new(ProcfsHost);
        let runtime = AcpRuntime::managed(host, world.config(), launch);
        match runtime.prepare(&key("a"), &world.spec()).await {
            Err(PoolError::LaunchRefused(reason)) => {
                assert!(reason.contains(expected), "{reason}");
                assert!(!reason.contains("sekret"), "{reason}");
            }
            other => panic!("not refused: {other:?}"),
        }
        assert_eq!(world.agent_args(), None);
    }
}

fn record(uri: Option<&str>) -> HostRecord {
    let dir = dir_of(uri.unwrap()).unwrap();
    serde_json::from_slice(&std::fs::read(dir.join(HOST_FILE)).unwrap()).unwrap()
}

fn liveness(record: &HostRecord) -> Liveness {
    ProcfsHost.inspect(record.pid, &record.start_identity)
}

fn parent_of(pid: u32) -> u32 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let parent = status.lines().find_map(|line| line.strip_prefix("PPid:"));
    parent.unwrap().trim().parse().unwrap()
}

#[tokio::test]
async fn the_recorded_process_is_the_agent_and_sigterm_ends_it() {
    if !has_bwrap() {
        return;
    }
    for preamble in ["", "trap '' TERM"] {
        let world = World::new();
        world.register(ACCOUNT).await;
        let runtime = world.managed(world.agent_that(false, preamble));
        let spec = world.spec();
        let prepared = runtime.prepare(&key("a"), &spec).await.unwrap();
        let binding = akort_providers::pool::SessionBinding::fresh(prepared);
        let launch = runtime.spawn(&key("a"), &spec, &binding).await.unwrap();
        let host = record(binding.control_channel_uri.as_deref());
        assert_eq!(host.pid, world.agent_pid());
        let identity = ProcfsHost::start_identity(host.pid);
        assert_eq!(identity.as_ref(), Some(&host.start_identity));
        assert_ne!(parent_of(host.pid), std::process::id(), "not wrapped");

        let outcome = runtime.terminate(&launch).await.unwrap();
        assert_eq!(outcome, TerminateOutcome::NotRunning);
        assert_ne!(liveness(&host), Liveness::Alive, "{preamble:?}");
    }
}

#[tokio::test]
async fn an_agent_survives_its_parent_and_is_found_again() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    world.register(ACCOUNT).await;
    let agent = world.agent(true);
    let first = world.managed(agent.clone());
    let (binding, _) = world.start(&first, &key("a")).await.unwrap();
    let host = record(binding.control_channel_uri.as_deref());
    let parent = i32::try_from(parent_of(host.pid)).unwrap();
    let parent = rustix::process::Pid::from_raw(parent).unwrap();
    rustix::process::kill_process(parent, rustix::process::Signal::KILL).unwrap();
    drop(first);
    let second = world.managed(agent);
    second.reattach(&key("a"), &binding).await.unwrap();
    assert_eq!(liveness(&host), Liveness::Alive);
}
