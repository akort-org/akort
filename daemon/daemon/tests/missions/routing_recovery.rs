use crate::common;
use akort_daemon_kernel::clock::ts;
use akort_daemon_kernel::session::{ProviderSignal, QuotaWindowKind};
use akort_daemon_mission::harness::classify;
use akort_daemon_mission::scheduler::{ErrorOutcome, Reaction};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::{self, ErrorClass};
use chrono::Duration;
use common::*;

const PINNED_NORTH: &str = "agent-w001";

pub(super) async fn spawn(daemon: &AkortDaemon, role: &str, pool: Option<&str>) -> String {
    let receipt = daemon
        .submit(
            &owner(),
            v1::SpawnRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                parent_id: ids::AGENT_COORDINATOR.into(),
                role_key: role.into(),
                stages_ref: Some(v1::Ref {
                    kind: "stages".into(),
                    id: "guided".into(),
                    ..Default::default()
                }),
                route_ref: pool.map(|p| v1::Ref {
                    kind: "pools".into(),
                    id: p.into(),
                    ..Default::default()
                }),
                wave_id: None,
                expected_wave_generation: None,
                stages: Vec::new(),
                ..Default::default()
            },
        )
        .await
        .expect("spawn");
    assert_accepted(&receipt);
    receipt.result.expect("agent").id
}

fn pin(daemon: &AkortDaemon, agent: &str) -> v1::Pin {
    daemon
        .read(|s| s.get::<v1::Pin>(agent).cloned())
        .expect("pin")
}

fn route_of(pin: &v1::Pin) -> (String, String, u64) {
    let harness = pin
        .route
        .as_ref()
        .map(|r| r.harness_key.clone())
        .unwrap_or_default();
    (harness, pin.account_key.clone(), pin.generation)
}

fn error(
    class: ErrorClass,
    retry_after_ms: Option<u64>,
    resets_at: Option<chrono::DateTime<chrono::Utc>>,
) -> v1::ProviderError {
    v1::ProviderError {
        class: Some(class as i32),
        retry_after_ms,
        resets_at: resets_at.map(ts),
        route_ref: None,
        diagnostic_ref: None,
        reason_code: format!("{class:?}"),
    }
}

async fn report(daemon: &AkortDaemon, agent: &str, error: v1::ProviderError) -> ErrorOutcome {
    let generation = pin(daemon, agent).generation;
    daemon
        .report_provider_error(agent, generation, error)
        .await
        .expect("report")
}

fn reaction(outcome: &ErrorOutcome) -> Reaction {
    match outcome {
        ErrorOutcome::Applied { reaction, .. } => *reaction,
        ErrorOutcome::Stale => panic!("unexpected stale report"),
    }
}

fn overlay_attempt(daemon: &AkortDaemon, agent: &str) -> Option<u32> {
    daemon.read(|s| {
        s.get::<v1::Agent>(agent)
            .and_then(|a| a.overlay.as_ref().map(|o| o.attempt))
    })
}

fn agent_state(daemon: &AkortDaemon, agent: &str) -> Option<i32> {
    daemon.read(|s| s.get::<v1::Agent>(agent).and_then(|a| a.state))
}

#[test]
fn classifier_maps_signals_to_exactly_one_class() {
    let at = |status: u16| ProviderSignal {
        http_status: Some(status),
        ..Default::default()
    };
    assert_eq!(
        classify(&ProviderSignal {
            network_failure: true,
            ..Default::default()
        }),
        ErrorClass::TransientNetwork
    );
    assert_eq!(classify(&at(503)), ErrorClass::ProviderOutage);
    assert_eq!(classify(&at(529)), ErrorClass::ProviderOutage);
    assert_eq!(classify(&at(429)), ErrorClass::MicroRateLimit);
    let five_hour_without_reset = ProviderSignal {
        http_status: Some(429),
        quota_window: Some(QuotaWindowKind::FiveHour),
        ..Default::default()
    };
    // Explicit quota stays quota without a reset; cooling (report_provider_error, outage close) still needs `resets_at`.
    assert_eq!(
        classify(&five_hour_without_reset),
        ErrorClass::MacroQuotaExhausted,
    );
    let weekly = ProviderSignal {
        resets_at: Some(chrono::Utc::now()),
        quota_window: Some(QuotaWindowKind::Weekly),
        ..five_hour_without_reset
    };
    assert_eq!(classify(&weekly), ErrorClass::MacroQuotaExhausted);
    assert_eq!(
        classify(&ProviderSignal {
            session_missing: true,
            ..Default::default()
        }),
        ErrorClass::SessionLost
    );
    assert_eq!(
        classify(&ProviderSignal {
            credential_rejected: true,
            http_status: Some(503),
            ..Default::default()
        }),
        ErrorClass::FatalConfig
    );
    assert_eq!(classify(&at(401)), ErrorClass::FatalConfig);
}

#[tokio::test]
async fn quota_without_reset_never_cools_or_rolls_over() {
    let dir = TestDir::new("quota-no-reset");
    let daemon = open_seeded(&dir, clock());
    let before = pin(&daemon, PINNED_NORTH);
    let outcome = report(
        &daemon,
        PINNED_NORTH,
        error(ErrorClass::MacroQuotaExhausted, None, None),
    )
    .await;
    assert_eq!(reaction(&outcome), Reaction::Reconnecting);
    assert_eq!(pin(&daemon, PINNED_NORTH).generation, before.generation);
    let status = daemon.read(|s| {
        s.get::<v1::Account>(&before.account_key)
            .and_then(|account| account.status)
    });
    assert_eq!(
        status,
        Some(v1::AccountLifecycleStatus::AccountStatusActive as i32)
    );
}

#[tokio::test]
async fn reactions_keep_pins_and_isolate_aimd_to_new_launches() {
    let dir = TestDir::new("reactions");
    let clock = clock();
    let daemon = open_seeded(&dir, clock.clone());

    // Transient network: Reconnecting overlay on the same pin; state and counts unchanged.
    let before = route_of(&pin(&daemon, PINNED_NORTH));
    let outcome = report(
        &daemon,
        PINNED_NORTH,
        error(ErrorClass::TransientNetwork, None, None),
    )
    .await;
    assert_eq!(reaction(&outcome), Reaction::Reconnecting);
    assert_eq!(route_of(&pin(&daemon, PINNED_NORTH)), before);
    assert_eq!(overlay_attempt(&daemon, PINNED_NORTH), Some(1));
    report(
        &daemon,
        PINNED_NORTH,
        error(ErrorClass::TransientNetwork, None, None),
    )
    .await;
    assert_eq!(
        overlay_attempt(&daemon, PINNED_NORTH),
        Some(2),
        "attempt counter, no [failed] cascade"
    );
    assert_eq!(
        agent_state(&daemon, PINNED_NORTH),
        Some(v1::AgentState::Running as i32)
    );
    assert_eq!(
        agent_state(&daemon, ids::AGENT_COORDINATOR),
        Some(v1::AgentState::Waiting as i32)
    );
    let requests = daemon.read(|s| s.tables.requests.len());

    // Burst 429 on north: pin retained, AIMD halves north's admission window only.
    let events_pin = route_of(&pin(&daemon, ids::AGENT_EVENTS));
    let outcome = report(
        &daemon,
        ids::AGENT_EVENTS,
        error(ErrorClass::MicroRateLimit, Some(30_000), None),
    )
    .await;
    assert_eq!(reaction(&outcome), Reaction::ThrottleNewLaunches);
    assert_eq!(route_of(&pin(&daemon, ids::AGENT_EVENTS)), events_pin);
    let windows = daemon.read(|s| {
        (
            s.internal
                .accounts
                .get(ids::ACCOUNT_NORTH)
                .map(|m| m.aimd_window),
            s.internal
                .accounts
                .get(ids::ACCOUNT_CODEX_TEAM)
                .map(|m| m.aimd_window),
        )
    });
    assert_eq!(windows, (Some(4), Some(8)));
    let launched = spawn(&daemon, "worker", Some(ids::POOL_CODEX_ATLAS)).await;
    assert_eq!(
        pin(&daemon, &launched).account_key,
        ids::ACCOUNT_CODEX_TEAM,
        "north admits no new launch during retry_after"
    );
    clock.advance(Duration::seconds(31));
    let grown = daemon
        .advance_congestion_window(ids::ACCOUNT_NORTH)
        .await
        .expect("grow");
    assert_eq!(grown, 5);
    // Seven seeded agents hold turns on north: the window admits a launch only once fewer than five do.
    let full = spawn(&daemon, "worker", Some(ids::POOL_CODEX_ATLAS)).await;
    assert_eq!(pin(&daemon, &full).account_key, ids::ACCOUNT_CODEX_TEAM);
    daemon
        .host(|tx| {
            for agent in ["agent-w001", "agent-w002", "agent-w003"] {
                let meta = tx.internal().agents.get_mut(agent).expect("seeded");
                meta.turn_settled = true;
            }
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let launched = spawn(&daemon, "worker", Some(ids::POOL_CODEX_ATLAS)).await;
    assert_eq!(pin(&daemon, &launched).account_key, ids::ACCOUNT_NORTH);

    // Green edge clears overlays without moving pins.
    daemon
        .report_green(ids::ACCOUNT_NORTH)
        .await
        .expect("green");
    assert_eq!(overlay_attempt(&daemon, PINNED_NORTH), None);
    assert_eq!(overlay_attempt(&daemon, ids::AGENT_EVENTS), None);

    // Session lost: reattach intent on the original pin.
    let outcome = report(
        &daemon,
        PINNED_NORTH,
        error(ErrorClass::SessionLost, None, None),
    )
    .await;
    assert_eq!(reaction(&outcome), Reaction::Reattach);
    assert_eq!(route_of(&pin(&daemon, PINNED_NORTH)), before);
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM outbox WHERE kind = 'reattach'"
        ),
        1
    );

    // Fatal config: the only "not accepted"; nothing moves.
    let outcome = report(
        &daemon,
        PINNED_NORTH,
        error(ErrorClass::FatalConfig, None, None),
    )
    .await;
    assert_eq!(reaction(&outcome), Reaction::NotAccepted);
    assert_eq!(route_of(&pin(&daemon, PINNED_NORTH)), before);

    // Macro exhaustion on north: Map view rolls to team exactly once despite a racing duplicate.
    let resets = clock.now_plus(60);
    let map_gen = pin(&daemon, ids::AGENT_MAP_VIEW).generation;
    let first = daemon
        .report_provider_error(
            ids::AGENT_MAP_VIEW,
            map_gen,
            error(ErrorClass::MacroQuotaExhausted, None, Some(resets)),
        )
        .await
        .expect("macro");
    let duplicate = daemon
        .report_provider_error(
            ids::AGENT_MAP_VIEW,
            map_gen,
            error(ErrorClass::MacroQuotaExhausted, None, Some(resets)),
        )
        .await
        .expect("duplicate");
    assert_eq!(reaction(&first), Reaction::CooldownAndRollover);
    assert_eq!(duplicate, ErrorOutcome::Stale);
    assert_eq!(
        route_of(&pin(&daemon, ids::AGENT_MAP_VIEW)),
        ("codex".into(), ids::ACCOUNT_CODEX_TEAM.into(), map_gen + 1)
    );
    let north_status = daemon.read(|s| {
        s.get::<v1::Account>(ids::ACCOUNT_NORTH)
            .and_then(|a| a.status)
    });
    assert_eq!(
        north_status,
        Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32)
    );
    assert_eq!(
        daemon.read(|s| s.tables.requests.len()),
        requests,
        "no new Needs you item"
    );
}

trait NowPlus {
    fn now_plus(&self, secs: i64) -> chrono::DateTime<chrono::Utc>;
}

impl NowPlus for akort_daemon_kernel::clock::ManualClock {
    fn now_plus(&self, secs: i64) -> chrono::DateTime<chrono::Utc> {
        use akort_daemon_kernel::clock::Clock;
        self.now() + Duration::seconds(secs)
    }
}

async fn set_failback(daemon: &AkortDaemon, mode: v1::FailbackPolicy) {
    let mut policy = daemon
        .read(|s| s.get::<v1::FallbackPolicy>(POLICY_PROBE).cloned())
        .expect("policy");
    let revision = policy
        .r#ref
        .as_ref()
        .map(|r| r.revision)
        .unwrap_or_default();
    policy.failback = Some(mode as i32);
    let receipt = daemon
        .submit(
            &owner(),
            v1::SetFallbackPolicyRequest {
                meta: meta(local(), revision),
                policy: Some(policy),
                entries_ref: None,
            },
        )
        .await
        .expect("set policy");
    assert_accepted(&receipt);
}

