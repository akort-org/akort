// SPDX-License-Identifier: AGPL-3.0-only
//! R5 Red-first suite: account labels, source-to-account sync with priority routing, live quota telemetry and local login.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::mesh::SecretVault;
use akort_daemon_mesh::credentials::CredentialConfig;
use akort_daemon_routing::routing::accounts::{
    self, AccountSource, ClientSlot, SecretScheme, account_secret_ref, client_secret_ref,
    secret_key,
};
use akort_daemon_routing::routing::cliproxy::{
    AuthFile, CliProxyClient, CliProxyError, CliProxyLimits, ProxyReader, parse_auth_files,
    snapshot_cache,
};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::ids;
use akort_daemon_supervisor::cliproxy_refresh;
use akort_proto::v1;
use chrono::Duration;
use common::mesh::MemoryVault;
use common::{TestDir, clock, owner};
use rusqlite::{Connection, OpenFlags};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use zeroize::Zeroizing;

const MGMT_KEY: &str = "mgmt-key-r5-do-not-leak";

pub(super) fn wire_meta() -> Option<v1::CommandMeta> {
    common::meta(common::local(), 0)
}

fn source_ref(id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: "account_sources".into(),
        id: id.into(),
        ..Default::default()
    })
}

fn managed_home(state: &Path, id: &str) -> PathBuf {
    state.join("accounts").join("claude").join(id)
}

pub(super) fn wire_local(
    state: &Path,
    id: &str,
    upstream: &str,
    priority: u32,
    label: &str,
) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: source_ref(id),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: "claude".into(),
        label: label.into(),
        priority,
        enabled: true,
        base_url: None,
        secret_ref: None,
        upstream_identity: upstream.into(),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        home_path: Some(managed_home(state, id).to_string_lossy().into_owned()),
        generation: 1,
        ..Default::default()
    }
}

fn wire_cliproxy(
    id: &str,
    upstream: &str,
    base_url: &str,
    secret_ref: &str,
    client_key_ref: &str,
    priority: u32,
    label: &str,
) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: source_ref(id),
        kind: Some(v1::AccountSourceKind::Cliproxy as i32),
        harness_key: "claude".into(),
        label: label.into(),
        priority,
        enabled: true,
        base_url: Some(base_url.into()),
        secret_ref: Some(secret_ref.into()),
        client_key_ref: Some(client_key_ref.into()),
        upstream_identity: upstream.into(),
        refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
        home_path: None,
        generation: 1,
    }
}

pub(super) async fn add_source(daemon: &AkortDaemon, source: v1::AccountSource) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::AddAccountSourceRequest {
                meta: wire_meta(),
                source: Some(source),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit add account source")
}

pub(super) async fn list_sources(daemon: &AkortDaemon) -> Vec<v1::AccountSource> {
    daemon
        .read_account_sources(
            &owner(),
            v1::ListAccountSourcesRequest {
                window: None,
                ..Default::default()
            },
        )
        .await
        .expect("list account sources")
        .rows
}

pub(super) fn listed<'a>(rows: &'a [v1::AccountSource], id: &str) -> &'a v1::AccountSource {
    rows.iter()
        .find(|row| row.r#ref.as_ref().is_some_and(|r| r.id == id))
        .unwrap_or_else(|| panic!("account source {id} is not listed"))
}

pub(super) fn account(daemon: &AkortDaemon, id: &str) -> Option<v1::Account> {
    daemon.read(|state| state.get::<v1::Account>(id).cloned())
}

fn stored_source(daemon: &AkortDaemon, id: &str) -> AccountSource {
    let conn =
        Connection::open_with_flags(daemon.database_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open ledger");
    accounts::get(&conn, id)
        .expect("read account source")
        .unwrap_or_else(|| panic!("account source {id} has no row"))
}

#[cfg(unix)]
fn stored_home(daemon: &AkortDaemon, id: &str) -> PathBuf {
    match stored_source(daemon, id).binding {
        accounts::Binding::Local { home_path } => home_path,
        other => panic!("{id} is not a Local source: {other:?}"),
    }
}

async fn spawn_probe(daemon: &AkortDaemon) -> String {
    let receipt = spawn_probe_receipt(daemon).await;
    common::assert_accepted(&receipt);
    receipt.result.expect("spawned agent").id
}

pub(super) async fn spawn_probe_receipt(daemon: &AkortDaemon) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::SpawnRequest {
                meta: common::meta(common::mission(ids::MISSION_LIVE), 0),
                parent_id: ids::AGENT_COORDINATOR.into(),
                role_key: ids::ROLE_PROBE.into(),
                stages_ref: Some(v1::Ref {
                    kind: "stages".into(),
                    id: "guided".into(),
                    ..Default::default()
                }),
                route_ref: None,
                wave_id: None,
                expected_wave_generation: None,
                stages: Vec::new(),
                ..Default::default()
            },
        )
        .await
        .expect("spawn")
}

fn pin(daemon: &AkortDaemon, agent: &str) -> v1::Pin {
    daemon
        .read(|state| state.get::<v1::Pin>(agent).cloned())
        .expect("pin")
}

/// Drains the two seeded Claude accounts (no new pins, existing pins kept) so only synced account sources compete.
pub(super) async fn drain_seeded_claude(daemon: &AkortDaemon) {
    for key in [ids::ACCOUNT_CLAUDE_MAX, ids::ACCOUNT_CLAUDE_TEAM] {
        let receipt = daemon
            .submit(
                &owner(),
                v1::SetAccountStatusRequest {
                    harness_id: ids::HARNESS_CLAUDE.into(),
                    account_id: key.into(),
                    status: Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32),
                    drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
                    idempotency_key: common::rid(),
                },
            )
            .await
            .expect("drain seeded claude account");
        common::assert_accepted(&receipt);
    }
}

/// Starts a turn for `agent` on its current pin and closes it on a five-hour quota rejection through the turn ledger.
#[cfg(unix)]
async fn close_on_quota(
    daemon: &Arc<AkortDaemon>,
    agent: &str,
    resets_at: chrono::DateTime<chrono::Utc>,
) {
    close_on_five_hour_quota(daemon, agent, Some(resets_at)).await;
}

