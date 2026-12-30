//! A Send never hangs unpinned: it pins the thread, waits for a route already on its way, or is refused whole.

use std::sync::Arc;

use akort_daemon_kernel::error::{ACCOUNT_HOME_REASON, NO_ROUTE_REASON};
use akort_daemon_kernel::storage::Tx;
use akort_daemon_mission::harness::session_store as store;
use akort_daemon_routing::routing::{accounts, governance};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::{self, SendDeliveryMode as Mode};

use super::chat_ux_trio_r2_recheck::{Rig, mk_mission, stage, tgt};
use crate::common::{
    self, TestDir, assert_accepted, assert_rejected, clock, count, entity, meta, owner,
};

pub(crate) async fn host(d: &AkortDaemon, write: impl FnOnce(&mut Tx) + Send + 'static) {
    d.host(move |tx| {
        write(tx);
        Ok(())
    })
    .await
    .unwrap()
    .unwrap();
}

/// Leaves exactly `keys` connected.
pub(crate) async fn connect_only(d: &AkortDaemon, keys: &'static [&'static str]) {
    host(d, move |tx| {
        let harnesses: Vec<_> = tx.rows::<v1::Harness>().values().cloned().collect();
        for mut harness in harnesses {
            harness.connection = Some(match keys.contains(&harness.harness_key.as_str()) {
                true => v1::HarnessConnection::Connected as i32,
                false => v1::HarnessConnection::Available as i32,
            });
            tx.put(harness);
        }
    })
    .await;
}

/// Replaces `harness`'s models with `models`.
pub(crate) async fn list_models(
    d: &AkortDaemon,
    harness: &'static str,
    models: &'static [&'static str],
) {
    host(d, move |tx| {
        let old: Vec<_> = tx
            .rows::<v1::Model>()
            .iter()
            .filter(|(_, model)| model.harness_key == harness)
            .map(|(key, model)| (key.clone(), model.clone()))
            .collect();
        for (key, _) in &old {
            tx.remove::<v1::Model>(key);
        }
        for model_key in models {
            tx.put(v1::Model {
                r#ref: Some(tx.make_ref("models", &format!("{harness}:{model_key}"), 1)),
                harness_key: harness.into(),
                model_key: (*model_key).into(),
                host_environment_id: String::new(),
                discovered_at: Some(akort_daemon_kernel::clock::ts(tx.now)),
                ..Default::default()
            });
        }
    })
    .await;
}

pub(crate) struct Thread {
    pub(crate) agent: String,
    pub(crate) thread: String,
    pub(crate) mission: String,
    pub(crate) target: v1::Target,
}

pub(crate) async fn create(d: &AkortDaemon) -> Thread {
    let (mission, agent, thread) = mk_mission(d, "New thread").await;
    let target = tgt(&mission, &thread, &agent);
    Thread {
        agent,
        thread,
        mission,
        target,
    }
}

pub(crate) async fn create_unpinned(d: &AkortDaemon) -> Thread {
    connect_only(d, &[]).await;
    let thread = create(d).await;
    assert_eq!(route_of(d, &thread.agent), None);
    thread
}

pub(crate) async fn send(
    d: &AkortDaemon,
    thread: &Thread,
    mode: Option<Mode>,
    fresh_context: bool,
) -> v1::Receipt {
    send_text(d, thread, "hello", mode, fresh_context).await
}

pub(crate) async fn send_text(
    d: &AkortDaemon,
    thread: &Thread,
    text: &str,
    mode: Option<Mode>,
    fresh_context: bool,
) -> v1::Receipt {
    let message_ref = Some(stage(d, &thread.target, text).await);
    let request = v1::SendRequest {
        meta: meta(thread.target.clone(), 0),
        message_ref,
        delivery_mode: mode.map(|mode| mode as i32),
        fresh_context,
        ..Default::default()
    };
    d.submit(&owner(), request).await.unwrap()
}

pub(crate) fn reason(receipt: &v1::Receipt) -> &str {
    let issue = receipt.issue.as_ref().expect("issue");
    &issue.provider.as_ref().expect("reason").reason_code
}

pub(crate) fn route_of(d: &AkortDaemon, agent: &str) -> Option<(String, String)> {
    d.read(|s| {
        let route = s.get::<v1::Pin>(agent)?.route.clone()?;
        Some((route.harness_key, route.model_key))
    })
}

pub(crate) fn on(harness: &str, model: &str) -> Option<(String, String)> {
    Some((harness.into(), model.into()))
}