async fn cool(
    daemon: &AkortDaemon,
    clock: &akort_daemon_kernel::clock::ManualClock,
    agent: &str,
) -> ErrorOutcome {
    report(
        daemon,
        agent,
        error(
            ErrorClass::MacroQuotaExhausted,
            None,
            Some(clock.now_plus(60)),
        ),
    )
    .await
}

#[tokio::test]
async fn tier1_tier2_and_three_failback_modes() {
    let dir = TestDir::new("failback");
    let clock = clock();
    let daemon = open_seeded(&dir, clock.clone());
    install_probe_policy(&daemon).await;
    let a = spawn(&daemon, ids::ROLE_PROBE, None).await;
    assert_eq!(
        route_of(&pin(&daemon, &a)),
        ("claude".into(), ids::ACCOUNT_CLAUDE_MAX.into(), 1)
    );

    // Sustained outage below the threshold keeps the pin; crossing it rolls to the other Claude account.
    let outage = error(ErrorClass::ProviderOutage, None, None);
    assert_eq!(
        reaction(&report(&daemon, &a, outage.clone()).await),
        Reaction::Reconnecting
    );
    assert_eq!(route_of(&pin(&daemon, &a)).2, 1);
    clock.advance(Duration::seconds(301));
    report(&daemon, &a, outage).await;
    assert_eq!(
        route_of(&pin(&daemon, &a)),
        ("claude".into(), ids::ACCOUNT_CLAUDE_TEAM.into(), 2)
    );

    // Exhaust both Claude profiles: Tier 1 has nothing left, Tier 2 moves to Codex GPT-5 [North].
    cool(&daemon, &clock, &a).await;
    assert_eq!(
        route_of(&pin(&daemon, &a)),
        ("claude".into(), ids::ACCOUNT_CLAUDE_MAX.into(), 3)
    );
    cool(&daemon, &clock, &a).await;
    assert_eq!(
        route_of(&pin(&daemon, &a)),
        ("codex".into(), ids::ACCOUNT_NORTH.into(), 4)
    );
    let b = spawn(&daemon, ids::ROLE_PROBE, None).await;
    assert_eq!(
        route_of(&pin(&daemon, &b)).0,
        "codex",
        "new launches follow the active fallback"
    );

    // FAILBACK_NEW_AGENTS_IMMEDIATELY: primary green routes new launches back, active pins stay.
    clock.advance(Duration::seconds(120));
    daemon
        .report_green(ids::ACCOUNT_CLAUDE_MAX)
        .await
        .expect("green");
    assert_eq!(
        route_of(&pin(&daemon, &a)),
        ("codex".into(), ids::ACCOUNT_NORTH.into(), 4)
    );
    let c = spawn(&daemon, ids::ROLE_PROBE, None).await;
    assert_eq!(
        route_of(&pin(&daemon, &c)),
        ("claude".into(), ids::ACCOUNT_CLAUDE_MAX.into(), 1)
    );

    // FAILBACK_NEXT_TURN: the fallback pin moves only at the next safe turn boundary.
    set_failback(&daemon, v1::FailbackPolicy::FailbackNextTurn).await;
    cool(&daemon, &clock, &c).await;
    assert_eq!(route_of(&pin(&daemon, &c)).0, "codex");
    clock.advance(Duration::seconds(120));
    daemon
        .report_green(ids::ACCOUNT_CLAUDE_MAX)
        .await
        .expect("green");
    assert_eq!(
        route_of(&pin(&daemon, &c)).0,
        "codex",
        "no mid-turn migration"
    );
    let moved = end_turn(&daemon, &c)
        .await
        .expect("boundary")
        .expect("moved");
    assert_eq!(
        route_of(&moved),
        ("claude".into(), ids::ACCOUNT_CLAUDE_MAX.into(), 3)
    );
    assert!(
        end_turn(&daemon, &c).await.expect("boundary").is_none(),
        "moves once"
    );

    // FAILBACK_MANUAL: green changes nothing until an explicit Failback on the current generation.
    set_failback(&daemon, v1::FailbackPolicy::FailbackManual).await;
    cool(&daemon, &clock, &c).await;
    let fallback = pin(&daemon, &c);
    assert_eq!(route_of(&fallback).0, "codex");
    clock.advance(Duration::seconds(120));
    daemon
        .report_green(ids::ACCOUNT_CLAUDE_MAX)
        .await
        .expect("green");
    let d = spawn(&daemon, ids::ROLE_PROBE, None).await;
    assert_eq!(
        route_of(&pin(&daemon, &d)).0,
        "codex",
        "manual keeps the selected route"
    );
    let stale = daemon
        .submit(
            &owner(),
            v1::FailbackRequest {
                meta: meta(entity(&c), 0),
                pin_generation: fallback.generation - 1,
            },
        )
        .await
        .expect("stale failback");
    assert_rejected(&stale, v1::IssueCode::RevisionConflict);
    let manual = daemon
        .submit(
            &owner(),
            v1::FailbackRequest {
                meta: meta(entity(&c), 0),
                pin_generation: fallback.generation,
            },
        )
        .await
        .expect("failback");
    assert_accepted(&manual);
    assert_eq!(
        route_of(&pin(&daemon, &c)),
        (
            "claude".into(),
            ids::ACCOUNT_CLAUDE_MAX.into(),
            fallback.generation + 1
        )
    );
    let e = spawn(&daemon, ids::ROLE_PROBE, None).await;
    assert_eq!(route_of(&pin(&daemon, &e)).0, "claude");
}

#[tokio::test]
async fn account_drain_and_disconnect_lifecycle() {
    let dir = TestDir::new("lifecycle");
    let daemon = open_seeded(&dir, clock());
    let status = |key: &str| {
        daemon.read(|s| {
            s.get::<v1::Account>(key)
                .map(|a| (a.status, a.pending_status))
                .expect("account")
        })
    };
    let set = |status: v1::AccountLifecycleStatus, drain: v1::AccountDrainPolicy, key: String| {
        v1::SetAccountStatusRequest {
            harness_id: ids::HARNESS_CODEX.into(),
            account_id: ids::ACCOUNT_NORTH.into(),
            status: Some(status as i32),
            drain_policy: Some(drain as i32),
            idempotency_key: key,
        }
    };
    use v1::AccountDrainPolicy::{
        AccountDrainForceMigratePins as Force, AccountDrainKeepPins as Keep,
    };
    use v1::AccountLifecycleStatus::*;
    let north_pins = |d: &AkortDaemon| {
        d.read(|s| {
            s.tables
                .pins
                .values()
                .filter(|p| p.account_key == ids::ACCOUNT_NORTH)
                .count()
        })
    };
    assert_eq!(north_pins(&daemon), 8);

    let drain = daemon
        .submit(&owner(), set(AccountStatusDraining, Keep, rid()))
        .await
        .expect("drain");
    assert_accepted(&drain);
    assert_eq!(north_pins(&daemon), 8, "draining preserves pins");
    let launched = spawn(&daemon, "worker", Some(ids::POOL_CODEX_ATLAS)).await;
    assert_eq!(
        pin(&daemon, &launched).account_key,
        ids::ACCOUNT_CODEX_TEAM,
        "draining admits no new pins"
    );

    let keep = daemon
        .submit(&owner(), set(AccountStatusDisconnected, Keep, rid()))
        .await
        .expect("keep");
    assert_accepted(&keep);
    assert_eq!(
        status(ids::ACCOUNT_NORTH),
        (
            Some(AccountStatusDraining as i32),
            Some(AccountStatusDisconnected as i32)
        )
    );
    let disabled = daemon
        .submit(&owner(), set(AccountStatusDisabled, Keep, rid()))
        .await
        .expect("disable");
    assert_rejected(&disabled, v1::IssueCode::GateBlocked);

    let in_flight = daemon
        .submit(&owner(), set(AccountStatusDisconnected, Force, rid()))
        .await
        .expect("force mid-turn");
    assert_rejected(&in_flight, v1::IssueCode::OwnershipUncertain);
    assert_eq!(
        in_flight.issue.as_ref().and_then(|i| i.blocker_count),
        Some(7),
        "running turns without a recorded boundary are not safe to migrate"
    );
    let north_agents: Vec<String> = daemon.read(|s| {
        s.tables
            .pins
            .values()
            .filter(|p| p.account_key == ids::ACCOUNT_NORTH)
            .map(|p| p.agent_id.clone())
            .collect()
    });
    for agent in &north_agents {
        end_turn(&daemon, agent).await.expect("turn boundary");
    }

    let force_key = rid();
    let events_before = daemon.read(|s| s.tables.route_events.len());
    let forced = daemon
        .submit(
            &owner(),
            set(AccountStatusDisconnected, Force, force_key.clone()),
        )
        .await
        .expect("force");
    assert_accepted(&forced);
    assert_eq!(
        status(ids::ACCOUNT_NORTH),
        (Some(AccountStatusDisconnected as i32), None)
    );
    assert_eq!(north_pins(&daemon), 0);
    let moved = daemon.read(|s| s.tables.route_events.len()) - events_before;
    assert_eq!(
        moved, 8,
        "exactly one rollover or stop per old pin generation"
    );
    let replay = daemon
        .submit(&owner(), set(AccountStatusDisconnected, Force, force_key))
        .await
        .expect("replay");
    assert_eq!(replay, forced);
    assert_eq!(
        daemon.read(|s| s.tables.route_events.len()) - events_before,
        8
    );
    super::account_reconnect::sign_in(&daemon, "codex", ids::ACCOUNT_NORTH);
    let reconnect = daemon
        .submit(&owner(), set(AccountStatusActive, Keep, rid()))
        .await
        .expect("reactivate");
    assert_accepted(&reconnect);
    assert_eq!(
        status(ids::ACCOUNT_NORTH),
        (Some(AccountStatusActive as i32), None)
    );
}

#[tokio::test]
async fn manual_failback_and_force_drain_require_reconciled_turn_boundary() {
    let dir = TestDir::new("turn-boundary");
    let clock = clock();
    let daemon = open_seeded(&dir, clock.clone());
    install_probe_policy(&daemon).await;
    set_failback(&daemon, v1::FailbackPolicy::FailbackManual).await;

    let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
    open_turn(&daemon, &agent).await;
    cool(&daemon, &clock, &agent).await;
    cool(&daemon, &clock, &agent).await;
    let fallback_pin = pin(&daemon, &agent);
    assert_eq!(fallback_pin.account_key, ids::ACCOUNT_NORTH);

    clock.advance(Duration::seconds(120));
    daemon
        .report_green(ids::ACCOUNT_CLAUDE_MAX)
        .await
        .expect("primary green");

    report(
        &daemon,
        &agent,
        error(ErrorClass::TransientNetwork, None, None),
    )
    .await;

    let blocked_failback = daemon
        .submit(
            &owner(),
            v1::FailbackRequest {
                meta: meta(entity(&agent), 0),
                pin_generation: fallback_pin.generation,
            },
        )
        .await
        .expect("manual failback with uncertain turn");
    assert_rejected(&blocked_failback, v1::IssueCode::OwnershipUncertain);
    assert_eq!(pin(&daemon, &agent).generation, fallback_pin.generation);

    let blocked_force = daemon
        .submit(
            &owner(),
            v1::SetAccountStatusRequest {
                harness_id: ids::HARNESS_CODEX.into(),
                account_id: ids::ACCOUNT_NORTH.into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32),
                drain_policy: Some(v1::AccountDrainPolicy::AccountDrainForceMigratePins as i32),
                idempotency_key: rid(),
            },
        )
        .await
        .expect("force drain with uncertain turn");
    assert_rejected(&blocked_force, v1::IssueCode::OwnershipUncertain);
    assert_eq!(pin(&daemon, &agent).account_key, ids::ACCOUNT_NORTH);

    assert_eq!(
        end_turn(&daemon, &agent)
            .await
            .expect_err("no boundary while the overlay is open")
            .message(),
        "ISSUE_CODE_OWNERSHIP_UNCERTAIN"
    );
    daemon
        .report_green(ids::ACCOUNT_NORTH)
        .await
        .expect("reconcile overlay");

    // Reconciled but the turn never ended: an empty effect ledger alone is not a safe boundary.
    let mid_turn = daemon
        .submit(
            &owner(),
            v1::FailbackRequest {
                meta: meta(entity(&agent), 0),
                pin_generation: fallback_pin.generation,
            },
        )
        .await
        .expect("manual failback mid-turn");
    assert_rejected(&mid_turn, v1::IssueCode::OwnershipUncertain);
    assert_eq!(pin(&daemon, &agent).generation, fallback_pin.generation);

    end_turn(&daemon, &agent).await.expect("turn boundary");
    let manual = daemon
        .submit(
            &owner(),
            v1::FailbackRequest {
                meta: meta(entity(&agent), 0),
                pin_generation: fallback_pin.generation,
            },
        )
        .await
        .expect("manual failback after reconcile");
    assert_accepted(&manual);
    assert_eq!(pin(&daemon, &agent).account_key, ids::ACCOUNT_CLAUDE_MAX);
}

