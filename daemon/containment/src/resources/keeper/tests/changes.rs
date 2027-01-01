//! Each row of the change table, and what happens when memory, systemd or akortd gives out in between.

use super::fakes::{FakeHost, POOL};
use super::*;
use crate::resources::limits::margin;

/// `p` runs in the slice of its own with `max` GiB; the unit of its one session.
async fn applied(max: u64) -> (Rig, String) {
    let rig = Rig::started(&[("p", max)]).await;
    let unit = rig.launch("p-1").await;
    rig.quiet().await;
    assert_eq!(rig.home_of(&unit), rig.names.own("p"));
    (rig, unit)
}

/// After the last scope ended: past every later look.
async fn emptied(rig: &Rig) {
    tokio::time::sleep(SETTLE + Duration::from_secs(2)).await;
    rig.quiet().await;
}

#[tokio::test(start_paused = true)]
async fn without_a_limit_no_slice_is_touched() {
    let rig = Rig::started(&[]).await;
    let unit = rig.launch("p-1").await;
    rig.quiet().await;
    assert_eq!(rig.home_of(&unit), rig.names.shared_child("p"));
    assert_eq!(rig.slices.0.lock().sets, []);
    assert_eq!(rig.state("p").limit, LimitState::None);
}

#[tokio::test(start_paused = true)]
async fn a_new_limit_caps_at_once_and_applies_when_the_agents_stopped() {
    let rig = Rig::started(&[]).await;
    let unit = rig.launch("p-1").await;
    rig.wish(&[("p", 26)]);
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::Capped);
    assert_eq!(rig.usage(&rig.names.shared_child("p")).max, Some(26 * GIB));
    assert_eq!(rig.usage(&rig.names.shared()).max, None);
    let second = rig.launch("p-2").await;
    assert_eq!(rig.home_of(&second), rig.names.shared_child("p"), "M1");

    rig.exit(&unit);
    emptied(&rig).await;
    assert_eq!(rig.state("p").limit, LimitState::Capped, "p-2 still runs");
    rig.exit(&second);
    emptied(&rig).await;
    assert_eq!(rig.state("p").limit, LimitState::Applied);
    assert_eq!(rig.usage(&rig.names.own("p")).max, Some(26 * GIB));
    assert_eq!(rig.usage(&rig.names.shared()).max, Some(POOL - 26 * GIB));
    let third = rig.launch("p-3").await;
    assert_eq!(rig.home_of(&third), rig.names.own("p"));
}

#[tokio::test(start_paused = true)]
async fn lowering_raising_and_clearing_with_a_running_agent() {
    let (rig, unit) = applied(26).await;
    let (own, shared) = (rig.names.own("p"), rig.names.shared());
    for max in [20, 30] {
        rig.wish(&[("p", max)]);
        rig.quiet().await;
        assert_eq!(rig.state("p").limit, LimitState::Applied);
        assert_eq!(rig.usage(&own).max, Some(max * GIB));
        assert_eq!(rig.usage(&own).high, None);
        assert_eq!(rig.usage(&shared).max, Some(POOL - max * GIB));
        assert_eq!(rig.usage(&shared).high, None);
    }
    rig.wish(&[]);
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::WaitingForAgents);
    assert_eq!(rig.usage(&own).max, Some(30 * GIB));
    rig.exit(&unit);
    emptied(&rig).await;
    assert_eq!(rig.state("p").limit, LimitState::None);
    assert_eq!(rig.usage(&own).max, None);
    assert_eq!(rig.usage(&shared).max, None);
}

