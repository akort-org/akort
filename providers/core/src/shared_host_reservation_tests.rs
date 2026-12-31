use super::*;

const LONG: Duration = Duration::from_secs(3600);
const SHORT: Duration = Duration::from_millis(20);
const DEADLINE: Duration = Duration::from_secs(10);

fn alive(host: &HostInstance<Arc<FakeHost>>) -> bool {
    host.handle.alive.load(Ordering::SeqCst)
}

async fn until_stopped(host: &HostInstance<Arc<FakeHost>>) {
    tokio::time::timeout(DEADLINE, async {
        while alive(host) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the idle host was never stopped");
}

/// Long enough for a `SHORT` grace timer to have run.
async fn past_the_grace() {
    tokio::time::sleep(SHORT * 10).await;
}

fn gated(world: &Arc<World>) -> (Arc<SharedHostSupervisor<FakeLauncher>>, Arc<Notify>) {
    let gate = Arc::new(Notify::new());
    let launcher = FakeLauncher {
        stop_gate: Some(gate.clone()),
        ..FakeLauncher::on(world)
    };
    (Arc::new(SharedHostSupervisor::new(launcher)), gate)
}

/// Lets every spawned task run until it waits; the tests using it have one thread.
async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn a_launch_keeps_its_host_until_its_session_is_unbound() {
    let world: Arc<World> = Arc::default();
    let supervisor = supervisor(&world);
    let ticket = Arc::new(LaunchTicket::default());
    let host = supervisor.ensure_for_launch("acct", &ticket).await.unwrap();
    let uri = host.control_channel_uri.as_str();
    assert_eq!(
        supervisor.retire_if_idle("acct", uri).await,
        Ok(Retired::Busy)
    );
    let binding = binding_on(&host, 1);
    supervisor
        .reserve_binding("acct", &binding, &ticket)
        .await
        .unwrap();
    drop(ticket);
    assert_eq!(
        supervisor.retire_if_idle("acct", uri).await,
        Ok(Retired::Busy)
    );
    world.accept_session(uri, &binding.session_bind_token, "s1");
    assert_eq!(supervisor.unbind("acct", &binding, "s1").await, Ok(true));
    assert_eq!(
        supervisor.retire_if_idle("acct", uri).await,
        Ok(Retired::Stopped)
    );
    assert!(!alive(&host));
    assert_eq!(
        supervisor.retire_if_idle("acct", uri).await,
        Ok(Retired::NotCurrent)
    );
    assert_eq!(
        supervisor.retire_if_idle("nobody", uri).await,
        Ok(Retired::NotCurrent)
    );
}

#[tokio::test]
async fn a_failed_resume_reserves_its_binding_again_and_no_other() {
    let world: Arc<World> = Arc::default();
    let supervisor = supervisor(&world);
    let ticket = Arc::new(LaunchTicket::default());
    let host = supervisor.ensure_for_launch("acct", &ticket).await.unwrap();
    let binding = binding_on(&host, 1);
    let reserve = |binding: SessionBinding| {
        let (supervisor, ticket) = (&supervisor, &ticket);
        async move { supervisor.reserve_binding("acct", &binding, ticket).await }
    };
    reserve(binding.clone()).await.unwrap();
    reserve(binding.clone()).await.unwrap();
    assert!(matches!(
        reserve(binding_on(&host, 2)).await,
        Err(PoolError::BindingMismatch(_))
    ));
    assert_eq!(host.handle.bindings.lock().len(), 1);

    world.accept_session(&host.control_channel_uri, &binding.session_bind_token, "s1");
    reserve(binding.clone()).await.unwrap();
    assert_eq!(
        host.handle.bindings.lock()[0]
            .external_session_id
            .as_deref(),
        Some("s1"),
        "reserving again must keep the recorded session"
    );
    assert_eq!(supervisor.unbind("acct", &binding, "s1").await, Ok(true));
    assert!(matches!(
        reserve(binding).await,
        Err(PoolError::BindingMismatch(_))
    ));
    assert!(host.handle.bindings.lock().is_empty());
    assert_eq!(
        supervisor
            .retire_if_idle("acct", &host.control_channel_uri)
            .await,
        Ok(Retired::Stopped)
    );
}

#[tokio::test]
async fn a_given_up_launch_ends_its_host_after_the_grace_period() {
    let supervisor = supervisor(&Arc::default());
    supervisor.set_release_grace(SHORT);
    let ticket = Arc::new(LaunchTicket::default());
    let host = supervisor.ensure_for_launch("acct", &ticket).await.unwrap();
    past_the_grace().await;
    assert!(alive(&host), "a held ticket has no deadline");
    // The last reference may go on a thread that knows no runtime.
    std::thread::spawn(move || drop(ticket)).join().unwrap();
    until_stopped(&host).await;
    let next = supervisor.ensure("acct").await.unwrap();
    assert_ne!(next.control_channel_uri, host.control_channel_uri);
    assert_eq!(
        supervisor.restarts("acct"),
        0,
        "the slot was cleared, not found dead"
    );
}

#[tokio::test]
async fn a_spawn_within_the_grace_period_takes_the_reservation_over() {
    let supervisor = supervisor(&Arc::default());
    supervisor.set_release_grace(SHORT * 5);
    let ticket = Arc::new(LaunchTicket::default());
    let host = supervisor.ensure_for_launch("acct", &ticket).await.unwrap();
    drop(ticket);
    assert_eq!(
        supervisor
            .retire_if_idle("acct", &host.control_channel_uri)
            .await,
        Ok(Retired::Busy)
    );
    supervisor
        .reserve_binding("acct", &binding_on(&host, 1), &LaunchTicket::default())
        .await
        .unwrap();
    host.handle.bindings.lock().clear();
    past_the_grace().await;
    assert!(alive(&host), "a used-up reservation must not stop the host");
    assert_eq!(
        supervisor
            .retire_if_idle("acct", &host.control_channel_uri)
            .await,
        Ok(Retired::Stopped)
    );
}

#[tokio::test]
async fn each_launch_gives_up_only_its_own_reservation() {
    let supervisor = supervisor(&Arc::default());
    supervisor.set_release_grace(SHORT);
    let (first, second) = (
        Arc::new(LaunchTicket::default()),
        Arc::new(LaunchTicket::default()),
    );
    let host = supervisor.ensure_for_launch("acct", &first).await.unwrap();
    let same = supervisor.ensure_for_launch("acct", &second).await.unwrap();
    supervisor.ensure_for_launch("acct", &second).await.unwrap();
    assert!(Arc::ptr_eq(&host, &same));
    drop(first);
    past_the_grace().await;
    assert!(alive(&host));
    supervisor
        .reserve_binding("acct", &binding_on(&host, 1), &second)
        .await
        .unwrap();
    drop(second);
    past_the_grace().await;
    assert!(alive(&host));
    host.handle.bindings.lock().clear();
    assert_eq!(
        supervisor
            .retire_if_idle("acct", &host.control_channel_uri)
            .await,
        Ok(Retired::Stopped)
    );
}

#[tokio::test]
async fn a_stop_that_fails_keeps_the_host_in_its_slot() {
    let supervisor = supervisor(&Arc::default());
    supervisor.set_release_grace(SHORT);
    let ticket = Arc::new(LaunchTicket::default());
    let host = supervisor.ensure_for_launch("acct", &ticket).await.unwrap();
    let uri = host.control_channel_uri.as_str();
    let launcher = supervisor.launcher();
    launcher.fail_stop.store(true, Ordering::SeqCst);
    drop(ticket);
    let failed = tokio::time::timeout(DEADLINE, async {
        loop {
            match supervisor.retire_if_idle("acct", uri).await {
                Ok(Retired::Busy) => tokio::time::sleep(Duration::from_millis(5)).await,
                other => break other,
            }
        }
    })
    .await
    .expect("the grace period never ended");
    assert!(matches!(failed, Err(PoolError::Unverified(_))));
    assert!(Arc::ptr_eq(
        &supervisor.ensure("acct").await.unwrap(),
        &host
    ));

    launcher.fail_stop.store(false, Ordering::SeqCst);
    launcher.fail_bindings.store(true, Ordering::SeqCst);
    assert!(
        supervisor.retire_if_idle("acct", uri).await.is_err(),
        "unreadable records are never an idle host"
    );
    assert!(alive(&host));
    launcher.fail_bindings.store(false, Ordering::SeqCst);
    assert_eq!(
        supervisor.retire_if_idle("acct", uri).await,
        Ok(Retired::Stopped)
    );
}

#[test]
fn a_ticket_dropped_after_its_runtime_or_supervisor_is_harmless() {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let supervisor = supervisor(&Arc::default());
    supervisor.set_release_grace(LONG);
    let early = Arc::new(LaunchTicket::default());
    let late = Arc::new(LaunchTicket::default());
    let first = runtime();
    let host = first
        .block_on(supervisor.ensure_for_launch("acct", &early))
        .unwrap();
    first
        .block_on(supervisor.ensure_for_launch("acct", &late))
        .unwrap();
    // One grace period is running when the runtime ends, the other starts after it.
    drop(early);
    drop(first);
    drop(late);
    let uri = host.control_channel_uri.as_str();
    let second = runtime();
    assert_eq!(
        second.block_on(supervisor.retire_if_idle("acct", uri)),
        Ok(Retired::Stopped),
        "no reservation may outlive its timer"
    );

    let orphan = Arc::new(LaunchTicket::default());
    let host = second
        .block_on(supervisor.ensure_for_launch("acct", &orphan))
        .unwrap();
    drop(supervisor);
    drop(orphan);
    assert!(alive(&host));
}

#[tokio::test(flavor = "current_thread")]
async fn a_reservation_racing_an_attached_stop_is_refused_or_keeps_the_host() {
    let world: Arc<World> = Arc::default();
    let (supervisor, gate) = gated(&world);
    let host = supervisor.ensure("acct").await.unwrap();
    let uri = host.control_channel_uri.clone();
    let retiring = tokio::spawn({
        let (supervisor, uri) = (supervisor.clone(), uri.clone());
        async move { supervisor.retire_if_idle("acct", &uri).await }
    });
    settle().await;
    let reserving = tokio::spawn({
        let (supervisor, binding) = (supervisor.clone(), binding_on(&host, 1));
        async move {
            supervisor
                .reserve_binding("acct", &binding, &LaunchTicket::default())
                .await
        }
    });
    settle().await;
    assert!(!retiring.is_finished() && !reserving.is_finished());
    gate.notify_one();
    assert_eq!(retiring.await.unwrap(), Ok(Retired::Stopped));
    assert!(matches!(
        reserving.await.unwrap(),
        Err(PoolError::BindingMismatch(_))
    ));
    assert!(host.handle.bindings.lock().is_empty());

    let ticket = Arc::new(LaunchTicket::default());
    let host = supervisor.ensure_for_launch("acct", &ticket).await.unwrap();
    let binding = binding_on(&host, 2);
    let (reserved, retired) = tokio::join!(
        supervisor.reserve_binding("acct", &binding, &ticket),
        supervisor.retire_if_idle("acct", &host.control_channel_uri),
    );
    assert_eq!((reserved, retired), (Ok(()), Ok(Retired::Busy)));
    assert!(alive(&host));
}

#[tokio::test(flavor = "current_thread")]
async fn a_launch_racing_a_detached_stop_gets_another_host_or_keeps_this_one() {
    let world: Arc<World> = Arc::default();
    let before = supervisor(&world);
    let host = before.ensure("acct").await.unwrap();
    let uri = host.control_channel_uri.clone();
    let binding = binding_on(&host, 1);
    before
        .reserve_binding("acct", &binding, &LaunchTicket::default())
        .await
        .unwrap();
    world.accept_session(&uri, &binding.session_bind_token, "s1");
    drop(before);

    let (supervisor, gate) = gated(&world);
    assert_eq!(
        supervisor.retire_detached_if_idle("acct", &uri).await,
        Ok(Retired::Busy)
    );
    let unbound = supervisor
        .unbind_detached(&uri, &binding.session_bind_token, "s1")
        .await;
    assert_eq!(unbound, Ok(true));
    let retiring = tokio::spawn({
        let (supervisor, uri) = (supervisor.clone(), uri.clone());
        async move { supervisor.retire_detached_if_idle("acct", &uri).await }
    });
    settle().await;
    let ticket = Arc::new(LaunchTicket::default());
    let launching = tokio::spawn({
        let (supervisor, ticket) = (supervisor.clone(), ticket.clone());
        async move { supervisor.ensure_for_launch("acct", &ticket).await }
    });
    settle().await;
    assert!(!retiring.is_finished() && !launching.is_finished());
    gate.notify_one();
    assert_eq!(retiring.await.unwrap(), Ok(Retired::Stopped));
    assert!(!alive(&host));
    let next = launching.await.unwrap().unwrap();
    assert_ne!(next.control_channel_uri, uri);
    assert_eq!(
        supervisor
            .retire_detached_if_idle("acct", &next.control_channel_uri)
            .await,
        Ok(Retired::Busy),
        "a host in the slot takes the attached path"
    );
    assert!(alive(&next));
}

#[tokio::test]
async fn a_detached_host_that_does_not_answer_is_stopped_only_on_proof() {
    let world: Arc<World> = Arc::default();
    let before = supervisor(&world);
    let host = before.ensure("acct").await.unwrap();
    let uri = host.control_channel_uri.as_str();
    drop(before);
    world.crash(uri);

    let supervisor = supervisor(&world);
    assert!(matches!(
        supervisor.retire_detached_if_idle("acct", uri).await,
        Err(PoolError::Unverified(_))
    ));
    let launcher = supervisor.launcher();
    launcher.proves_gone.store(true, Ordering::SeqCst);
    assert_eq!(
        supervisor.retire_detached_if_idle("acct", uri).await,
        Ok(Retired::Stopped)
    );
    assert_eq!(launcher.stops.load(Ordering::SeqCst), 0);
}