#[tokio::test]
async fn keep_pins_disconnect_waits_for_both_pins_and_in_flight_reservations() {
    let dir = TestDir::new("keep-pins-res");
    let daemon = open_seeded(&dir, clock());
    let status = |key: &str| {
        daemon.read(|s| {
            s.get::<v1::Account>(key)
                .map(|a| (a.status, a.pending_status))
                .expect("account")
        })
    };
    let pins_on_max = daemon.read(|s| {
        s.tables
            .pins
            .values()
            .filter(|p| p.account_key == ids::ACCOUNT_CLAUDE_MAX)
            .count()
    });
    assert_eq!(pins_on_max, 0);

    assert_eq!(
        daemon
            .reserve_account_slot(ids::ACCOUNT_CLAUDE_MAX)
            .await
            .expect("reserve"),
        1
    );
    let keep = daemon
        .submit(
            &owner(),
            v1::SetAccountStatusRequest {
                harness_id: ids::HARNESS_CLAUDE.into(),
                account_id: ids::ACCOUNT_CLAUDE_MAX.into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32),
                drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
                idempotency_key: rid(),
            },
        )
        .await
        .expect("keep pins disconnect");
    assert_accepted(&keep);
    assert_eq!(
        status(ids::ACCOUNT_CLAUDE_MAX),
        (
            Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32),
            Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32),
        ),
        "must remain draining while in-flight reservation > 0"
    );

    assert_eq!(
        daemon
            .release_account_reservation(ids::ACCOUNT_CLAUDE_MAX)
            .await
            .expect("release reservation"),
        0
    );
    assert_eq!(
        status(ids::ACCOUNT_CLAUDE_MAX),
        (
            Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32),
            None,
        ),
        "disconnects once both pins and in-flight reservations reach 0"
    );
}

#[tokio::test]
async fn delayed_turn_boundary_from_an_earlier_turn_or_pin_cannot_settle_the_current_turn() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use akort_daemon_kernel::Io;
    use akort_daemon_mission::remote::{ToolCall, ToolExecutor, ToolOutcome};
    use akort_daemon_runtime::server::AkortService;
    use akort_rpc::v1::tree_service_server::TreeService;

    #[derive(Default)]
    struct CountingExecutor(AtomicUsize);

    impl ToolExecutor for CountingExecutor {
        fn execute(&self, call: ToolCall) -> Io<'_, Result<String, String>> {
            let count = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(async move { Ok(format!("{}:{count}", call.call_id)) })
        }
    }

    let dir = TestDir::new("stale-boundary");
    let clock = clock();
    let daemon = open_seeded(&dir, clock.clone());
    install_probe_policy(&daemon).await;
    set_failback(&daemon, v1::FailbackPolicy::FailbackManual).await;

    let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
    open_turn(&daemon, &agent).await;
    let (first_turn, first_pin_generation) = daemon.active_turn(&agent).expect("turn 1");
    let first_turn_generation = daemon
        .active_turn_generation(&agent)
        .expect("turn generation 1");
    let executor = CountingExecutor::default();
    let owner_epoch = daemon
        .read(|s| {
            akort_daemon_mission::remote::mission_owner_epoch(s, ids::MISSION_LIVE)
                .map(|(epoch, _)| epoch)
        })
        .expect("owner epoch");
    let first_call = daemon
        .apply_tool_proposal(
            ToolCall {
                agent_id: agent.clone(),
                turn_id: first_turn.clone(),
                call_id: "call-pre-recovery".into(),
                tool_key: "edit_file".into(),
                arguments: "{}".into(),
                owner_epoch,
            },
            &executor,
        )
        .await
        .expect("initial tool call");
    assert_eq!(
        first_call,
        ToolOutcome::Executed("ok:call-pre-recovery:1".into())
    );
    assert_eq!(executor.0.load(Ordering::SeqCst), 1);

    cool(&daemon, &clock, &agent).await;
    cool(&daemon, &clock, &agent).await;
    let fallback_pin = pin(&daemon, &agent);
    assert_ne!(fallback_pin.generation, first_pin_generation);
    clock.advance(Duration::seconds(120));
    daemon
        .report_green(ids::ACCOUNT_CLAUDE_MAX)
        .await
        .expect("primary green");

    let settled = || daemon.read(|s| s.internal.agents.get(&agent).map(|m| m.turn_settled));
    let failback = || {
        let request = v1::FailbackRequest {
            meta: meta(entity(&agent), 0),
            pin_generation: fallback_pin.generation,
        };
        let daemon = daemon.clone();
        async move { daemon.submit(&owner(), request).await.expect("failback") }
    };
    let force_drain = || {
        let request = v1::SetAccountStatusRequest {
            harness_id: ids::HARNESS_CODEX.into(),
            account_id: ids::ACCOUNT_NORTH.into(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32),
            drain_policy: Some(v1::AccountDrainPolicy::AccountDrainForceMigratePins as i32),
            idempotency_key: rid(),
        };
        let daemon = daemon.clone();
        async move { daemon.submit(&owner(), request).await.expect("force") }
    };

    // A boundary observed on the pre-rollover pin is stale even for the same turn and generation.
    let stale_pin = daemon
        .turn_boundary(
            &agent,
            &first_turn,
            first_turn_generation,
            first_pin_generation,
        )
        .await
        .expect_err("stale pin generation");
    assert_eq!(stale_pin.message(), "ISSUE_CODE_STALE_TURN");
    assert_eq!(settled(), Some(false));

    // Recovery continuation keeps logical turn_id for effect-ledger reuse while bumping turn_generation.
    daemon
        .recovery_pause("rec-stale-boundary", vec![agent.clone()])
        .await
        .expect("recovery pause");
    AkortService::new(daemon.clone())
        .resume_all(owner_request(
            &daemon,
            v1::ResumeAllRequest {
                recovery_id: "rec-stale-boundary".into(),
                lead_ids: vec![agent.clone()],
                idempotency_key: rid(),
            },
        ))
        .await
        .expect("resume all");
    let (resumed_turn, pin_generation) = daemon.active_turn(&agent).expect("resumed turn");
    let resumed_turn_generation = daemon
        .active_turn_generation(&agent)
        .expect("resumed turn generation");
    assert_eq!(
        resumed_turn, first_turn,
        "recovery continuation preserves logical turn_id"
    );
    assert_eq!(
        resumed_turn_generation,
        first_turn_generation + 1,
        "recovery continuation advances turn_generation"
    );
    assert_eq!(pin_generation, fallback_pin.generation);

    // Replaying the committed tool call under the resumed logical turn reuses the ledger result.
    let replayed_call = daemon
        .apply_tool_proposal(
            ToolCall {
                agent_id: agent.clone(),
                turn_id: resumed_turn.clone(),
                call_id: "call-pre-recovery".into(),
                tool_key: "edit_file".into(),
                arguments: "{}".into(),
                owner_epoch,
            },
            &executor,
        )
        .await
        .expect("replayed tool call after recovery");
    assert_eq!(
        replayed_call,
        ToolOutcome::Reused("ok:call-pre-recovery:1".into())
    );
    assert_eq!(
        executor.0.load(Ordering::SeqCst),
        1,
        "zero duplicate tool execution across recovery"
    );

    // A delayed boundary from the prior turn_generation cannot settle the resumed turn.
    let delayed = daemon
        .turn_boundary(
            &agent,
            &resumed_turn,
            first_turn_generation,
            fallback_pin.generation,
        )
        .await
        .expect_err("delayed boundary of prior turn_generation");
    assert_eq!(delayed.message(), "ISSUE_CODE_STALE_TURN");
    assert_eq!(settled(), Some(false));
    assert_rejected(&failback().await, v1::IssueCode::OwnershipUncertain);
    assert_rejected(&force_drain().await, v1::IssueCode::OwnershipUncertain);
    assert_eq!(pin(&daemon, &agent), fallback_pin);

    // The boundary of the resumed turn_generation on the current pin settles it and authorizes failback.
    daemon
        .turn_boundary(
            &agent,
            &resumed_turn,
            resumed_turn_generation,
            fallback_pin.generation,
        )
        .await
        .expect("current boundary");
    assert_eq!(settled(), Some(true));
    assert_accepted(&failback().await);
    assert_eq!(pin(&daemon, &agent).account_key, ids::ACCOUNT_CLAUDE_MAX);
}