async fn close_on_five_hour_quota(
    daemon: &Arc<AkortDaemon>,
    agent: &str,
    resets_at: Option<chrono::DateTime<chrono::Utc>>,
) {
    use akort_daemon_harness::outage::HealthBridge;
    use akort_daemon_harness::settle::{Settled, TurnLedger};
    use akort_daemon_kernel::session::{ProviderSignal, QuotaWindowKind};
    use akort_daemon_kernel::state::{ActiveAttempt, AttemptKind, AttemptPhase};
    use akort_providers::pool::{TurnAttempt, TurnObserver, TurnOutcome};

    let attempt = TurnAttempt {
        intent_key: format!("send:{agent}:q1"),
        turn_id: format!("turn-{agent}-q1"),
        turn_generation: 1,
    };
    let pin_generation = pin(daemon, agent).generation;
    let (agent_id, seeded) = (agent.to_owned(), attempt.clone());
    daemon
        .host(move |tx| {
            let meta = tx.internal().agents.get_mut(&agent_id).expect("meta");
            meta.turn_id = seeded.turn_id.clone();
            meta.turn_generation = seeded.turn_generation;
            meta.turn_settled = false;
            meta.active_attempt = Some(ActiveAttempt {
                intent_key: seeded.intent_key.clone(),
                turn_id: seeded.turn_id.clone(),
                turn_generation: seeded.turn_generation,
                kind: AttemptKind::Send,
                key: Default::default(),
                session_gen: 1,
                session_bind_token: "bind".into(),
                pin_generation,
                phase: AttemptPhase::Accepted {
                    provider_turn_id: None,
                },
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("start turn");
    let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
    let bridge = HealthBridge::new(ledger.clone());
    ledger.expect(agent, &attempt, pin_generation);
    ledger.started(&attempt.intent_key).await;
    bridge
        .on_provider_error(
            agent,
            &attempt,
            ProviderSignal {
                http_status: Some(429),
                quota_window: Some(QuotaWindowKind::FiveHour),
                resets_at,
                reason_code: "quota".into(),
                ..Default::default()
            },
        )
        .await;
    ledger.settled(agent, &attempt, TurnOutcome::Failed("provider".into()));
    assert_eq!(
        ledger.tick().await.terminals,
        vec![(attempt.intent_key.clone(), Settled::OutageClosed)]
    );
}

pub(super) fn status_of(account: &v1::Account) -> Option<v1::AccountLifecycleStatus> {
    akort_daemon_kernel::state::account_status(account)
}

fn approx(left: f64, right: f64) -> bool {
    (left - right).abs() < 1e-9
}

#[tokio::test]
async fn f502_account_source_label_persists_updates_and_validates() {
    let dir = TestDir::new("r5-f502-label");
    let state = dir.path().to_path_buf();
    let daemon = common::open_plain(&dir, "env-local", clock());

    let added = add_source(
        &daemon,
        wire_local(&state, "labelled", "up-labelled", 0, "Work Claude Max"),
    )
    .await;
    common::assert_accepted(&added);
    let rows = list_sources(&daemon).await;
    assert_eq!(listed(&rows, "labelled").label, "Work Claude Max");

    common::shutdown(daemon);
    let daemon = common::open_plain(&dir, "env-local", clock());
    let rows = list_sources(&daemon).await;
    assert_eq!(
        listed(&rows, "labelled").label,
        "Work Claude Max",
        "the label survives a reopen of the same state dir"
    );

    let current = listed(&rows, "labelled").clone();
    let updated = daemon
        .submit(
            &owner(),
            v1::UpdateAccountSourceRequest {
                meta: wire_meta(),
                source: Some(v1::AccountSource {
                    label: "Personal Claude Pro".into(),
                    ..current.clone()
                }),
            },
        )
        .await
        .expect("submit label update");
    common::assert_accepted(&updated);
    let rows = list_sources(&daemon).await;
    let after = listed(&rows, "labelled");
    assert_eq!(after.label, "Personal Claude Pro");
    assert_eq!(
        after.generation,
        current.generation + 1,
        "a label edit is one generation step"
    );

    let too_long = "x".repeat(257);
    for (id, label) in [
        ("long-label", too_long.as_str()),
        ("control-label", "bad\nlabel"),
    ] {
        let rejected = add_source(
            &daemon,
            wire_local(&state, id, &format!("up-{id}"), 1, label),
        )
        .await;
        common::assert_rejected(&rejected, v1::IssueCode::InvalidArgument);
        assert!(
            !managed_home(&state, id).exists(),
            "a rejected label never leaves a home behind"
        );
    }
    let rows = list_sources(&daemon).await;
    assert_eq!(rows.len(), 1, "rejected labels add no rows");
    daemon.shutdown();
}

/// Marks `from` as the source of a pending move the way `begin_move` records it, leaving every other row untouched.
async fn start_pending_move(daemon: &AkortDaemon, from: &str) {
    let from = from.to_owned();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
                       to_account_id, reason, outcome, started_at_ms)
                     VALUES (?1, ?2, 'claude', ?3, NULL, ?4, 'pending', 1)",
                    rusqlite::params![
                        format!("move-{from}"),
                        accounts::MOVE_AGENT_ID,
                        from,
                        accounts::MOVE_REASON
                    ],
                )
                .expect("record pending move");
            Ok(())
        })
        .await
        .expect("host")
        .expect("pending move");
}

