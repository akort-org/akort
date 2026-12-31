use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use tokio::sync::Notify;

use super::*;
use crate::pool::{LaunchTicket, Prepared, new_bind_token};

/// Hosts that outlive any one supervisor, as detached UDS hosts outlive akortd.
#[derive(Default)]
struct World {
    hosts: Mutex<BTreeMap<String, Arc<FakeHost>>>,
}

#[derive(Default)]
struct FakeHost {
    alive: AtomicBool,
    bindings: Mutex<Vec<HostBinding>>,
    unbound: Mutex<Vec<SessionBinding>>,
}

impl World {
    /// The provider accepting a session RPC that carried `token`.
    fn accept_session(&self, uri: &str, token: &str, external_session_id: &str) {
        let host = self.hosts.lock().get(uri).cloned().unwrap();
        for held in host.bindings.lock().iter_mut() {
            if held.binding.session_bind_token == token {
                held.external_session_id = Some(external_session_id.into());
            }
        }
    }

    fn crash(&self, uri: &str) {
        self.hosts.lock()[uri].alive.store(false, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct FakeLauncher {
    world: Arc<World>,
    starts: AtomicU32,
    stops: AtomicU32,
    fail_next: AtomicBool,
    fail_stop: AtomicBool,
    empty_uri: AtomicBool,
    fail_bindings: AtomicBool,
    proves_gone: AtomicBool,
    /// Bindings come from akortd-side records, like ACP's, with no durable host records.
    local_records: bool,
    stop_gate: Option<Arc<Notify>>,
}

impl FakeLauncher {
    fn on(world: &Arc<World>) -> Self {
        Self {
            world: world.clone(),
            ..Self::default()
        }
    }
}

impl HostLauncher for FakeLauncher {
    type Handle = Arc<FakeHost>;

    fn start<'a>(
        &'a self,
        account_key: &'a str,
        instance_id: &'a str,
    ) -> Io<'a, Result<StartedHost<Arc<FakeHost>>, PoolError>> {
        Box::pin(async move {
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(PoolError::Launch("boom".into()));
            }
            self.starts.fetch_add(1, Ordering::SeqCst);
            let uri = match self.empty_uri.swap(false, Ordering::SeqCst) {
                true => String::new(),
                false => format!("uds:///run/{account_key}/{instance_id}.sock"),
            };
            let host = Arc::new(FakeHost {
                alive: AtomicBool::new(true),
                ..FakeHost::default()
            });
            self.world.hosts.lock().insert(uri.clone(), host.clone());
            Ok(StartedHost {
                handle: host,
                control_channel_uri: uri,
            })
        })
    }

    fn connect<'a>(&'a self, uri: &'a str) -> Io<'a, Result<Arc<FakeHost>, PoolError>> {
        Box::pin(async move {
            self.world
                .hosts
                .lock()
                .get(uri)
                .filter(|host| host.alive.load(Ordering::SeqCst))
                .cloned()
                .ok_or_else(|| PoolError::Launch(format!("no host at {uri}")))
        })
    }

    fn proven_gone<'a>(&'a self, _uri: &'a str) -> Io<'a, Result<bool, PoolError>> {
        Box::pin(async { Ok(self.proves_gone.load(Ordering::SeqCst)) })
    }

    fn is_alive(&self, handle: &Arc<FakeHost>) -> bool {
        handle.alive.load(Ordering::SeqCst)
    }

