//! An untouched Umcode import goes away completely; one owner action on any part of it keeps all of it.

use std::collections::BTreeMap;

use akort_proto::v1::{self, DuplicatePolicy, IssueCode, SendDeliveryMode};

use super::umcode_source::Source;
use super::umcode_support::{Imported, Rig, within};
use crate::import::MANIFESTS;
use crate::plan_engine::commit_dag::CommitDagOutcome;
use crate::plan_engine::verify::{StopAt, VerifyConfig, run_one};
use crate::storage::codec;

/// Every entity, decoded transcript and meta row and the internal state, without the counters and the docs index a removal keeps.
async fn everything(rig: &Rig) -> BTreeMap<String, String> {
    let read = rig.daemon.query_ledger(|sql| {
        let mut found = BTreeMap::new();
        for query in [
            "SELECT 'entity ' || kind || ' ' || id, hex(body) FROM entities",
            "SELECT 'binding ' || project_id, repo_root FROM project_repo_bindings",
            "SELECT 'meta ' || key, value FROM meta
             WHERE key NOT LIKE 'docs!_rev:%' ESCAPE '!' AND key NOT LIKE 'docs!_invalid:%' ESCAPE '!'",
        ] {
            let mut rows = sql.prepare(query)?;
            let rows = rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            for row in rows {
                let (key, value): (String, String) = row?;
                found.insert(key, value);
            }
        }
        let mut rows = sql.prepare("SELECT id, codec, body FROM transcript_items")?;
        let mut rows = rows.query([])?;
        while let Some(row) = rows.next()? {
            let key = format!("transcript {}", row.get::<_, String>(0)?);
            let stored: Vec<u8> = row.get(2)?;
            let body = codec::decode(&key, row.get(1)?, &stored)?;
            let body = format!("{body:x?}");
            found.insert(key, body);
        }
        Ok(found)
    });
    let mut found = within("dump", read).await.expect("dump");
    let internal = rig.daemon.read(|s| serde_json::to_value(&s.internal));
    let serde_json::Value::Object(fields) = internal.expect("internal") else {
        panic!("internal state is no object");
    };
    for (field, value) in fields {
        if !["sequence", "agent_ordinal"].contains(&field.as_str()) {
            found.insert(format!("internal {field}"), value.to_string());
        }
    }
    found
}

