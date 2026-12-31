//! Who sees the journal rows of a real Umcode import, and what its removal leaves of the journal.

mod viewers;

use std::collections::BTreeSet;
use std::time::Duration;

use akort_daemon_kernel::activity::ActivityDraft;
use akort_daemon_kernel::import_scope::import_origin_key;
use akort_daemon_mission::scheduled_tasks::test_support::create_mission_in_tx;
use akort_proto::v1::{self, ActivityAudience, ActivityKind, ActivitySeverity, DuplicatePolicy};

use super::umcode_source::Source;
use super::umcode_support::{Agent, Rig, item, within};
use super::{cmd_meta, ref_of};
use crate::daemon::{Actor, Command};
use crate::import::{MANIFESTS, list_items_with_cut};
use crate::state::{Entity, NodeMeta};
use crate::storage::{Tx, set_meta};
use crate::transcript::{ImportScope, Transcripts};
use viewers::{Seen, Viewer};

async fn write(rig: &Rig, body: impl FnOnce(&mut Tx) + Send + 'static) {
    let done = rig.daemon.host(move |tx| {
        body(tx);
        Ok(())
    });
    within("write", done)
        .await
        .expect("host")
        .expect("accepted");
}

fn rows(rig: &Rig) -> Vec<v1::ActivityEvent> {
    let rows =
        |state: &crate::state::DaemonState| state.tables.activity.values().cloned().collect();
    rig.daemon.read(rows)
}

fn fail_agent(tx: &mut Tx, id: &str) {
    let mut agent = tx.get::<v1::Agent>(id).cloned().expect("agent");
    agent.state = Some(v1::AgentState::Failed as i32);
    tx.put(agent);
}

/// An import previewed, staged and committed under the principal of `viewer`.
struct DeviceImport {
    id: String,
    mission: String,
    project: String,
}

/// Imports are Owner-only, so the viewer's principal submits as an Owner.
async fn submit_as<R: Command + 'static>(rig: &Rig, viewer: &Viewer, request: R) -> v1::Ref {
    let importer = Actor::owner_with(&*viewer.actor.principal, &*viewer.actor.device);
    let submitted = rig.daemon.submit(&importer, request);
    let receipt = within("submit", submitted).await.expect("submit");
    assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed, "{receipt:?}");
    receipt.result.expect("result")
}

async fn import_as(rig: &Rig, viewer: &Viewer, source: &Source) -> DeviceImport {
    let meta = |revision| {
        let mut meta = cmd_meta(&rig.daemon, revision)?;
        meta.device_id = viewer.actor.device.clone();
        Some(meta)
    };
    let preview = v1::PreviewImportRequest {
        meta: meta(0),
        source_ref: ref_of("t3_code", &source.root),
    };
    let id = submit_as(rig, viewer, preview).await.id;
    let stage = v1::StageImportRequest {
        meta: meta(1),
        manifest_ref: ref_of(MANIFESTS, &id),
        duplicate_policy: Some(DuplicatePolicy::Skip as i32),
        selected_item_ids: Vec::new(),
    };
    submit_as(rig, viewer, stage).await;
    let commit = v1::CommitImportRequest {
        meta: meta(2),
        manifest_ref: ref_of(MANIFESTS, &id),
    };
    submit_as(rig, viewer, commit).await;

    let (manifest, principal) = (id.clone(), viewer.actor.principal.clone());
    let read = crate::internal::store(&rig.daemon)
        .read_sql(move |sql| list_items_with_cut(sql, &manifest, Some(&principal)));
    let (items, _) = within("items", read).await.expect("items");
    let items: Vec<_> = items.into_iter().map(|(_, item)| item).collect();
    let mission = item(&items, "r").copy_ref.clone().expect("imported").id;
    let project = rig.daemon.read(|s| {
        let mission = s.get::<v1::Mission>(&mission).expect("mission");
        mission.project_id.clone()
    });
    DeviceImport {
        id,
        mission,
        project,
    }
}