/// A sole managed source that the pool refuses to route must never fall back to its still-Active `v1::Account`.
async fn assert_sole_managed_source_never_routes(
    name: &str,
    strand: impl AsyncFnOnce(&AkortDaemon),
) {
    let dir = TestDir::new(name);
    let state = dir.path().to_path_buf();
    let daemon = common::open_seeded(&dir, clock());
    common::install_probe_policy(&daemon).await;
    drain_seeded_claude(&daemon).await;
    let added = add_source(
        &daemon,
        wire_local(&state, "src-solo", "up-solo", 0, "Solo"),
    )
    .await;
    common::assert_accepted(&added);
    strand(&daemon).await;
    assert_eq!(
        status_of(&account(&daemon, "src-solo").expect("solo account")),
        Some(v1::AccountLifecycleStatus::AccountStatusActive),
        "the routable account row still reads Active"
    );

    let receipt = spawn_probe_receipt(&daemon).await;
    let pinned = receipt
        .result
        .as_ref()
        .and_then(|agent| daemon.read(|state| state.get::<v1::Pin>(&agent.id).cloned()))
        .map(|pin| pin.account_key);
    assert_ne!(
        pinned.as_deref(),
        Some("src-solo"),
        "a moving or disabled managed source leaked into legacy routing: {receipt:?}"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn p1_5_pending_move_managed_source_never_leaks_into_legacy_routing() {
    assert_sole_managed_source_never_routes("r5-p1-5-moving", async |daemon| {
        start_pending_move(daemon, "src-solo").await;
    })
    .await;
}

#[tokio::test]
async fn p1_5_disabled_managed_source_never_leaks_into_legacy_routing() {
    assert_sole_managed_source_never_routes("r5-p1-5-disabled", async |daemon| {
        daemon
            .host(|tx| {
                accounts::disable(tx.sql, "src-solo", 1).expect("disable the source row only");
                Ok(())
            })
            .await
            .expect("host")
            .expect("disable");
    })
    .await;
}

#[tokio::test]
async fn p1_6_macro_quota_without_reset_stays_held_instead_of_failing_over() {
    let dir = TestDir::new("r5-p1-6-held");
    let state = dir.path().to_path_buf();
    let daemon = common::open_seeded(&dir, clock());
    common::install_probe_policy(&daemon).await;
    drain_seeded_claude(&daemon).await;
    for (id, upstream, priority) in [
        ("src-held-a", "up-held-a", 1),
        ("src-held-b", "up-held-b", 2),
    ] {
        let added = add_source(&daemon, wire_local(&state, id, upstream, priority, id)).await;
        common::assert_accepted(&added);
    }
    let agent = spawn_probe(&daemon).await;
    let before = pin(&daemon, &agent);
    assert_eq!(before.account_key, "src-held-a");

    close_on_five_hour_quota(&daemon, &agent, None).await;

    let after = pin(&daemon, &agent);
    assert_eq!(
        (after.account_key.as_str(), after.generation),
        ("src-held-a", before.generation),
        "no reset evidence: the exhausted account is not swapped away"
    );
    let hold = daemon
        .read(|state| state.internal.agents[&agent].hold.clone())
        .expect("the agent holds durably");
    assert!(matches!(
        hold.reason,
        akort_daemon_kernel::state::HoldReason::Outage { class, resets_at: None, .. }
            if class == v1::ErrorClass::MacroQuotaExhausted as i32
    ));
    assert_ne!(
        status_of(&account(&daemon, "src-held-a").expect("account")),
        Some(v1::AccountLifecycleStatus::AccountStatusCooldown),
        "no reset evidence, no cooldown"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn p1_7_p2_9_label_edits_respect_moves_and_clearing_resets_the_account_label() {
    let dir = TestDir::new("r5-p1-7-label");
    let state = dir.path().to_path_buf();
    let daemon = common::open_seeded(&dir, clock());
    let added = add_source(
        &daemon,
        wire_local(&state, "src-label", "up-label", 0, "Named"),
    )
    .await;
    common::assert_accepted(&added);
    assert_eq!(
        account(&daemon, "src-label").expect("account").label,
        "Named"
    );

    let rows = list_sources(&daemon).await;
    let cleared = daemon
        .submit(
            &owner(),
            v1::UpdateAccountSourceRequest {
                meta: wire_meta(),
                source: Some(v1::AccountSource {
                    label: String::new(),
                    ..listed(&rows, "src-label").clone()
                }),
            },
        )
        .await
        .expect("submit label clear");
    common::assert_accepted(&cleared);
    assert_eq!(stored_source(&daemon, "src-label").label, "");
    assert_eq!(
        account(&daemon, "src-label").expect("account").label,
        "src-label",
        "clearing the label falls back to the account id"
    );

    start_pending_move(&daemon, "src-label").await;
    let refused = daemon
        .host(|tx| {
            Ok(matches!(
                accounts::set_label(tx.sql, "src-label", "Renamed", 2),
                Err(accounts::AccountError::MoveInProgress { .. })
            ))
        })
        .await
        .expect("host")
        .expect("set_label");
    assert!(refused, "set_label is refused while the source is moving");
    assert_eq!(stored_source(&daemon, "src-label").label, "");

    let colliding = add_source(
        &daemon,
        wire_local(&state, ids::ACCOUNT_NORTH, "up-collide", 1, "Collider"),
    )
    .await;
    common::assert_rejected(&colliding, v1::IssueCode::RevisionConflict);
    assert!(!managed_home(&state, ids::ACCOUNT_NORTH).exists());
    assert_eq!(
        account(&daemon, ids::ACCOUNT_NORTH)
            .expect("codex account")
            .harness_key,
        ids::HARNESS_CODEX,
        "a cross-harness account_id never rewrites the other harness's account"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn p1_7_an_account_without_a_source_is_never_taken_over_by_another_harness() {
    const BARE: &str = "codex-bare";
    let dir = TestDir::new("r5-p1-7-bare");
    let state = dir.path().to_path_buf();
    let daemon = common::open_seeded(&dir, clock());
    daemon
        .host(|tx| {
            let mut bare = tx
                .get::<v1::Account>(ids::ACCOUNT_NORTH)
                .cloned()
                .expect("codex account");
            bare.r#ref = Some(tx.make_ref("accounts", BARE, 1));
            tx.put(bare);
            Ok(())
        })
        .await
        .expect("host")
        .expect("put an account without a source");
    let before = account(&daemon, BARE).expect("codex account");

    let colliding = add_source(&daemon, wire_local(&state, BARE, "up-bare", 1, "Collider")).await;

    common::assert_rejected(&colliding, v1::IssueCode::InvalidArgument);
    let sources = common::count(
        &daemon,
        "SELECT COUNT(*) FROM account_sources WHERE account_id = 'codex-bare'",
    );
    assert_eq!(sources, 0);
    assert!(!managed_home(&state, BARE).exists());
    assert_eq!(account(&daemon, BARE), Some(before));
    daemon.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn p1_4_add_account_source_syncs_routable_account_and_routes_by_priority_with_local_failover()
{
    let dir = TestDir::new("r5-p1-4-routing");
    let state = dir.path().to_path_buf();
    let clock = clock();
    let daemon = common::open_seeded(&dir, clock.clone());
    common::install_probe_policy(&daemon).await;
    drain_seeded_claude(&daemon).await;

    for (id, upstream, priority, label) in [
        ("src-local-primary", "up-primary", 1, "Primary Local"),
        ("src-local-backup", "up-backup", 2, "Backup Local"),
    ] {
        let added = add_source(&daemon, wire_local(&state, id, upstream, priority, label)).await;
        common::assert_accepted(&added);
        let synced = account(&daemon, id).unwrap_or_else(|| {
            panic!("AddAccountSource must sync a routable v1::Account for {id}")
        });
        assert_eq!(
            status_of(&synced),
            Some(v1::AccountLifecycleStatus::AccountStatusActive)
        );
        assert_eq!(synced.label, label);
        assert_eq!(synced.harness_key, ids::HARNESS_CLAUDE);
    }

    let agent = spawn_probe(&daemon).await;
    let first = pin(&daemon, &agent);
    assert_eq!(
        first.account_key, "src-local-primary",
        "priority 1 outranks priority 2"
    );
    assert_eq!(
        stored_home(&daemon, &first.account_key),
        managed_home(&state, "src-local-primary")
    );

    let held = spawn_probe(&daemon).await;
    let held_first = pin(&daemon, &held);
    assert_eq!(held_first.account_key, "src-local-primary");
    let resets_at = daemon.now() + Duration::seconds(60);
    close_on_quota(&daemon, &held, resets_at).await;
    let held_next = pin(&daemon, &held);
    assert_eq!(
        held_next.account_key, "src-local-backup",
        "a quota outage close on a managed pool fails over at once"
    );
    assert_eq!(held_next.generation, held_first.generation + 1);
    let held_meta = daemon.read(|state| state.internal.agents[&held].clone());
    assert!(held_meta.hold.is_none(), "a failover takes no timer hold");
    assert!(
        daemon
            .read(|state| state.get::<v1::Agent>(&held).cloned())
            .expect("held agent")
            .overlay
            .is_none(),
        "a failover leaves no outage overlay"
    );
    assert_eq!(
        status_of(&account(&daemon, "src-local-primary").expect("primary")),
        Some(v1::AccountLifecycleStatus::AccountStatusCooldown)
    );
    let exhausted = daemon.read(|state| {
        state
            .tables
            .quotas
            .values()
            .filter(|quota| quota.account_key == "src-local-primary")
            .map(|quota| (quota.window_key.clone(), quota.used_fraction))
            .collect::<Vec<_>>()
    });
    assert_eq!(exhausted, vec![("five_hour".to_owned(), 1.0)]);

    let cooled = daemon
        .report_provider_error(
            &agent,
            first.generation,
            v1::ProviderError {
                class: Some(v1::ErrorClass::MacroQuotaExhausted as i32),
                retry_after_ms: None,
                resets_at: Some(akort_daemon_kernel::clock::ts(
                    daemon.now() + Duration::seconds(60),
                )),
                route_ref: None,
                diagnostic_ref: None,
                reason_code: "MacroQuotaExhausted".into(),
            },
        )
        .await
        .expect("report quota exhaustion");
    assert!(matches!(
        cooled,
        akort_daemon_mission::scheduler::ErrorOutcome::Applied { .. }
    ));
    let second = pin(&daemon, &agent);
    assert_eq!(second.account_key, "src-local-backup");
    assert_eq!(second.generation, first.generation + 1);
    assert_eq!(
        stored_home(&daemon, &second.account_key),
        managed_home(&state, "src-local-backup")
    );
    assert_ne!(
        stored_home(&daemon, &second.account_key),
        stored_home(&daemon, &first.account_key),
        "failover never shares a home"
    );

    let tampered = add_source(
        &daemon,
        wire_local(&state, "src-local-tampered", "up-tampered", 0, "Tampered"),
    )
    .await;
    common::assert_accepted(&tampered);
    let tampered_home = managed_home(&state, "src-local-tampered");
    let elsewhere = state.join("not-a-managed-home");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::remove_dir_all(&tampered_home).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &tampered_home).unwrap();
    let fenced = spawn_probe(&daemon).await;
    assert_eq!(
        pin(&daemon, &fenced).account_key,
        "src-local-backup",
        "F503: a source whose isolated home no longer verifies is never launched, despite priority 0"
    );

    let removed = daemon
        .submit(
            &owner(),
            v1::RemoveAccountSourceRequest {
                meta: wire_meta(),
                source_id: "src-local-backup".into(),
            },
        )
        .await
        .expect("submit remove");
    common::assert_accepted(&removed);
    let backup = account(&daemon, "src-local-backup").expect("the synced account row is kept");
    assert_eq!(
        status_of(&backup),
        Some(v1::AccountLifecycleStatus::AccountStatusDisabled),
        "removing a source disables its routable account"
    );
    daemon.shutdown();
}

#[cfg(target_os = "linux")]
mod claude_quota {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use akort_daemon_containment::containment::ContainmentPolicy;
    use akort_daemon_containment::process::ProcfsHost;
    use akort_daemon_harness::adapters::claude::McpBridge;
    use akort_daemon_harness::adapters::{ClaudeCli, ClaudeConfig};
    use akort_daemon_harness::observers::UsageRecorder;
    use akort_daemon_harness::settle::FanOut;
    use akort_daemon_kernel::Io;
    use akort_daemon_kernel::session::{Prepared, SessionBinding, SessionKey};
    use akort_daemon_kernel::usage::{CommandSample, UsageSample};
    use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
    use akort_providers::pool::{
        LaunchSpec, RuntimeAdapter, ToolCallEvent, TurnAttempt, TurnObserver, TurnOutcome,
        TurnRequest,
    };
    use parking_lot::Mutex;

    use super::{Arc, PathBuf, approx, managed_home};

    const FIVE_HOUR_RESET: i64 = 1_800_003_600;
    const SEVEN_DAY_RESET: i64 = 1_800_600_000;

    const FAKE_QUOTA_CLAUDE: &str = r#"#!/bin/sh
set -u
session=
resume=
while [ $# -gt 0 ]; do
  case "$1" in
    --session-id) shift; session=$1 ;;
    --resume) shift; resume=$1 ;;
  esac
  shift
done
if [ -n "$resume" ]; then
  session=$resume
fi
[ -n "$session" ] || { echo "fake-claude: no session id" >&2; exit 2; }
while IFS= read -r line; do
  case "$line" in
    *'"type":"user"'*)
      uuid=$(printf '%s' "$line" | sed -nE 's/.*"uuid":"([^"]*)".*/\1/p')
      printf '{"type":"system","subtype":"init","claude_code_version":"2.1.358","session_id":"%s","tools":[],"mcp_servers":[{"name":"akort","status":"connected"}]}\n' "$session"
      case "$line" in
        *bare-allowed*)
          printf '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","isUsingOverage":false},"session_id":"%s"}\n' "$session"
          ;;
        *)
          printf '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","rateLimitType":"five_hour","utilization":0.72,"resetsAt":1800003600,"isUsingOverage":false},"session_id":"%s"}\n' "$session"
          printf '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","rateLimitType":"seven_day","utilization":0.45,"resetsAt":1800600000,"isUsingOverage":false},"session_id":"%s"}\n' "$session"
          ;;
      esac
      printf '{"type":"assistant","session_id":"%s","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}\n' "$session"
      printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":10,"session_id":"%s","user_message_uuids":["%s"],"result":"ok"}\n' "$session" "$uuid"
      ;;
  esac
done
exit 0
"#;

    #[derive(Default)]
    struct Settled {
        turns: Mutex<Vec<String>>,
        notify: tokio::sync::Notify,
    }

    impl Settled {
        async fn wait(&self, turn_id: &str) {
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let notified = self.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.turns.lock().iter().any(|turn| turn == turn_id) {
                        return;
                    }
                    notified.await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("turn {turn_id} never settled: {:?}", self.turns.lock()));
        }
    }

    impl TurnObserver for Settled {
        fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_text<'a>(&'a self, _: &'a str, _: &'a TurnAttempt, _: &'a str) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_tool_call<'a>(
            &'a self,
            _: &'a str,
            _: &'a TurnAttempt,
            _: ToolCallEvent,
        ) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_turn_settled<'a>(
            &'a self,
            _: &'a str,
            attempt: &'a TurnAttempt,
            _: TurnOutcome,
        ) -> Io<'a, ()> {
            self.turns.lock().push(attempt.turn_id.clone());
            self.notify.notify_waiters();
            Box::pin(async {})
        }
    }

    struct ShortDir(PathBuf);

    impl ShortDir {
        fn new(label: &str) -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let path = PathBuf::from(format!("/tmp/akc-{label}-{}", &id[id.len() - 10..]));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for ShortDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `(window_key, used_fraction, resets_at seconds)` of every quota row of `account`.
    fn quota_rows(daemon: &AkortDaemon, account: &str) -> Vec<(String, f64, Option<i64>)> {
        let mut rows: Vec<_> = daemon.read(|state| {
            state
                .tables
                .quotas
                .values()
                .filter(|quota| quota.account_key == account)
                .map(|quota| {
                    (
                        quota.window_key.clone(),
                        quota.used_fraction,
                        quota.resets_at.as_ref().map(|at| at.seconds),
                    )
                })
                .collect()
        });
        rows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        rows
    }

    fn has_window(rows: &[(String, f64, Option<i64>)], key: &str, used: f64, reset: i64) -> bool {
        rows.iter().any(|(window, fraction, resets)| {
            window == key && approx(*fraction, used) && *resets == Some(reset)
        })
    }

    #[tokio::test]
    async fn p1_5_claude_rate_limit_info_records_live_5h_and_7d_quota_windows() {
        let root = ShortDir::new("r5q");
        let state = root.0.join("state");
        let worktree = root.0.join("worktree");
        let bin = root.0.join("bin");
        let account = "src-quota-claude";
        for dir in [&state, &worktree, &bin] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let binary = bin.join("claude");
        super::common::write_program(&binary, FAKE_QUOTA_CLAUDE);

        let daemon = AkortDaemon::open(
            DaemonConfig::new(&state)
                .with_environment("env-local", "env-local")
                .with_account_providers(akort_daemon_harness::test_support::account_port())
                .with_clock(super::clock()),
        )
        .expect("open daemon");
        let added = super::add_source(
            &daemon,
            super::wire_local(&state, account, "up-quota", 0, "Quota Account"),
        )
        .await;
        super::common::assert_accepted(&added);
        let config_home = managed_home(&state, account).canonicalize().unwrap();
        let agent = "agent-r5-quota";
        let socket_dir =
            akort_daemon_containment::containment::ensure_agent_socket_dir(&state, agent).unwrap();
        let _mcp = tokio::net::UnixListener::bind(socket_dir.join("mcp.sock")).unwrap();

        let settled = Arc::new(Settled::default());
        let observer: Arc<dyn TurnObserver> = Arc::new(FanOut(vec![
            Arc::new(UsageRecorder::new(daemon.clone())),
            settled.clone(),
        ]));
        let claude = ClaudeCli::new(
            Arc::new(ProcfsHost),
            ClaudeConfig {
                binary,
                state_dir: Some(state.clone()),
                containment: ContainmentPolicy::new()
                    .with_bwrap_binary(root.0.join("no-such-bwrap"))
                    .with_allow_uncontained_local_workers(true),
                mcp_bridge: Some(McpBridge {
                    command: "/bin/true".into(),
                    args: Vec::new(),
                }),
                ..ClaudeConfig::default()
            },
        )
        .with_observer(observer);
        let key = SessionKey {
            agent_id: agent.into(),
            harness_key: "claude".into(),
            provider_key: "anthropic".into(),
            account_key: account.into(),
        };
        let spec = LaunchSpec {
            cwd: worktree,
            model: Some("claude-haiku-5-5".into()),
            env: BTreeMap::from([(
                "CLAUDE_CONFIG_DIR".to_owned(),
                config_home.to_string_lossy().into_owned(),
            )]),
            scope_join: None,
            ..Default::default()
        };
        let launch = claude
            .spawn(
                &key,
                &spec,
                &SessionBinding::fresh(Prepared {
                    control_channel_uri: None,
                }),
            )
            .await
            .expect("session spawns");
        let turn = |id: &str, text: &str| TurnRequest {
            attempt: TurnAttempt {
                intent_key: format!("intent-{id}"),
                turn_id: id.into(),
                turn_generation: 1,
            },
            thread_id: "thread-r5-quota".into(),
            text: text.into(),
            replay: None,
        };

        claude
            .deliver_turn(&launch, &turn("turn-1", "warn"))
            .await
            .expect("turn 1 accepted");
        settled.wait("turn-1").await;
        daemon
            .host(|_| Ok(()))
            .await
            .expect("writer barrier")
            .expect("writer barrier decision");
        let rows = quota_rows(&daemon, account);
        assert!(
            has_window(&rows, "five_hour", 0.72, FIVE_HOUR_RESET),
            "an allowed_warning turn records the live five_hour window: {rows:?}"
        );
        assert!(
            has_window(&rows, "seven_day", 0.45, SEVEN_DAY_RESET),
            "an allowed_warning turn records the live seven_day window: {rows:?}"
        );

        claude
            .deliver_turn(&launch, &turn("turn-2", "bare-allowed"))
            .await
            .expect("turn 2 accepted");
        settled.wait("turn-2").await;
        daemon
            .host(|_| Ok(()))
            .await
            .expect("writer barrier")
            .expect("writer barrier decision");
        assert_eq!(
            quota_rows(&daemon, account),
            rows,
            "an allowed event without utilization fabricates no window"
        );

        claude.terminate(&launch).await.expect("terminate session");
        daemon.shutdown();
    }
}