#[tokio::test]
async fn set_agent_route_generation_conflict_next_turn_and_immediate() {
    let dir = TestDir::new("set-agent-route");
    let clock = clock();
    let daemon = open_seeded(&dir, clock);
    install_probe_policy(&daemon).await;
    let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
    open_turn(&daemon, &agent).await;
    let initial = pin(&daemon, &agent);
    assert_eq!(initial.generation, 1);

    let codex = v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: ids::HARNESS_CODEX.into(),
        model_key: ids::MODEL_GPT5.into(),
        pool_key: ids::POOL_CODEX_ATLAS.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    let stale = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent), 0),
                agent_id: agent.clone(),
                target_route: Some(codex.clone()),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: 99,
                target_account_key: None,
            },
        )
        .await
        .expect("stale generation");
    assert_rejected(&stale, v1::IssueCode::RevisionConflict);
    let conflict_issue = stale.issue.as_ref().expect("issue");
    assert_eq!(conflict_issue.current_revision, Some(1));
    assert_eq!(conflict_issue.winner, initial.r#ref);

    let wrong_pool = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent), 0),
                agent_id: agent.clone(),
                target_route: Some(codex.clone()),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: 1,
                target_account_key: Some(ids::ACCOUNT_CLAUDE_MAX.into()),
            },
        )
        .await
        .expect("wrong pool account");
    assert_rejected(&wrong_pool, v1::IssueCode::InvalidArgument);

    report(
        &daemon,
        &agent,
        error(ErrorClass::TransientNetwork, None, None),
    )
    .await;
    let blocked_immediate = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent), 0),
                agent_id: agent.clone(),
                target_route: Some(codex.clone()),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: 1,
                target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
            },
        )
        .await
        .expect("immediate while overlay open");
    assert_rejected(&blocked_immediate, v1::IssueCode::OwnershipUncertain);
    daemon
        .report_green(ids::ACCOUNT_CLAUDE_MAX)
        .await
        .expect("reconcile overlay");

    let queued = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent), 0),
                agent_id: agent.clone(),
                target_route: Some(codex.clone()),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: 1,
                target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
            },
        )
        .await
        .expect("next-turn queue");
    assert_eq!(phase(&queued), v1::ReceiptPhase::Accepted);
    assert_eq!(queued.revision, 1);
    assert_eq!(pin(&daemon, &agent).generation, 1);

    let agent_copy = agent.clone();
    daemon
        .host(move |tx| {
            tx.internal()
                .agents
                .get_mut(&agent_copy)
                .expect("agent meta")
                .failback_pending = true;
            Ok(())
        })
        .await
        .expect("host")
        .expect("set failback_pending");

    let switched = end_turn(&daemon, &agent)
        .await
        .expect("turn boundary")
        .expect("applied pending route");
    assert_eq!(switched.generation, 2);
    assert_eq!(switched.account_key, ids::ACCOUNT_CODEX_TEAM);
    assert_eq!(
        switched.route.as_ref().map(|r| r.harness_key.as_str()),
        Some(ids::HARNESS_CODEX)
    );
    let resolved_apply = match daemon
        .get_receipt(
            &owner(),
            v1::ReceiptQuery {
                environment_id: ids::ENV_LOCAL.into(),
                device_id: "desktop-local".into(),
                client_request_id: queued.client_request_id.clone(),
            },
        )
        .await
        .expect("get_receipt after apply")
        .lookup
    {
        Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => receipt,
        other => panic!("expected terminal receipt on apply, got {other:?}"),
    };
    assert_eq!(phase(&resolved_apply), v1::ReceiptPhase::Completed);
    assert_eq!(resolved_apply.revision, 2);
    assert_eq!(resolved_apply.result, switched.r#ref);
    let flags = daemon.read(|s| {
        let meta = s.internal.agents.get(&agent).expect("agent meta");
        (meta.pending_route.is_some(), meta.failback_pending)
    });
    assert_eq!(flags, (false, false));

    let immediate = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent), 0),
                agent_id: agent.clone(),
                target_route: Some(codex.clone()),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: 2,
                target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
            },
        )
        .await
        .expect("immediate settled");
    assert_eq!(phase(&immediate), v1::ReceiptPhase::Completed);
    assert_eq!(
        pin(&daemon, &agent).generation,
        2,
        "reapplying the same route and account is a no-op"
    );

    let next_when_settled = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent), 0),
                agent_id: agent.clone(),
                target_route: Some(codex),
                context_policy: Some(v1::ContextPolicy::Fresh as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: 2,
                target_account_key: Some(ids::ACCOUNT_NORTH.into()),
            },
        )
        .await
        .expect("next-turn when settled");
    assert_eq!(phase(&next_when_settled), v1::ReceiptPhase::Completed);
    assert_eq!(pin(&daemon, &agent).generation, 3);
    assert_eq!(pin(&daemon, &agent).account_key, ids::ACCOUNT_NORTH);

    let thread_id = daemon.read(|s| s.get::<v1::Agent>(&agent).expect("agent").thread_id.clone());
    let handoffs: Vec<v1::HandoffNotice> = daemon
        .transcript_rows(&thread_id)
        .expect("rows")
        .into_iter()
        .filter_map(|t| match &t.body {
            Some(v1::transcript_item::Body::Handoff(h)) => Some(h.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(handoffs.len(), 2, "the no-op reapply wrote no handoff");
    assert_eq!(handoffs[0].reason, Some(v1::HandoffReason::Manual as i32));
    assert_eq!(handoffs[0].cache_impact, Some(v1::CacheImpact::Cold as i32));
    assert_eq!(handoffs[1].cache_impact, Some(v1::CacheImpact::Cold as i32));
    assert!(
        handoffs.iter().all(|h| h.summary_stats.is_none()),
        "unobserved handoffs omit summary_stats instead of fabricating zeros"
    );
}

#[tokio::test]
async fn a_stored_outage_threshold_out_of_range_never_fails_over() {
    let dir = TestDir::new("outage-invalid-threshold");
    let clock = clock();
    let daemon = open_seeded(&dir, clock.clone());
    install_probe_policy(&daemon).await;
    let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
    let first = pin(&daemon, &agent).account_key;
    let above = akort_proto::MAX_OUTAGE_FAILOVER_SECS + 1;
    for (secs, moves) in [(0, false), (44, false), (above, false), (45, true)] {
        daemon
            .host(move |tx| {
                let mut policy = tx
                    .get::<v1::FallbackPolicy>(POLICY_PROBE)
                    .cloned()
                    .expect("policy");
                let trigger = policy.trigger.as_mut().expect("trigger");
                trigger.on_provider_outage_after_secs = Some(secs);
                tx.put(policy);
                Ok(())
            })
            .await
            .expect("host")
            .expect("store the threshold");
        let outage = || error(ErrorClass::ProviderOutage, None, None);
        report(&daemon, &agent, outage()).await;
        clock.advance(Duration::seconds(60));
        report(&daemon, &agent, outage()).await;
        let moved = pin(&daemon, &agent).account_key != first;
        assert_eq!(moved, moves, "{secs}s");
    }
}

#[tokio::test]
async fn outage_failover_enforces_45s_minimum_and_emits_all_four_handoff_reasons() {
    let dir = TestDir::new("outage-45s-handoffs");
    let clock = clock();
    let daemon = open_seeded(&dir, clock.clone());
    install_probe_policy(&daemon).await;

    let mut invalid_policy = daemon
        .read(|s| s.get::<v1::FallbackPolicy>(POLICY_PROBE).cloned())
        .expect("probe policy");
    let policy_rev = invalid_policy
        .r#ref
        .as_ref()
        .map(|r| r.revision)
        .unwrap_or(0);
    invalid_policy
        .trigger
        .as_mut()
        .expect("trigger")
        .on_provider_outage_after_secs = Some(44);
    let rejected = daemon
        .submit(
            &owner(),
            v1::SetFallbackPolicyRequest {
                meta: meta(local(), policy_rev),
                policy: Some(invalid_policy.clone()),
                entries_ref: None,
            },
        )
        .await
        .expect("reject <45s outage");
    assert_rejected(&rejected, v1::IssueCode::InvalidArgument);

    invalid_policy
        .trigger
        .as_mut()
        .expect("trigger")
        .on_provider_outage_after_secs = Some(45);
    let accepted_45 = daemon
        .submit(
            &owner(),
            v1::SetFallbackPolicyRequest {
                meta: meta(local(), policy_rev),
                policy: Some(invalid_policy),
                entries_ref: None,
            },
        )
        .await
        .expect("accept 45s outage");
    assert_accepted(&accepted_45);

    let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
    let thread_id = daemon.read(|s| s.get::<v1::Agent>(&agent).expect("agent").thread_id.clone());
    assert_eq!(pin(&daemon, &agent).account_key, ids::ACCOUNT_CLAUDE_MAX);

    let first_outage = report(
        &daemon,
        &agent,
        error(ErrorClass::ProviderOutage, None, None),
    )
    .await;
    assert!(matches!(
        first_outage,
        ErrorOutcome::Applied {
            reaction: Reaction::Reconnecting,
            pin: None,
        }
    ));
    clock.advance(Duration::seconds(30));
    let still_waiting = report(
        &daemon,
        &agent,
        error(ErrorClass::ProviderOutage, None, None),
    )
    .await;
    assert!(
        matches!(still_waiting, ErrorOutcome::Applied { pin: None, .. }),
        "a 45s threshold holds the outage rollover back at 30s"
    );
    assert_eq!(pin(&daemon, &agent).account_key, ids::ACCOUNT_CLAUDE_MAX);
    clock.advance(Duration::seconds(15));
    let rolled_outage = report(
        &daemon,
        &agent,
        error(ErrorClass::ProviderOutage, None, None),
    )
    .await;
    assert!(
        matches!(rolled_outage, ErrorOutcome::Applied { pin: Some(_), .. }),
        "outage rolls over once the 45s threshold is reached"
    );
    assert_eq!(pin(&daemon, &agent).account_key, ids::ACCOUNT_CLAUDE_TEAM);

    let resets = clock.now_plus(120);
    let rolled_quota_1 = report(
        &daemon,
        &agent,
        error(ErrorClass::MacroQuotaExhausted, None, Some(resets)),
    )
    .await;
    assert_eq!(reaction(&rolled_quota_1), Reaction::CooldownAndRollover);
    assert_eq!(pin(&daemon, &agent).account_key, ids::ACCOUNT_CLAUDE_MAX);
    let rolled_quota_2 = report(
        &daemon,
        &agent,
        error(ErrorClass::MacroQuotaExhausted, None, Some(resets)),
    )
    .await;
    assert_eq!(reaction(&rolled_quota_2), Reaction::CooldownAndRollover);
    assert_eq!(pin(&daemon, &agent).account_key, ids::ACCOUNT_NORTH);

    clock.advance(Duration::seconds(180));
    daemon
        .report_green(ids::ACCOUNT_CLAUDE_MAX)
        .await
        .expect("primary green");
    end_turn(&daemon, &agent)
        .await
        .expect("settle before failback");
    let fb = daemon
        .submit(
            &owner(),
            v1::FailbackRequest {
                meta: meta(entity(&agent), 0),
                pin_generation: pin(&daemon, &agent).generation,
            },
        )
        .await
        .expect("failback");
    assert_accepted(&fb);
    assert_eq!(pin(&daemon, &agent).account_key, ids::ACCOUNT_CLAUDE_MAX);

    let manual = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent), 0),
                agent_id: agent.clone(),
                target_route: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CODEX.into(),
                    model_key: ids::MODEL_GPT5.into(),
                    pool_key: ids::POOL_CODEX_ATLAS.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: pin(&daemon, &agent).generation,
                target_account_key: Some(ids::ACCOUNT_NORTH.into()),
            },
        )
        .await
        .expect("manual route");
    assert_accepted(&manual);

    let reasons: Vec<i32> = daemon
        .transcript_rows(&thread_id)
        .expect("rows")
        .into_iter()
        .filter_map(|t| match &t.body {
            Some(v1::transcript_item::Body::Handoff(h)) => h.reason,
            _ => None,
        })
        .collect();
    assert_eq!(
        reasons,
        vec![
            v1::HandoffReason::Outage as i32,
            v1::HandoffReason::Quota as i32,
            v1::HandoffReason::Quota as i32,
            v1::HandoffReason::Failback as i32,
            v1::HandoffReason::Manual as i32,
        ]
    );

    // Seeded Atlas agent-map-view supports live Failback directly once primary pool recovers.
    let seeded_dir = TestDir::new("atlas-live-failback");
    let seeded_clock = common::clock();
    let seeded = open_seeded(&seeded_dir, seeded_clock.clone());
    seeded_clock.advance(Duration::hours(4));
    seeded
        .report_green(ids::ACCOUNT_CODEX_STUDIO)
        .await
        .expect("studio green");
    let map_pin = pin(&seeded, ids::AGENT_MAP_VIEW);
    let live_fb = seeded
        .submit(
            &owner(),
            v1::FailbackRequest {
                meta: meta(entity(ids::AGENT_MAP_VIEW), 0),
                pin_generation: map_pin.generation,
            },
        )
        .await
        .expect("seeded map-view failback");
    assert_accepted(&live_fb);
    assert_eq!(
        pin(&seeded, ids::AGENT_MAP_VIEW).generation,
        map_pin.generation + 1
    );
}