    fn stop<'a>(&'a self, handle: &'a Arc<FakeHost>) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            if let Some(gate) = &self.stop_gate {
                gate.notified().await;
            }
            if self.fail_stop.load(Ordering::SeqCst) {
                return Err(PoolError::Unverified("host did not exit".into()));
            }
            handle.alive.store(false, Ordering::SeqCst);
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn write_binding<'a>(
        &'a self,
        handle: &'a Arc<FakeHost>,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let mut bindings = handle.bindings.lock();
            if bindings.iter().any(|held| held.binding == *binding) {
                return Ok(());
            }
            // Like the real hosts, which keep one record per token.
            bindings.retain(|held| held.binding.session_bind_token != binding.session_bind_token);
            bindings.push(HostBinding {
                binding: binding.clone(),
                external_session_id: None,
            });
            Ok(())
        })
    }

    fn lookup<'a>(
        &'a self,
        handle: &'a Arc<FakeHost>,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<HostLookup, PoolError>> {
        Box::pin(async move {
            if self.fail_bindings.load(Ordering::SeqCst) {
                return Err(PoolError::Launch("host did not answer".into()));
            }
            let held = handle
                .bindings
                .lock()
                .iter()
                .find(|held| held.binding.session_bind_token == binding.session_bind_token)
                .cloned();
            Ok(held.map_or(HostLookup::Unknown, HostLookup::Held))
        })
    }

    fn stored_binding<'a>(
        &'a self,
        handle: &'a Arc<FakeHost>,
        session_bind_token: &'a str,
    ) -> Io<'a, Result<Option<DurableBinding>, PoolError>> {
        Box::pin(async move {
            if self.local_records {
                return Ok(None);
            }
            if self.fail_bindings.load(Ordering::SeqCst) {
                return Err(PoolError::Launch("host did not answer".into()));
            }
            let held = handle
                .bindings
                .lock()
                .iter()
                .find(|held| held.binding.session_bind_token == session_bind_token)
                .map(|held| DurableBinding {
                    binding: held.binding.clone(),
                    unbound: false,
                });
            Ok(held.or_else(|| {
                handle
                    .unbound
                    .lock()
                    .iter()
                    .find(|binding| binding.session_bind_token == session_bind_token)
                    .map(|binding| DurableBinding {
                        binding: binding.clone(),
                        unbound: true,
                    })
            }))
        })
    }

    fn open_bindings<'a>(
        &'a self,
        handle: &'a Arc<FakeHost>,
    ) -> Io<'a, Result<Vec<SessionBinding>, PoolError>> {
        Box::pin(async move {
            if self.fail_bindings.load(Ordering::SeqCst) {
                return Err(PoolError::Launch("host did not answer".into()));
            }
            let held = handle.bindings.lock();
            Ok(held.iter().map(|held| held.binding.clone()).collect())
        })
    }

    fn remove_binding<'a>(
        &'a self,
        handle: &'a Arc<FakeHost>,
        binding: &'a SessionBinding,
        _proof: &'a UnbindProof,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            handle
                .bindings
                .lock()
                .retain(|held| held.binding.session_bind_token != binding.session_bind_token);
            handle.unbound.lock().push(binding.clone());
            Ok(())
        })
    }
}

fn supervisor(world: &Arc<World>) -> SharedHostSupervisor<FakeLauncher> {
    SharedHostSupervisor::new(FakeLauncher::on(world))
}

fn binding_on(host: &HostInstance<Arc<FakeHost>>, session_gen: i64) -> SessionBinding {
    SessionBinding {
        resume_attempt_id: format!("attempt-{session_gen}"),
        session_gen,
        ..SessionBinding::fresh(Prepared {
            control_channel_uri: Some(host.control_channel_uri.clone()),
        })
    }
}

#[tokio::test]
async fn starts_lazily_once_per_account() {
    let supervisor = supervisor(&Arc::default());
    assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 0);
    let a1 = supervisor.ensure("acct-a").await.unwrap();
    let a2 = supervisor.ensure("acct-a").await.unwrap();
    let b = supervisor.ensure("acct-b").await.unwrap();
    assert!(Arc::ptr_eq(&a1, &a2));
    assert_ne!(a1.control_channel_uri, b.control_channel_uri);
    assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn concurrent_ensure_starts_one_host() {
    let supervisor = supervisor(&Arc::default());
    let (a, b) = tokio::join!(supervisor.ensure("acct"), supervisor.ensure("acct"));
    assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
    assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn crashed_host_restarts_with_a_new_uri_and_old_bindings_never_reattach() {
    let world = Arc::default();
    let supervisor = supervisor(&world);
    let old = supervisor.ensure("acct").await.unwrap();
    let binding = binding_on(&old, 1);
    supervisor
        .reserve_binding("acct", &binding, &LaunchTicket::default())
        .await
        .unwrap();
    world.accept_session(&old.control_channel_uri, &binding.session_bind_token, "s1");
    world.crash(&old.control_channel_uri);
    let new = supervisor.ensure("acct").await.unwrap();
    assert_ne!(old.control_channel_uri, new.control_channel_uri);
    assert_eq!(supervisor.restarts("acct"), 1);
    assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);
    assert!(matches!(
        supervisor.reattach("acct", &binding).await,
        Err(ReattachRefused::Mismatch)
    ));
}

