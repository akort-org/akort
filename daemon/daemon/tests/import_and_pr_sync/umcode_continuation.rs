// SPDX-License-Identifier: AGPL-3.0-only
//! An owner Send to an imported Umcode agent reaches the harness with that agent's own history, and nobody else's.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_harness::hibernation::Hibernator;
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::TurnLedger;
use akort_daemon_kernel::session::{RuntimeClass, read_migrated_thread_meta};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_workspace::harness::workspace::WorkspaceResolver;
use akort_proto::v1;
use akort_providers::pool::{FakeAdapter, ReplayRole, RuntimeAdapter};
use akort_providers::registry::RuntimeTable;
use akort_providers::replay::render_replay;
use rusqlite::{Connection, params};

use crate::common::*;

const MAIN_SQL: &str = include_str!("../../../import/src/import/test_support/umcode_main.sql");
const FORK_SQL: &str = include_str!("../../../import/src/import/test_support/umcode_fork.sql");

const STEP_LIMIT: Duration = Duration::from_secs(30);
const INPUT: &str = "Carry on with step seven";

/// `(thread, parent, subagent status)`; a thread without a status is the root.
const THREADS: [(&str, Option<&str>, &str); 5] = [
    ("root", None, ""),
    ("done", Some("root"), "waiting"),
    ("failed", Some("done"), "pending"),
    ("live", Some("root"), "running"),
    ("settled", Some("root"), "completed"),
];
const IMPORTED_THREADS: usize = 4;

async fn within<T>(what: &str, step: impl Future<Output = T>) -> T {
    let done = tokio::time::timeout(STEP_LIMIT, step).await;
    done.unwrap_or_else(|_| panic!("{what} took over {STEP_LIMIT:?}"))
}

fn canonical(path: &Path) -> String {
    let path = std::fs::canonicalize(path).expect("canonical");
    let path = akort_daemon_kernel::fsutil::strip_windows_verbatim(&path);
    path.to_string_lossy().into_owned()
}

fn asked(thread: &str) -> String {
    format!("Question for {thread}")
}

fn answered(thread: &str) -> String {
    format!("Answer from {thread}")
}

/// One root with nested agents, each with a question and an answer of its own.
fn write_source(dir: &Path, workspace: &str) {
    std::fs::create_dir(dir.join("fork")).expect("fork dir");
    let fork = Connection::open(dir.join("fork/orchestration.sqlite")).expect("fork db");
    fork.execute_batch(FORK_SQL).expect("fork ddl");
    let db = Connection::open(dir.join("statev2.sqlite")).expect("main db");
    db.execute_batch(MAIN_SQL).expect("main ddl");
    db.execute(
        "INSERT INTO projection_projects
           (project_id, title, workspace_root, scripts_json, created_at, updated_at)
         VALUES ('p', 'Imported project', ?1, '[]', '1', '1')",
        [workspace],
    )
    .expect("project");
    for (thread, parent, status) in THREADS {
        let relation = parent.map(|_| "subagent");
        let payload = serde_json::json!({ "lineage": {
            "rootThreadId": "root", "parentThreadId": parent, "relationshipToParent": relation,
        }});
        db.execute(
            "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
               default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
             VALUES (?1, 'p', 'Title ' || ?1, 'claude', 'full', 'default', '1', '2', ?2)",
            params![thread, payload.to_string()],
        )
        .expect("thread");
        if let Some(parent) = parent {
            db.execute(
                "INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id,
                   parent_node_id, provider, child_thread_id, origin, status, started_at, updated_at, payload_json)
                 VALUES ('s-' || ?1, ?2, 'n', 'claude', ?1, 'app', ?3, '1', '2', '{}')",
                params![thread, parent, status],
            )
            .expect("subagent");
        }
        for (at, role, text) in [
            ("1", "user", asked(thread)),
            ("2", "assistant", answered(thread)),
        ] {
            db.execute(
                "INSERT INTO orchestration_v2_projection_messages
                   (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
                 VALUES (?1 || ?2, ?1, ?3, 0, ?2, ?2, json_object('text', ?4))",
                params![thread, at, role, text],
            )
            .expect("message");
        }
    }
}

