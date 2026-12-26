use std::sync::Arc;

use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
use akort_providers::pool::{PoolError, RuntimeAdapter, TerminateOutcome};

use super::*;
use crate::test_support::{ACCOUNT, World, has_bwrap, host_record, key, write_executable};
use crate::{AcpRuntime, HostRecord};

#[test]
fn every_way_to_the_session_is_named_in_the_options() {
    let world = World::new();
    let covers = Covers::find(&world.desktop(), &[&world.user_home()]).unwrap();
    let command = LocalLoginCommand {
        binary: "/bin/x".into(),
        args: vec!["acp".into()],
    };
    let wrap =
        |home: &Path| KeyringIsolation::Bwrap("/b".into()).wrap(command.clone(), home, &covers);
    let wrapped = wrap(Path::new("/state/a b,c;d%")).unwrap();
    assert_eq!(
        wrapped.args.join(" "),
        format!(
            "--dev-bind / / --tmpfs {} --setenv DBUS_SESSION_BUS_ADDRESS \
             unix:path=/state/a%20b%2cc%3bd%25/.no-session-bus --setenv BROWSER false --unsetenv XDG_RUNTIME_DIR \
             --unsetenv DISPLAY --unsetenv WAYLAND_DISPLAY --unsetenv XAUTHORITY \
             --unsetenv GNOME_KEYRING_CONTROL --unsetenv KDE_FULL_SESSION -- /bin/x acp",
            world.run_user().display()
        )
    );
    std::fs::write(world.root.join(MISSING_BUS), "").unwrap();
    assert!(wrap(&world.root).unwrap_err().contains("must not exist"));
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

#[test]
fn the_owner_is_told_what_helps_and_the_probe_detail_stays_out() {
    let held = KeyringIsolation::Unavailable("sekret detail".into());
    let reason = "Akort needs a working bubblewrap (bwrap) to keep Antigravity apart from the login in this computer's keyring. Install bubblewrap, then start Akort again. If it is already installed, Akort's log says why it does not work.";
    assert_eq!(held.held(), Some(reason));
    assert_eq!(held.bwrap(), Err(reason.to_owned()));
    assert_eq!(
        HELD_ELSEWHERE,
        "Antigravity accounts are not supported on this system yet."
    );
    assert_eq!(KeyringIsolation::Bwrap("/b".into()).held(), None);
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
        let host = host_record(&binding);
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
    let host = host_record(&binding);
    let parent = i32::try_from(parent_of(host.pid)).unwrap();
    let parent = rustix::process::Pid::from_raw(parent).unwrap();
    rustix::process::kill_process(parent, rustix::process::Signal::KILL).unwrap();
    drop(first);
    let second = world.managed(agent);
    second.reattach(&key("a"), &binding).await.unwrap();
    assert_eq!(liveness(&host), Liveness::Alive);
}

/// Leaves its process group, then answers the handshake with a version nobody speaks.
const LONER: &str = r#"[ -n "$ALONE" ] || ALONE=1 exec setsid "$0" "$@"
IFS= read -r line
id=$(printf '%s' "$line" | sed -n 's/.*[{,]"id":"\([^"]*\)".*/\1/p')
printf '{"id":"%s","result":{"protocolVersion":99}}\n' "$id""#;

#[tokio::test]
async fn an_agent_that_left_its_group_is_killed_when_its_start_fails() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    world.register(ACCOUNT).await;
    let runtime = world.managed(world.agent_that(true, LONER));
    let refused = runtime.prepare(&key("a"), &world.spec()).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("99")),
        "{refused:?}"
    );
    let stat = format!("/proc/{}/stat", world.agent_pid());
    let gone = || {
        std::fs::read_to_string(&stat).map_or(true, |stat| {
            stat.rsplit(") ")
                .next()
                .is_some_and(|rest| rest.starts_with('Z'))
        })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !gone() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let was_killed = gone();
    if !was_killed {
        let pid = rustix::process::Pid::from_raw(world.agent_pid().cast_signed()).unwrap();
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    }
    assert!(was_killed, "the agent outlived its failed start");
}

struct UnknownHost;

impl ProcessHost for UnknownHost {
    fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
        Liveness::Unknown
    }
}

#[tokio::test]
async fn an_agent_whose_exit_is_unproven_is_reported_as_still_running() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    world.register(ACCOUNT).await;
    let launch = world.managed_launch(world.agent_that(true, LONER));
    let runtime = AcpRuntime::managed(Arc::new(UnknownHost), world.config(), launch);
    let failed = runtime.prepare(&key("a"), &world.spec()).await;
    assert!(
        matches!(&failed, Err(PoolError::MayStillRun(Some(stray))) if stray.pid == world.agent_pid()),
        "{failed:?}"
    );
}