#[tokio::test]
async fn an_imported_tree_is_seen_by_its_creator_and_the_owner_alone() {
    let source = Source::full("activity-tree");
    let rig = Rig::new("activity-tree").await;
    let viewers = [
        ("owner", Viewer::owner()),
        ("creator", Viewer::paired(&rig, "alice", 3).await),
        ("another device", Viewer::paired(&rig, "bob", 4).await),
    ];
    let start = rig.daemon.head();
    let mut open = Vec::new();
    for (who, viewer) in &viewers {
        let (live, before) = viewer.subscribe(&rig, None).await;
        assert_eq!(before, Seen::default(), "{who}");
        open.push(live);
    }

    let import = import_as(&rig, &viewers[1].1, &source).await;
    let root = rig.agent(&import.mission, "r").await;
    let child = rig.agent(&import.mission, "a").await;
    let threads = [root.thread(), child.thread()];
    let read = rig.daemon.query_ledger(move |sql| {
        let transcripts = Transcripts::new(sql);
        let scopes = threads
            .iter()
            .map(|thread| transcripts.import_scope(thread));
        scopes.collect::<Result<Vec<_>, _>>()
    });
    let scopes = within("scopes", read).await.expect("scopes");
    assert_eq!(
        scopes,
        [ImportScope::Hidden, ImportScope::Hidden],
        "the transcript of a migrated thread proves no importer"
    );

    let failed_child = child.id.clone();
    write(&rig, move |tx| fail_agent(tx, &failed_child)).await;
    let finished_root = root.id.clone();
    write(&rig, move |tx| {
        let agents = &mut tx.internal().agents;
        let meta = agents.get_mut(&finished_root).expect("root");
        meta.turn_id = "turn-continued".into();
        meta.turn_settled = true;
        tx.note_turn_completed(&finished_root, "turn-continued");
    })
    .await;
    let project = import.project.clone();
    let native = rig
        .daemon
        .host(move |tx| Ok(create_mission_in_tx(tx, &project, "Native", false)));
    let (native, native_root) = within("native", native)
        .await
        .expect("host")
        .expect("created");
    write(&rig, move |tx| fail_agent(tx, &native_root)).await;
    let written = rig.daemon.head();

    let recorded = rows(&rig);
    let described: Vec<_> = recorded
        .iter()
        .map(|row| {
            assert_eq!(row.owning_manifest_id.as_ref(), Some(&import.id), "{row:?}");
            let (thread, agent) = (row.mission_id.as_deref(), row.agent_id.as_deref());
            let principal = row.principal_id.as_str();
            (row.kind(), row.audience(), principal, thread, agent)
        })
        .collect();
    let (mine, all) = (ActivityAudience::Principal, ActivityAudience::HostReaders);
    let thread = Some(import.mission.as_str());
    let native_agent = recorded[3].agent_id.as_deref();
    assert_eq!(
        described,
        [
            (ActivityKind::ImportCommitted, mine, "alice", None, None),
            (
                ActivityKind::AgentFailed,
                mine,
                "alice",
                thread,
                Some(child.id.as_str())
            ),
            (
                ActivityKind::ThreadFinished,
                mine,
                "alice",
                thread,
                Some(root.id.as_str())
            ),
            (
                ActivityKind::AgentFailed,
                all,
                "",
                Some(native.as_str()),
                native_agent
            ),
        ]
    );

    let every: BTreeSet<String> = recorded.iter().map(Entity::key).collect();
    let shared = BTreeSet::from([recorded[3].key()]);
    let expected = [every.clone(), every.clone(), shared];
    for (((who, viewer), live), ids) in viewers.iter().zip(&mut open).zip(&expected) {
        assert_eq!(&viewer.listed(&rig).await, ids, "{who}: list");
        let as_rows = Seen {
            rows: ids.clone(),
            ..Default::default()
        };
        assert_eq!(live.until(written).await, as_rows, "{who}: live");
        let (_replay, replayed) = viewer.subscribe(&rig, Some(start)).await;
        assert_eq!(replayed, as_rows, "{who}: replay");
    }

    write(&rig, move |tx| {
        for id in every {
            assert!(tx.remove::<v1::ActivityEvent>(&id).is_some(), "{id}");
        }
    })
    .await;
    let removed = rig.daemon.head();
    for (((who, viewer), live), ids) in viewers.iter().zip(&mut open).zip(expected) {
        let as_deletions = Seen {
            deleted: ids,
            ..Default::default()
        };
        assert_eq!(live.until(removed).await, as_deletions, "{who}: deletion");
        let (_replay, replayed) = viewer.subscribe(&rig, Some(written)).await;
        assert_eq!(replayed, as_deletions, "{who}: replayed deletion");
    }
}