async fn submit<R: akort_daemon_runtime::daemon::Command + 'static>(
    d: &AkortDaemon,
    request: R,
) -> v1::Receipt {
    let owner = owner();
    let submitted = within("submit", d.submit(&owner, request)).await;
    let receipt = submitted.expect("submit");
    assert_accepted(&receipt);
    receipt
}

/// Preview, stage and commit; returns the mission.
async fn import(d: &AkortDaemon, source: &str) -> String {
    let named = |kind: &str, id: &str| {
        Some(v1::Ref {
            kind: kind.into(),
            id: id.into(),
            ..Default::default()
        })
    };
    let preview = v1::PreviewImportRequest {
        meta: meta(local(), 0),
        source_ref: named("t3_code", source),
    };
    let id = submit(d, preview).await.result.expect("manifest").id;
    let stage = v1::StageImportRequest {
        meta: meta(local(), 1),
        manifest_ref: named("imports", &id),
        duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
        selected_item_ids: Vec::new(),
    };
    submit(d, stage).await;
    let commit = v1::CommitImportRequest {
        meta: meta(local(), 2),
        manifest_ref: named("imports", &id),
    };
    let copy = submit(d, commit).await.result.expect("mission");
    assert_eq!(copy.kind, "missions");
    copy.id
}

/// The imported agent of `mission` that was `thread` in the source.
async fn agent_of(d: &AkortDaemon, mission: &str, thread: &'static str) -> String {
    let ids: Vec<String> = d.read(|s| {
        let agents = s.internal.agents.iter();
        let ours = agents.filter(|(_, meta)| meta.mission_id == mission);
        ours.map(|(id, _)| id.clone()).collect()
    });
    assert_eq!(ids.len(), IMPORTED_THREADS);
    let read = d.query_ledger(move |sql| {
        let mut found = None;
        for id in ids {
            let meta = read_migrated_thread_meta(sql, &id).expect("origin");
            assert_ne!(
                meta.source_thread_id, "settled",
                "settled subagent must not be imported"
            );
            if meta.source_thread_id == thread {
                found = Some(id);
            }
        }
        Ok(found)
    });
    within("agent", read).await.expect("read").expect("agent")
}

async fn send(d: &AkortDaemon, mission: &str, agent: &str) {
    let target = v1::Target {
        mission_id: Some(mission.to_owned()),
        thread_id: Some(format!("thread-{agent}")),
        entity_id: Some(agent.to_owned()),
        ..local()
    };
    let stage = v1::StageBatchRequest {
        meta: meta(target.clone(), 0),
        batch_id: rid(),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        digest: akort_daemon_kernel::staging::digest(INPUT.as_bytes()),
        chunk: INPUT.as_bytes().to_vec(),
        final_chunk: true,
    };
    let message_ref = submit(d, stage).await.result;
    let request = v1::SendRequest {
        meta: meta(target, 0),
        message_ref,
        delivery_mode: Some(v1::SendDeliveryMode::Auto as i32),
        ..Default::default()
    };
    submit(d, request).await;
}