#[tokio::test]
async fn a_dead_host_is_not_replaced_until_its_stop_proves_exit() {
    let world = Arc::default();
    let supervisor = supervisor(&world);
    let old = supervisor.ensure("acct").await.unwrap();
    world.crash(&old.control_channel_uri);
    supervisor
        .launcher()
        .fail_stop
        .store(true, Ordering::SeqCst);
    assert!(matches!(
        supervisor.ensure("acct").await,
        Err(PoolError::Launch(message)) if message.contains("exit")
    ));
    assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 1);
    assert_eq!(supervisor.restarts("acct"), 0);
    supervisor
        .launcher()
        .fail_stop
        .store(false, Ordering::SeqCst);
    let new = supervisor.ensure("acct").await.unwrap();
    assert_ne!(old.control_channel_uri, new.control_channel_uri);
    assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 2);
    assert_eq!(supervisor.restarts("acct"), 1);
    assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn reattach_replaces_a_dead_slot_host_only_once_its_stop_proves_exit() {
    let world: Arc<World> = Arc::default();
    let other = supervisor(&world);
    let live = other.ensure("acct").await.unwrap();
    let binding = binding_on(&live, 2);
    other
        .reserve_binding("acct", &binding, &LaunchTicket::default())
        .await
        .unwrap();
    world.accept_session(&live.control_channel_uri, &binding.session_bind_token, "s1");

    let supervisor = supervisor(&world);
    let dead = supervisor.ensure("acct").await.unwrap();
    world.crash(&dead.control_channel_uri);
    supervisor
        .launcher()
        .fail_stop
        .store(true, Ordering::SeqCst);
    assert!(matches!(
        supervisor.reattach("acct", &binding).await,
        Err(ReattachRefused::Mismatch)
    ));
    let slot = supervisor.shared.slot("acct");
    assert!(Arc::ptr_eq(slot.lock.lock().await.as_ref().unwrap(), &dead));
    assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 0);

    supervisor
        .launcher()
        .fail_stop
        .store(false, Ordering::SeqCst);
    let target = supervisor.reattach("acct", &binding).await.unwrap();
    assert_eq!(target.external_session_id, "s1");
    assert_eq!(
        target.instance.control_channel_uri,
        live.control_channel_uri
    );
    assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);
    let ensured = supervisor.ensure("acct").await.unwrap();
    assert!(Arc::ptr_eq(&ensured, &target.instance));
}