#[tokio::test]
async fn an_unreadable_origin_hides_the_event_from_every_device_and_lets_the_write_commit() {
    let source = Source::full("activity-origin");
    let rig = Rig::new("activity-origin").await;
    let creator = Viewer::paired(&rig, "alice", 3).await;
    let other = Viewer::paired(&rig, "bob", 4).await;
    let import = import_as(&rig, &creator, &source).await;
    let child = rig.agent(&import.mission, "a").await;
    let committed = creator.listed(&rig).await;
    assert_eq!(committed.len(), 1, "the import itself");

    let key = import_origin_key("missions", &import.mission);
    let failed: Agent = child.clone();
    write(&rig, move |tx| {
        set_meta(tx.sql(), &key, "{").expect("damage");
        fail_agent(tx, &failed.id);
    })
    .await;

    assert_eq!(rig.state_of(&child), v1::AgentState::Failed);
    let kinds: Vec<_> = rows(&rig)
        .iter()
        .map(|r| (r.kind(), r.audience()))
        .collect();
    assert_eq!(
        kinds,
        [
            (ActivityKind::ImportCommitted, ActivityAudience::Principal),
            (ActivityKind::EventsNotRecorded, ActivityAudience::Owner),
        ]
    );
    assert_eq!(creator.listed(&rig).await, committed);
    assert_eq!(other.listed(&rig).await, BTreeSet::new());
    assert_eq!(Viewer::owner().listed(&rig).await.len(), 2);
}

#[tokio::test]
async fn an_import_is_recorded_once_however_often_its_commit_is_sent() {
    let source = Source::full("activity-once");
    let rig = Rig::new("activity-once").await;
    let (id, _) = rig.preview(&source).await;
    let stage = v1::StageImportRequest {
        meta: cmd_meta(&rig.daemon, 1),
        manifest_ref: ref_of(MANIFESTS, &id),
        duplicate_policy: Some(DuplicatePolicy::Skip as i32),
        selected_item_ids: Vec::new(),
    };
    rig.ok(stage).await;
    let commit = |revision| v1::CommitImportRequest {
        meta: cmd_meta(&rig.daemon, revision),
        manifest_ref: ref_of(MANIFESTS, &id),
    };
    let request = commit(2);
    let first = rig.ok(request.clone()).await;
    let recorded = rows(&rig);
    let kinds: Vec<_> = recorded.iter().map(|row| row.kind()).collect();
    assert_eq!(kinds, [ActivityKind::ImportCommitted]);

    let replayed = rig.ok(request).await;
    assert_eq!(replayed.result, first.result, "the same receipt");
    assert_eq!(rows(&rig), recorded, "after the replay");
    for revision in [2, 3] {
        let again = rig.submit(commit(revision)).await;
        assert_eq!(again.phase(), v1::ReceiptPhase::Rejected, "{again:?}");
        assert_eq!(rows(&rig), recorded, "after a new request at {revision}");
    }
}

/// Makes the pull request of thread `a` in `source` number 7.
fn renumber_pull_request(source: &Source) {
    let path = std::path::Path::new(&source.root).join("statev2.sqlite");
    let db = rusqlite::Connection::open(path).expect("open source");
    db.busy_timeout(Duration::from_secs(5)).expect("timeout");
    let changed = db.execute(
        "UPDATE orchestration_v2_projection_threads
         SET payload_json = json_set(payload_json, '$.pullRequests[0].number', 7,
             '$.pullRequests[0].url', 'https://github.com/acme/app/pull/7')
         WHERE thread_id = 'a'",
        [],
    );
    assert_eq!(changed.expect("renumber"), 1);
}

const PR: &str = "pr-acme/app-7";
const LANE: &str = "lane-before";

fn put_pull_request(tx: &mut Tx, state: v1::MergeQueueState) {
    tx.put(v1::PullRequest {
        r#ref: Some(tx.make_ref("prs", PR, 1)),
        forge_key: "github".into(),
        repo_id: "acme/app".into(),
        number: 7,
        lane_id: LANE.into(),
        branch: "fix".into(),
        queue_state: Some(state as i32),
        ..Default::default()
    });
}

fn counted(rows: &[v1::ActivityEvent], keep: impl Fn(&v1::ActivityEvent) -> bool) -> u32 {
    let rows = rows
        .iter()
        .filter(|row| row.kind() == ActivityKind::AgentFailed);
    rows.filter(|row| keep(row)).map(|row| row.count).sum()
}

