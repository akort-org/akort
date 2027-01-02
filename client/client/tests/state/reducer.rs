use akort_client::identity::{ChannelBinding, DeviceKeys};
use akort_client::v1::client_frame::Frame as Out;
use akort_client::v1::server_frame::Frame as In;
use akort_client::{
    Collection, DeviceSigner, InterestPhase, InterestSpec, InterestTable, SyncAction,
    subscribe_request_digest, subscribe_scope_digest, v1,
};
use akort_mesh::canon::{self, DestinationBinding};
use prost::Message;
use std::collections::BTreeMap;
use std::sync::Arc;

mod action_prompts;
mod fixes;
mod projections;
mod proofs;
mod wave4_budgets;
mod wave4_deltas;
mod wave4_rows;

const ENV: &str = "env-local";

fn spec(id: &str) -> InterestSpec {
    InterestSpec {
        interest_id: id.to_owned(),
        collection: Collection::All,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    }
}

fn ready(id: &str, generation: u64, cut: u64) -> v1::ServerFrame {
    v1::ServerFrame {
        frame: Some(In::Ready(v1::SubscribeReady {
            interest_id: id.into(),
            generation,
            snapshot_cursor: cut,
            stream_epoch: "epoch-1".into(),
        })),
    }
}

fn delta(id: &str, generation: u64, cursor: u64) -> v1::ServerFrame {
    v1::ServerFrame {
        frame: Some(In::Delta(v1::DeltaFrame {
            cursor,
            interest_id: id.into(),
            generation,
            event: Some(v1::Event {
                event_id: format!("evt-{cursor}"),
                client_request_id: None,
                change: None,
            }),
        })),
    }
}

fn caught_up(id: &str, generation: u64, cursor: u64) -> v1::ServerFrame {
    v1::ServerFrame {
        frame: Some(In::CaughtUp(v1::CaughtUpFrame {
            interest_id: id.into(),
            generation,
            cursor,
        })),
    }
}

fn gap(id: &str, generation: u64, from: u64, to: u64) -> v1::ServerFrame {
    v1::ServerFrame {
        frame: Some(In::Gap(v1::GapFrame {
            interest_id: id.into(),
            generation,
            from_cursor: from,
            to_cursor: to,
            reason: "expired".into(),
        })),
    }
}

fn subscribe(frame: &v1::ClientFrame) -> &v1::SubscribeRequest {
    match &frame.frame {
        Some(Out::Subscribe(s)) => s,
        other => panic!("expected subscribe, got {other:?}"),
    }
}

fn ack(frame: Option<v1::ClientFrame>) -> v1::AckFrame {
    match frame.and_then(|f| f.frame) {
        Some(Out::Ack(a)) => a,
        other => panic!("expected ack, got {other:?}"),
    }
}

/// Applies every `Apply` action and returns the acknowledgments the store would send.
fn apply(table: &mut InterestTable, actions: Vec<SyncAction>) -> Vec<v1::AckFrame> {
    actions
        .into_iter()
        .filter_map(|action| match action {
            SyncAction::Apply {
                interest_id,
                generation,
                cursor,
                ..
            } => {
                table.applied(&interest_id, generation, cursor);
                table.committed(&interest_id, generation, cursor)
            }
            _ => None,
        })
        .map(|f| ack(Some(f)))
        .collect()
}

fn phase(table: &InterestTable, id: &str) -> InterestPhase {
    table
        .statuses()
        .into_iter()
        .find(|s| s.interest_id == id)
        .unwrap()
        .phase
}

