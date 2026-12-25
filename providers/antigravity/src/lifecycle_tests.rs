use akort_providers::pool::RuntimeAdapter;

use super::*;
use crate::test_support::{ACCOUNT, World, has_bwrap, key};

fn old_hosts(world: &World) -> UnisolatedHosts {
    UnisolatedHosts::new(Some(&world.state_dir()), "antigravity")
}

fn host_dir(binding: &SessionBinding) -> PathBuf {
    dir_of(binding.control_channel_uri.as_deref().unwrap()).unwrap()
}

fn record(binding: &SessionBinding) -> HostRecord {
    read(&host_dir(binding).join(HOST_FILE)).unwrap().unwrap()
}

fn alive(record: &HostRecord) -> bool {
    ProcfsHost.inspect(record.pid, &record.start_identity) == Liveness::Alive
}

async fn retire(
    hosts: &UnisolatedHosts,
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
    assert_eq!(host_dir(&first.0), host_dir(&second.0));

    for _ in 0..2 {
        let hosts = old_hosts(&world);
        let outcome = retire(&hosts, "a", &first).await.unwrap();
        assert_eq!(outcome, TerminateOutcome::Unbound);
        assert!(alive(&record(&first.0)));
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
    let bindings = || std::fs::read(host_dir(&held.0).join(BINDINGS_FILE)).unwrap();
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
    assert!(alive(&record(&held.0)) && alive(&record(&isolated.0)));
}

#[tokio::test]
async fn a_reused_pid_is_not_signalled() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let held = world.start(&runtime, &key("a")).await.unwrap();
    let real = record(&held.0);
    let mut forged = real.clone();
    forged.start_identity.push('9');
    let path = host_dir(&held.0).join(HOST_FILE);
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
