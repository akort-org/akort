use std::os::unix::fs::symlink;

use akort_providers::pool::{RuntimeAdapter, SessionBinding, SessionLaunch};

use super::*;
use crate::AcpRuntime;
use crate::test_support::{ACCOUNT, World, has_bwrap, host_record, key};

const STAMP: AccountStamp = AccountStamp {
    generation: 3,
    credential_epoch: 5,
};

async fn launched(
    world: &World,
    runtime: &AcpRuntime,
    agent: &str,
    account: Option<AccountStamp>,
) -> (SessionBinding, SessionLaunch) {
    let (key, mut spec) = (key(agent), world.spec());
    spec.account = account;
    let binding = SessionBinding::fresh(runtime.prepare(&key, &spec).await.unwrap());
    let launch = runtime.spawn(&key, &spec, &binding).await.unwrap();
    (binding, launch)
}

#[tokio::test]
async fn a_shared_host_keeps_its_account_numbers_across_a_restart() {
    let world = World::new();
    let agent = world.agent(true);
    let first = world.unisolated(agent.clone());
    let (binding, launch) = launched(&world, &first, "a", Some(STAMP)).await;
    assert_eq!(first.launched_account(&launch), Some(STAMP));

    let newer = AccountStamp {
        credential_epoch: 6,
        ..STAMP
    };
    let (_, joined) = launched(&world, &first, "b", Some(newer)).await;
    assert_eq!(joined.control_channel_uri, launch.control_channel_uri);
    assert_eq!(
        first.launched_account(&joined),
        Some(STAMP),
        "the process still runs on the login it was started with"
    );

    drop(first);
    let second = world.unisolated(agent);
    assert_eq!(second.launched_account(&launch), None, "not attached yet");
    assert!(second.attachments_readable(&launch).is_err());
    let adopted = second.reattach(&key("a"), &binding).await.unwrap().launch;
    assert_eq!(second.launched_account(&adopted), Some(STAMP));
    assert_eq!(second.attachments_readable(&adopted), Ok(()));
}

#[tokio::test]
async fn a_shared_host_on_an_older_login_is_joined_while_busy_and_replaced_once_idle() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let newer = AccountStamp {
        credential_epoch: 6,
        ..STAMP
    };
    let (_, a) = launched(&world, &runtime, "a", Some(STAMP)).await;
    let (_, b) = launched(&world, &runtime, "b", Some(newer)).await;
    assert_eq!(b.control_channel_uri, a.control_channel_uri, "a is open");
    runtime.terminate(&a).await.unwrap();
    let (_, a) = launched(&world, &runtime, "a", Some(newer)).await;
    assert_eq!(a.control_channel_uri, b.control_channel_uri, "b is open");

    runtime.terminate(&a).await.unwrap();
    runtime.terminate(&b).await.unwrap();
    let (_, unstamped) = launched(&world, &runtime, "a", None).await;
    assert_eq!(
        unstamped.control_channel_uri, a.control_channel_uri,
        "a launch without numbers compares nothing"
    );
    runtime.terminate(&unstamped).await.unwrap();
    let (_, new) = launched(&world, &runtime, "a", Some(newer)).await;
    assert_ne!(new.control_channel_uri, a.control_channel_uri);
    assert_eq!(runtime.launched_account(&new), Some(newer));

    let (_, late) = launched(&world, &runtime, "b", Some(STAMP)).await;
    assert_eq!(
        late.control_channel_uri, new.control_channel_uri,
        "an older launch never replaces a newer host"
    );
}

#[tokio::test]
async fn an_idle_shared_host_without_account_numbers_counts_as_older() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let (_, old) = launched(&world, &runtime, "a", None).await;
    runtime.terminate(&old).await.unwrap();
    let (_, new) = launched(&world, &runtime, "a", Some(STAMP)).await;
    assert_ne!(new.control_channel_uri, old.control_channel_uri);
    assert_eq!(runtime.launched_account(&new), Some(STAMP));
}

#[tokio::test]
async fn a_host_started_without_account_numbers_reports_none() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let (_, launch) = launched(&world, &runtime, "a", None).await;
    assert_eq!(runtime.launched_account(&launch), None);
}

#[tokio::test]
async fn a_host_of_one_agent_records_its_launch() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(false));
    runtime.prepare(&key("probe"), &world.spec()).await.unwrap();
    let (binding, launch) = launched(&world, &runtime, "a", Some(STAMP)).await;
    let HostStart::Agent(record) = host_record(&binding).launch else {
        panic!("not in the agent's own slot");
    };
    assert_eq!(record.folders.len(), 1);
    assert_eq!(runtime.launched_account(&launch), Some(STAMP));
    assert_eq!(runtime.attachments_readable(&launch), Ok(()));
}

/// The live login folder leads to agent `a`'s own folder, so covering the one hides the other.
fn hide_attachments_of_a(world: &World) {
    let sockets = agent_socket_dir(&world.state_dir(), "a").unwrap();
    std::fs::create_dir_all(&sockets).unwrap();
    symlink(&sockets, world.user_home().join(".gemini")).unwrap();
}

#[tokio::test]
async fn a_shared_sandbox_hides_attachments_only_from_the_agent_it_covers() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    world.register(ACCOUNT).await;
    hide_attachments_of_a(&world);
    let runtime = world.managed(world.agent(true));
    let (_, a) = launched(&world, &runtime, "a", None).await;
    let (_, b) = launched(&world, &runtime, "b", None).await;
    assert_eq!(a.control_channel_uri, b.control_channel_uri);
    let reason = runtime.attachments_readable(&a).unwrap_err();
    assert!(reason.contains("sandbox hides"), "{reason}");
    assert_eq!(runtime.attachments_readable(&b), Ok(()));
}

#[tokio::test]
async fn a_sandboxed_host_of_one_agent_records_whether_attachments_are_visible() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    world.register(ACCOUNT).await;
    hide_attachments_of_a(&world);
    let runtime = world.managed(world.agent(false));
    runtime.prepare(&key("probe"), &world.spec()).await.unwrap();
    let (_, a) = launched(&world, &runtime, "a", None).await;
    let (_, b) = launched(&world, &runtime, "b", None).await;
    let reason = runtime.attachments_readable(&a).unwrap_err();
    assert!(reason.contains("restart this agent"), "{reason}");
    assert_eq!(runtime.attachments_readable(&b), Ok(()));
}