#[test]
fn overlapping_interests_survive_delayed_snapshot_reconnect_and_retired_frames() {
    let mut t = InterestTable::new(ENV);
    let a1 = t.subscribe(spec("A"));
    let b1 = t.subscribe(spec("B"));
    assert_eq!(
        (subscribe(&a1).generation, subscribe(&b1).generation),
        (1, 1)
    );
    assert_eq!(subscribe(&a1).after_cursor, None);

    assert!(matches!(
        t.on_frame(ready("A", 1, 10)).as_slice(),
        [SyncAction::LoadSnapshot { cut: 10, .. }]
    ));
    assert!(matches!(
        t.on_frame(ready("B", 1, 10)).as_slice(),
        [SyncAction::LoadSnapshot { cut: 10, .. }]
    ));

    let installed = t.snapshot_installed("A", 1).unwrap();
    assert_eq!(
        apply(&mut t, vec![installed])
            .iter()
            .map(|a| a.cursor)
            .collect::<Vec<_>>(),
        [10]
    );

    let shared_a = t.on_frame(delta("A", 1, 11));
    assert_eq!(
        apply(&mut t, shared_a)[0].cursor,
        11,
        "A applies and acknowledges while B loads"
    );
    assert!(
        t.on_frame(delta("B", 1, 11)).is_empty(),
        "B buffers without acknowledging"
    );
    assert!(
        t.committed("B", 1, 11).is_none(),
        "never acknowledge a loading interest"
    );
    assert_eq!(phase(&t, "B"), InterestPhase::Loading);

    let frames = t.reconnect();
    let a2 = frames
        .iter()
        .map(subscribe)
        .find(|s| s.interest_id == "A")
        .unwrap()
        .clone();
    let b2 = frames
        .iter()
        .map(subscribe)
        .find(|s| s.interest_id == "B")
        .unwrap()
        .clone();
    assert_eq!(
        (a2.generation, a2.after_cursor),
        (2, Some(11)),
        "A resumes from its own cursor"
    );
    assert_eq!(
        (b2.generation, b2.after_cursor),
        (2, None),
        "B restarts at a fresh cut"
    );

    let dropped = t.dropped_retired();
    assert!(
        t.snapshot_installed("B", 1).is_none(),
        "retired snapshot is discarded"
    );
    assert!(t.on_frame(delta("B", 1, 12)).is_empty());
    assert!(t.on_frame(ready("B", 1, 12)).is_empty());
    assert!(
        t.committed("A", 1, 12).is_none(),
        "retired acknowledgment dropped"
    );
    assert!(t.dropped_retired() >= dropped + 3);

    assert!(
        t.on_frame(ready("A", 2, 11)).is_empty(),
        "echoed cut needs no snapshot"
    );
    assert_eq!(phase(&t, "A"), InterestPhase::Live);
    let a_next = t.on_frame(delta("A", 2, 12));
    assert_eq!(
        apply(&mut t, a_next)[0].cursor,
        12,
        "A keeps advancing before B is released"
    );

    assert!(matches!(
        t.on_frame(ready("B", 2, 12)).as_slice(),
        [SyncAction::LoadSnapshot {
            cut: 12,
            generation: 2,
            ..
        }]
    ));
    assert!(t.on_frame(delta("B", 2, 12)).is_empty());
    assert!(t.on_frame(delta("B", 2, 13)).is_empty());
    assert!(t.on_frame(delta("B", 2, 13)).is_empty());
    assert!(t.on_frame(caught_up("B", 2, 14)).is_empty());
    let drained = t.snapshot_installed("B", 2).unwrap();
    let SyncAction::Apply { cursor, events, .. } = &drained else {
        panic!("apply")
    };
    assert_eq!(
        (*cursor, events.len()),
        (14, 1),
        "only new-generation deltas after the cut, deduplicated"
    );
    assert_eq!(
        apply(&mut t, vec![drained])[0],
        v1::AckFrame {
            cursor: 14,
            interest_id: "B".into(),
            generation: 2
        }
    );
}

#[test]
fn live_deltas_dedupe_and_caught_up_certifies_progress() {
    let mut t = InterestTable::new(ENV);
    t.subscribe(spec("A"));
    t.on_frame(ready("A", 1, 5));
    let installed = t.snapshot_installed("A", 1).unwrap();
    apply(&mut t, vec![installed]);
    let first = t.on_frame(delta("A", 1, 9));
    assert_eq!(apply(&mut t, first).len(), 1);
    assert!(t.on_frame(delta("A", 1, 9)).is_empty(), "duplicate cursor");
    assert!(t.on_frame(delta("A", 1, 7)).is_empty(), "older cursor");
    let certify = t.on_frame(caught_up("A", 1, 20));
    assert_eq!(
        apply(&mut t, certify)[0].cursor,
        20,
        "sparse filtered positions are valid"
    );
    assert!(t.on_frame(caught_up("A", 1, 20)).is_empty());
}

#[test]
fn gap_rebases_only_that_interest() {
    let mut t = InterestTable::new(ENV);
    t.subscribe(spec("A"));
    t.subscribe(spec("B"));
    for id in ["A", "B"] {
        t.on_frame(ready(id, 1, 3));
        let installed = t.snapshot_installed(id, 1).unwrap();
        apply(&mut t, vec![installed]);
    }
    let actions = t.on_frame(gap("A", 1, 3, 40));
    let [SyncAction::Send(frame)] = actions.as_slice() else {
        panic!("resubscribe")
    };
    let s = subscribe(frame);
    assert_eq!(
        (s.interest_id.as_str(), s.generation, s.after_cursor),
        ("A", 2, None)
    );
    assert!(t.on_frame(delta("A", 1, 41)).is_empty());
    let b = t.on_frame(delta("B", 1, 41));
    assert_eq!(apply(&mut t, b)[0].cursor, 41, "B is unaffected");
}

