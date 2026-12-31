//! A host in an agent's own slot serves only the folders it was started on.

use akort_daemon_containment::process::ProcfsHost;
use akort_providers::launch_env::{ENV_CHECKOUT_FENCE, ENV_CHECKOUT_RW_DIRS};

use super::*;
use crate::test_support::{World, dir_of, host_record, key};

/// Written by the agent into its current folder as it starts.
const MARK: &str = "made-by-agent";

/// A runtime that already knows its agent serves one session per host, so every agent gets its own slot.
async fn own_slots(world: &World) -> AcpRuntime {
    let runtime = world.unisolated(world.agent_that(false, &format!("echo here > {MARK}")));
    let probe = runtime.prepare(&key("probe"), &world.spec()).await;
    probe.unwrap();
    runtime
}

fn fenced(world: &World, fence: &str) -> LaunchSpec {
    let mut spec = world.spec();
    spec.env.insert(ENV_CHECKOUT_FENCE.into(), fence.into());
    spec
}

async fn prepared(runtime: &AcpRuntime, spec: &LaunchSpec) -> SessionBinding {
    SessionBinding::fresh(runtime.prepare(&key("a"), spec).await.unwrap())
}

fn alive(record: &HostRecord) -> bool {
    ProcfsHost.inspect(record.pid, &record.start_identity) == Liveness::Alive
}

/// The same path, and an inode of its own because the old folder still exists.
fn replace_folder(world: &World) {
    let work = world.root.join("work");
    std::fs::rename(&work, world.root.join("old-work")).unwrap();
    std::fs::create_dir(&work).unwrap();
}

#[tokio::test]
async fn a_worktree_made_again_at_the_same_path_gets_a_new_host_when_idle() {
    let world = World::new();
    let runtime = own_slots(&world).await;
    let work = world.root.join("work");
    let old = prepared(&runtime, &fenced(&world, "a:1")).await;
    let old_host = host_record(&old);
    assert!(work.join(MARK).exists(), "the agent runs in its worktree");

    std::fs::remove_dir_all(&work).unwrap();
    std::fs::create_dir(&work).unwrap();
    let new = prepared(&runtime, &fenced(&world, "a:2")).await;
    assert_ne!(new.control_channel_uri, old.control_channel_uri);
    assert!(!alive(&old_host) && !dir_of(&old).exists());
    assert!(alive(&host_record(&new)));
    assert!(work.join(MARK).exists(), "the new host runs in the new one");
}

#[tokio::test]
async fn a_replaced_project_folder_is_noticed_without_a_fence() {
    let world = World::new();
    let runtime = own_slots(&world).await;
    let old = prepared(&runtime, &world.spec()).await;
    replace_folder(&world);
    let new = prepared(&runtime, &world.spec()).await;
    assert_ne!(new.control_channel_uri, old.control_channel_uri);
    assert!(world.root.join("work").join(MARK).exists());
}

#[tokio::test]
async fn a_busy_host_on_other_folders_refuses_the_launch_and_keeps_running() {
    let world = World::new();
    let runtime = own_slots(&world).await;
    let spec = fenced(&world, "a:1");
    let binding = prepared(&runtime, &spec).await;
    let launch = runtime.spawn(&key("a"), &spec, &binding).await.unwrap();
    let host = host_record(&binding);

    let next = fenced(&world, "a:2");
    let refused = runtime.prepare(&key("a"), &next).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason))
            if reason.contains("open session") && reason.contains("a:1") && reason.contains("a:2")),
        "{refused:?}"
    );
    replace_folder(&world);
    let refused = runtime.prepare(&key("a"), &spec).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("was replaced")),
        "{refused:?}"
    );
    assert!(alive(&host));

    let ended = runtime.terminate(&launch).await;
    assert_eq!(ended, Ok(TerminateOutcome::NotRunning));
    let new = prepared(&runtime, &next).await;
    assert_ne!(new.control_channel_uri, binding.control_channel_uri);
}

#[tokio::test]
async fn an_equal_fence_and_equal_folders_keep_the_host_and_another_folder_does_not() {
    let world = World::new();
    let runtime = own_slots(&world).await;
    let mut spec = fenced(&world, "a:1");
    let first = prepared(&runtime, &spec).await;
    let again = prepared(&runtime, &fenced(&world, "a:1")).await;
    assert_eq!(again.control_channel_uri, first.control_channel_uri);

    let extra = serde_json::to_string(&[world.bin()]).unwrap();
    spec.env.insert(ENV_CHECKOUT_RW_DIRS.into(), extra);
    let wider = prepared(&runtime, &spec).await;
    assert_ne!(wider.control_channel_uri, first.control_channel_uri);
    let same = prepared(&runtime, &spec).await;
    assert_eq!(same.control_channel_uri, wider.control_channel_uri);
}

#[tokio::test]
async fn an_unusable_folder_refuses_the_launch_and_leaves_the_host_alone() {
    let world = World::new();
    let runtime = own_slots(&world).await;
    let first = prepared(&runtime, &world.spec()).await;
    let mut lost = world.spec();
    lost.cwd = world.root.join("lost");
    let mut unreadable = world.spec();
    unreadable
        .env
        .insert(ENV_CHECKOUT_RW_DIRS.into(), "nope".into());
    for (spec, named) in [(lost, "lost"), (unreadable, ENV_CHECKOUT_RW_DIRS)] {
        let refused = runtime.prepare(&key("a"), &spec).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains(named)),
            "{refused:?}"
        );
    }
    let again = prepared(&runtime, &world.spec()).await;
    assert_eq!(again.control_channel_uri, first.control_channel_uri);
}

#[tokio::test]
async fn a_host_shared_by_an_account_serves_any_folder() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let (first, _) = world.start(&runtime, &key("a")).await.unwrap();
    replace_folder(&world);
    let second = prepared(&runtime, &fenced(&world, "a:2")).await;
    assert_eq!(second.control_channel_uri, first.control_channel_uri);
    let started = host_record(&first).launch;
    assert!(matches!(started, HostStart::Account { .. }), "{started:?}");
}