/// T7, and launches do not wait for the 10 s of a decrease.
#[tokio::test(start_paused = true)]
async fn t7_a_limit_below_the_use_waits_for_memory_and_launches_go_on() {
    let (rig, unit) = applied(26).await;
    let own = rig.names.own("p");
    rig.using(&own, 24 * GIB);
    rig.wish(&[("p", 20)]);
    rig.quiet().await;
    let slowed = 20 * GIB - margin(20 * GIB);
    assert_eq!(rig.usage(&own).high, Some(slowed));
    assert_eq!(rig.usage(&own).max, Some(26 * GIB));

    let asked = tokio::time::Instant::now();
    rig.launch("p-2").await;
    assert!(
        asked.elapsed() < Duration::from_millis(500),
        "{:?}",
        asked.elapsed()
    );

    tokio::time::sleep(Duration::from_secs(11)).await;
    let state = rig.state("p");
    assert_eq!(state.limit, LimitState::WaitingForMemory);
    assert!(
        state.detail.contains("24 GB") && state.detail.contains("20 GB"),
        "{}",
        state.detail
    );
    assert_eq!(
        rig.usage(&own).max,
        Some(26 * GIB),
        "the old limit is intact"
    );
    assert_eq!(
        rig.usage(&own).high,
        None,
        "and nothing is slowed down for nothing"
    );

    rig.using(&own, 5 * GIB);
    rig.exit(&unit);
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::Applied);
    assert_eq!(rig.usage(&own).max, Some(20 * GIB));
}

#[tokio::test(start_paused = true)]
async fn waiting_for_memory_is_tried_again_every_minute() {
    let (rig, _unit) = applied(26).await;
    let own = rig.names.own("p");
    rig.using(&own, 24 * GIB);
    rig.wish(&[("p", 20)]);
    tokio::time::sleep(Duration::from_secs(11)).await;
    rig.using(&own, 5 * GIB);
    tokio::time::sleep(Duration::from_secs(61)).await;
    rig.quiet().await;
    assert_eq!(rig.usage(&own).max, Some(20 * GIB));
}

#[tokio::test(start_paused = true)]
async fn a_newer_wish_replaces_a_waiting_decrease() {
    let (rig, _unit) = applied(26).await;
    let own = rig.names.own("p");
    rig.using(&own, 24 * GIB);
    rig.wish(&[("p", 20)]);
    rig.quiet().await;
    rig.wish(&[("p", 30)]);
    rig.quiet().await;
    assert_eq!(rig.usage(&own).max, Some(30 * GIB));
    assert_eq!(rig.usage(&own).high, None);
    let sets = &rig.slices.0.lock().sets;
    assert!(
        !sets.iter().any(|(_, max, _)| *max == Some(20 * GIB)),
        "{sets:?}"
    );
}

/// T8.
#[tokio::test(start_paused = true)]
async fn t8_two_updates_race_against_ten_launches() {
    let rig = Arc::new(Rig::started(&[]).await);
    let mut launches = tokio::task::JoinSet::new();
    for agent in 0..10 {
        let launcher = rig.clone();
        launches.spawn(async move { launcher.launch(&format!("p-{agent}")).await });
        if agent == 3 {
            rig.wish(&[("p", 20)]);
        }
        if agent == 6 {
            rig.wish(&[("p", 26)]);
        }
        tokio::task::yield_now().await;
    }
    let units = launches.join_all().await;
    rig.quiet().await;
    let homes: BTreeSet<String> = units.iter().map(|unit| rig.home_of(unit)).collect();
    assert_eq!(homes.len(), 1, "{homes:?}");
    let home = homes.first().unwrap();
    assert_eq!(rig.usage(home).max, Some(26 * GIB));
}