#[test]
fn buffer_overflow_resumes_after_the_load_and_epoch_change_forces_fresh_cuts() {
    let mut t = InterestTable::new(ENV).with_buffer_budget(64);
    t.subscribe(spec("A"));
    t.on_frame(ready("A", 1, 1));
    for cursor in 2..20 {
        assert!(
            t.on_frame(delta("A", 1, cursor)).is_empty(),
            "an overflow never restarts the load"
        );
    }
    let installed = t.snapshot_installed("A", 1).unwrap();
    let kept = apply(&mut t, vec![installed])[0].cursor;
    assert!((1..19).contains(&kept), "per-interest byte budget enforced");
    let resume = t.resume_after_overflow("A", 1).unwrap();
    assert_eq!(
        (
            subscribe(&resume).generation,
            subscribe(&resume).after_cursor
        ),
        (2, Some(kept))
    );

    let mut t = InterestTable::new(ENV);
    t.observe_epoch("epoch-1");
    t.subscribe(spec("A"));
    t.on_frame(ready("A", 1, 4));
    let installed = t.snapshot_installed("A", 1).unwrap();
    apply(&mut t, vec![installed]);
    let resume = t.reconnect();
    assert_eq!(
        subscribe(&resume[0]).stream_epoch.as_deref(),
        Some("epoch-1")
    );
    t.on_frame(ready("A", 2, 4));
    t.observe_epoch("epoch-2");
    let fresh = t.reconnect();
    assert_eq!(
        subscribe(&fresh[0]).after_cursor,
        None,
        "replaced history restarts at a fresh cut"
    );
}

#[test]
fn close_retires_the_interest() {
    let mut t = InterestTable::new(ENV);
    t.subscribe(spec("A"));
    let close = t.close("A").unwrap();
    assert!(matches!(
        close.frame,
        Some(Out::Close(v1::Close { generation: 1, .. }))
    ));
    assert!(t.on_frame(ready("A", 1, 1)).is_empty());
    assert!(t.statuses().is_empty());
}

fn r(kind: &str, id: &str, revision: u64) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision,
        environment_id: ENV.to_owned(),
    })
}

fn route(harness: &str, model: &str, pool: &str) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: ENV.to_owned(),
        harness_key: harness.to_owned(),
        model_key: model.to_owned(),
        pool_key: pool.to_owned(),
        effort_key: None,
        execution_mode: None,
    }
}