fn changes(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Vec<String> {
    let keys: std::collections::BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let changed = keys
        .into_iter()
        .filter(|key| before.get(*key) != after.get(*key));
    changed.cloned().collect()
}

async fn remove(rig: &Rig, copy: v1::Ref) -> v1::Receipt {
    rig.submit(v1::RemoveImportRequest {
        meta: super::cmd_meta(&rig.daemon, 3),
        copy_ref: Some(copy),
    })
    .await
}

struct Touched {
    rig: Rig,
    source: Source,
    imported: Imported,
    mission: String,
}

impl Touched {
    async fn new(name: &str) -> Self {
        let source = Source::full(name);
        let rig = Rig::new(name).await;
        let imported = rig.import(&source, DuplicatePolicy::Skip, &[]).await;
        let mission = imported.mission("r");
        Self {
            rig,
            source,
            imported,
            mission,
        }
    }

    fn mission_target(&self) -> v1::Target {
        v1::Target {
            mission_id: Some(self.mission.clone()),
            ..Default::default()
        }
    }

    /// Refuses the removal by mission and by manifest, before and after a reopen, and changes nothing.
    async fn assert_kept(self) {
        let Self { rig, imported, .. } = self;
        let manifest = v1::Ref {
            kind: MANIFESTS.into(),
            id: imported.id.clone(),
            ..Default::default()
        };
        for copy in [imported.primary.clone(), manifest] {
            refuse(&rig, copy).await;
        }
        let rig = rig.reopen().await;
        refuse(&rig, imported.primary).await;
    }
}

async fn refuse(rig: &Rig, copy: v1::Ref) {
    let before = everything(rig).await;
    let refused = remove(rig, copy).await;
    assert_eq!(refused.phase(), v1::ReceiptPhase::Rejected, "{refused:?}");
    let issue = refused.issue.expect("issue");
    assert_eq!(issue.code(), IssueCode::GateBlocked, "{issue:?}");
    assert!(issue.blocker_count() > 0, "{issue:?}");
    let after = everything(rig).await;
    assert_eq!(
        changes(&before, &after),
        [""; 0],
        "a refusal writes nothing"
    );
}

async fn removed_completely(name: &str, reopened: bool) {
    let source = Source::full(name);
    let mut rig = Rig::new(name).await;
    rig.tick().await;
    let before = everything(&rig).await;
    let first = rig.import(&source, DuplicatePolicy::Skip, &[]).await;
    assert!(changes(&before, &everything(&rig).await).len() > 30);
    if reopened {
        rig = rig.reopen().await;
        let docs = rig.count("SELECT COUNT(*) FROM project_docs").await;
        assert!(docs > 0, "the tick indexed the imported project's docs");
    }
    let removed = remove(&rig, first.primary.clone()).await;
    assert_eq!(removed.phase(), v1::ReceiptPhase::Completed, "{removed:?}");
    assert_eq!(changes(&before, &everything(&rig).await), [""; 0]);

    let again = rig.import(&source, DuplicatePolicy::Skip, &[]).await;
    let details = |imported: &Imported| -> Vec<_> {
        let items = imported.committed.iter();
        items
            .map(|item| {
                (
                    item.source_path.clone(),
                    item.detail.clone(),
                    item.disposition(),
                )
            })
            .collect()
    };
    assert_eq!(details(&again), details(&first));
    assert_ne!(again.mission("r"), first.mission("r"));
}

#[tokio::test]
async fn an_untouched_import_is_removed_completely_and_can_return() {
    removed_completely("gone", false).await;
}

#[tokio::test]
async fn an_untouched_import_is_removed_completely_after_a_reopen() {
    removed_completely("gone-later", true).await;
}

#[tokio::test]
async fn continuing_only_the_root_keeps_the_import() {
    let import = Touched::new("root").await;
    let root = import.rig.agent(&import.mission, "r").await;
    import
        .rig
        .send(&root, "Go on", SendDeliveryMode::Auto, vec![])
        .await;
    import.assert_kept().await;
}

#[tokio::test]
async fn continuing_a_child_keeps_the_import() {
    let import = Touched::new("child").await;
    let child = import.rig.agent(&import.mission, "b").await;
    import
        .rig
        .send(&child, "Go on", SendDeliveryMode::Auto, vec![])
        .await;
    import.assert_kept().await;
}

#[tokio::test]
async fn spawning_a_child_keeps_the_import() {
    let import = Touched::new("spawn").await;
    let root = import.rig.agent(&import.mission, "r").await;
    let request = v1::SpawnRequest {
        meta: import.rig.meta(import.mission_target(), 0),
        parent_id: root.id,
        role_key: "researcher".into(),
        route_ref: super::ref_of("pools", "claude-pool"),
        action: Some(v1::SpawnAction::Research as i32),
        ..Default::default()
    };
    import.rig.ok(request).await;
    import.assert_kept().await;
}

#[tokio::test]
async fn editing_a_todo_keeps_the_import() {
    let import = Touched::new("todo").await;
    let todos = import.rig.daemon.read(|s| {
        let todos = s.rows::<v1::Todo>().iter();
        let open = todos.filter(|(_, todo)| todo.title == "Todo open");
        open.map(|(id, _)| id.clone()).collect::<Vec<_>>()
    });
    let request = v1::UpdateTodoRequest {
        meta: import.rig.meta(import.mission_target(), 1),
        todo_id: todos[0].clone(),
        action: Some(v1::TodoAction::Start as i32),
        ..Default::default()
    };
    import.rig.ok(request).await;
    import.assert_kept().await;
}

/// In the fork's mission, whose empty plan accepts new nodes.
#[tokio::test]
async fn adding_a_plan_node_keeps_the_import() {
    let import = Touched::new("node").await;
    let added = import.rig.add_node(&import.imported.mission("f")).await;
    assert!(matches!(added, CommitDagOutcome::Accepted(_)), "{added:?}");
    import.assert_kept().await;
}

#[tokio::test]
async fn binding_a_browser_tab_keeps_the_import() {
    let import = Touched::new("tab").await;
    let request = v1::BindTabRequest {
        meta: import.rig.meta(v1::Target::default(), 0),
        binding: Some(v1::BrowserTabBinding {
            actor_id: "owner".into(),
            mission_id: import.mission.clone(),
            profile_id: "default".into(),
            tab_id: "tab-1".into(),
            frame_id: "frame-1".into(),
            document_id: "document-1".into(),
            origin: "https://example.test".into(),
            attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
            external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
            ..Default::default()
        }),
    };
    import.rig.ok(request).await;
    import.assert_kept().await;
}

#[tokio::test]
async fn a_staged_batch_for_the_mission_keeps_the_import() {
    let import = Touched::new("batch").await;
    import
        .rig
        .stage_text(import.mission_target(), "Draft")
        .await;
    import.assert_kept().await;
}

#[tokio::test]
async fn a_staged_batch_for_an_imported_pr_keeps_the_import() {
    let import = Touched::new("pr-batch").await;
    let target = v1::Target {
        entity_id: Some("pr-acme/app-1".into()),
        ..Default::default()
    };
    import.rig.stage_text(target, "Draft reply").await;
    import.assert_kept().await;
}

async fn set_permissions(import: &Touched, scope: v1::PermissionScope, target: v1::Target) {
    let request = v1::SetPermissionsRequest {
        meta: import.rig.meta(target, 0),
        scope: Some(scope as i32),
        mode: Some(v1::RuntimeMode::FullAccess as i32),
    };
    import.rig.ok(request).await;
}

#[tokio::test]
async fn permissions_of_the_mission_keep_the_import() {
    let import = Touched::new("mission-mode").await;
    let target = import.mission_target();
    set_permissions(&import, v1::PermissionScope::Mission, target).await;
    import.assert_kept().await;
}

#[tokio::test]
async fn permissions_of_an_agent_keep_the_import() {
    let import = Touched::new("agent-mode").await;
    let agent = import.rig.agent(&import.mission, "a").await;
    set_permissions(&import, v1::PermissionScope::Agent, agent.target()).await;
    import.assert_kept().await;
}

#[tokio::test]
async fn a_settled_verification_keeps_the_import() {
    let import = Touched::new("verify").await;
    let lane = import.rig.node(&import.mission, "Node n1").id;
    let target = v1::Target {
        node_id: Some(lane.clone()),
        ..Default::default()
    };
    let head = import.source.head.clone();
    let request = v1::PlanVerifyLaneRequest {
        meta: import.rig.meta(target, 0),
        baseline_ref: Some(v1::Ref {
            kind: "baselines".into(),
            id: head.clone(),
            ..Default::default()
        }),
        head_sha: head,
    };
    import.rig.ok(request).await;
    let config = VerifyConfig::default();
    let settled = within(
        "verify",
        run_one(&import.rig.daemon, &config, StopAt::Settled),
    )
    .await;
    assert!(settled.expect("verify").is_some());
    let open = "SELECT COUNT(*) FROM outbox WHERE state != 'done'";
    assert_eq!(
        import.rig.count(open).await,
        0,
        "no open intent does the blocking"
    );
    let passed = import.rig.daemon.read(|s| {
        let attestation = s.internal.nodes[&lane].attestation.clone();
        attestation.expect("attestation").passed
    });
    assert_eq!(passed, Some(true));
    import.assert_kept().await;
}

#[tokio::test]
async fn a_scheduled_task_on_the_imported_project_keeps_the_import() {
    use v1::scheduled_task_trigger::Kind;
    let import = Touched::new("schedule").await;
    let project = import.rig.daemon.read(|s| {
        let mission = s.get::<v1::Mission>(&import.mission).expect("mission");
        mission.project_id.clone()
    });
    let every_ms = 30 * 24 * 60 * 60 * 1000;
    let request = v1::UpsertScheduledTaskRequest {
        meta: import.rig.meta(v1::Target::default(), 0),
        project_id: Some(project),
        title: Some("Monthly".into()),
        prompt: Some("Look around".into()),
        trigger: Some(v1::ScheduledTaskTrigger {
            kind: Some(Kind::Interval(v1::IntervalTrigger { every_ms })),
        }),
        enabled: Some(true),
        ..Default::default()
    };
    import.rig.ok(request).await;
    import.assert_kept().await;
}

#[tokio::test]
async fn a_queued_citation_of_an_imported_message_keeps_the_import() {
    let import = Touched::new("citation").await;
    let root = import.rig.agent(&import.mission, "r").await;
    let rows = import.rig.daemon.transcript_rows(&root.thread());
    let cited = rows.expect("rows")[0].r#ref.clone().expect("ref").id;
    let citation = v1::MessageCitation {
        id: "c1".into(),
        source_item_id: cited,
        quoted_text: "Build".into(),
        end_offset: 5,
        ..Default::default()
    };
    let rig = &import.rig;
    let other = rig.other.clone();
    // The first Send makes the foreign agent busy, so the second one stays queued.
    rig.send(&other, "Work", SendDeliveryMode::Auto, vec![])
        .await;
    rig.send(&other, "See this", SendDeliveryMode::Queue, vec![citation])
        .await;
    let queued = rig.daemon.read(|s| s.internal.queued_send_meta.len());
    assert_eq!(queued, 1);
    import.assert_kept().await;
}

#[tokio::test]
async fn work_on_another_mission_does_not_keep_the_import() {
    let import = Touched::new("elsewhere").await;
    let other = import.rig.other.clone();
    let rig = &import.rig;
    rig.send(&other, "Work", SendDeliveryMode::Auto, vec![])
        .await;
    rig.send(&other, "Later", SendDeliveryMode::Queue, vec![])
        .await;
    let removed = remove(rig, import.imported.primary.clone()).await;
    assert_eq!(removed.phase(), v1::ReceiptPhase::Completed, "{removed:?}");
}