/// T9: systemd stops answering after any number of changes, akortd dies, and the next one gets there.
#[tokio::test(start_paused = true)]
async fn t9_a_restart_after_any_single_change_reaches_the_wish() {
    for (from, to) in [(0, 26), (26, 20), (26, 30), (26, 0)] {
        for changes in 0..8 {
            let list = |max: u64| if max == 0 { vec![] } else { vec![("p", max)] };
            let rig = Rig::started(&list(from)).await;
            let unit = rig.launch("p-1").await;
            rig.quiet().await;
            rig.slices.0.lock().sets_left = Some(changes);
            rig.wish(&list(to));
            rig.quiet().await;

            let (slices, host) = (rig.slices.clone(), rig.host.clone());
            drop(rig);
            slices.0.lock().sets_left = None;
            let rig = Rig::over(slices, host);
            rig.start().await.unwrap();
            rig.exit(&unit);
            emptied(&rig).await;
            let wanted = (to > 0).then_some(to * GIB);
            let rest = (to > 0).then_some(POOL - to * GIB);
            assert_eq!(
                rig.usage(&rig.names.own("p")).max,
                wanted,
                "{from} to {to}, cut at {changes}"
            );
            assert_eq!(
                rig.usage(&rig.names.shared()).max,
                rest,
                "{from} to {to}, cut at {changes}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_restart_finds_running_agents_in_their_own_slice() {
    let (rig, _unit) = applied(26).await;
    let (slices, host) = (rig.slices.clone(), rig.host.clone());
    drop(rig);
    let rig = Rig::over(slices, host);
    rig.wish(&[]);
    rig.start().await.unwrap();
    assert_eq!(rig.state("p").limit, LimitState::WaitingForAgents);
    let unit = rig.launch("p-2").await;
    assert_eq!(
        rig.home_of(&unit),
        rig.names.own("p"),
        "M1 across a restart"
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_first_pass_refuses_only_projects_with_a_limit() {
    let rig = Rig::over(Arc::default(), FakeHost::new());
    rig.wish(&[("p", 26)]);
    rig.slices.0.lock().reads_fail = true;
    rig.start().await.unwrap();
    let PermitError::Refused(reason) = rig.permit("p-1").await.unwrap_err() else {
        panic!("the project is known");
    };
    assert!(reason.contains("the slice cannot be read"), "{reason}");
    assert_eq!(rig.state("p").limit, LimitState::Failed);
    rig.launch("q-1").await;

    rig.slices.0.lock().reads_fail = false;
    tokio::time::sleep(Duration::from_secs(61)).await;
    rig.quiet().await;
    let unit = rig.launch("p-1").await;
    assert_eq!(rig.home_of(&unit), rig.names.own("p"));
}

#[tokio::test(start_paused = true)]
async fn a_limit_systemd_does_not_take_refuses_launches_until_it_does() {
    let rig = Rig::over(Arc::default(), FakeHost::new());
    rig.wish(&[("p", 26)]);
    rig.slices.0.lock().sets_left = Some(0);
    rig.start().await.unwrap();
    assert_eq!(rig.state("p").limit, LimitState::Failed);
    let refused = rig.permit("p-1").await.unwrap_err().to_string();
    assert!(refused.contains("systemctl does not answer"), "{refused}");
    rig.slices.0.lock().sets_left = None;
    rig.resources.ended();
    rig.quiet().await;
    assert!(rig.permit("p-1").await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_kill_during_a_change_is_told() {
    let (rig, _unit) = applied(26).await;
    rig.slices.0.lock().kills = true;
    rig.wish(&[("p", 20)]);
    rig.quiet().await;
    let state = rig.state("p");
    assert_eq!(state.limit, LimitState::Applied);
    assert!(
        state.detail.contains("the system ended"),
        "{}",
        state.detail
    );
}

#[tokio::test(start_paused = true)]
async fn a_scope_that_comes_late_keeps_its_home() {
    let rig = Rig::started(&[]).await;
    let permit = rig.permit("p-1").await.unwrap();
    let prefix = rig.resources.placements().take("p-1").unwrap().unwrap();
    permit.started();
    rig.wish(&[("p", 26)]);
    tokio::time::sleep(SETTLE / 2).await;
    let child = rig.names.shared_child("p");
    let unit = prefix
        .argv
        .iter()
        .find_map(|arg| arg.to_str()?.strip_prefix("--unit="))
        .unwrap();
    rig.slices
        .0
        .lock()
        .scopes
        .insert(unit.to_owned(), child.clone());
    tokio::time::sleep(SETTLE).await;
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::Capped);
    let second = rig.launch("p-2").await;
    assert_eq!(rig.home_of(&second), child);
}

#[tokio::test(start_paused = true)]
async fn another_unreadable_project_refuses_only_unapplied_limited_projects() {
    let rig = Rig::started(&[("r", 10)]).await;
    rig.launch("o-1").await;
    rig.launch("q-1").await;
    rig.quiet().await;

    rig.slices
        .0
        .lock()
        .unread_slices
        .insert(rig.names.shared_child("o"));
    rig.wish(&[("r", 10), ("p", 26)]);
    rig.quiet().await;

    let PermitError::Refused(reason) = rig.permit("p-1").await.unwrap_err() else {
        panic!("the project is known");
    };
    assert!(
        reason.contains("project o's memory groups cannot be read")
            && reason.contains("the slice cannot be read"),
        "{reason}"
    );
    let capped = rig.launch("r-1").await;
    assert_eq!(rig.home_of(&capped), rig.names.own("r"));
    let unlimited = rig.launch("q-2").await;
    assert_eq!(rig.home_of(&unlimited), rig.names.shared_child("q"));

    rig.slices.0.lock().unread_slices.clear();
    tokio::time::sleep(Duration::from_secs(61)).await;
    rig.quiet().await;
    let unit = rig.launch("p-1").await;
    assert_eq!(rig.home_of(&unit), rig.names.own("p"));
}

fn unplaced_row(id: &str, project_id: &str, agent_id: &str) -> ScopeRow {
    ScopeRow {
        launch_id: id.to_owned(),
        kind: ScopeKind::Unplaced,
        project_id: project_id.to_owned(),
        agent_id: Some(agent_id.to_owned()),
        attempt_id: None,
        generation: None,
        index: None,
        unit: None,
        boot_id: ProcfsHost::boot_id(),
        started_at: Utc::now() - chrono::Duration::seconds(10),
        ended_at: None,
    }
}

fn set_handle_state(host: &FakeHost, agent_id: &str, state: &str) {
    host.sql
        .lock()
        .execute(
            "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state)
             VALUES (?1, 'claude', 'anthropic', 'acct', ?2)
             ON CONFLICT (agent_id, harness_key, provider_key, account_key)
             DO UPDATE SET state = excluded.state",
            rusqlite::params![agent_id, state],
        )
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_open_unplaced_session_holds_the_limit_at_waiting_for_agents_until_its_handle_stops() {
    let host = FakeHost::new();
    {
        let sql = host.sql.lock();
        rows::insert(&sql, &unplaced_row("old-1", "p", "p-old1")).unwrap();
        rows::insert(&sql, &unplaced_row("old-2", "", "p-old2")).unwrap();
    }
    set_handle_state(&host, "p-old1", "warm");
    set_handle_state(&host, "p-old2", "warm");

    let rig = Rig::over(Arc::default(), host);
    rig.wish(&[("p", 26)]);
    rig.start().await.unwrap();

    let state = rig.state("p");
    assert_eq!(state.limit, LimitState::WaitingForAgents);
    assert!(
        state.detail.contains("2 older sessions") && state.detail.contains("outside the limit"),
        "{}",
        state.detail
    );

    // Closing the handle stops counting the open unplaced row while keeping it open for session proof.
    set_handle_state(&rig.host, "p-old1", "closed");
    rig.resources.ended();
    rig.quiet().await;
    let state = rig.state("p");
    assert_eq!(state.limit, LimitState::WaitingForAgents);
    assert!(
        state.detail.contains("1 older session") && state.detail.contains("outside the limit"),
        "{}",
        state.detail
    );

    set_handle_state(&rig.host, "p-old2", "hibernated");
    rig.resources.ended();
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::Applied);

    let proof = rig.resources.sessions().end_all("p-old1", Utc::now()).await;
    assert!(
        matches!(
            proof,
            crate::process::session_proof::ScopeEnd::Unprovable(_)
        ),
        "{proof:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_later_placed_session_does_not_count_as_an_older_unplaced_session() {
    let host = FakeHost::new();
    rows::insert(&host.sql.lock(), &unplaced_row("old-1", "p", "p-1")).unwrap();
    set_handle_state(&host, "p-1", "warm");

    let rig = Rig::over(Arc::default(), host);
    rig.wish(&[("p", 26)]);
    rig.start().await.unwrap();
    assert_eq!(rig.state("p").limit, LimitState::WaitingForAgents);

    rig.launch("p-1").await;
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::Applied);

    let proof = rig.resources.sessions().end_all("p-1", Utc::now()).await;
    assert!(
        matches!(
            proof,
            crate::process::session_proof::ScopeEnd::Unprovable(_)
        ),
        "{proof:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_open_unplaced_session_prevents_capped_state_until_it_ends() {
    let host = FakeHost::new();
    rows::insert(&host.sql.lock(), &unplaced_row("old-1", "p", "p-old")).unwrap();
    set_handle_state(&host, "p-old", "warm");
    let rig = Rig::over(Arc::default(), host);
    rig.start().await.unwrap();
    let unit = rig.launch("p-1").await;
    rig.wish(&[("p", 26)]);
    rig.quiet().await;

    assert_eq!(rig.state("p").limit, LimitState::WaitingForAgents);
    set_handle_state(&rig.host, "p-old", "closed");
    rig.resources.ended();
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::Capped);

    rig.exit(&unit);
    emptied(&rig).await;
    assert_eq!(rig.state("p").limit, LimitState::Applied);
}

#[tokio::test(start_paused = true)]
async fn an_open_unplaced_verify_row_holds_the_limit_until_the_attempt_ends() {
    let attempt_id = "0198c0de-0000-7000-8000-000000000001";
    let host = FakeHost::new();
    rows::insert(
        &host.sql.lock(),
        &ScopeRow {
            launch_id: "verify-1".to_owned(),
            kind: ScopeKind::Unplaced,
            project_id: "p".to_owned(),
            agent_id: None,
            attempt_id: Some(attempt_id.to_owned()),
            generation: Some(1),
            index: Some(0),
            unit: None,
            boot_id: ProcfsHost::boot_id(),
            started_at: Utc::now() - chrono::Duration::seconds(10),
            ended_at: None,
        },
    )
    .unwrap();
    let rig = Rig::over(Arc::default(), host);
    rig.wish(&[("p", 26)]);
    rig.start().await.unwrap();
    assert_eq!(rig.state("p").limit, LimitState::WaitingForAgents);

    assert_eq!(
        rig.resources.end_attempt(attempt_id).await.unwrap(),
        crate::resources::scopes::AttemptEnd::Unproven
    );
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::Applied);
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_first_unplaced_read_is_failed_until_a_retry_succeeds() {
    let host = FakeHost::new();
    *host.reads_fail.lock() = true;
    let rig = Rig::over(Arc::default(), host);
    rig.wish(&[("p", 26)]);
    rig.start().await.unwrap();

    let state = rig.state("p");
    assert_eq!(state.limit, LimitState::Failed);
    assert!(
        state.detail.contains("Older sessions")
            && state.detail.contains("the store cannot be read"),
        "{}",
        state.detail
    );

    *rig.host.reads_fail.lock() = false;
    tokio::time::sleep(Duration::from_secs(61)).await;
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::Applied);
}

#[tokio::test(start_paused = true)]
async fn a_later_unplaced_read_failure_keeps_last_counts_and_retries() {
    let host = FakeHost::new();
    rows::insert(&host.sql.lock(), &unplaced_row("old-1", "p", "p-old")).unwrap();
    set_handle_state(&host, "p-old", "warm");
    let rig = Rig::over(Arc::default(), host);
    rig.wish(&[("p", 26)]);
    rig.start().await.unwrap();
    assert_eq!(rig.state("p").limit, LimitState::WaitingForAgents);

    set_handle_state(&rig.host, "p-old", "closed");
    *rig.host.reads_fail.lock() = true;
    rig.resources.ended();
    tokio::time::sleep(Duration::from_secs(7)).await;
    rig.quiet().await;
    let state = rig.state("p");
    assert_eq!(state.limit, LimitState::WaitingForAgents);
    assert!(state.detail.contains("1 older session"), "{}", state.detail);

    *rig.host.reads_fail.lock() = false;
    tokio::time::sleep(Duration::from_secs(61)).await;
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::Applied);

    // Even when every state is Applied, a failed later read still schedules a retry.
    set_handle_state(&rig.host, "p-old", "warm");
    *rig.host.reads_fail.lock() = true;
    rig.resources.ended();
    tokio::time::sleep(Duration::from_secs(7)).await;
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::Applied);

    *rig.host.reads_fail.lock() = false;
    tokio::time::sleep(Duration::from_secs(61)).await;
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::WaitingForAgents);
}