struct Kept(Vec<(&'static str, usize, Arc<dyn std::any::Any + Send + Sync>)>);

impl Kept {
    fn ptrs(&self) -> Vec<(&'static str, usize)> {
        self.0.iter().map(|(name, ptr, _)| (*name, *ptr)).collect()
    }
}

fn arc_fingerprint(s: &akort_client::StoreSnapshot) -> Kept {
    fn keep<T: std::any::Any + Send + Sync>(
        items: &mut Vec<(&'static str, usize, Arc<dyn std::any::Any + Send + Sync>)>,
        name: &'static str,
        arc: &Arc<T>,
    ) {
        let clone: Arc<T> = arc.clone();
        let ptr = Arc::as_ptr(&clone) as *const () as usize;
        let clone: Arc<dyn std::any::Any + Send + Sync> = clone;
        items.push((name, ptr, clone));
    }
    let mut items = Vec::new();
    keep(&mut items, "interests", &s.interests);
    keep(&mut items, "projects", &s.projects);
    keep(&mut items, "missions", &s.missions);
    keep(&mut items, "agents", &s.agents);
    keep(&mut items, "waves", &s.waves);
    keep(&mut items, "queue", &s.queue);
    keep(&mut items, "transcript", &s.transcript);
    keep(&mut items, "requests", &s.requests);
    keep(&mut items, "plan_nodes", &s.plan_nodes);
    keep(&mut items, "plan_edges", &s.plan_edges);
    keep(&mut items, "findings", &s.findings);
    keep(&mut items, "lane_gates", &s.lane_gates);
    keep(&mut items, "roi_summaries", &s.roi_summaries);
    keep(&mut items, "file_locks", &s.file_locks);
    keep(&mut items, "prs", &s.prs);
    keep(&mut items, "pins", &s.pins);
    keep(&mut items, "accounts", &s.accounts);
    keep(&mut items, "quotas", &s.quotas);
    keep(&mut items, "harnesses", &s.harnesses);
    keep(&mut items, "models", &s.models);
    keep(&mut items, "pools", &s.pools);
    keep(&mut items, "route_events", &s.route_events);
    keep(&mut items, "policies", &s.policies);
    keep(&mut items, "usage_samples", &s.usage_samples);
    keep(&mut items, "environments", &s.environments);
    keep(&mut items, "connection_routes", &s.connection_routes);
    keep(&mut items, "recovery_batches", &s.recovery_batches);
    keep(&mut items, "recovery_leads", &s.recovery_leads);
    keep(&mut items, "recovery_outcomes", &s.recovery_outcomes);
    keep(&mut items, "dismissed_recoveries", &s.dismissed_recoveries);
    keep(&mut items, "receipts", &s.receipts);
    keep(&mut items, "pending", &s.pending);
    keep(&mut items, "sent", &s.sent);
    keep(&mut items, "drafts", &s.drafts);
    keep(&mut items, "stale", &s.stale);
    keep(&mut items, "account_sources", &s.account_sources);
    keep(
        &mut items,
        "model_approval_policies",
        &s.model_approval_policies,
    );
    keep(&mut items, "tab_bindings", &s.tab_bindings);
    keep(&mut items, "thread_read_grants", &s.thread_read_grants);
    keep(&mut items, "plan_adoptions", &s.plan_adoptions);
    keep(&mut items, "design_gates", &s.design_gates);
    keep(&mut items, "design_artifacts", &s.design_artifacts);
    if let Some(update) = s.update_status.as_ref() {
        keep(&mut items, "update_status", update);
    }
    keep(&mut items, "import_manifests", &s.import_manifests);
    keep(&mut items, "import_items", &s.import_items);
    keep(&mut items, "pr_guides", &s.pr_guides);
    Kept(items)
}

fn assert_untouched(before: &Kept, after: &Kept, expected_changed: &[&str]) {
    let (before, after) = (before.ptrs(), after.ptrs());
    assert_eq!(before.len(), after.len());
    for ((b_name, b_ptr), (a_name, a_ptr)) in before.iter().zip(&after) {
        assert_eq!(b_name, a_name);
        if expected_changed.contains(b_name) {
            assert_ne!(b_ptr, a_ptr, "{b_name} should be a fresh Arc");
        } else {
            assert_eq!(b_ptr, a_ptr, "{b_name} should stay Arc::ptr_eq");
        }
    }
}

fn deleted(kind: &str, id: &str) -> akort_client::v1::event::Change {
    use akort_client::v1::event::Change;
    Change::Deleted(r(kind, id, 0).unwrap())
}

fn account_source(id: &str, harness: &str, generation: u64, priority: u32) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: r("account_source", id, generation),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        harness_key: harness.into(),
        label: format!("source-{id}"),
        priority,
        enabled: true,
        base_url: Some("https://api.example.com".into()),
        secret_ref: None,
        upstream_identity: format!("upstream-{id}"),
        home_path: None,
        generation,
        ..Default::default()
    }
}

fn model_policy(role: &str, model: &str, revision: u64) -> v1::ModelApprovalPolicy {
    v1::ModelApprovalPolicy {
        role_key: role.into(),
        model_key: model.into(),
        require_owner_approval: true,
        min_remaining_quota_pct: Some(10),
        policy_revision: revision,
    }
}

fn tab_binding(id: &str, mission: &str, actor: &str) -> v1::BrowserTabBinding {
    v1::BrowserTabBinding {
        r#ref: r("tab_binding", id, 1),
        actor_id: actor.into(),
        mission_id: mission.into(),
        origin: "https://example.test".into(),
        attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
        external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
        ..Default::default()
    }
}

fn read_grant(id: &str, thread: &str, grantee: &str, revision: u64) -> v1::ThreadReadGrant {
    v1::ThreadReadGrant {
        r#ref: r("thread_read_grant", id, revision),
        thread_id: thread.into(),
        grantee_id: grantee.into(),
        granted_by: "owner".into(),
        mission_id: "m-1".into(),
        grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
        ..Default::default()
    }
}

fn plan_adoption(node: &str, agent: &str) -> v1::PlanAdoption {
    v1::PlanAdoption {
        node_id: node.into(),
        agent_id: agent.into(),
        adopted_at_sha: "a".repeat(40),
        ..Default::default()
    }
}

fn design_artifact(id: &str, node: &str, revision: u64) -> v1::DesignArtifact {
    v1::DesignArtifact {
        r#ref: r("design_artifact", id, revision),
        plan_id: "plan-1".into(),
        node_id: node.into(),
        source: Some(v1::design_artifact::Source::Path("ui/flow.akd".into())),
        content_digest: "b".repeat(64),
        revision,
    }
}

fn design_gate(node: &str, artifact: Option<v1::DesignArtifact>) -> v1::DesignGate {
    v1::DesignGate {
        target: Some(v1::Target {
            environment_id: ENV.into(),
            node_id: Some(node.into()),
            entity_id: Some(node.into()),
            ..Default::default()
        }),
        state: Some(v1::DesignGateState::Pending as i32),
        artifact,
        ..Default::default()
    }
}

fn attachment(id: &str) -> v1::Attachment {
    v1::Attachment {
        id: id.into(),
        media_type: "image/png".into(),
        byte_size: 12,
        sha256: "a".repeat(64),
        name: "shot.png".into(),
        width: Some(10),
        height: Some(20),
        artifact: r("artifact", &format!("artifact-{id}"), 1),
    }
}

fn max_shape_attachment() -> v1::Attachment {
    let mut attachment = v1::Attachment {
        id: "att-max".into(),
        media_type: "image/png".into(),
        byte_size: 12,
        sha256: "a".repeat(64),
        name: String::new(),
        width: Some(10),
        height: Some(20),
        artifact: r("artifact", "artifact-max", 1),
    };
    let base = attachment.encoded_len();
    attachment.name = "n".repeat(akort_client::MAX_ATTACHMENT_METADATA_BYTES - base - 3);
    while attachment.encoded_len() < akort_client::MAX_ATTACHMENT_METADATA_BYTES {
        attachment.name.push('n');
    }
    assert_eq!(
        attachment.encoded_len(),
        akort_client::MAX_ATTACHMENT_METADATA_BYTES
    );
    attachment
}

fn transcript_item(
    id: &str,
    revision: u64,
    attachments: Vec<v1::Attachment>,
) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: r("transcript_item", id, revision),
        thread_id: "th-1".into(),
        ordinal: 1,
        attachments,
        ..Default::default()
    }
}