#[tokio::test]
async fn turn_boundary_settles_independently_and_draining_force_migrate_and_bounds() {
    let dir = TestDir::new("turn-boundary-fence-drain-bounds");
    let clock = common::clock();
    let daemon = open_seeded(&dir, clock);
    install_probe_policy(&daemon).await;
    let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
    open_turn(&daemon, &agent).await;
    assert_eq!(pin(&daemon, &agent).generation, 1);

    let claude = v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: ids::HARNESS_CLAUDE.into(),
        model_key: ids::MODEL_CLAUDE_OPUS.into(),
        pool_key: ids::POOL_CLAUDE.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    let queued = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent), 0),
                agent_id: agent.clone(),
                target_route: Some(claude),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: 1,
                target_account_key: Some(ids::ACCOUNT_CLAUDE_TEAM.into()),
            },
        )
        .await
        .expect("queue next turn");
    assert_eq!(phase(&queued), v1::ReceiptPhase::Accepted);

    let drain_claude = daemon
        .submit(
            &owner(),
            v1::SetAccountStatusRequest {
                idempotency_key: rid(),
                harness_id: ids::HARNESS_CLAUDE.into(),
                account_id: ids::ACCOUNT_CLAUDE_TEAM.into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32),
                drain_policy: Some(v1::AccountDrainPolicy::AccountDrainForceMigratePins as i32),
            },
        )
        .await
        .expect("draining force migrate");
    assert_eq!(phase(&drain_claude), v1::ReceiptPhase::Completed);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::Account>(ids::ACCOUNT_CLAUDE_TEAM)
            .unwrap()
            .status),
        Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32)
    );
    assert_eq!(
        pin(&daemon, ids::AGENT_COORDINATOR).account_key,
        ids::ACCOUNT_CLAUDE_MAX
    );

    let switched = end_turn(&daemon, &agent)
        .await
        .expect("turn boundary must not fail when pending target became draining");
    assert!(switched.is_none());
    let (settled, pending_cleared) = daemon.read(|s| {
        let meta = &s.internal.agents[&agent];
        (meta.turn_settled, meta.pending_route.is_none())
    });
    assert!(settled, "turn_settled must commit independently");
    assert!(
        pending_cleared,
        "unresolvable pending_route must be discarded"
    );
    let resolved_discard = match daemon
        .get_receipt(
            &owner(),
            v1::ReceiptQuery {
                environment_id: ids::ENV_LOCAL.into(),
                device_id: "desktop-local".into(),
                client_request_id: queued.client_request_id.clone(),
            },
        )
        .await
        .expect("get_receipt after lost-target discard")
        .lookup
    {
        Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => receipt,
        other => panic!("expected rejected receipt on lost-target discard, got {other:?}"),
    };
    assert_rejected(&resolved_discard, v1::IssueCode::GateBlocked);

    // Stale generation discard (rollover before turn_boundary) settles original command_id with RevisionConflict.
    let agent_stale = spawn(&daemon, ids::ROLE_PROBE, None).await;
    open_turn(&daemon, &agent_stale).await;
    let stale_queued = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent_stale), 0),
                agent_id: agent_stale.clone(),
                target_route: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CODEX.into(),
                    model_key: ids::MODEL_GPT5.into(),
                    pool_key: ids::POOL_CODEX_ATLAS.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: 1,
                target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
            },
        )
        .await
        .expect("queue stale next turn");
    assert_eq!(phase(&stale_queued), v1::ReceiptPhase::Accepted);
    let resets = common::clock().now_plus(120);
    let rolled = report(
        &daemon,
        &agent_stale,
        error(ErrorClass::MacroQuotaExhausted, None, Some(resets)),
    )
    .await;
    assert_eq!(reaction(&rolled), Reaction::CooldownAndRollover);
    assert!(
        end_turn(&daemon, &agent_stale)
            .await
            .expect("end turn")
            .is_none()
    );
    let resolved_stale = match daemon
        .get_receipt(
            &owner(),
            v1::ReceiptQuery {
                environment_id: ids::ENV_LOCAL.into(),
                device_id: "desktop-local".into(),
                client_request_id: stale_queued.client_request_id.clone(),
            },
        )
        .await
        .expect("get_receipt after stale discard")
        .lookup
    {
        Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => receipt,
        other => panic!("expected rejected receipt on stale discard, got {other:?}"),
    };
    assert_rejected(&resolved_stale, v1::IssueCode::RevisionConflict);

    let mut invalid_policy = daemon
        .read(|s| s.get::<v1::FallbackPolicy>(POLICY_PROBE).cloned())
        .expect("probe policy");
    let policy_rev = invalid_policy.r#ref.as_ref().map_or(0, |r| r.revision);
    invalid_policy
        .trigger
        .as_mut()
        .expect("trigger")
        .on_provider_outage_after_secs = Some(akort_proto::MAX_OUTAGE_FAILOVER_SECS + 1);
    let too_long = daemon
        .submit(
            &owner(),
            v1::SetFallbackPolicyRequest {
                meta: meta(entity(POLICY_PROBE), policy_rev),
                policy: Some(invalid_policy),
                entries_ref: None,
            },
        )
        .await
        .expect("outage above max");
    assert_rejected(&too_long, v1::IssueCode::InvalidArgument);

    // Explicit target_account_key enforces account_admits health and slot capacity.
    daemon
        .host(|tx| {
            let mut acct = tx
                .get::<v1::Account>(ids::ACCOUNT_NORTH)
                .cloned()
                .expect("north account");
            acct.health = Some(v1::AccountHealth::Degraded as i32);
            if let Some(r) = acct.r#ref.as_mut() {
                r.revision += 1;
            }
            tx.put(acct);
            Ok(())
        })
        .await
        .expect("host")
        .expect("degrade north");
    let degraded_route = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent), 0),
                agent_id: agent.clone(),
                target_route: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CODEX.into(),
                    model_key: ids::MODEL_GPT5.into(),
                    pool_key: ids::POOL_CODEX_ATLAS.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: pin(&daemon, &agent).generation,
                target_account_key: Some(ids::ACCOUNT_NORTH.into()),
            },
        )
        .await
        .expect("degraded explicit route");
    assert_rejected(&degraded_route, v1::IssueCode::GateBlocked);
}

/// Adds an enabled Codex account on its own home, after the seeded ones in sign-in order.
async fn add_codex_account(daemon: &AkortDaemon, dir: &TestDir, id: &str) {
    let home = dir.path().join("accounts/codex").join(id);
    let source = v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: "codex".into(),
        label: id.into(),
        priority: 200,
        enabled: true,
        upstream_identity: format!("{id}@example.com"),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        home_path: Some(home.to_string_lossy().into_owned()),
        generation: 1,
        ..Default::default()
    };
    let request = v1::AddAccountSourceRequest {
        meta: meta(local(), 0),
        source: Some(source),
        ..Default::default()
    };
    let added = daemon.submit(&owner(), request).await.expect("add");
    assert_eq!(phase(&added), v1::ReceiptPhase::Completed, "{added:?}");
}

/// Adds an enabled keyless `local_v1` endpoint account.
async fn add_local_endpoint(daemon: &AkortDaemon, id: &str) {
    let source = v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        harness_key: "local_v1".into(),
        label: id.into(),
        priority: 200,
        enabled: true,
        base_url: Some("https://own.example/v1".into()),
        upstream_identity: id.into(),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        generation: 1,
        ..Default::default()
    };
    let request = v1::AddAccountSourceRequest {
        meta: meta(local(), 0),
        source: Some(source),
        ..Default::default()
    };
    let added = daemon.submit(&owner(), request).await.expect("add");
    assert_eq!(phase(&added), v1::ReceiptPhase::Completed, "{added:?}");
}

#[tokio::test]
async fn an_account_added_after_boot_starts_with_its_route_endpoint() {
    let dir = TestDir::new("added-account-route-endpoint");
    let daemon = open_seeded(&dir, clock());
    let route = akort_daemon_kernel::state::AccountEndpoint {
        url: "https://route.example".into(),
        secret: None,
    };
    let wanted = route.clone();
    daemon
        .host(move |tx| {
            tx.internal()
                .route_endpoints
                .insert("local-routed".into(), wanted);
            Ok(())
        })
        .await
        .expect("host")
        .expect("routes");
    add_local_endpoint(&daemon, "local-routed").await;
    let stored = daemon.read(|s| {
        s.internal
            .accounts
            .get("local-routed")
            .and_then(|meta| meta.endpoint.clone())
    });
    assert_eq!(
        stored,
        Some(route),
        "an account added after boot keeps the --route-endpoint route"
    );
}

#[tokio::test]
async fn a_new_or_reconnected_account_keeps_unverified_health_until_probed() {
    let dir = TestDir::new("account-unverified-health");
    let clock = clock();
    let daemon = open_seeded(&dir, clock);
    let now_ms = daemon.now().timestamp_millis();

    add_codex_account(&daemon, &dir, "codex-unprobed").await;
    let unprobed = daemon
        .read(|s| s.get::<v1::Account>("codex-unprobed").cloned())
        .expect("new account stored");
    assert_eq!(
        unprobed.status,
        Some(v1::AccountLifecycleStatus::AccountStatusActive as i32)
    );
    assert_eq!(unprobed.health, Some(v1::AccountHealth::Unknown as i32));
    assert!(
        unprobed.measured_at.is_none(),
        "adding an account must not fabricate a probe timestamp"
    );

    assert!(
        daemon.read(|s| akort_daemon_routing::capacity::account_admits(
            s,
            &Default::default(),
            "codex-unprobed",
            now_ms
        ))
    );
    let ranked = daemon.read(|s| {
        akort_daemon_mission::scheduler::ranked_accounts(
            s,
            &Default::default(),
            ids::POOL_CODEX_ATLAS,
            now_ms,
        )
    });
    assert!(ranked.iter().any(|k| k == "codex-unprobed"));
    assert_eq!(
        ranked.last().map(String::as_str),
        Some("codex-unprobed"),
        "verified healthy accounts rank ahead of unprobed accounts in the same pool"
    );

    let drained = daemon
        .submit(
            &owner(),
            v1::SetAccountStatusRequest {
                idempotency_key: rid(),
                harness_id: ids::HARNESS_CODEX.into(),
                account_id: "codex-unprobed".into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32),
                drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
            },
        )
        .await
        .expect("drain unprobed account");
    assert_eq!(phase(&drained), v1::ReceiptPhase::Completed);
    assert!(
        !daemon.read(|s| akort_daemon_routing::capacity::account_admits(
            s,
            &Default::default(),
            "codex-unprobed",
            now_ms
        ))
    );
    let reactivated = daemon
        .submit(
            &owner(),
            v1::SetAccountStatusRequest {
                idempotency_key: rid(),
                harness_id: ids::HARNESS_CODEX.into(),
                account_id: "codex-unprobed".into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
            },
        )
        .await
        .expect("reactivate unprobed account");
    assert_eq!(phase(&reactivated), v1::ReceiptPhase::Completed);

    // Explicit routing to an unprobed ACTIVE account succeeds once the turn is affirmatively settled.
    let agent = spawn(&daemon, ids::ROLE_PROBE, Some(ids::POOL_CODEX_ATLAS)).await;
    end_turn(&daemon, &agent).await.expect("settle first turn");
    let routed = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent), 0),
                agent_id: agent.clone(),
                target_route: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CODEX.into(),
                    model_key: ids::MODEL_GPT5.into(),
                    pool_key: ids::POOL_CODEX_ATLAS.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: pin(&daemon, &agent).generation,
                target_account_key: Some("codex-unprobed".into()),
            },
        )
        .await
        .expect("route to unprobed account");
    assert_eq!(phase(&routed), v1::ReceiptPhase::Completed);
    assert_eq!(pin(&daemon, &agent).account_key, "codex-unprobed");

    // Reconnecting a disconnected account clears stale probed health until probed again.
    let disc = daemon
        .submit(
            &owner(),
            v1::SetAccountStatusRequest {
                idempotency_key: rid(),
                harness_id: ids::HARNESS_CLAUDE.into(),
                account_id: ids::ACCOUNT_CLAUDE_MAX.into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32),
                drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
            },
        )
        .await
        .expect("disconnect claude-max");
    assert_eq!(phase(&disc), v1::ReceiptPhase::Completed);
    super::account_reconnect::sign_in(&daemon, "claude", ids::ACCOUNT_CLAUDE_MAX);
    let reconnected = daemon
        .submit(
            &owner(),
            v1::SetAccountStatusRequest {
                idempotency_key: rid(),
                harness_id: ids::HARNESS_CLAUDE.into(),
                account_id: ids::ACCOUNT_CLAUDE_MAX.into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
            },
        )
        .await
        .expect("reconnect claude-max");
    assert_eq!(phase(&reconnected), v1::ReceiptPhase::Completed);
    let claude_max = daemon
        .read(|s| s.get::<v1::Account>(ids::ACCOUNT_CLAUDE_MAX).cloned())
        .expect("claude-max");
    assert_eq!(claude_max.health, Some(v1::AccountHealth::Unknown as i32));
    assert!(claude_max.measured_at.is_none());

    // A real provider probe (report_green) promotes Unknown -> Healthy and stamps measured_at.
    daemon
        .report_green("codex-unprobed")
        .await
        .expect("probe green");
    let probed = daemon
        .read(|s| s.get::<v1::Account>("codex-unprobed").cloned())
        .expect("probed account");
    assert_eq!(probed.health, Some(v1::AccountHealth::Healthy as i32));
    assert!(probed.measured_at.is_some());

    shutdown(daemon);
}

// ---- D3 handoff synthesis: the packets, refs and restarts a committed route switch leaves behind.
// Replay consumption (`replay_before`, the `fresh:` launch baseline) is L6b; these tests pin what L6a produces.

mod handoff_synthesis {
    use super::*;
    use akort_daemon_kernel::session::{HandleState, LaunchMarker, SessionHandle, SessionKey};
    use akort_daemon_kernel::tokens::estimate_tokens;
    use akort_daemon_mission::handoff;
    use akort_daemon_mission::harness::session_store::put_handle;
    use sha2::{Digest, Sha256};

    #[derive(Debug, Clone, PartialEq)]
    struct Packet {
        id: String,
        from_generation: i64,
        to_generation: i64,
        covered_from: i64,
        covered_to: i64,
        artifact_ref: String,
    }

