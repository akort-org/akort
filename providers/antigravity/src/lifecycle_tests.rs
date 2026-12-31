use akort_providers::pool::RuntimeAdapter;

use super::*;
use crate::test_support::{ACCOUNT, World, dir_of, has_bwrap, host_record, key};
use akort_daemon_containment::process::ProcfsHost;

fn old_hosts(world: &World) -> AbandonedHosts {
    let root = HostRoot::open(&world.state_dir(), "antigravity");
    AbandonedHosts::new(root, Duration::from_secs(1))
}

fn alive(record: &HostRecord) -> bool {
    ProcfsHost.inspect(record.pid, &record.start_identity) == Liveness::Alive
}

async fn retire(
    hosts: &AbandonedHosts,
    agent: &str,
    (binding, session): &(SessionBinding, String),
) -> Result<TerminateOutcome, PoolError> {
    hosts
        .retire_for_owner(&ProcfsHost, &key(agent), binding, session)
        .await
}

#[tokio::test]
async fn a_shared_host_stops_with_its_last_binding_and_every_step_can_be_repeated() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let first = world.start(&runtime, &key("a")).await.unwrap();
    let second = world.start(&runtime, &key("b")).await.unwrap();
    assert_eq!(dir_of(&first.0), dir_of(&second.0));

    for _ in 0..2 {
        let hosts = old_hosts(&world);
        let outcome = retire(&hosts, "a", &first).await.unwrap();
        assert_eq!(outcome, TerminateOutcome::Unbound);
        assert!(alive(&host_record(&first.0)));
    }
    for _ in 0..2 {
        let hosts = old_hosts(&world);
        let outcome = retire(&hosts, "b", &second).await.unwrap();
        assert_eq!(outcome, TerminateOutcome::NotRunning);
    }
    let outcome = retire(&old_hosts(&world), "a", &first).await.unwrap();
    assert_eq!(outcome, TerminateOutcome::NotRunning);
}

#[tokio::test]
async fn a_binding_the_runtime_unbound_does_not_keep_the_host() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let first = world.start(&runtime, &key("a")).await.unwrap();
    let second = world.start(&runtime, &key("b")).await.unwrap();
    let launch = in_process_launch(first.1.clone(), &first.0);
    let ended = runtime.terminate(&launch).await;
    assert_eq!(ended, Ok(TerminateOutcome::Unbound));
    let hosts = old_hosts(&world);
    let outcome = retire(&hosts, "a", &first).await;
    assert_eq!(outcome, Ok(TerminateOutcome::Unbound));
    let outcome = retire(&hosts, "b", &second).await;
    assert_eq!(outcome, Ok(TerminateOutcome::NotRunning));
}

#[tokio::test]
async fn two_sessions_retired_at_once_both_count() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let first = world.start(&runtime, &key("a")).await.unwrap();
    let second = world.start(&runtime, &key("b")).await.unwrap();
    let hosts = old_hosts(&world);
    let (one, two) = tokio::join!(retire(&hosts, "a", &first), retire(&hosts, "b", &second));
    let outcomes = [one.unwrap(), two.unwrap()];
    assert!(outcomes.contains(&TerminateOutcome::Unbound));
    assert!(outcomes.contains(&TerminateOutcome::NotRunning));
}

#[tokio::test]
async fn anything_but_the_exact_binding_is_refused_and_changes_nothing() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    world.register(ACCOUNT).await;
    let runtime = world.unisolated(world.agent(true));
    let held = world.start(&runtime, &key("a")).await.unwrap();
    let bindings = || std::fs::read(dir_of(&held.0).join(BINDINGS_FILE)).unwrap();
    let before = bindings();
    let hosts = old_hosts(&world);

    let mut later = held.clone();
    later.0.session_gen += 1;
    let mut attempt = held.clone();
    attempt.0.resume_attempt_id.push('x');
    let other_session = (held.0.clone(), "another".to_owned());
    let mut detour = held.clone();
    let uri = held.0.control_channel_uri.clone().unwrap();
    detour.0.control_channel_uri = Some(format!("{uri}/../x"));
    let mut nowhere = held.clone();
    nowhere.0.control_channel_uri = None;
    let isolated = world.managed(world.agent(true));
    let isolated = world.start(&isolated, &key("a")).await.unwrap();
    for wrong in [
        &later,
        &attempt,
        &other_session,
        &detour,
        &nowhere,
        &isolated,
    ] {
        let refused = retire(&hosts, "a", wrong).await;
        assert!(
            matches!(refused, Err(PoolError::BindingMismatch(_))),
            "{refused:?}"
        );
    }

    let mut foreign = key("a");
    foreign.account_key = "acct-2".into();
    let (binding, session) = &held;
    let refused = hosts
        .retire_for_owner(&ProcfsHost, &foreign, binding, session)
        .await;
    assert!(matches!(refused, Err(PoolError::BindingMismatch(_))));

    let mut unknown = held.clone();
    unknown.0.session_bind_token.push('x');
    let refused = retire(&hosts, "a", &unknown).await;
    assert!(matches!(refused, Err(PoolError::Unverified(_))));

    assert_eq!(bindings(), before);
    assert!(alive(&host_record(&held.0)) && alive(&host_record(&isolated.0)));
}