#[tokio::test]
async fn reattach_over_a_dropped_link_to_the_same_live_host_never_stops_it() {
    let world: Arc<World> = Arc::default();
    let supervisor = supervisor(&world);
    let host = supervisor.ensure("acct").await.unwrap();
    let binding = binding_on(&host, 3);
    supervisor
        .reserve_binding("acct", &binding, &LaunchTicket::default())
        .await
        .unwrap();
    world.accept_session(&host.control_channel_uri, &binding.session_bind_token, "s1");
    let dropped = Arc::new(HostInstance {
        control_channel_uri: host.control_channel_uri.clone(),
        handle: Arc::new(FakeHost::default()),
    });
    *supervisor.shared.slot("acct").lock.lock().await = Some(dropped);

    let target = supervisor.reattach("acct", &binding).await.unwrap();
    assert_eq!(target.external_session_id, "s1");
    assert!(Arc::ptr_eq(&target.instance.handle, &host.handle));
    assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 0);
    assert!(host.handle.alive.load(Ordering::SeqCst));
    let ensured = supervisor.ensure("acct").await.unwrap();
    assert!(Arc::ptr_eq(&ensured, &target.instance));
    assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_start_leaves_no_host_and_retries() {
    let supervisor = supervisor(&Arc::default());
    supervisor
        .launcher()
        .fail_next
        .store(true, Ordering::SeqCst);
    assert!(matches!(
        supervisor.ensure("acct").await,
        Err(PoolError::Launch(_))
    ));
    assert!(supervisor.ensure("acct").await.is_ok());
    assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn fresh_supervisor_reattaches_a_session_accepted_before_the_daemon_recorded_it() {
    let world = Arc::default();
    let first = supervisor(&world);
    let host = first.ensure("acct").await.unwrap();
    let binding = binding_on(&host, 2);
    first
        .reserve_binding("acct", &binding, &LaunchTicket::default())
        .await
        .unwrap();
    world.accept_session(&host.control_channel_uri, &binding.session_bind_token, "s1");
    drop(first);

    let fresh = supervisor(&world);
    let target = fresh.reattach("acct", &binding).await.unwrap();
    assert_eq!(target.external_session_id, "s1");
    assert_eq!(
        target.instance.control_channel_uri,
        host.control_channel_uri
    );
    let ensured = fresh.ensure("acct").await.unwrap();
    assert!(Arc::ptr_eq(&ensured, &target.instance));
    assert_eq!(fresh.launcher().starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn reattach_refuses_any_binding_mismatch_or_unaccepted_session() {
    let world = Arc::default();
    let first = supervisor(&world);
    let host = first.ensure("acct").await.unwrap();
    let accepted = binding_on(&host, 2);
    let reserved_only = binding_on(&host, 3);
    first
        .reserve_binding("acct", &accepted, &LaunchTicket::default())
        .await
        .unwrap();
    first
        .reserve_binding("acct", &reserved_only, &LaunchTicket::default())
        .await
        .unwrap();
    world.accept_session(
        &host.control_channel_uri,
        &accepted.session_bind_token,
        "s1",
    );

    let fresh = supervisor(&world);
    assert!(matches!(
        fresh
            .reattach(
                "acct",
                &SessionBinding {
                    session_bind_token: new_bind_token(),
                    ..accepted.clone()
                }
            )
            .await,
        Err(ReattachRefused::Mismatch)
    ));
    let refused = [
        SessionBinding {
            session_gen: 3,
            ..accepted.clone()
        },
        SessionBinding {
            resume_attempt_id: "other".into(),
            ..accepted.clone()
        },
        SessionBinding {
            control_channel_uri: Some("uds:///run/acct/gone.sock".into()),
            ..accepted.clone()
        },
        reserved_only,
    ];
    for binding in refused {
        assert!(
            matches!(
                fresh.reattach("acct", &binding).await,
                Err(ReattachRefused::Mismatch)
            ),
            "{binding:?}"
        );
    }
    assert!(matches!(
        fresh
            .reattach(
                "acct",
                &SessionBinding {
                    control_channel_uri: None,
                    ..accepted.clone()
                }
            )
            .await,
        Err(ReattachRefused::NotReconnectable)
    ));
    assert!(fresh.reattach("acct", &accepted).await.is_ok());
}

#[tokio::test]
async fn absent_only_after_a_durably_recorded_exact_unbind() {
    let world = Arc::default();
    let first = supervisor(&world);
    let host = first.ensure("acct").await.unwrap();
    let accepted = binding_on(&host, 2);
    first
        .reserve_binding("acct", &accepted, &LaunchTicket::default())
        .await
        .unwrap();
    world.accept_session(
        &host.control_channel_uri,
        &accepted.session_bind_token,
        "s1",
    );

    let fresh = supervisor(&world);
    fresh.launcher().fail_bindings.store(true, Ordering::SeqCst);
    assert!(matches!(
        fresh.reattach("acct", &accepted).await,
        Err(ReattachRefused::Mismatch)
    ));
    fresh
        .launcher()
        .fail_bindings
        .store(false, Ordering::SeqCst);
    assert!(fresh.reattach("acct", &accepted).await.is_ok());
    assert!(fresh.unbind("acct", &accepted, "s1").await.unwrap());
    assert!(matches!(
        fresh.reattach("acct", &accepted).await,
        Err(ReattachRefused::Absent)
    ));
    assert!(matches!(
        fresh
            .reattach(
                "acct",
                &SessionBinding {
                    resume_attempt_id: "other".into(),
                    ..accepted.clone()
                }
            )
            .await,
        Err(ReattachRefused::Mismatch)
    ));
    let never_bound = SessionBinding {
        session_bind_token: new_bind_token(),
        ..accepted.clone()
    };
    assert!(matches!(
        fresh.reattach("acct", &never_bound).await,
        Err(ReattachRefused::Mismatch)
    ));
    assert_eq!(
        fresh
            .unbind_detached(
                &host.control_channel_uri,
                &accepted.session_bind_token,
                "s1"
            )
            .await,
        Ok(true)
    );
    assert_eq!(
        fresh
            .unbind_detached(
                &host.control_channel_uri,
                &never_bound.session_bind_token,
                "s1"
            )
            .await,
        Ok(false)
    );

    world.crash(&host.control_channel_uri);
    assert!(matches!(
        supervisor(&world).reattach("acct", &accepted).await,
        Err(ReattachRefused::Mismatch)
    ));
}

#[tokio::test]
async fn local_only_binding_records_never_prove_absence() {
    let world = Arc::default();
    let first = supervisor(&world);
    let host = first.ensure("acct").await.unwrap();
    let accepted = binding_on(&host, 2);
    first
        .reserve_binding("acct", &accepted, &LaunchTicket::default())
        .await
        .unwrap();
    world.accept_session(
        &host.control_channel_uri,
        &accepted.session_bind_token,
        "s1",
    );
    let fresh = SharedHostSupervisor::new(FakeLauncher {
        local_records: true,
        ..FakeLauncher::on(&world)
    });
    let unknown = SessionBinding {
        session_bind_token: new_bind_token(),
        ..accepted.clone()
    };
    assert!(matches!(
        fresh.reattach("acct", &unknown).await,
        Err(ReattachRefused::Mismatch)
    ));
    assert!(fresh.reattach("acct", &accepted).await.is_ok());
    assert!(fresh.unbind("acct", &accepted, "s1").await.unwrap());
    assert!(matches!(
        fresh.reattach("acct", &accepted).await,
        Err(ReattachRefused::Mismatch)
    ));
}

#[tokio::test]
async fn reserve_binding_refuses_a_host_that_is_not_current() {
    let world = Arc::default();
    let supervisor = supervisor(&world);
    let host = supervisor.ensure("acct").await.unwrap();
    let stale = SessionBinding {
        control_channel_uri: Some("uds:///run/acct/replaced.sock".into()),
        ..binding_on(&host, 1)
    };
    assert!(matches!(
        supervisor
            .reserve_binding("acct", &stale, &LaunchTicket::default())
            .await,
        Err(PoolError::BindingMismatch(_))
    ));
    assert!(host.handle.bindings.lock().is_empty());
}

#[tokio::test]
async fn unbind_requires_the_exact_binding_and_a_host_confirmed_session() {
    let world: Arc<World> = Arc::default();
    let supervisor = supervisor(&world);
    let host = supervisor.ensure("acct").await.unwrap();
    let binding = binding_on(&host, 2);
    supervisor
        .reserve_binding("acct", &binding, &LaunchTicket::default())
        .await
        .unwrap();
    let older = SessionBinding {
        session_gen: 1,
        ..binding.clone()
    };
    let other = SessionBinding {
        session_bind_token: new_bind_token(),
        ..binding.clone()
    };
    assert_eq!(
        supervisor.unbind("acct", &binding, "s1").await,
        Ok(false),
        "a held binding with no confirmed session is never proof of absence"
    );
    world.accept_session(&host.control_channel_uri, &binding.session_bind_token, "s1");
    assert_eq!(supervisor.unbind("acct", &older, "s1").await, Ok(false));
    assert_eq!(
        supervisor.unbind("acct", &other, "s1").await,
        Ok(false),
        "an unknown token is never proof of absence"
    );
    assert_eq!(supervisor.unbind("acct", &binding, "s2").await, Ok(false));
    assert_eq!(host.handle.bindings.lock().len(), 1);
    assert!(host.handle.unbound.lock().is_empty());
    assert_eq!(supervisor.unbind("acct", &binding, "s1").await, Ok(true));
    assert!(host.handle.bindings.lock().is_empty());
}

#[tokio::test]
async fn removed_host_is_stopped_not_reattachable_and_restarts_fresh() {
    let world = Arc::default();
    let supervisor = supervisor(&world);
    let host = supervisor.ensure("acct").await.unwrap();
    let binding = binding_on(&host, 1);
    supervisor
        .reserve_binding("acct", &binding, &LaunchTicket::default())
        .await
        .unwrap();
    world.accept_session(&host.control_channel_uri, &binding.session_bind_token, "s1");
    assert_eq!(supervisor.remove("acct").await, Ok(true));
    assert!(!host.handle.alive.load(Ordering::SeqCst));
    assert!(matches!(
        supervisor.reattach("acct", &binding).await,
        Err(ReattachRefused::Mismatch)
    ));
    let fresh = supervisor.ensure("acct").await.unwrap();
    assert_ne!(fresh.control_channel_uri, host.control_channel_uri);
    assert_eq!(supervisor.restarts("acct"), 0);
    assert_eq!(supervisor.remove("nobody").await, Ok(false));
}

#[tokio::test]
async fn remove_if_uri_stops_matching_host_and_preserves_newer_host() {
    let world = Arc::default();
    let supervisor = supervisor(&world);
    let old = supervisor.ensure("acct").await.unwrap();
    assert_eq!(
        supervisor
            .remove_if_uri("acct", "uds:///run/acct/other.sock")
            .await,
        Ok(false)
    );
    assert_eq!(
        supervisor
            .remove_if_uri("nobody", &old.control_channel_uri)
            .await,
        Ok(false)
    );
    assert!(old.handle.alive.load(Ordering::SeqCst));
    assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 0);

    assert_eq!(
        supervisor
            .remove_if_uri("acct", &old.control_channel_uri)
            .await,
        Ok(true)
    );
    assert!(!old.handle.alive.load(Ordering::SeqCst));
    assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);

    let newer = supervisor.ensure("acct").await.unwrap();
    assert_ne!(newer.control_channel_uri, old.control_channel_uri);
    assert_eq!(
        supervisor
            .remove_if_uri("acct", &old.control_channel_uri)
            .await,
        Ok(false)
    );
    assert!(newer.handle.alive.load(Ordering::SeqCst));
    assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);
    assert!(Arc::ptr_eq(
        &supervisor.ensure("acct").await.unwrap(),
        &newer
    ));
    assert_eq!(
        supervisor
            .remove_if_uri("acct", &newer.control_channel_uri)
            .await,
        Ok(true)
    );
    assert!(!newer.handle.alive.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "current_thread")]
