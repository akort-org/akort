//! Bindings in a host's own file: a session survives a repeat, and an unbind is final.

use akort_daemon_containment::process::ProcfsHost;
use akort_providers::pool::LaunchTicket;

use super::*;
use crate::test_support::{World, dir_of};

fn supervisor(
    world: &World,
    process_host: Arc<dyn ProcessHost>,
) -> SharedHostSupervisor<AcpLauncher> {
    SharedHostSupervisor::new(AcpLauncher {
        config: AcpConfig {
            binary: world.agent(true),
            ..world.config()
        },
        process_host,
        wiring: Wiring::default(),
        starts: Mutex::default(),
        managed: None,
        containment: ContainmentPolicy::new(),
    })
}

fn binding_on(host: &AcpHost) -> SessionBinding {
    SessionBinding::fresh(Prepared {
        control_channel_uri: Some(host.uri()),
    })
}

#[tokio::test]
async fn the_same_binding_again_keeps_its_session_and_another_one_does_not() {
    let world = World::new();
    let supervisor = supervisor(&world, Arc::new(ProcfsHost));
    let host = supervisor.ensure("slot").await.unwrap().handle.clone();
    let launcher = supervisor.launcher();
    let binding = binding_on(&host);
    let ticket = LaunchTicket::default();
    supervisor
        .reserve_binding("slot", &binding, &ticket)
        .await
        .unwrap();
    host.conn
        .accept_binding(&binding.session_bind_token, "s-1")
        .unwrap();
    for ticket in [ticket, LaunchTicket::default()] {
        supervisor
            .reserve_binding("slot", &binding, &ticket)
            .await
            .unwrap();
        let HostLookup::Held(held) = launcher.lookup(&host, &binding).await.unwrap() else {
            panic!("the binding is gone");
        };
        assert_eq!(held.external_session_id.as_deref(), Some("s-1"));
    }

    let mut next = binding.clone();
    next.session_gen += 1;
    launcher.write_binding(&host, &next).await.unwrap();
    let held = launcher.lookup(&host, &next).await.unwrap();
    assert_eq!(
        held,
        HostLookup::Held(HostBinding {
            binding: next,
            external_session_id: None
        })
    );
}

#[tokio::test]
async fn an_unbound_binding_leaves_a_tombstone_that_no_repeat_revives() {
    let world = World::new();
    let supervisor = supervisor(&world, Arc::new(ProcfsHost));
    let host = supervisor.ensure("slot").await.unwrap().handle.clone();
    let launcher = supervisor.launcher();
    let (gone, open) = (binding_on(&host), binding_on(&host));
    for binding in [&gone, &open] {
        launcher.write_binding(&host, binding).await.unwrap();
    }
    let token = &gone.session_bind_token;
    host.conn.accept_binding(token, "s-1").unwrap();
    let stored = |unbound| {
        Ok(Some(DurableBinding {
            binding: gone.clone(),
            unbound,
        }))
    };
    assert_eq!(launcher.stored_binding(&host, token).await, stored(false));
    assert_eq!(supervisor.unbind("slot", &gone, "s-1").await, Ok(true));

    let mut later = gone.clone();
    later.session_gen += 1;
    for stale in [&gone, &later] {
        let ticket = LaunchTicket::default();
        let reserved = supervisor.reserve_binding("slot", stale, &ticket).await;
        let written = launcher.write_binding(&host, stale).await;
        for refused in [reserved, written] {
            assert!(
                matches!(refused, Err(PoolError::BindingMismatch(_))),
                "{refused:?}"
            );
        }
    }
    // A later daemon reads the same from a connection of its own.
    let fresh = launcher.connect(&host.uri()).await.unwrap();
    for host in [&host, &fresh] {
        assert_eq!(launcher.stored_binding(host, token).await, stored(true));
        assert_eq!(launcher.lookup(host, &gone).await, Ok(HostLookup::Unknown));
        assert_eq!(launcher.open_bindings(host).await, Ok(vec![open.clone()]));
    }
    assert_eq!(launcher.stored_binding(&host, "never").await, Ok(None));
    assert_eq!(supervisor.unbind("slot", &gone, "s-1").await, Ok(true));
    let adopted = supervisor.reattach("slot", &gone).await.map(|_| ());
    assert_eq!(adopted, Err(ReattachRefused::Absent));
}

#[tokio::test]
async fn a_host_with_only_tombstones_is_idle() {
    let world = World::new();
    let supervisor = supervisor(&world, Arc::new(ProcfsHost));
    let host = supervisor.ensure("slot").await.unwrap().handle.clone();
    let binding = binding_on(&host);
    let launcher = supervisor.launcher();
    launcher.write_binding(&host, &binding).await.unwrap();
    let retire =
        || supervisor.retire_if_idle("slot", binding.control_channel_uri.as_deref().unwrap());
    assert_eq!(retire().await, Ok(Retired::Busy));
    let token = &binding.session_bind_token;
    host.conn.accept_binding(token, "s-1").unwrap();
    assert_eq!(supervisor.unbind("slot", &binding, "s-1").await, Ok(true));
    assert_eq!(retire().await, Ok(Retired::Stopped));
    assert!(!dir_of(&binding).exists());
}

struct Unreadable;

impl ProcessHost for Unreadable {
    fn inspect(&self, _: u32, _: &str) -> Liveness {
        Liveness::Unknown
    }
}

#[tokio::test]
async fn only_the_recorded_process_proves_a_host_gone() {
    let world = World::new();
    let hosts = supervisor(&world, Arc::new(ProcfsHost));
    let host = hosts.ensure("slot").await.unwrap().handle.clone();
    let (launcher, uri) = (hosts.launcher(), host.uri());
    assert_eq!(launcher.proven_gone(&uri).await, Ok(false));
    let blind = supervisor(&world, Arc::new(Unreadable));
    assert_eq!(blind.launcher().proven_gone(&uri).await, Ok(false));

    let path = host.dir.join(HOST_FILE);
    let good = std::fs::read(&path).unwrap();
    let mut other = host.record.clone();
    other.start_identity.push('9');
    std::fs::write(&path, serde_json::to_vec(&other).unwrap()).unwrap();
    let reused = launcher.proven_gone(&uri).await;
    std::fs::remove_file(&path).unwrap();
    let lost = launcher.proven_gone(&uri).await;
    std::fs::write(&path, good).unwrap();
    assert_eq!(reused, Ok(true));
    assert!(lost.is_err(), "a lost record proves nothing");
    assert!(launcher.proven_gone("acp-fifo:///elsewhere").await.is_err());
}
