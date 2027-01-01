//! Hosts in memory groups, with the real keeper over slices that exist only here and a stand-in for `systemd-run`.

use std::io;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_containment::resources::probe::Tools;
use akort_daemon_containment::resources::slices::{Names, SliceFs, SliceUsage};
use akort_daemon_containment::resources::{
    HostFuture, HostRead, HostWrite, Launch, ProjectLimit, ResourceHost, Resources, Support,
    Unavailable, scopes,
};
use akort_daemon_kernel::provider_catalog::ProviderMeta;
use akort_providers::provider::{Provider, ProviderSettings};

use super::*;
use crate::provider::AntigravityProvider;
use crate::test_support::{ACCOUNT, World, host_record, key, write_executable};

const LIMIT: Duration = Duration::from_secs(30);

/// Logs the slice, then drops everything up to and including `-- sh -c SCRIPT sh`.
const PASS: &str = r#"for arg; do case "$arg" in --slice=*) echo "$arg" >>"$0.slices" ;; esac; done
while [ "$1" != -- ]; do shift; done; shift 5; unset XDG_RUNTIME_DIR; exec "$@""#;

#[derive(Default)]
struct Slices(Mutex<HashMap<String, SliceUsage>>);

impl SliceFs for Slices {
    fn read(&self, slice: &str) -> io::Result<Option<SliceUsage>> {
        Ok(self.0.lock().get(slice).copied())
    }

    fn set(&self, slice: &str, max: Option<u64>, high: Option<u64>) -> io::Result<()> {
        let mut slices = self.0.lock();
        let usage = slices.entry(slice.to_owned()).or_default();
        (usage.max, usage.high) = (max, high);
        Ok(())
    }

    fn populated(&self, _: &str) -> io::Result<bool> {
        Ok(false)
    }

    fn scopes_with_prefix(&self, _: &str) -> io::Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }

    fn end_scope(&self, _: &str, _: Duration) -> io::Result<bool> {
        Ok(true)
    }
}

/// Every agent has a project of its own; no row is kept.
struct Projects;

impl ResourceHost for Projects {
    fn agent_project(&self, agent_id: &str) -> Option<String> {
        Some(format!("project-of-{agent_id}"))
    }

    fn wishes(&self) -> BTreeMap<String, ProjectLimit> {
        BTreeMap::new()
    }

    fn write<'a>(&'a self, _: HostWrite) -> HostFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn scopes<'a>(&'a self, _: HostRead) -> HostFuture<'a, Vec<scopes::ScopeRow>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// `systemd_run` is the body of the stand-in.
fn supported(world: &World, systemd_run: &str) -> Support {
    let program = world.bin().join("systemd-run");
    write_executable(&program, &format!("#!/bin/sh\n{systemd_run}\n"));
    let tool = |name: &str| PathBuf::from("/bin").join(name);
    Support {
        tools: Arc::new(Tools {
            systemd_run: program,
            systemctl: tool("systemctl"),
            sh: tool("sh"),
            sed: tool("sed"),
            grep: tool("grep"),
            mkdir: tool("mkdir"),
            cat: tool("cat"),
            sleep: tool("sleep"),
            runtime_dir: world.run_user(),
        }),
        names: Names::new(&world.state_dir()),
        slices: Arc::new(Slices::default()),
        pool_bytes: 32 << 30,
    }
}

async fn started(support: Result<Support, Unavailable>) -> (Arc<Resources>, ContainmentPolicy) {
    let resources = Resources::with(support);
    resources.start(Arc::new(Projects)).await.unwrap();
    let policy = ContainmentPolicy::new().with_placements(resources.placements());
    (resources, policy)
}

fn unavailable() -> Unavailable {
    Unavailable {
        step: "platform",
        detail: "a test".into(),
    }
}

/// Prepares and spawns `agent`'s session under a permit.
async fn launch(
    world: &World,
    resources: &Resources,
    runtime: &AcpRuntime,
    agent: &str,
) -> (SessionBinding, SessionLaunch) {
    let agent_id = agent.to_owned();
    let permit = resources.permit(Launch::Session { agent_id }).await;
    let permit = permit.unwrap();
    let started = tokio::time::timeout(LIMIT, world.start(runtime, &key(agent))).await;
    let (binding, external) = started.expect("in time").unwrap();
    permit.started();
    let launch = in_process_launch(external, &binding);
    (binding, launch)
}

fn alive(record: &HostRecord) -> bool {
    ProcfsHost.inspect(record.pid, &record.start_identity) == Liveness::Alive
}