    fn ledger(daemon: &AkortDaemon) -> rusqlite::Connection {
        rusqlite::Connection::open_with_flags(
            daemon.database_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open ledger")
    }

    fn packets(daemon: &AkortDaemon, agent: &str, harness: &str, account: &str) -> Vec<Packet> {
        let prefix = format!("hibernation:{agent}:{harness}:{harness}:{account}:");
        let conn = ledger(daemon);
        let mut stmt = conn
            .prepare(
                "SELECT packet_id, from_generation, to_generation, covered_from, covered_to, artifact_ref
                 FROM handoff_packets WHERE substr(packet_id, 1, length(?1)) = ?1 ORDER BY to_generation, packet_id",
            )
            .expect("prepare");
        stmt.query_map([prefix], |row| {
            Ok(Packet {
                id: row.get(0)?,
                from_generation: row.get(1)?,
                to_generation: row.get(2)?,
                covered_from: row.get(3)?,
                covered_to: row.get(4)?,
                artifact_ref: row.get(5)?,
            })
        })
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
    }

    fn packet_count(daemon: &AkortDaemon) -> i64 {
        count(daemon, "SELECT COUNT(*) FROM handoff_packets")
    }

    fn restarts(daemon: &AkortDaemon, agent: &str) -> i64 {
        count(
            daemon,
            &format!(
                "SELECT COUNT(*) FROM outbox WHERE kind = 'restart_agent' AND target_id = '{agent}'"
            ),
        )
    }

    fn checkpoint_of(
        daemon: &AkortDaemon,
        agent: &str,
        harness: &str,
        account: &str,
    ) -> Option<String> {
        ledger(daemon)
            .query_row(
                "SELECT checkpoint_ref FROM session_handles WHERE agent_id = ?1 AND harness_key = ?2 AND account_key = ?3",
                [agent, harness, account],
                |row| row.get(0),
            )
            .ok()
            .flatten()
    }

    fn thread_of(daemon: &AkortDaemon, agent: &str) -> String {
        daemon.read(|s| s.get::<v1::Agent>(agent).expect("agent").thread_id.clone())
    }

    fn newest_ordinal(daemon: &AkortDaemon, agent: &str) -> u64 {
        let thread = thread_of(daemon, agent);
        let rows = daemon.transcript_rows(&thread).expect("rows");
        rows.last().map_or(0, |item| item.ordinal)
    }

    fn handoff_notices(daemon: &AkortDaemon, agent: &str) -> Vec<v1::HandoffNotice> {
        let thread = thread_of(daemon, agent);
        daemon
            .transcript_rows(&thread)
            .expect("rows")
            .into_iter()
            .filter_map(|item| match &item.body {
                Some(v1::transcript_item::Body::Handoff(notice)) => Some(notice.clone()),
                _ => None,
            })
            .collect()
    }

    fn markers(daemon: &AkortDaemon, agent: &str) -> Vec<String> {
        let thread = thread_of(daemon, agent);
        let rows = daemon.transcript_rows(&thread).expect("rows");
        rows.into_iter()
            .filter_map(|item| match item.body {
                Some(v1::transcript_item::Body::Marker(marker)) => Some(marker.label),
                _ => None,
            })
            .collect()
    }

    fn packet_text(daemon: &AkortDaemon, agent: &str, pin_generation: u64) -> Option<String> {
        daemon.read(|s| {
            let chunk = s.get::<v1::Chunk>(&format!(
                "{}/0",
                handoff::artifact_id(agent, pin_generation)
            ))?;
            String::from_utf8(chunk.data.clone()).ok()
        })
    }

    async fn seed_transcript(daemon: &AkortDaemon, agent: &str, items: usize) {
        let agent = agent.to_owned();
        daemon
            .host(move |tx| {
                let thread = tx
                    .get::<v1::Agent>(&agent)
                    .expect("agent")
                    .thread_id
                    .clone();
                let newest = tx.transcripts().max_ordinal(&thread).expect("newest");
                for index in 0..items {
                    let ordinal = newest + index as u64 + 1;
                    let body = match index % 3 {
                        0 => v1::transcript_item::Body::Text(v1::TextSegment {
                            author_id: "owner".into(),
                            text: format!("Owner instruction {index}: keep the migration reversible and note it in the plan."),
                            continuation_ref: None,
                            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                            author_label: None,
                        }),
                        1 => v1::transcript_item::Body::Text(v1::TextSegment {
                            author_id: agent.clone(),
                            text: format!("Agent note {index}: edited the module and the unit tests still pass after the change."),
                            continuation_ref: None,
                            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                            author_label: None,
                        }),
                        _ => v1::transcript_item::Body::Tool(v1::ToolSummary {
                            tool_key: "shell".into(),
                            summary: format!("ran cargo test number {index}"),
                            outcome: None,
                            detail_ref: None,
                        }),
                    };
                    let id = tx.next_id("transcript");
                    let item = v1::TranscriptItem {
                        r#ref: Some(tx.make_ref("transcript", &id, 1)),
                        thread_id: thread.clone(),
                        turn_id: "seed".into(),
                        wave_id: String::new(),
                        ordinal,
                        occurred_at: Some(ts(tx.now)),
                        body: Some(body),
                        attachments: Vec::new(),
                        citations: Vec::new(),
                    };
                    tx.put(item);
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed transcript");
    }

    async fn seed_handle(
        daemon: &AkortDaemon,
        key: SessionKey,
        state: HandleState,
        external: Option<&str>,
        last_delivered_ordinal: i64,
    ) {
        let external = external.map(str::to_owned);
        daemon
            .host(move |tx| {
                let marker = match state {
                    HandleState::Warm => LaunchMarker::Running,
                    _ => LaunchMarker::Idle,
                };
                put_handle(
                    tx,
                    &SessionHandle {
                        key,
                        external_session_id: external,
                        state,
                        process_gen: 1,
                        session_gen: 1,
                        resume_attempt_id: None,
                        launch_marker: marker,
                        control_channel_uri: None,
                        process_group_token: None,
                        session_bind_token: None,
                        last_delivered_ordinal,
                        last_activity_ms: 0,
                        checkpoint_ref: None,
                    },
                )
                .expect("put handle");
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed handle");
    }

    fn key(agent: &str, harness: &str, account: &str) -> SessionKey {
        SessionKey {
            agent_id: agent.into(),
            harness_key: harness.into(),
            provider_key: harness.into(),
            account_key: account.into(),
        }
    }

    fn codex_route() -> v1::RouteTarget {
        v1::RouteTarget {
            environment_id: ids::ENV_LOCAL.into(),
            harness_key: ids::HARNESS_CODEX.into(),
            model_key: ids::MODEL_GPT5.into(),
            pool_key: ids::POOL_CODEX_ATLAS.into(),
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        }
    }

    fn claude_route(model: &str) -> v1::RouteTarget {
        v1::RouteTarget {
            environment_id: ids::ENV_LOCAL.into(),
            harness_key: ids::HARNESS_CLAUDE.into(),
            model_key: model.into(),
            pool_key: ids::POOL_CLAUDE.into(),
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        }
    }

    async fn switch(
        daemon: &AkortDaemon,
        agent: &str,
        route: v1::RouteTarget,
        account: &str,
        policy: v1::ContextPolicy,
        timing: v1::RouteApplyTiming,
    ) -> v1::Receipt {
        let generation = pin(daemon, agent).generation;
        daemon
            .submit(
                &owner(),
                v1::SetAgentRouteRequest {
                    meta: meta(entity(agent), 0),
                    agent_id: agent.into(),
                    target_route: Some(route),
                    context_policy: Some(policy as i32),
                    apply_timing: Some(timing as i32),
                    expected_generation: generation,
                    target_account_key: Some(account.into()),
                },
            )
            .await
            .expect("set agent route")
    }

    async fn settled_agent(daemon: &AkortDaemon, items: usize) -> String {
        install_probe_policy(daemon).await;
        let agent = spawn(daemon, ids::ROLE_PROBE, None).await;
        seed_transcript(daemon, &agent, items).await;
        end_turn(daemon, &agent).await.expect("settle first turn");
        agent
    }

    #[tokio::test]
    async fn same_key_model_switch_relaunches_with_packet() {
        let dir = TestDir::new("handoff-same-key");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 12).await;
        let account = pin(&daemon, &agent).account_key;
        let committed = newest_ordinal(&daemon, &agent) as i64;

        let receipt = switch(
            &daemon,
            &agent,
            claude_route("claude-sonnet"),
            &account,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
        let next = pin(&daemon, &agent);
        assert_eq!(
            (next.generation, next.account_key.as_str()),
            (2, account.as_str())
        );

        let rows = packets(&daemon, &agent, ids::HARNESS_CLAUDE, &account);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].to_generation, 2);
        assert_eq!(rows[0].covered_to, committed);
        assert_eq!(rows[0].artifact_ref, handoff::artifact_id(&agent, 2));
        let text = packet_text(&daemon, &agent, 2).expect("compact packet chunk");
        assert!(text.contains("claude/claude-sonnet"), "{text}");
        assert_eq!(
            restarts(&daemon, &agent),
            1,
            "the warm session must relaunch"
        );
        assert!(markers(&daemon, &agent).contains(&"restarted:compact".to_owned()));
        // L4a: restart.rs must seed this Compact restart from `handoff::compact_seed(agent, pin_gen)`.
        shutdown(daemon);
    }

    #[tokio::test]
    async fn cross_harness_compact_packet_injected() {
        let dir = TestDir::new("handoff-cross-harness");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 9).await;
        let committed = newest_ordinal(&daemon, &agent) as i64;

        let receipt = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::NextTurn,
        )
        .await;
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");

        let rows = packets(&daemon, &agent, ids::HARNESS_CODEX, ids::ACCOUNT_CODEX_TEAM);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            (
                rows[0].from_generation,
                rows[0].to_generation,
                rows[0].covered_from,
                rows[0].covered_to
            ),
            (1, 2, 1, committed)
        );
        let text = packet_text(&daemon, &agent, 2).expect("compact packet chunk");
        assert!(text.contains("Owner instruction"), "{text}");
        assert!(text.contains("codex/gpt-5"), "{text}");
        assert_eq!(
            restarts(&daemon, &agent),
            0,
            "a new key launches fresh, no restart"
        );
        let notices = handoff_notices(&daemon, &agent);
        assert_eq!(notices.len(), 1);
        assert_eq!(
            notices[0].artifact_ref.as_ref().map(|r| r.id.clone()),
            Some(handoff::artifact_id(&agent, 2))
        );
        // L6b: `replay_before` must accept the `handoff:` artifact_ref and inject this packet before the next turn.
        shutdown(daemon);
    }

    #[tokio::test]
    async fn failback_delta_since_target_last_seen() {
        let dir = TestDir::new("handoff-failback-delta");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 12).await;
        let origin = pin(&daemon, &agent).account_key;
        seed_handle(
            &daemon,
            key(&agent, ids::HARNESS_CLAUDE, &origin),
            HandleState::Hibernated,
            Some("ext-claude"),
            8,
        )
        .await;
        let away = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&away), v1::ReceiptPhase::Completed, "{away:?}");
        seed_transcript(&daemon, &agent, 4).await;
        let committed = newest_ordinal(&daemon, &agent) as i64;

        let back = switch(
            &daemon,
            &agent,
            claude_route(ids::MODEL_CLAUDE_OPUS),
            &origin,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&back), v1::ReceiptPhase::Completed, "{back:?}");

        let rows = packets(&daemon, &agent, ids::HARNESS_CLAUDE, &origin);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            (
                rows[0].to_generation,
                rows[0].covered_from,
                rows[0].covered_to
            ),
            (3, 9, committed),
            "delta covers strictly the undelivered ordinals"
        );
        let text = packet_text(&daemon, &agent, 3).expect("delta chunk");
        assert!(text.contains("#9..#"), "{text}");
        assert!(text.contains("you already saw through #8"), "{text}");
        assert!(
            !text.contains("[#8 "),
            "delivered ordinals stay out of the delta: {text}"
        );
        shutdown(daemon);
    }

    #[tokio::test]
    async fn older_packet_ignored_at_failback() {
        let dir = TestDir::new("handoff-older-packet");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 6).await;
        let origin = pin(&daemon, &agent).account_key;
        let mut older: Option<Vec<Packet>> = None;
        for round in 0..2 {
            let away = switch(
                &daemon,
                &agent,
                codex_route(),
                ids::ACCOUNT_CODEX_TEAM,
                v1::ContextPolicy::Compact,
                v1::RouteApplyTiming::Immediate,
            )
            .await;
            assert_eq!(phase(&away), v1::ReceiptPhase::Completed, "{away:?}");
            seed_transcript(&daemon, &agent, 3).await;
            let back = switch(
                &daemon,
                &agent,
                claude_route(ids::MODEL_CLAUDE_OPUS),
                &origin,
                v1::ContextPolicy::Compact,
                v1::RouteApplyTiming::Immediate,
            )
            .await;
            assert_eq!(phase(&back), v1::ReceiptPhase::Completed, "{back:?}");
            let rows = packets(&daemon, &agent, ids::HARNESS_CLAUDE, &origin);
            assert_eq!(rows.len(), round + 1, "{rows:?}");
            if let Some(before) = &older {
                assert_eq!(
                    &rows[..1],
                    &before[..1],
                    "an earlier packet is never rewritten"
                );
            }
            older = Some(rows);
        }
        let rows = older.expect("rows");
        assert!(rows[1].to_generation > rows[0].to_generation);
        assert!(rows[1].covered_to > rows[0].covered_to);
        let newest: String = ledger(&daemon)
            .query_row(
                "SELECT packet_id FROM handoff_packets WHERE substr(packet_id, 1, length(?1)) = ?1
                 AND to_generation <= ?2 AND covered_to > 0 ORDER BY to_generation DESC LIMIT 1",
                rusqlite::params![
                    format!("hibernation:{agent}:claude:claude:{origin}:"),
                    pin(&daemon, &agent).generation as i64
                ],
                |row| row.get(0),
            )
            .expect("newest packet");
        assert_eq!(
            newest, rows[1].id,
            "failback selects the newest generation, not the older packet"
        );
        // L6b: `replay_honors_packet_bounds` proves the consumer ignores `rows[0]`.
        shutdown(daemon);
    }

    #[tokio::test]
    async fn immediate_unsafe_rejected_ownership_uncertain() {
        let dir = TestDir::new("handoff-immediate-unsafe");
        let daemon = open_seeded(&dir, clock());
        install_probe_policy(&daemon).await;
        let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
        open_turn(&daemon, &agent).await;
        let account = pin(&daemon, &agent).account_key;
        seed_transcript(&daemon, &agent, 6).await;

        // Mid-turn, a model switch on the same key would need a restart: rejected, never queued.
        let mid_turn = switch(
            &daemon,
            &agent,
            claude_route("claude-sonnet"),
            &account,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_rejected(&mid_turn, v1::IssueCode::OwnershipUncertain);

        // An open reconnect overlay is unreconciled ownership for every IMMEDIATE switch.
        report(
            &daemon,
            &agent,
            error(ErrorClass::TransientNetwork, None, None),
        )
        .await;
        let overlay = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_rejected(&overlay, v1::IssueCode::OwnershipUncertain);

        assert_eq!(pin(&daemon, &agent).generation, 1);
        assert_eq!(packet_count(&daemon), 0);
        assert_eq!(restarts(&daemon, &agent), 0);
        assert!(packet_text(&daemon, &agent, 2).is_none());
        assert!(
            daemon.read(|s| s
                .internal
                .agents
                .get(&agent)
                .expect("meta")
                .pending_route
                .is_none()),
            "an IMMEDIATE rejection is never queued"
        );
        shutdown(daemon);
    }

    #[tokio::test]
    async fn next_turn_deferred_commit_writes_packet() {
        let dir = TestDir::new("handoff-next-turn");
        let daemon = open_seeded(&dir, clock());
        install_probe_policy(&daemon).await;
        let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
        open_turn(&daemon, &agent).await;
        seed_transcript(&daemon, &agent, 7).await;

        let queued = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::NextTurn,
        )
        .await;
        assert_eq!(phase(&queued), v1::ReceiptPhase::Accepted, "{queued:?}");
        assert_eq!(pin(&daemon, &agent).generation, 1);
        assert_eq!(
            packet_count(&daemon),
            0,
            "nothing is written before the commit"
        );
        assert!(packet_text(&daemon, &agent, 2).is_none());

        seed_transcript(&daemon, &agent, 2).await;
        let committed = newest_ordinal(&daemon, &agent) as i64;
        let switched = end_turn(&daemon, &agent)
            .await
            .expect("turn boundary")
            .expect("applied pending route");
        assert_eq!(switched.generation, 2);

        let rows = packets(&daemon, &agent, ids::HARNESS_CODEX, ids::ACCOUNT_CODEX_TEAM);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!((rows[0].to_generation, rows[0].covered_to), (2, committed));
        assert!(packet_text(&daemon, &agent, 2).is_some());
        shutdown(daemon);
    }

    #[tokio::test]
    async fn fresh_watermark_survives_relaunch() {
        let dir = TestDir::new("handoff-fresh-watermark");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 10).await;
        let committed = newest_ordinal(&daemon, &agent) as i64;

        let receipt = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Fresh,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");

        assert_eq!(packet_count(&daemon), 0, "Fresh writes no packet");
        assert!(packet_text(&daemon, &agent, 2).is_none());
        let checkpoint =
            checkpoint_of(&daemon, &agent, ids::HARNESS_CODEX, ids::ACCOUNT_CODEX_TEAM)
                .expect("fresh watermark on the target row");
        assert_eq!(checkpoint, format!("fresh:{committed}"));
        assert_eq!(handoff::fresh_watermark(&checkpoint), Some(committed));
        assert_eq!(
            restarts(&daemon, &agent),
            0,
            "a closed target has no native session to retire"
        );
        // L6b: `launch_columns_for` seeds `last_delivered_ordinal` from this ref and `reserve_fresh` keeps it through retries.
        shutdown(daemon);
    }

    #[tokio::test]
    async fn packet_immutable_and_linked() {
        let dir = TestDir::new("handoff-immutable");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 8).await;
        let thread = thread_of(&daemon, &agent);
        let origin = pin(&daemon, &agent).account_key;
        let away = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&away), v1::ReceiptPhase::Completed, "{away:?}");

        let artifact_id = handoff::artifact_id(&agent, 2);
        let (artifact, chunk) = daemon.read(|s| {
            (
                s.get::<v1::Artifact>(&artifact_id)
                    .cloned()
                    .expect("artifact"),
                s.get::<v1::Chunk>(&format!("{artifact_id}/0"))
                    .cloned()
                    .expect("chunk"),
            )
        });
        assert_eq!(artifact.r#ref.as_ref().map(|r| r.revision), Some(1));
        assert_eq!(artifact.digest, chunk.digest);
        assert_eq!(artifact.digest, hex::encode(Sha256::digest(&chunk.data)));
        assert_eq!(artifact.size_bytes, chunk.data.len() as u64);
        assert_eq!(artifact.author_id, agent);
        let row = packets(&daemon, &agent, ids::HARNESS_CODEX, ids::ACCOUNT_CODEX_TEAM);
        assert_eq!(row.len(), 1);
        assert_eq!(row[0].artifact_ref, artifact_id);
        let notice = handoff_notices(&daemon, &agent).remove(0);
        assert_eq!(notice.artifact_ref, artifact.r#ref);

        // Later switches (Keep writes a `transcript:` packet, Fresh none) leave the earlier packet byte-identical.
        let keep = switch(
            &daemon,
            &agent,
            claude_route(ids::MODEL_CLAUDE_OPUS),
            &origin,
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&keep), v1::ReceiptPhase::Completed, "{keep:?}");
        let kept = packets(&daemon, &agent, ids::HARNESS_CLAUDE, &origin);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].artifact_ref, format!("transcript:{thread}"));
        assert_eq!(handoff_notices(&daemon, &agent)[1].artifact_ref, None);
        let fresh = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_NORTH,
            v1::ContextPolicy::Fresh,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&fresh), v1::ReceiptPhase::Completed, "{fresh:?}");
        let after = daemon.read(|s| {
            (
                s.get::<v1::Artifact>(&artifact_id).cloned(),
                s.get::<v1::Chunk>(&format!("{artifact_id}/0")).cloned(),
            )
        });
        assert_eq!(after, (Some(artifact), Some(chunk)));
        assert_eq!(
            packets(&daemon, &agent, ids::HARNESS_CODEX, ids::ACCOUNT_CODEX_TEAM),
            row
        );

        // The production commit refuses to rewrite a packet for a pin generation it already holds.
        let rewrite = daemon
            .host(move |tx| {
                let from = tx.get::<v1::Pin>(&agent).cloned().expect("pin");
                let mut to = from.clone();
                to.generation = 2;
                to.account_key = ids::ACCOUNT_CODEX_TEAM.into();
                to.route = Some(codex_route());
                let again = handoff::commit(tx, Some(&from), &to, v1::ContextPolicy::Compact);
                Ok(again.err().map(|rejection| rejection.issue().code))
            })
            .await
            .expect("host")
            .expect("closure");
        assert_eq!(rewrite, Some(Some(v1::IssueCode::RevisionConflict as i32)));
        shutdown(daemon);
    }

    #[tokio::test]
    async fn budget_10k_items_le_1500_tokens() {
        let dir = TestDir::new("handoff-budget");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 10_000).await;

        let receipt = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");

        let text = packet_text(&daemon, &agent, 2).expect("compact packet");
        assert!(
            estimate_tokens(&text) <= handoff::HANDOFF_BUDGET_TOKENS,
            "{} tokens",
            estimate_tokens(&text)
        );
        assert!(
            estimate_tokens(&text) > 200,
            "the budget is used, not skipped: {text}"
        );
        assert!(
            text.contains("Owner instruction"),
            "instructions survive compaction"
        );
        assert!(text.contains("[#"), "{text}");
        let artifact = daemon
            .read(|s| {
                s.get::<v1::Artifact>(&handoff::artifact_id(&agent, 2))
                    .cloned()
            })
            .expect("artifact");
        assert_eq!(artifact.size_bytes, text.len() as u64);
        shutdown(daemon);
    }

    #[tokio::test]
    async fn fresh_on_warm_target_retires_before_delivery() {
        let dir = TestDir::new("handoff-fresh-warm");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 10).await;
        seed_handle(
            &daemon,
            key(&agent, ids::HARNESS_CODEX, ids::ACCOUNT_CODEX_TEAM),
            HandleState::Warm,
            Some("ext-codex-warm"),
            4,
        )
        .await;
        let committed = newest_ordinal(&daemon, &agent) as i64;

        let receipt = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Fresh,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");

        assert_eq!(pin(&daemon, &agent).generation, 2);
        assert_eq!(
            restarts(&daemon, &agent),
            1,
            "the reused warm session is retired by RestartAgent(Fresh)"
        );
        assert!(markers(&daemon, &agent).contains(&"restarted:fresh".to_owned()));
        assert_eq!(
            checkpoint_of(&daemon, &agent, ids::HARNESS_CODEX, ids::ACCOUNT_CODEX_TEAM),
            Some(format!("fresh:{committed}"))
        );
        assert_eq!(packet_count(&daemon), 0);
        // L4b/L6b: retire must keep the `fresh:` ref (it writes `retire:<intent>`), and launch seeds the baseline from it.
        shutdown(daemon);
    }

    fn pending_route(daemon: &AkortDaemon, agent: &str) -> bool {
        daemon.read(|s| s.internal.agents[agent].pending_route.is_some())
    }

    fn agent_state(daemon: &AkortDaemon, agent: &str) -> Option<i32> {
        daemon.read(|s| s.get::<v1::Agent>(agent).unwrap().state)
    }

    async fn finish_restarts(daemon: &AkortDaemon, agent: &str) {
        let agent = agent.to_owned();
        daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "UPDATE outbox SET state = 'done' WHERE kind = 'restart_agent' AND target_id = ?1",
                        [agent.as_str()],
                    )
                    .expect("finish restart rows");
                Ok(())
            })
            .await
            .expect("host")
            .expect("finish restarts");
    }

    #[tokio::test]
    async fn immediate_cold_cross_family_switch_rejected_while_turn_open() {
        let dir = TestDir::new("handoff-immediate-open-turn");
        let daemon = open_seeded(&dir, clock());
        install_probe_policy(&daemon).await;
        let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
        open_turn(&daemon, &agent).await;
        seed_transcript(&daemon, &agent, 2).await;
        let account = pin(&daemon, &agent).account_key;
        let queued = switch(
            &daemon,
            &agent,
            claude_route("claude-sonnet"),
            &account,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::NextTurn,
        )
        .await;
        assert_eq!(phase(&queued), v1::ReceiptPhase::Accepted);
        let receipt = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_rejected(&receipt, v1::IssueCode::OwnershipUncertain);
        assert_eq!(pin(&daemon, &agent).generation, 1, "the pin never moves");
        assert!(
            pending_route(&daemon, &agent),
            "the queued request survives"
        );
        assert_eq!(packet_count(&daemon), 0);
        assert_eq!(restarts(&daemon, &agent), 0);
        shutdown(daemon);
    }

    #[tokio::test]
    async fn compact_header_stays_within_budget_for_long_model_key() {
        let dir = TestDir::new("handoff-long-model-key");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 5).await;
        let route = v1::RouteTarget {
            model_key: "model-".repeat(2000),
            ..codex_route()
        };
        let receipt = switch(
            &daemon,
            &agent,
            route,
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
        let text = packet_text(&daemon, &agent, 2).expect("route packet");
        let tokens = estimate_tokens(&text);
        assert!(tokens <= handoff::HANDOFF_BUDGET_TOKENS, "{tokens} tokens");
        assert!(text.contains("[#1 "), "excerpts still fit: {text}");
        shutdown(daemon);
    }

    #[tokio::test]
    async fn deferred_model_switch_restart_fences_later_routing() {
        let dir = TestDir::new("handoff-deferred-restart-fence");
        let daemon = open_seeded(&dir, clock());
        install_probe_policy(&daemon).await;
        let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
        open_turn(&daemon, &agent).await;
        seed_transcript(&daemon, &agent, 2).await;
        let account = pin(&daemon, &agent).account_key;
        let queued = switch(
            &daemon,
            &agent,
            claude_route("claude-sonnet"),
            &account,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::NextTurn,
        )
        .await;
        assert_eq!(phase(&queued), v1::ReceiptPhase::Accepted);
        let (turn, pin_generation) = daemon.active_turn(&agent).expect("active turn");
        let turn_generation = daemon
            .active_turn_generation(&agent)
            .expect("turn generation");
        let switched = daemon
            .settle_turn(&agent, &turn, turn_generation, pin_generation)
            .await
            .expect("settlement")
            .expect("applied pending switch");
        assert_eq!(switched.generation, pin_generation + 1);
        assert_eq!(restarts(&daemon, &agent), 1);
        assert_eq!(
            agent_state(&daemon, &agent),
            Some(v1::AgentState::Running as i32),
            "the restart's turn is open"
        );

        let followup = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::NextTurn,
        )
        .await;
        assert_eq!(phase(&followup), v1::ReceiptPhase::Accepted, "{followup:?}");
        let immediate = switch(
            &daemon,
            &agent,
            codex_route(),
            ids::ACCOUNT_CODEX_TEAM,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_rejected(&immediate, v1::IssueCode::OwnershipUncertain);
        assert_eq!(pin(&daemon, &agent).generation, switched.generation);

        end_turn(&daemon, &agent)
            .await
            .expect("restart turn settles");
        assert_eq!(
            pin(&daemon, &agent).generation,
            switched.generation,
            "no pin advance while the restart is open"
        );
        assert!(pending_route(&daemon, &agent));

        finish_restarts(&daemon, &agent).await;
        let (turn, pin_generation) = daemon.active_turn(&agent).expect("active turn");
        let turn_generation = daemon
            .active_turn_generation(&agent)
            .expect("turn generation");
        let next = daemon
            .settle_turn(&agent, &turn, turn_generation, pin_generation)
            .await
            .expect("settlement")
            .expect("pending switch commits on the current turn fence");
        assert_eq!(next.generation, switched.generation + 1);
        assert_eq!(next.account_key, ids::ACCOUNT_CODEX_TEAM);
        shutdown(daemon);
    }

    #[tokio::test]
    async fn restart_enqueued_before_old_terminal_keeps_agent_running() {
        let dir = TestDir::new("handoff-late-restart-running");
        let daemon = open_seeded(&dir, clock());
        let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
        seed_transcript(&daemon, &agent, 2).await;
        let (old_turn, pin_generation) = daemon.active_turn(&agent).expect("active turn");
        let old_generation = daemon
            .active_turn_generation(&agent)
            .expect("turn generation");
        let restarted = daemon
            .submit(
                &owner(),
                v1::RestartAgentRequest {
                    meta: meta(entity(&agent), 0),
                    context_policy: Some(v1::ContextPolicy::Keep as i32),
                },
            )
            .await
            .expect("restart");
        assert_eq!(
            phase(&restarted),
            v1::ReceiptPhase::Accepted,
            "{restarted:?}"
        );
        assert!(
            daemon
                .settle_turn(&agent, &old_turn, old_generation, pin_generation)
                .await
                .is_err(),
            "the old terminal is stale"
        );
        assert_eq!(
            agent_state(&daemon, &agent),
            Some(v1::AgentState::Running as i32)
        );
        end_turn(&daemon, &agent)
            .await
            .expect("restart turn settles");
        let (turn, pin_generation) = daemon.active_turn(&agent).expect("active turn");
        let turn_generation = daemon
            .active_turn_generation(&agent)
            .expect("turn generation");
        let _ = daemon
            .settle_turn(&agent, &turn, turn_generation, pin_generation)
            .await;
        assert_eq!(
            agent_state(&daemon, &agent),
            Some(v1::AgentState::Waiting as i32)
        );
        shutdown(daemon);
    }

    #[tokio::test]
    async fn fresh_repin_after_stop_discards_reused_warm_target() {
        let dir = TestDir::new("handoff-fresh-after-stop");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 10).await;
        let target_key = key(&agent, ids::HARNESS_CODEX, ids::ACCOUNT_CODEX_TEAM);
        seed_handle(
            &daemon,
            target_key,
            HandleState::Warm,
            Some("prior-codex"),
            4,
        )
        .await;
        let stopped = daemon
            .submit(
                &owner(),
                v1::StopAgentRequest {
                    meta: meta(entity(&agent), 0),
                    turn_id: String::new(),
                },
            )
            .await
            .expect("stop");
        assert_eq!(phase(&stopped), v1::ReceiptPhase::Completed);
        assert!(daemon.read(|s| !s.tables.pins.contains_key(&agent)));
        let committed = newest_ordinal(&daemon, &agent);
        let fresh = daemon
            .submit(
                &owner(),
                v1::SetAgentRouteRequest {
                    meta: meta(entity(&agent), 0),
                    agent_id: agent.clone(),
                    target_route: Some(codex_route()),
                    target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
                    expected_generation: 0,
                    context_policy: Some(v1::ContextPolicy::Fresh as i32),
                    apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                },
            )
            .await
            .expect("re-pin");
        assert_eq!(phase(&fresh), v1::ReceiptPhase::Completed, "{fresh:?}");
        assert_eq!(
            checkpoint_of(&daemon, &agent, ids::HARNESS_CODEX, ids::ACCOUNT_CODEX_TEAM),
            Some(format!("fresh:{committed}"))
        );
        assert_eq!(
            restarts(&daemon, &agent),
            1,
            "the reused warm session is retired"
        );
        shutdown(daemon);
    }

    #[tokio::test]
    async fn immediate_effort_only_change_rejected_while_turn_open() {
        let dir = TestDir::new("handoff-immediate-effort");
        let daemon = open_seeded(&dir, clock());
        install_probe_policy(&daemon).await;
        let agent = spawn(&daemon, ids::ROLE_PROBE, None).await;
        open_turn(&daemon, &agent).await;
        let before = pin(&daemon, &agent);
        let mut route = before.route.clone().expect("route");
        route.effort_key = Some("high".into());
        let receipt = switch(
            &daemon,
            &agent,
            route.clone(),
            &before.account_key,
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_rejected(&receipt, v1::IssueCode::OwnershipUncertain);
        assert_eq!(pin(&daemon, &agent), before, "the pin never moves");

        end_turn(&daemon, &agent).await.expect("settle first turn");
        let settled = switch(
            &daemon,
            &agent,
            route,
            &before.account_key,
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&settled), v1::ReceiptPhase::Completed, "{settled:?}");
        assert_eq!(pin(&daemon, &agent).generation, before.generation + 1);
        assert_eq!(packet_count(&daemon), 0, "packets follow the triple only");
        shutdown(daemon);
    }

    #[tokio::test]
    async fn fresh_same_route_repin_after_stop_retires_native_target() {
        let dir = TestDir::new("handoff-fresh-same-route-after-stop");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 10).await;
        let target = codex_route();
        let account = ids::ACCOUNT_CODEX_TEAM;
        let moved = switch(
            &daemon,
            &agent,
            target.clone(),
            account,
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&moved), v1::ReceiptPhase::Completed, "{moved:?}");
        seed_handle(
            &daemon,
            key(&agent, ids::HARNESS_CODEX, account),
            HandleState::Warm,
            Some("warm-codex"),
            4,
        )
        .await;
        let stopped = daemon
            .submit(
                &owner(),
                v1::StopAgentRequest {
                    meta: meta(entity(&agent), 0),
                    turn_id: String::new(),
                },
            )
            .await
            .expect("stop");
        assert_eq!(phase(&stopped), v1::ReceiptPhase::Completed);
        assert!(daemon.read(|s| !s.tables.pins.contains_key(&agent)));
        let committed = newest_ordinal(&daemon, &agent);
        let fresh = daemon
            .submit(
                &owner(),
                v1::SetAgentRouteRequest {
                    meta: meta(entity(&agent), 0),
                    agent_id: agent.clone(),
                    target_route: Some(target),
                    target_account_key: Some(account.into()),
                    expected_generation: 0,
                    context_policy: Some(v1::ContextPolicy::Fresh as i32),
                    apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                },
            )
            .await
            .expect("re-pin");
        assert_eq!(phase(&fresh), v1::ReceiptPhase::Completed, "{fresh:?}");
        assert_eq!(
            checkpoint_of(&daemon, &agent, ids::HARNESS_CODEX, account),
            Some(format!("fresh:{committed}"))
        );
        assert_eq!(
            restarts(&daemon, &agent),
            1,
            "the reused warm session is retired"
        );
        shutdown(daemon);
    }

    #[tokio::test]
    async fn fresh_same_route_repin_after_stop_watermarks_closed_target() {
        let dir = TestDir::new("handoff-fresh-same-route-closed");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 6).await;
        let account = ids::ACCOUNT_CODEX_TEAM;
        let moved = switch(
            &daemon,
            &agent,
            codex_route(),
            account,
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
        )
        .await;
        assert_eq!(phase(&moved), v1::ReceiptPhase::Completed, "{moved:?}");
        seed_handle(
            &daemon,
            key(&agent, ids::HARNESS_CODEX, account),
            HandleState::Closed,
            None,
            4,
        )
        .await;
        let stopped = daemon
            .submit(
                &owner(),
                v1::StopAgentRequest {
                    meta: meta(entity(&agent), 0),
                    turn_id: String::new(),
                },
            )
            .await
            .expect("stop");
        assert_eq!(phase(&stopped), v1::ReceiptPhase::Completed);
        let committed = newest_ordinal(&daemon, &agent);
        let fresh = daemon
            .submit(
                &owner(),
                v1::SetAgentRouteRequest {
                    meta: meta(entity(&agent), 0),
                    agent_id: agent.clone(),
                    target_route: Some(codex_route()),
                    target_account_key: Some(account.into()),
                    expected_generation: 0,
                    context_policy: Some(v1::ContextPolicy::Fresh as i32),
                    apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                },
            )
            .await
            .expect("re-pin");
        assert_eq!(phase(&fresh), v1::ReceiptPhase::Completed, "{fresh:?}");
        assert_eq!(
            checkpoint_of(&daemon, &agent, ids::HARNESS_CODEX, account),
            Some(format!("fresh:{committed}"))
        );
        assert_eq!(restarts(&daemon, &agent), 0, "nothing native to retire");
        shutdown(daemon);
    }

    #[tokio::test]
    async fn first_pin_after_spawn_writes_no_handoff() {
        let dir = TestDir::new("handoff-first-pin");
        let daemon = open_seeded(&dir, clock());
        let agent = settled_agent(&daemon, 3).await;
        assert_eq!(packet_count(&daemon), 0);
        assert_eq!(restarts(&daemon, &agent), 0);
        shutdown(daemon);
    }
}