pub(crate) fn markers(d: &AkortDaemon, thread: &str) -> Vec<String> {
    let rows = d.transcript_rows(thread).expect("rows");
    let labels = rows.iter().filter_map(|item| match &item.body {
        Some(v1::transcript_item::Body::Marker(marker)) => Some(marker.label.clone()),
        _ => None,
    });
    labels.collect()
}

pub(crate) async fn forget_policies(d: &AkortDaemon) {
    host(d, |tx| {
        let keys: Vec<_> = tx.rows::<v1::FallbackPolicy>().keys().cloned().collect();
        for key in keys {
            tx.remove::<v1::FallbackPolicy>(&key);
        }
    })
    .await;
}

#[tokio::test]
async fn create_pins_by_catalogue_order_then_preferred_models() {
    let dir = TestDir::new("auto-pin-order");
    let d = common::open_seeded(&dir, clock());
    forget_policies(&d).await;
    let claude: &[&str] = &["a-first-by-name", "claude-sonnet-5-5", "claude-opus-5-5"];
    list_models(&d, ids::HARNESS_CLAUDE, claude).await;
    let codex: &[&str] = &["gpt-6.3-astra", "gpt-6-luna", "gpt-6.1-sol"];
    list_models(&d, ids::HARNESS_CODEX, codex).await;

    connect_only(
        &d,
        &[
            ids::HARNESS_CODEX,
            ids::HARNESS_CLAUDE,
            ids::HARNESS_ANTIGRAVITY,
        ],
    )
    .await;
    let both = create(&d).await;
    assert_eq!(route_of(&d, &both.agent), on("claude", "claude-opus-5-5"));
    connect_only(&d, &[ids::HARNESS_CODEX]).await;
    let codex = create(&d).await;
    assert_eq!(route_of(&d, &codex.agent), on("codex", "gpt-6.1-sol"));

    host(&d, |tx| {
        let preferred: Vec<_> = tx
            .rows::<v1::Model>()
            .values()
            .filter(|model| model.model_key == "gpt-6.1-sol")
            .cloned()
            .collect();
        for mut model in preferred {
            model.host_environment_id = "env-elsewhere".into();
            tx.put(model);
        }
    })
    .await;
    let local = create(&d).await;
    assert_eq!(route_of(&d, &local.agent), on("codex", "gpt-6-luna"));
}

#[tokio::test]
async fn a_newer_opus_than_any_preferred_model_is_picked_before_fable() {
    let dir = TestDir::new("auto-pin-newer");
    let d = common::open_seeded(&dir, clock());
    forget_policies(&d).await;
    connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
    let live = &["claude-fable-5-2", "claude-haiku-5-5", "claude-opus-5-7"];
    list_models(&d, ids::HARNESS_CLAUDE, live).await;
    let thread = create(&d).await;
    assert_eq!(route_of(&d, &thread.agent), on("claude", "claude-opus-5-7"));
}

#[tokio::test]
async fn a_scarce_model_is_never_auto_picked() {
    let dir = TestDir::new("auto-pin-scarce");
    let d = common::open_seeded(&dir, clock());
    forget_policies(&d).await;
    list_models(
        &d,
        ids::HARNESS_CODEX,
        &["gpt-6.3-astra", "openai/gpt-6.3-astra"],
    )
    .await;
    let thread = create_unpinned(&d).await;
    let agent = thread.agent.clone();
    host(&d, move |tx| {
        let migrated = store::MigratedThreadMeta {
            source_flavor: "t3code".into(),
            source_thread_id: "src".into(),
            source_provider: Some("codex".into()),
            source_model: Some("gpt-6.3-astra".into()),
            native_session_id: None,
            imported_through_ordinal: 1,
        };
        store::write_migrated_thread_meta(tx.sql(), &agent, &migrated).unwrap();
    })
    .await;

    connect_only(&d, &[ids::HARNESS_CODEX]).await;
    let refused = send(&d, &thread, None, false).await;
    assert_rejected(&refused, v1::IssueCode::GateBlocked);
    assert_eq!(reason(&refused), NO_ROUTE_REASON);

    list_models(&d, ids::HARNESS_CODEX, &["gpt-6.3-astra", "gpt-6-luna"]).await;
    assert_accepted(&send(&d, &thread, None, false).await);
    assert_eq!(route_of(&d, &thread.agent), on("codex", "gpt-6-luna"));
}