/// Sends to the agent that was `thread` and checks everything the harness received.
async fn continues(thread: &'static str, state: v1::AgentState) {
    let dir = TestDir::new(&format!("umcode-go-{thread}"));
    let source = TestDir::new(&format!("umcode-go-{thread}-src"));
    let workspace = TestDir::new(&format!("umcode-go-{thread}-ws"));
    let cwd = canonical(workspace.path());
    write_source(source.path(), &cwd);
    let d = open_seeded(&dir, clock());
    let mission = import(&d, &canonical(source.path())).await;
    let agent = agent_of(&d, &mission, thread).await;
    let row = d.read(|s| s.get::<v1::Agent>(&agent).cloned());
    assert_eq!(row.expect("agent").state(), state);
    send(&d, &mission, &agent).await;

    let route = d.read(|s| s.get::<v1::Pin>(&agent)?.route.clone());
    assert_eq!(route.expect("pinned").harness_key, "claude");
    let fake = Arc::new(FakeAdapter::new("claude", RuntimeClass::Multiplexed));
    let registry = RuntimeTable::empty().with(fake.clone() as Arc<dyn RuntimeAdapter>);
    let resolver = WorkspaceResolver::new([]).expect("resolver");
    let hibernator = Hibernator::new(
        d.clone(),
        Arc::new(FakeSampler::new(10.0)),
        clock(),
        Arc::new(akort_daemon_containment::process::ProcfsHost),
    )
    .with_registry(&registry)
    .with_launch_specs(Arc::new(resolver.with_state_dir(dir.path())));
    let hibernator = Arc::new(hibernator);
    let ledger = Arc::new(TurnLedger::new(d.clone()));
    let runner = PoolRunner::new(d.clone(), &registry, hibernator.clone(), ledger);
    // Rounds after the delivery would show a second turn or a turn for another agent.
    for _ in 0..8 {
        let drained = d.drain_agent_outbox_gated(&runner, hibernator.clone());
        within("drain", drained).await.expect("drain");
        within("resumes", hibernator.join_resumes()).await;
    }

    let turns = fake.delivered_turns();
    assert_eq!(turns.len(), 1, "one Send is one turn");
    let launches: Vec<(String, PathBuf)> = fake
        .launch_specs()
        .into_iter()
        .map(|(key, spec)| (key.agent_id, spec.cwd))
        .collect();
    assert_eq!(launches, [(agent.clone(), PathBuf::from(&cwd))]);

    let replay = turns[0].replay.as_ref().expect("replay");
    let history: Vec<(ReplayRole, &str)> = replay
        .messages
        .iter()
        .map(|message| (message.role, message.text.as_str()))
        .collect();
    let (question, answer) = (asked(thread), answered(thread));
    assert_eq!(
        history[..2],
        [
            (ReplayRole::Owner, question.as_str()),
            (ReplayRole::Agent, answer.as_str())
        ]
    );
    assert_eq!(history.len(), 3, "{history:?}");
    let (role, note) = history[2];
    assert_eq!(role, ReplayRole::System);
    let expected = match thread {
        "root" => "Imported from Umcode; nothing was resumed. Agents: 3.",
        "done" => "Imported from Umcode; not resumed. Status there: waiting.",
        _ => "Imported from Umcode; not resumed. Status there: pending.",
    };
    assert!(note.starts_with(expected), "{note}");
    assert_eq!((replay.covered_from, replay.covered_to), (1, 3));

    let received = format!("{}\n{}", render_replay(replay), turns[0].text);
    assert!(received.starts_with("<akort-handoff "), "{received}");
    let source_named = format!("Migrated from t3_code (thread {thread})");
    assert!(received.contains(&source_named), "{received}");
    assert_eq!(received.matches(INPUT).count(), 1, "{received}");
    assert_eq!(turns[0].text.matches(INPUT).count(), 1);
    for (other, ..) in THREADS.iter().filter(|(other, ..)| *other != thread) {
        assert!(!received.contains(&asked(other)), "{other}: {received}");
        assert!(!received.contains(&answered(other)), "{other}: {received}");
    }
    d.shutdown();
}

#[tokio::test]
async fn a_send_to_the_imported_root_delivers_its_own_history() {
    continues("root", v1::AgentState::Waiting).await;
}

#[tokio::test]
async fn a_send_to_an_imported_done_child_delivers_its_own_history() {
    continues("done", v1::AgentState::Done).await;
}

#[tokio::test]
async fn a_send_to_an_imported_failed_child_delivers_its_own_history() {
    continues("failed", v1::AgentState::Done).await;
}