fn max_witness() -> v1::RedBeforeGreen {
    v1::RedBeforeGreen {
        test_command: "c".repeat(akort_proto::MAX_TEST_COMMAND_BYTES),
        test_ids: vec!["t".repeat(akort_proto::MAX_TEST_IDS_JSON_BYTES - 4)],
        red_at_sha: "a".repeat(40),
        red_exit_code: 1,
        red_output_digest: "d".repeat(64),
        red_excerpt: "r".repeat(akort_proto::MAX_TEST_EXCERPT_BYTES),
        green_at_sha: "b".repeat(40),
        green_exit_code: 0,
        green_output_digest: "d".repeat(64),
        green_excerpt: "g".repeat(akort_proto::MAX_TEST_EXCERPT_BYTES),
    }
}

fn guide_entry(id: &str, pr_id: &str, ordinal: u64) -> v1::GuideEntry {
    v1::GuideEntry {
        r#ref: r("guide_entry", id, 1),
        pr_id: pr_id.into(),
        ordinal,
        title: "Witness".into(),
        summary: "Review entry".into(),
        ..Default::default()
    }
}

fn update_status() -> v1::UpdateStatus {
    v1::UpdateStatus {
        current_version: "1.0.0".into(),
        current_source_sha: "a".repeat(40),
        phase: Some(v1::UpdatePhase::Available as i32),
        policy: Some(v1::UpdatePolicy {
            auto_check: true,
            auto_stage: false,
            channel: Some(v1::UpdateChannel::Stable as i32),
            drain_grace_secs: 30,
            manifest_url: None,
        }),
        available: Some(v1::UpdateCandidate {
            version: "1.1.0".into(),
            source_sha: "b".repeat(40),
            min_schema_version: 1,
            target: "desktop".into(),
            sha256: "d".repeat(64),
            size_bytes: 10,
            changelog: "notes".into(),
            url: "https://updates.example.com/1.1.0".into(),
        }),
        staged: None,
        progress: None,
        last_error: None,
        last_checked_at: None,
        active_update_id: None,
        pending_target: None,
    }
}

fn import_manifest(id: &str) -> v1::ImportManifest {
    v1::ImportManifest {
        r#ref: r("import_manifest", id, 1),
        source_ref: r("import_source", &format!("src-{id}"), 1),
        status: Some(v1::ImportStatus::Previewed as i32),
        item_count: 1,
        duplicate_count: 0,
        created_at: None,
    }
}

fn import_item(id: &str, manifest_id: &str) -> v1::ImportItem {
    v1::ImportItem {
        r#ref: r("import_item", id, 1),
        manifest_id: manifest_id.into(),
        source_path: format!("docs/{id}.md"),
        disposition: Some(v1::ImportItemDisposition::New as i32),
        copy_ref: None,
        ..Default::default()
    }
}