#[tokio::test]
async fn a_send_with_no_route_is_refused_and_writes_nothing_unless_it_queues() {
    let dir = TestDir::new("auto-pin-refused");
    let d = common::open_seeded(&dir, clock());
    let thread = create_unpinned(&d).await;
    let facts = |d: &AkortDaemon| {
        let (queue, reserved, agent, route_events) = d.read(|s| {
            (
                s.rows::<v1::QueueItem>().len(),
                s.internal.missions[&thread.mission].auto_title_reserved,
                s.internal.agents[&thread.agent].clone(),
                s.rows::<v1::RouteEvent>().len(),
            )
        });
        let transcript = d.transcript_rows(&thread.thread).expect("rows").len();
        let outbox = count(d, "SELECT COUNT(*) FROM outbox");
        (queue, reserved, agent, route_events, transcript, outbox)
    };
    let before = facts(&d);
    for mode in [None, Some(Mode::Auto), Some(Mode::Restart)] {
        let refused = send(&d, &thread, mode, true).await;
        assert_rejected(&refused, v1::IssueCode::GateBlocked);
        assert_eq!(reason(&refused), NO_ROUTE_REASON, "{mode:?}");
        assert_eq!(facts(&d), before, "{mode:?}");
    }
    let kept = send(&d, &thread, Some(Mode::Queue), false).await;
    assert_accepted(&kept);
    assert_eq!(reason(&kept), NO_ROUTE_REASON);
    let id = kept.result.expect("queue item").id;
    let item = d.read(|s| s.get::<v1::QueueItem>(&id).cloned().unwrap());
    assert!(!item.held && item.claim_id.is_none());

    connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
    assert_accepted(&send(&d, &thread, Some(Mode::Auto), false).await);
    assert!(route_of(&d, &thread.agent).is_some());
}

#[tokio::test]
async fn a_denied_model_leaves_a_thread_that_can_still_send() {
    let dir = TestDir::new("auto-pin-denied");
    let d = common::open_seeded(&dir, clock());
    let thread = create_unpinned(&d).await;
    let agent = thread.agent.clone();
    host(&d, move |tx| {
        let mut row = tx.get::<v1::Agent>(&agent).cloned().unwrap();
        row.state = Some(v1::AgentState::Queued as i32);
        tx.put(row);
    })
    .await;
    connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
    assert_accepted(&send(&d, &thread, Some(Mode::Auto), false).await);
    let rig = Rig::new(&d);
    rig.drain().await;
    assert_eq!(rig.1.delivered_turns().len(), 1);
}