#[tokio::test]
async fn a_reused_pid_is_not_signalled() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let held = world.start(&runtime, &key("a")).await.unwrap();
    let real = host_record(&held.0);
    let mut forged = real.clone();
    forged.start_identity.push('9');
    let path = dir_of(&held.0).join(HOST_FILE);
    std::fs::write(&path, serde_json::to_vec(&forged).unwrap()).unwrap();
    let outcome = retire(&old_hosts(&world), "a", &held).await;
    std::fs::write(&path, serde_json::to_vec(&real).unwrap()).unwrap();
    assert_eq!(outcome.unwrap(), TerminateOutcome::NotRunning);
    assert!(alive(&real));
}

struct Unreadable;

impl ProcessHost for Unreadable {
    fn inspect(&self, _: u32, _: &str) -> Liveness {
        Liveness::Unknown
    }
}

#[tokio::test]
async fn an_unproven_process_is_left_alone() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let (binding, session) = world.start(&runtime, &key("a")).await.unwrap();
    let hosts = old_hosts(&world);
    let refused = hosts
        .retire_for_owner(&Unreadable, &key("a"), &binding, &session)
        .await;
    assert!(matches!(refused, Err(PoolError::Unverified(_))));
    assert!(runtime.reattach(&key("a"), &binding).await.is_ok());
}

/// Vouches for the process twice, up to the signal, and then loses sight of it.
struct Blinded(std::sync::atomic::AtomicU32);

impl ProcessHost for Blinded {
    fn inspect(&self, pid: u32, start_identity: &str) -> Liveness {
        match self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 | 1 => ProcfsHost.inspect(pid, start_identity),
            _ => Liveness::Unknown,
        }
    }
}

#[tokio::test]
async fn the_exit_is_proven_by_the_given_process_host_only() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let (binding, session) = world.start(&runtime, &key("a")).await.unwrap();
    let blinded = Blinded(0.into());
    let refused = old_hosts(&world)
        .retire_for_owner(&blinded, &key("a"), &binding, &session)
        .await;
    assert!(
        matches!(refused, Err(PoolError::Unverified(_))),
        "{refused:?}"
    );
    assert!(blinded.0.into_inner() > 2, "asked again after the signal");
}

#[tokio::test]
async fn a_host_that_ignores_sigterm_is_not_reported_as_gone() {
    let world = World::new();
    let runtime = world.unisolated(world.agent_that(true, "trap '' TERM"));
    let held = world.start(&runtime, &key("a")).await.unwrap();
    let host = host_record(&held.0);
    let refused = retire(&old_hosts(&world), "a", &held).await;
    let still_alive = alive(&host);
    let pid = rustix::process::Pid::from_raw(host.pid.cast_signed()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
    assert!(
        matches!(refused, Err(PoolError::Unverified(_))),
        "{refused:?}"
    );
    assert!(still_alive);
}

#[tokio::test]
async fn a_retirement_cut_off_before_the_stop_is_finished_by_the_next_one() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let held = world.start(&runtime, &key("a")).await.unwrap();
    let path = dir_of(&held.0).join(BINDINGS_FILE);
    let mut bindings: Vec<BindingRecord> = read(&path).unwrap().unwrap();
    bindings
        .iter_mut()
        .for_each(|binding| binding.unbound = true);
    std::fs::write(&path, serde_json::to_vec(&bindings).unwrap()).unwrap();
    assert!(alive(&host_record(&held.0)));
    let outcome = retire(&old_hosts(&world), "a", &held).await.unwrap();
    assert_eq!(outcome, TerminateOutcome::NotRunning);
}

#[tokio::test]
async fn a_host_or_binding_record_missing_a_key_is_neither_adopted_nor_retired() {
    let world = World::new();
    let agent = world.agent(true);
    let first = world.unisolated(agent.clone());
    let held = world.start(&first, &key("a")).await.unwrap();
    let host = host_record(&held.0);
    drop(first);
    let host_file = dir_of(&held.0).join(HOST_FILE);
    let bindings_file = dir_of(&held.0).join(BINDINGS_FILE);
    for (path, pointer) in [(&host_file, ""), (&bindings_file, "/0")] {
        let good = std::fs::read(path).unwrap();
        let whole: serde_json::Value = serde_json::from_slice(&good).unwrap();
        for field in whole.pointer(pointer).unwrap().as_object().unwrap().keys() {
            let mut partial = whole.clone();
            let record = partial.pointer_mut(pointer).unwrap();
            record.as_object_mut().unwrap().remove(field).unwrap();
            std::fs::write(path, partial.to_string()).unwrap();
            let adopted = world.unisolated(agent.clone());
            let adopted = adopted.reattach(&key("a"), &held.0).await;
            assert!(adopted.is_err(), "{field}");
            let refused = retire(&old_hosts(&world), "a", &held).await;
            assert!(
                matches!(&refused, Err(PoolError::Launch(reason)) if reason.contains(field)),
                "{field}: {refused:?}"
            );
            assert!(alive(&host), "{field}");
        }
        std::fs::write(path, &good).unwrap();
    }
    let last = world.unisolated(agent);
    assert!(last.reattach(&key("a"), &held.0).await.is_ok());
}