async fn ensure_waits_for_an_in_flight_remove_to_finish_stopping() {
    let gate = Arc::new(Notify::new());
    let world = Arc::default();
    let supervisor = Arc::new(SharedHostSupervisor::new(FakeLauncher {
        stop_gate: Some(gate.clone()),
        ..FakeLauncher::on(&world)
    }));
    let old = supervisor.ensure("acct").await.unwrap();
    let removing = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.remove("acct").await }
    });
    tokio::task::yield_now().await;
    let ensuring = tokio::spawn({
        let supervisor = supervisor.clone();
        async move {
            supervisor
                .ensure("acct")
                .await
                .map(|host| host.control_channel_uri.clone())
        }
    });
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(
        !ensuring.is_finished(),
        "ensure interleaved with a stopping remove"
    );
    assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 1);
    gate.notify_one();
    assert_eq!(removing.await.unwrap(), Ok(true));
    let replacement = ensuring.await.unwrap().unwrap();
    assert_ne!(replacement, old.control_channel_uri);
    assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_connected_host_is_published_only_after_the_binding_verifies() {
    let world = Arc::default();
    let first = supervisor(&world);
    let host = first.ensure("acct").await.unwrap();
    let accepted = binding_on(&host, 2);
    first
        .reserve_binding("acct", &accepted, &LaunchTicket::default())
        .await
        .unwrap();
    world.accept_session(
        &host.control_channel_uri,
        &accepted.session_bind_token,
        "s1",
    );

    let other = first.ensure("acct-b").await.unwrap();

    let fresh = supervisor(&world);
    let unverified = SessionBinding {
        session_bind_token: new_bind_token(),
        control_channel_uri: Some(other.control_channel_uri.clone()),
        ..accepted.clone()
    };
    assert!(matches!(
        fresh.reattach("acct", &unverified).await,
        Err(ReattachRefused::Mismatch)
    ));
    let target = fresh.reattach("acct", &accepted).await.unwrap();
    assert_eq!(
        target.instance.control_channel_uri,
        host.control_channel_uri
    );
}

#[tokio::test]
async fn a_started_host_without_a_uri_is_stopped_not_leaked() {
    let supervisor = supervisor(&Arc::default());
    supervisor
        .launcher()
        .empty_uri
        .store(true, Ordering::SeqCst);
    assert!(matches!(
        supervisor.ensure("acct").await,
        Err(PoolError::Launch(_))
    ));
    assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);
    assert!(supervisor.ensure("acct").await.is_ok());
}

#[path = "shared_host_reservation_tests.rs"]
mod reservations;