#[tokio::test]
async fn an_unroutable_promotion_holds_the_item_and_lets_the_command_stand() {
    let dir = TestDir::new("auto-pin-promotion");
    let d = common::open_seeded(&dir, clock());
    let thread = create_unpinned(&d).await;
    let message = stage(&d, &thread.target, "queued").await;
    let (thread_id, message) = (thread.thread.clone(), Some(message));
    host(&d, move |tx| {
        tx.put(v1::QueueItem {
            r#ref: Some(tx.make_ref("queue", "q-1", 1)),
            thread_id,
            order_key: "q1".into(),
            message_ref: message,
            held: true,
            ..Default::default()
        });
        let queued = &mut tx.internal().queued_send_meta;
        queued.insert("q-1".into(), Default::default());
    })
    .await;
    let unhold = |revision| v1::EditQueueRequest {
        meta: meta(entity("q-1"), revision),
        item_id: "q-1".into(),
        edit: Some(v1::edit_queue_request::Edit::SetHeld(false)),
        ..Default::default()
    };
    let receipt = d.submit(&owner(), unhold(1)).await.unwrap();
    assert_accepted(&receipt);
    let item = d.read(|s| s.get::<v1::QueueItem>("q-1").cloned().unwrap());
    assert!(item.held && item.claim_id.is_none());
    assert_eq!(receipt.result, item.r#ref, "the receipt names the held row");
    let expected = format!("Not delivered: {NO_ROUTE_REASON}");
    assert_eq!(markers(&d, &thread.thread), [expected]);

    connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
    let revision = item.r#ref.unwrap().revision;
    assert_accepted(&d.submit(&owner(), unhold(revision)).await.unwrap());
    let item = d.read(|s| s.get::<v1::QueueItem>("q-1").cloned().unwrap());
    assert!(item.claim_id.is_some(), "the retry is dispatched");
}

#[tokio::test]
async fn a_hold_stands_when_its_marker_cannot_be_written() {
    let dir = TestDir::new("auto-pin-no-marker");
    let d = common::open_seeded(&dir, clock());
    let thread = create_unpinned(&d).await;
    let thread_id = thread.thread.clone();
    host(&d, move |tx| {
        tx.put(v1::QueueItem {
            r#ref: Some(tx.make_ref("queue", "q-1", 1)),
            thread_id,
            order_key: "q1".into(),
            text_preview: "queued".into(),
            held: true,
            ..Default::default()
        });
        let queued = &mut tx.internal().queued_send_meta;
        queued.insert("q-1".into(), Default::default());
    })
    .await;
    host(&d, |tx| {
        let renamed = "ALTER TABLE transcript_items RENAME TO transcript_gone";
        tx.sql().execute_batch(renamed).unwrap();
    })
    .await;
    let unhold = v1::EditQueueRequest {
        meta: meta(entity("q-1"), 1),
        item_id: "q-1".into(),
        edit: Some(v1::edit_queue_request::Edit::SetHeld(false)),
        ..Default::default()
    };
    let receipt = d.submit(&owner(), unhold).await.unwrap();
    assert_accepted(&receipt);
    let item = d.read(|s| s.get::<v1::QueueItem>("q-1").cloned().unwrap());
    assert!(item.held);
    assert_eq!(receipt.result, item.r#ref);
}

#[tokio::test]
async fn a_route_dispatch_would_refuse_is_never_pinned() {
    let dir = TestDir::new("auto-pin-governed");
    let d = common::open_seeded(&dir, clock());
    forget_policies(&d).await;
    let models: &[&str] = &["claude-opus-5-5", "claude-sonnet-5-5"];
    list_models(&d, ids::HARNESS_CLAUDE, models).await;
    connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
    host(&d, |tx| {
        // The best seeded Claude account has 88% left.
        let floor = Some(95);
        governance::put_policy(tx.sql(), "coordinator", "claude-opus-5-5", false, floor, 0)
            .unwrap();
        tx.put(v1::FallbackPolicy {
            r#ref: Some(tx.make_ref("policies", "policy-effort", 1)),
            scope: Some(v1::fallback_policy::Scope::RoleKey("coordinator".into())),
            primary: Some(v1::RouteTarget {
                environment_id: tx.env.to_owned(),
                harness_key: ids::HARNESS_CLAUDE.into(),
                model_key: "claude-haiku-5-5".into(),
                pool_key: ids::POOL_CLAUDE.into(),
                effort_key: Some("high".into()),
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            }),
            ..Default::default()
        });
    })
    .await;
    let thread = create(&d).await;
    assert_eq!(
        route_of(&d, &thread.agent),
        on("claude", "claude-sonnet-5-5")
    );
    assert_accepted(&send(&d, &thread, None, false).await);
    let rig = Rig::new(&d);
    rig.drain().await;
    assert_eq!(rig.1.delivered_turns().len(), 1);
}

/// Sends, then takes the pin away; `keep_origin` keeps the recorded fence, else the send is fenced to the unpinned agent.
async fn strand_send(d: &Arc<AkortDaemon>, keep_origin: bool) -> Thread {
    connect_only(d, &[ids::HARNESS_CLAUDE]).await;
    let thread = create(d).await;
    assert_accepted(&send(d, &thread, None, false).await);
    let agent = thread.agent.clone();
    host(d, move |tx| {
        tx.remove::<v1::Pin>(&agent);
        if !keep_origin {
            let unpinned = akort_daemon_mission::harness::session_store::turn_fence(tx, &agent);
            let changed = tx.sql().execute(
                "UPDATE outbox SET payload = CAST(json_set(CAST(payload AS TEXT), '$.origin', json(?2)) AS BLOB)
                 WHERE kind = 'send_agent' AND target_id = ?1",
                [&agent, &serde_json::to_string(&unpinned).unwrap()],
            );
            assert_eq!(changed.unwrap(), 1);
        }
    })
    .await;
    thread
}

#[tokio::test]
async fn an_accepted_send_that_cannot_run_says_so_once_and_the_thread_goes_on() {
    let dir = TestDir::new("auto-pin-marker");
    let d = common::open_seeded(&dir, clock());
    let thread = strand_send(&d, false).await;
    let rig = Rig::new(&d);
    for _ in 0..2 {
        d.drain_agent_outbox_gated(&rig.4, rig.2.clone())
            .await
            .unwrap();
    }
    let expected = format!("Not delivered: {NO_ROUTE_REASON}");
    assert_eq!(markers(&d, &thread.thread), [expected]);
    let state = d.read(|s| s.get::<v1::Agent>(&thread.agent).unwrap().state);
    assert_eq!(state, Some(v1::AgentState::Waiting as i32));

    assert_accepted(&send(&d, &thread, None, false).await);
    rig.drain().await;
    assert_eq!(rig.1.delivered_turns().len(), 1);
}

#[tokio::test]
async fn a_send_closed_as_stale_says_so_in_the_thread() {
    let dir = TestDir::new("auto-pin-stale");
    let d = common::open_seeded(&dir, clock());
    let thread = strand_send(&d, true).await;
    let rig = Rig::new(&d);
    d.drain_agent_outbox_gated(&rig.4, rig.2.clone())
        .await
        .unwrap();
    let labels = markers(&d, &thread.thread);
    assert_eq!(labels.len(), 1, "{labels:?}");
    assert!(labels[0].starts_with("Not delivered: The thread moved on"));
}

/// Leaves `local-1` the only Claude account, with each pinned level's `st_dev` replaced by `dev(level, st_dev)`.
#[cfg(unix)]
async fn one_local_account(
    d: &AkortDaemon,
    dir: &TestDir,
    dev: fn(usize, i64) -> i64,
) -> std::path::PathBuf {
    use std::os::unix::fs::MetadataExt;
    connect_only(d, &[ids::HARNESS_CLAUDE]).await;
    let state = dir.path().canonicalize().unwrap();
    let home = state.join("accounts").join("claude").join("local-1");
    let mut private = std::fs::DirBuilder::new();
    std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
    private.recursive(true).create(&home).unwrap();
    let home_path = home.to_str().unwrap().to_owned();
    host(d, move |tx| {
        for key in [ids::ACCOUNT_CLAUDE_TEAM, ids::ACCOUNT_CLAUDE_MAX] {
            let mut seeded = tx.get::<v1::Account>(key).cloned().unwrap();
            seeded.status = Some(v1::AccountLifecycleStatus::AccountStatusDisabled as i32);
            tx.put(seeded);
        }
        let mut chain: Vec<(i64, i64)> = std::path::Path::new(&home_path)
            .ancestors()
            .take(4)
            .map(|level| {
                let meta = std::fs::metadata(level).unwrap();
                (meta.dev() as i64, meta.ino() as i64)
            })
            .collect();
        chain.reverse();
        for (level, pin) in chain.iter_mut().enumerate() {
            pin.0 = dev(level, pin.0);
        }
        let (home_dev, home_ino) = *chain.last().unwrap();
        let inserted = tx.sql().execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, generation, created_at_ms, updated_at_ms,
               home_dev, home_ino, home_chain_pins)
             VALUES ('local-1', 'claude', 'org-1', 'local', 0, 1, 'local_harness', ?1, 1, 1, 1,
               ?2, ?3, ?4)",
            (
                &home_path,
                home_dev,
                home_ino,
                serde_json::to_string(&chain).unwrap(),
            ),
        );
        assert_eq!(inserted.unwrap(), 1);
        let row = accounts::get(tx.sql(), "local-1").unwrap().unwrap();
        accounts::sync_routable_account_in_tx(tx, &row);
    })
    .await;
    home
}