async fn auth_files_stub(hits: Arc<AtomicUsize>, body: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            hits.fetch_add(1, Ordering::SeqCst);
            let body = body.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match socket.read(&mut byte).await {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    base
}

struct StubReader(Vec<AuthFile>);

impl ProxyReader for StubReader {
    fn auth_files<'a>(
        &'a self,
        _base_url: &'a str,
        _secret_ref: &'a str,
    ) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        let files = self.0.clone();
        Box::pin(async move { Ok(files) })
    }
}

#[tokio::test]
async fn p1_5_cliproxy_telemetry_is_recorded_and_a_cooldown_moves_work_to_the_local_account_until_it_ends()
 {
    let dir = TestDir::new("r5-p1-5-cliproxy");
    let state = dir.path().to_path_buf();
    let clock = clock();
    let vault = MemoryVault::new();
    let provider_vault: Arc<dyn SecretVault> = vault.clone();
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&state)
            .with_clock(clock.clone())
            .with_account_providers(akort_daemon_harness::test_support::account_port())
            .with_atlas_seed()
            .with_credentials(CredentialConfig {
                vault: Some(provider_vault),
                token_endpoint: None,
            }),
    )
    .expect("open seeded daemon");
    common::install_probe_policy(&daemon).await;
    drain_seeded_claude(&daemon).await;

    let retry_at = daemon.now().timestamp() + 300;
    let auth_files = format!(
        r#"{{"files":[{{"auth_index":"src-cliproxy-1","provider":"claude","type":"claude","status":"active",
          "cooldowns":[{{"scope":"all","reason":"rate_limit","retry_at":{retry_at}}}],
          "quota":{{"signals":{{
            "5h":{{"Utilization":0.91,"Reset":{retry_at},"Status":"allowed_warning"}},
            "7d":{{"Utilization":0.64,"Reset":{},"Status":"allowed"}}}}}}}}]}}"#,
        retry_at + 86_400
    );
    let admission_files = format!(
        r#"{{"files":[{{"auth_index":"src-cliproxy-1","provider":"claude","type":"claude","status":"active",
          "quota":{{"signals":{{
            "5h":{{"Utilization":0.10,"Reset":{retry_at},"Status":"allowed"}},
            "7d":{{"Utilization":0.20,"Reset":{},"Status":"allowed"}}}}}}}}]}}"#,
        retry_at + 86_400
    );
    let hits = Arc::new(AtomicUsize::new(0));
    let base = auth_files_stub(hits.clone(), admission_files).await;
    let secret_ref = accounts::mint_account_secret(
        vault.as_ref(),
        SecretScheme::Vault,
        "claude",
        "src-cliproxy-1",
        MGMT_KEY.as_bytes(),
    )
    .await
    .expect("mint management secret");
    assert_eq!(
        secret_ref,
        account_secret_ref(SecretScheme::Vault, "claude", "src-cliproxy-1")
    );
    let client_ref = client_secret_ref(
        SecretScheme::Vault,
        "claude",
        "src-cliproxy-1",
        ClientSlot::A,
    );
    vault
        .put(
            secret_key(&client_ref).expect("client key entry"),
            b"client-key-r5-do-not-leak",
        )
        .await
        .expect("store client secret");

    let proxied = add_source(
        &daemon,
        wire_cliproxy(
            "src-cliproxy-1",
            "org-proxy",
            &base,
            &secret_ref,
            &client_ref,
            1,
            "Proxy Claude",
        ),
    )
    .await;
    common::assert_accepted(&proxied);
    let fallback = add_source(
        &daemon,
        wire_local(
            &state,
            "src-local-fallback",
            "up-fallback",
            2,
            "Local Fallback",
        ),
    )
    .await;
    common::assert_accepted(&fallback);
    for id in ["src-cliproxy-1", "src-local-fallback"] {
        assert!(
            account(&daemon, id).is_some(),
            "AddAccountSource must sync a routable v1::Account for {id}"
        );
    }

    let now_ms = daemon.now().timestamp_millis();
    let admitted = CliProxyClient::new(
        &base,
        Zeroizing::new(MGMT_KEY.to_owned()),
        CliProxyLimits::default(),
    )
    .expect("client")
    .fetch_auth_files(now_ms)
    .await
    .expect("fetch auth files");
    let origin = admitted.origin().to_owned();
    assert!(!admitted.all_in_cooldown("claude", daemon.now().timestamp()));
    snapshot_cache().clear_state_dir(daemon.state_dir());
    assert!(
        snapshot_cache().get(daemon.state_dir(), &origin).is_none(),
        "nothing is cached before the refresh"
    );
    let hot_files = parse_auth_files(auth_files.as_bytes()).expect("parse hot auth files");
    let stub: Arc<dyn ProxyReader> = Arc::new(StubReader(hot_files));
    assert_eq!(
        cliproxy_refresh::refresh_cliproxy_telemetry(&daemon, Some(stub))
            .await
            .expect("refresh CLIProxy telemetry"),
        1,
        "the one enabled CLIProxy origin is refreshed"
    );
    let snapshot = snapshot_cache()
        .get(daemon.state_dir(), &origin)
        .expect("the refresh caches the snapshot under the daemon's state dir");
    let signals = snapshot.files[0]
        .quota
        .as_ref()
        .and_then(|quota| quota.signals.as_ref())
        .expect("real quota signals");
    assert_eq!(
        signals.five_hour.as_ref().and_then(|s| s.utilization),
        Some(0.91)
    );
    assert_eq!(
        signals.seven_day.as_ref().and_then(|s| s.utilization),
        Some(0.64)
    );
    assert!(snapshot.all_in_cooldown("claude", daemon.now().timestamp()));
    let windows = daemon.read(|state| {
        let mut rows: Vec<_> = state
            .tables
            .quotas
            .values()
            .filter(|quota| quota.account_key == "src-cliproxy-1")
            .map(|quota| (quota.window_key.clone(), quota.used_fraction))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    });
    assert_eq!(
        windows,
        vec![
            ("five_hour".to_owned(), 0.91),
            ("seven_day".to_owned(), 0.64)
        ],
        "the CLIProxy 5h/7d signals persist as real quota windows"
    );

    let hits_before = hits.load(Ordering::SeqCst);
    let cooled_agent = spawn_probe(&daemon).await;
    let cooled_pin = pin(&daemon, &cooled_agent);
    assert_eq!(
        cooled_pin.account_key, "src-local-fallback",
        "a cooled-down CLIProxy source is skipped for the lower-priority local source"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        hits_before,
        "the skip reads the cached snapshot and never calls the proxy"
    );
    let on_proxy = daemon.read(|state| {
        state
            .tables
            .pins
            .values()
            .filter(|pin| pin.account_key == "src-cliproxy-1")
            .count()
    });
    assert_eq!(on_proxy, 0, "nothing is pinned to the cooled-down source");

    clock.advance(Duration::seconds(301));
    assert!(!snapshot.all_in_cooldown("claude", daemon.now().timestamp()));
    let recovered_agent = spawn_probe(&daemon).await;
    assert_eq!(
        pin(&daemon, &recovered_agent).account_key,
        "src-cliproxy-1",
        "once cooldown expires, the higher-priority Claude CLIProxy account takes new work"
    );
    daemon.shutdown();
}