#[tokio::test]
async fn a_removal_with_folded_counts_keeps_the_events_of_others_exactly() {
    let source = Source::full("activity-folded");
    renumber_pull_request(&source);
    let rig = Rig::new("activity-folded").await;
    let elsewhere = rig.other.mission.clone();
    let mission_id = elsewhere.clone();
    write(&rig, move |tx| {
        tx.put(v1::PlanNode {
            id: LANE.into(),
            revision: 1,
            kind: Some(v1::PlanNodeKind::Lane as i32),
            ..Default::default()
        });
        let node = NodeMeta {
            mission_id,
            ..Default::default()
        };
        tx.internal().nodes.insert(LANE.into(), node);
        put_pull_request(tx, v1::MergeQueueState::NotQueued);
    })
    .await;
    write(&rig, |tx| put_pull_request(tx, v1::MergeQueueState::Failed)).await;
    let target = v1::Target {
        entity_id: Some(PR.into()),
        ..Default::default()
    };
    let unlink = v1::UnlinkPrRequest {
        meta: rig.meta(target, 1),
    };
    rig.ok(unlink).await;
    let old_failure = rows(&rig);
    assert_eq!(old_failure.len(), 1);
    assert_eq!(old_failure[0].kind(), ActivityKind::PrMergeFailed);
    assert_eq!(old_failure[0].owning_manifest_id, None);

    let imported = rig.import(&source, DuplicatePolicy::Skip, &[]).await;
    let second_source = Source::full("activity-folded-second");
    let second = rig
        .import(&second_source, DuplicatePolicy::KeepBoth, &[])
        .await;
    let mission = imported.mission("r");
    let project = rig.daemon.read(|s| {
        let pr = s.get::<v1::PullRequest>(PR).expect("imported again");
        assert_ne!(pr.lane_id, LANE);
        let mission = s.get::<v1::Mission>(&mission).expect("mission");
        mission.project_id.clone()
    });
    let (thread, folder, other) = (mission.clone(), project.clone(), elsewhere.clone());
    write(&rig, move |tx| {
        let failed = || ActivityDraft::new(ActivityKind::AgentFailed, ActivitySeverity::Error);
        for (times, mission_id, project_id) in [
            (40, Some(thread), None),
            (12, None, Some(folder)),
            (40, Some(other), None),
        ] {
            for _ in 0..times {
                let mut draft = failed();
                draft.mission_id = mission_id.clone();
                draft.project_id = project_id.clone();
                tx.record_activity(draft);
            }
        }
    })
    .await;

    let before = rows(&rig);
    let in_thread = |id: &str| counted(&before, |row| row.mission_id.as_deref() == Some(id));
    assert_eq!((in_thread(&mission), in_thread(&elsewhere)), (40, 40));
    let in_project = |row: &v1::ActivityEvent| {
        row.mission_id.is_none() && row.project_id.as_ref() == Some(&project)
    };
    assert_eq!(counted(&before, in_project), 12);
    assert!(before.iter().any(|row| row.count > 1), "counts are folded");

    let removal = v1::RemoveImportRequest {
        meta: cmd_meta(&rig.daemon, 3),
        copy_ref: Some(imported.primary.clone()),
    };
    let removed = rig.submit(removal).await;
    assert_eq!(removed.phase(), v1::ReceiptPhase::Completed, "{removed:?}");

    let after = rows(&rig);
    let in_import = |row: &v1::ActivityEvent| {
        row.mission_id.as_ref() == Some(&mission) || row.project_id.as_ref() == Some(&project)
    };
    let events = [&before, &after].map(|rows| counted(rows, in_import));
    assert_eq!(events, [52, 0], "events in the scope of the import");
    let goes = |row: &v1::ActivityEvent| {
        in_import(row)
            || (row.kind() == ActivityKind::ImportCommitted
                && row.owning_manifest_id.as_deref() == Some(imported.id.as_str()))
    };
    let kept: Vec<_> = before.iter().filter(|row| !goes(row)).cloned().collect();
    assert_eq!(after, kept, "the other rows are untouched");
    let second_rows: Vec<_> = after
        .iter()
        .filter(|row| {
            row.kind() == ActivityKind::ImportCommitted
                && row.owning_manifest_id.as_deref() == Some(second.id.as_str())
        })
        .collect();
    assert_eq!(second_rows.len(), 1, "the second import's row survives");
    let elsewhere = |row: &v1::ActivityEvent| row.mission_id.as_ref() == Some(&elsewhere);
    assert_eq!(counted(&after, elsewhere), 40);
    assert_eq!(after.first(), old_failure.first());
}