/// An ended child still counts as alive until it is reaped, which the runtime does on its own once its handle is gone.
async fn reaped(record: &HostRecord) -> bool {
    let gone = async {
        while alive(record) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(LIMIT, gone).await.is_ok()
}

#[tokio::test]
async fn two_agents_of_one_account_get_two_hosts_in_two_slices() {
    let world = World::new();
    let (resources, policy) = started(Ok(supported(&world, PASS))).await;
    // This agent could serve both on one host.
    let runtime = world.unisolated(world.agent(true)).placed_by(&policy);
    let (a, a_launch) = launch(&world, &resources, &runtime, "a").await;
    let (b, _) = launch(&world, &resources, &runtime, "b").await;
    let (a_host, b_host) = (host_record(&a), host_record(&b));
    assert_ne!(a_host.pid, b_host.pid);
    assert!(!a_host.launch.is_shared() && !b_host.launch.is_shared());
    let log = std::fs::read_to_string(world.bin().join("systemd-run.slices")).unwrap();
    let slices: Vec<&str> = log.lines().collect();
    assert!(slices.len() == 2 && slices[0] != slices[1], "{slices:?}");

    let ended = runtime.terminate(&a_launch).await;
    assert_eq!(ended, Ok(TerminateOutcome::NotRunning));
    assert!(!alive(&a_host), "nobody else would ever join it");
    assert!(alive(&b_host));
}

#[tokio::test]
async fn a_host_is_not_started_without_a_permit_or_for_a_whole_account() {
    let world = World::new();
    let (_resources, policy) = started(Ok(supported(&world, PASS))).await;
    let runtime = world.unisolated(world.agent(true)).placed_by(&policy);
    let refused = runtime.prepare(&key("a"), &world.spec()).await.unwrap_err();
    assert!(refused.to_string().contains("permit"), "{refused}");
    let shared = runtime.supervisor.ensure(&shared_slot(ACCOUNT)).await;
    let refused = shared.err().unwrap();
    assert!(
        matches!(&refused, PoolError::LaunchRefused(reason) if reason.contains("memory limits")),
        "{refused}"
    );
    assert_eq!(world.agent_args(), None);
}

#[tokio::test]
async fn without_support_an_account_still_shares_one_host() {
    let world = World::new();
    let (resources, policy) = started(Err(unavailable())).await;
    let runtime = world.unisolated(world.agent(true)).placed_by(&policy);
    let (a, a_launch) = launch(&world, &resources, &runtime, "a").await;
    let (b, _) = launch(&world, &resources, &runtime, "b").await;
    assert_eq!(a.control_channel_uri, b.control_channel_uri);
    let ended = runtime.terminate(&a_launch).await;
    assert_eq!(ended, Ok(TerminateOutcome::Unbound));
    assert!(alive(&host_record(&b)));
    let refused = runtime.prepare(&key("c"), &world.spec()).await;
    assert!(refused.is_err(), "joining needs a permit too");
}

#[tokio::test]
async fn an_older_shared_host_is_found_again_and_ends_with_its_last_session() {
    let world = World::new();
    let agent = world.agent(true);
    let before = world.unisolated(agent.clone());
    let (a, _) = world.start(&before, &key("a")).await.unwrap();
    let (b, _) = world.start(&before, &key("b")).await.unwrap();
    assert_eq!(a.control_channel_uri, b.control_channel_uri);
    let shared = host_record(&a);
    drop(before);

    let (resources, policy) = started(Ok(supported(&world, PASS))).await;
    let runtime = world.unisolated(agent).placed_by(&policy);
    let a = runtime.reattach(&key("a"), &a).await.unwrap().launch;
    let b = runtime.reattach(&key("b"), &b).await.unwrap().launch;
    let (c, _) = launch(&world, &resources, &runtime, "c").await;
    assert_ne!(c.control_channel_uri, a.control_channel_uri);

    let ended = runtime.terminate(&a).await;
    assert_eq!(ended, Ok(TerminateOutcome::Unbound));
    assert!(alive(&shared), "b still uses it");
    let ended = runtime.terminate(&b).await;
    assert_eq!(ended, Ok(TerminateOutcome::NotRunning));
    assert!(reaped(&shared).await, "the host outlived its last session");
}

#[tokio::test]
async fn what_systemd_run_complains_about_reaches_the_owner() {
    let world = World::new();
    world.register(ACCOUNT).await;
    let failing = "echo 'Failed to start transient scope unit: no luck' >&2; exit 1";
    let (resources, policy) = started(Ok(supported(&world, failing))).await;
    let runtime = world.managed(world.agent(true)).placed_by(&policy);
    let agent_id = "a".to_owned();
    let permit = resources.permit(Launch::Session { agent_id }).await;
    let refused = runtime.prepare(&key("a"), &world.spec()).await;
    drop(permit);
    let shown = refused.unwrap_err().shown("Antigravity");
    assert!(
        shown.contains("memory group") && shown.contains("no luck"),
        "{shown}"
    );
    assert_eq!(world.agent_args(), None);
}

#[tokio::test]
async fn the_capability_note_says_how_many_hosts_there_are() {
    let world = World::new();
    let note = |meta: &ProviderMeta| meta.turn_notes[0].1;
    for (support, expected) in [
        (
            Ok(supported(&world, PASS)),
            "one ACP server per active agent",
        ),
        (Err(unavailable()), "Single shared ACP server"),
    ] {
        let resources = Resources::with(support);
        let settings = ProviderSettings {
            containment: ContainmentPolicy::new().with_placements(resources.placements()),
            ..ProviderSettings::default()
        };
        let keyring = KeyringIsolation::Bwrap("/nonexistent/bwrap".into());
        let provider = AntigravityProvider::new(&settings, keyring);
        assert!(note(provider.meta()).contains(expected));
    }
}