#[cfg(target_os = "linux")]
mod local_login {
    use std::collections::{BTreeMap, HashMap};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use akort_daemon_kernel::login_files::LocalLoginCommand;
    use akort_daemon_routing::routing::accounts::{
        self, LocalLoginConfig, LocalLoginOutcome, LocalLoginStatus,
    };
    use akort_daemon_runtime::daemon::AkortDaemon;
    use akort_proto::v1;

    use super::common::{self, TestDir, clock, owner};
    use super::{add_source, managed_home, start_pending_move, wire_local, wire_meta};

    const SECRET: &str = "SECRET_OAUTH_TOKEN_NEVER_ECHO_999";
    const SAFE_VARS: [&str; 16] = [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XAUTHORITY",
        "DBUS_SESSION_BUS_ADDRESS",
        "BROWSER",
        "PATH",
        "LANG",
        "LC_ALL",
        "TERM",
        "TZ",
        "TMPDIR",
        "HOME",
        "CLAUDE_CONFIG_DIR",
        "PWD",
        "SHLVL",
        "_",
    ];
    const FORBIDDEN_VARS: [&str; 3] = ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "SSH_AUTH_SOCK"];

    fn configure(state: &Path, binary: &Path, args: &[&str], timeout: Duration) {
        let command = LocalLoginCommand {
            binary: binary.to_path_buf(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        };
        accounts::set_local_login_config(
            state,
            LocalLoginConfig {
                commands: BTreeMap::from([("claude".to_owned(), command)]),
                timeout,
            },
        );
    }

    async fn launch(daemon: &AkortDaemon, source_id: &str) -> v1::Receipt {
        let receipt = daemon
            .submit(
                &owner(),
                v1::LaunchLocalAccountLoginRequest {
                    meta: wire_meta(),
                    source_id: source_id.into(),
                    provider_key: "claude".into(),
                    login_profile: None,
                    callback_uri: None,
                    account_name: None,
                },
            )
            .await
            .expect("submit local login");
        common::assert_accepted(&receipt);
        receipt
    }

    async fn settled(daemon: &AkortDaemon, receipt: &v1::Receipt) -> LocalLoginStatus {
        let session = &receipt.result.as_ref().expect("login session ref").id;
        accounts::wait_local_login(daemon.state_dir(), session, Duration::from_secs(5))
            .await
            .unwrap_or_else(|| panic!("login {session} recorded no status"))
    }

    /// The fake CLI's view of its process: `argv`, `pwd`, `HOME`, `CLAUDE_CONFIG_DIR` and every env var name.
    struct Logged {
        fields: HashMap<String, String>,
        env: Vec<String>,
    }

    fn read_log(logs: &Path, home: &Path) -> Logged {
        let name = home.file_name().expect("home name").to_string_lossy();
        let text = std::fs::read_to_string(logs.join(format!("{name}.log")))
            .unwrap_or_else(|_| panic!("the fake CLI never ran in {}", home.display()));
        let mut fields = HashMap::new();
        let mut env = Vec::new();
        for line in text.lines() {
            let (key, value) = line.split_once('=').expect("log line");
            if key == "env" {
                env.push(value.to_owned());
            } else {
                fields.insert(key.to_owned(), value.to_owned());
            }
        }
        Logged { fields, env }
    }

    fn assert_isolated(logged: &Logged, home: &Path) {
        let shown = home.to_string_lossy();
        for field in ["home", "config", "pwd"] {
            assert_eq!(
                logged.fields.get(field).map(String::as_str),
                Some(&*shown),
                "{field} is the isolated home"
            );
        }
        assert_eq!(
            logged.fields.get("argv").map(String::as_str),
            Some("auth login")
        );
        let leaked: Vec<_> = logged
            .env
            .iter()
            .filter(|key| !SAFE_VARS.contains(&key.as_str()) && !key.starts_with("XDG_"))
            .collect();
        assert!(leaked.is_empty(), "the login CLI inherited {leaked:?}");
        for forbidden in FORBIDDEN_VARS {
            assert!(!logged.env.iter().any(|key| key == forbidden));
        }
    }

    fn assert_no_secret(receipt: &v1::Receipt, status: &LocalLoginStatus) {
        assert!(!format!("{receipt:?}").contains(SECRET));
        assert!(!format!("{status:?}").contains(SECRET));
    }

    /// Dead or a zombie awaiting its reaper: either way it holds no fd and runs nothing.
    fn process_gone(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        }
    }

    #[tokio::test]
    async fn p1_6_launch_local_account_login_spawns_in_isolated_home_with_sanitized_env() {
        let dir = TestDir::new("r5-p1-6-login");
        let state = dir.path().to_path_buf();
        let tools = TestDir::new("r5-p1-6-tools");
        let logs = tools.path().join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let daemon = common::open_plain(&dir, "env-local", clock());

        let login_cli = tools.path().join("fake-claude-login");
        common::write_program(
            &login_cli,
            format!(
                r#"#!/bin/sh
log="{logs}/$(basename "$HOME").log"
{{
  printf 'argv=%s\n' "$*"
  printf 'pwd=%s\n' "$(pwd)"
  printf 'home=%s\n' "$HOME"
  printf 'config=%s\n' "$CLAUDE_CONFIG_DIR"
  env | while IFS='=' read -r key _; do printf 'env=%s\n' "$key"; done
}} > "$log"
umask 077
printf '{{"claudeAiOauth":{{"accessToken":"fake-login"}}}}' > "$CLAUDE_CONFIG_DIR/.credentials.json"
echo "{SECRET}"
echo "{SECRET}" >&2
exit 0
"#,
                logs = logs.display()
            ),
        );
        configure(
            daemon.state_dir(),
            &login_cli,
            &["auth", "login"],
            Duration::from_secs(5),
        );

        let added = add_source(
            &daemon,
            wire_local(&state, "src-login-1", "up-login", 0, "Login Source"),
        )
        .await;
        common::assert_accepted(&added);
        let home = managed_home(&state, "src-login-1").canonicalize().unwrap();

        let relogin = launch(&daemon, "src-login-1").await;
        let status = settled(&daemon, &relogin).await;
        assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);
        assert_eq!(status.source_id, "src-login-1");
        assert_eq!(status.isolated_home.canonicalize().unwrap(), home);
        assert_isolated(
            &read_log(&logs, &status.isolated_home),
            &status.isolated_home,
        );
        assert_no_secret(&relogin, &status);

        let fresh = launch(&daemon, "").await;
        let status = settled(&daemon, &fresh).await;
        assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);
        let session = fresh.result.as_ref().expect("login session ref").id.clone();
        let session_home = managed_home(&state, &session).canonicalize().unwrap();
        assert_eq!(status.isolated_home.canonicalize().unwrap(), session_home);
        assert_ne!(
            session_home, home,
            "a fresh login never reuses a source home"
        );
        assert_isolated(
            &read_log(&logs, &status.isolated_home),
            &status.isolated_home,
        );
        assert_no_secret(&fresh, &status);

        let fifo = tools.path().join("held");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        let pid_file = tools.path().join("sleep.pid");
        let hung_cli = tools.path().join("fake-claude-hung");
        common::write_program(
            &hung_cli,
            format!(
                "#!/bin/sh\nexec 3>\"{fifo}\"\nsleep 60 &\necho $! > \"{pids}\"\nwait\n",
                fifo = fifo.display(),
                pids = pid_file.display()
            ),
        );
        let reader_fifo: PathBuf = fifo.clone();
        let closed = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut held = std::fs::File::open(reader_fifo).unwrap();
            held.read_to_end(&mut Vec::new()).unwrap();
        });
        configure(
            daemon.state_dir(),
            &hung_cli,
            &["auth", "login"],
            Duration::from_millis(250),
        );
        let hung = launch(&daemon, "src-login-1").await;
        let status = settled(&daemon, &hung).await;
        assert_eq!(status.outcome, LocalLoginOutcome::TimedOut);
        tokio::time::timeout(Duration::from_secs(5), closed)
            .await
            .expect("every process holding the fifo died with the login's process group")
            .unwrap();
        let sleep_pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("the hung login recorded its child")
            .trim()
            .parse()
            .unwrap();
        assert!(
            process_gone(sleep_pid),
            "the timed-out login's child {sleep_pid} outlived its group"
        );

        accounts::clear_local_login_config(daemon.state_dir());
        daemon.shutdown();
    }

    fn counting_cli(tools: &Path) -> (PathBuf, PathBuf) {
        let launches = tools.join("launches");
        let cli = tools.join("fake-claude-counting");
        common::write_program(
            &cli,
            format!("#!/bin/sh\necho x >> \"{}\"\nexit 0\n", launches.display()),
        );
        (cli, launches)
    }

    fn launch_count(launches: &Path) -> usize {
        std::fs::read_to_string(launches).map_or(0, |text| text.lines().count())
    }

    #[tokio::test]
    async fn p1_1_replayed_login_request_keeps_its_status_and_spawns_once() {
        let dir = TestDir::new("r5-p1-1-replay");
        let tools = TestDir::new("r5-p1-1-tools");
        let daemon = common::open_plain(&dir, "env-local", clock());
        let (cli, launches) = counting_cli(tools.path());
        configure(daemon.state_dir(), &cli, &[], Duration::from_secs(5));

        let request = v1::LaunchLocalAccountLoginRequest {
            meta: wire_meta(),
            source_id: String::new(),
            provider_key: "claude".into(),
            login_profile: None,
            callback_uri: None,
            account_name: None,
        };
        let first = daemon
            .submit(&owner(), request.clone())
            .await
            .expect("submit login");
        common::assert_accepted(&first);
        let status = settled(&daemon, &first).await;
        assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);
        assert_eq!(launch_count(&launches), 1);

        let replay = daemon
            .submit(&owner(), request)
            .await
            .expect("replay login");
        assert_eq!(
            replay.result, first.result,
            "the replay returns the same receipt"
        );
        assert_eq!(replay.phase, first.phase);
        daemon
            .host(|_| Ok(()))
            .await
            .expect("barrier")
            .expect("barrier");
        let session = &first.result.as_ref().expect("login session ref").id;
        assert_eq!(
            accounts::local_login_status(daemon.state_dir(), session).map(|s| s.outcome),
            Some(LocalLoginOutcome::Succeeded),
            "a replay never resets a settled login to Running"
        );
        assert_eq!(launch_count(&launches), 1, "a replay spawns no second CLI");

        accounts::clear_local_login_config(daemon.state_dir());
        daemon.shutdown();
    }

    #[tokio::test]
    async fn p1_2_relogin_refuses_tampered_home_and_pending_move_without_spawning() {
        let dir = TestDir::new("r5-p1-2-relogin");
        let state = dir.path().to_path_buf();
        let tools = TestDir::new("r5-p1-2-tools");
        let daemon = common::open_plain(&dir, "env-local", clock());
        let (cli, launches) = counting_cli(tools.path());
        configure(daemon.state_dir(), &cli, &[], Duration::from_secs(5));
        for id in ["src-tampered", "src-moving"] {
            let added =
                add_source(&daemon, wire_local(&state, id, &format!("up-{id}"), 0, id)).await;
            common::assert_accepted(&added);
        }

        let home = managed_home(&state, "src-tampered");
        let elsewhere = state.join("not-a-managed-home");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::remove_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &home).unwrap();
        let tampered = launch(&daemon, "src-tampered").await;
        assert_eq!(
            settled(&daemon, &tampered).await.outcome,
            LocalLoginOutcome::Refused {
                reason: "local home failed isolation or pin check".into()
            }
        );
        assert!(
            std::fs::symlink_metadata(&home).unwrap().is_symlink(),
            "a refused relogin never recreates the home"
        );

        start_pending_move(&daemon, "src-moving").await;
        let moving = launch(&daemon, "src-moving").await;
        assert_eq!(
            settled(&daemon, &moving).await.outcome,
            LocalLoginOutcome::Refused {
                reason: "account source has a pending move".into()
            }
        );
        assert_eq!(
            launch_count(&launches),
            0,
            "a refused relogin spawns no CLI"
        );

        accounts::clear_local_login_config(daemon.state_dir());
        daemon.shutdown();
    }
}