#[cfg(unix)]
#[tokio::test]
async fn a_send_still_runs_after_a_reboot_renumbered_the_filesystem_of_the_account_home() {
    let dir = TestDir::new("auto-pin-reboot");
    let d = common::open_seeded(&dir, clock());
    let thread = create_unpinned(&d).await;
    one_local_account(&d, &dir, |_, dev| dev ^ 1).await;
    assert_accepted(&send(&d, &thread, None, false).await);
    let account = d.read(|s| s.get::<v1::Pin>(&thread.agent).unwrap().account_key.clone());
    assert_eq!(account, "local-1");
    let rig = Rig::new(&d);
    rig.drain().await;
    assert_eq!(rig.1.delivered_turns().len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn a_send_refused_over_the_account_home_says_so() {
    let dir = TestDir::new("auto-pin-home-mount");
    let d = common::open_seeded(&dir, clock());
    let thread = create_unpinned(&d).await;
    let home = one_local_account(
        &d,
        &dir,
        |level, dev| if level == 3 { dev ^ 1 } else { dev },
    );
    let home = home.await;
    let refused = send(&d, &thread, None, false).await;
    assert_rejected(&refused, v1::IssueCode::GateBlocked);
    assert_eq!(reason(&refused), ACCOUNT_HOME_REASON);
    assert_eq!(route_of(&d, &thread.agent), None);

    std::fs::remove_dir(&home).unwrap();
    let refused = send(&d, &thread, None, false).await;
    assert_eq!(reason(&refused), ACCOUNT_HOME_REASON);
}
