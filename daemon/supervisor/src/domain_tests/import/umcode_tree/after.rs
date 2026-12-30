//! What an imported tree does after its commit: nothing by itself, a Send when the owner sends one, and never a landing.

use std::sync::{Arc, Mutex};

use rusqlite::params;

use akort_daemon_plan_engine::pr_sync::{
    ForgeCheck, ForgeClient, ForgeError, ForgePr, ForgePrState, ForgeToken, GITHUB, token_key,
};
use akort_daemon_runtime::mesh::SecretVault;
use akort_daemon_runtime::mesh::vault::MemoryVault;

use super::super::umcode_support::{Agent, within};
use super::*;
use crate::plan_engine::commit_dag::CommitDagOutcome;
use crate::plan_engine::verify::{StopAt, VerifyConfig, run_one};
use crate::pr_poller::PrSync;

/// Answers every poll with one open, green PR and records each call.
struct Forge {
    head: String,
    calls: Mutex<Vec<String>>,
}

impl ForgeClient for Forge {
    fn pull_request<'a>(
        &'a self,
        _: &'a ForgeToken,
        repo: &'a str,
        number: u64,
    ) -> crate::Io<'a, Result<ForgePr, ForgeError>> {
        let mut calls = self.calls.lock().expect("calls");
        calls.push(format!("poll {repo}#{number}"));
        let answer = ForgePr {
            state: ForgePrState::Open,
            head_sha: self.head.clone(),
            checks: Ok(vec![ForgeCheck {
                name: "build".into(),
                status: v1::CheckStatus::Success,
            }]),
        };
        Box::pin(async move { Ok(answer) })
    }

    fn merge_pr<'a>(
        &'a self,
        _: &'a ForgeToken,
        repo: &'a str,
        number: u64,
        _: &'a str,
    ) -> crate::Io<'a, Result<akort_daemon_plan_engine::pr_sync::ForgeMergeOutcome, ForgeError>>
    {
        let mut calls = self.calls.lock().expect("calls");
        calls.push(format!("merge {repo}#{number}"));
        Box::pin(async { Ok(akort_daemon_plan_engine::pr_sync::ForgeMergeOutcome::Merged) })
    }
}

/// One poll round and one forge outbox drain; returns what the forge was asked.
async fn forge_calls(rig: &Rig, head: &str) -> Vec<String> {
    let vault = Arc::new(MemoryVault::new());
    let key = token_key(GITHUB);
    let record = akort_daemon_plan_engine::pr_sync::vault_record(
        "env:GH_TOKEN",
        "ghp_UNITprovisioned0123456789",
    );
    let stored = vault.put(&key, record.as_bytes());
    within("token", stored).await.expect("token");
    let forge = Arc::new(Forge {
        head: head.to_owned(),
        calls: Mutex::default(),
    });
    let sync = PrSync::new(forge.clone(), vault);
    within("poll", sync.run_once(&rig.daemon))
        .await
        .expect("poll");
    let drained = within("drain", sync.drain_outbox(&rig.daemon)).await;
    drained.expect("drain");
    let calls = forge.calls.lock().expect("calls");
    calls.clone()
}

/// No agent runs, and no outbox row, session, pin or forge call exists.
async fn assert_quiet(rig: &Rig, source: &Source, when: &str) {
    let running = rig.daemon.read(|s| {
        let agents = s.rows::<v1::Agent>().values();
        agents.filter(|a| a.state() == AgentState::Running).count()
    });
    assert_eq!(running, 0, "running agents {when}");
    for table in [
        "SELECT COUNT(*) FROM outbox",
        "SELECT COUNT(*) FROM session_handles",
    ] {
        assert_eq!(rig.count(table).await, 0, "{table} {when}");
    }
    assert!(
        rig.daemon.read(|s| s.rows::<v1::Pin>().is_empty()),
        "{when}"
    );
    let calls = forge_calls(rig, &source.head).await;
    assert_eq!(calls, [""; 0], "{when}");
}

#[tokio::test]
async fn nothing_starts_after_commit_reopen_ticks_or_an_explicit_run_ready() {
    let source = Source::full("quiet");
    let rig = Rig::new("quiet").await;
    let imported = rig.import(&source, DuplicatePolicy::Skip, &[]).await;
    let mission = imported.mission("r");
    assert_quiet(&rig, &source, "after commit").await;
    rig.tick().await;
    assert_quiet(&rig, &source, "after ticks").await;
    let rig = rig.reopen().await;
    assert_quiet(&rig, &source, "after a reopen").await;

    let target = v1::Target {
        mission_id: Some(mission.clone()),
        ..Default::default()
    };
    let ran = rig
        .ok(v1::RunReadyRequest {
            meta: rig.meta(target, 0),
            selection_ref: None,
        })
        .await;
    assert_eq!(ran.revision, 2, "both unfinished nodes were ready");
    for title in ["Node n3", "Node n4"] {
        let node = rig.node(&mission, title);
        let running = rig.daemon.read(|s| s.internal.nodes[&node.id].running);
        assert!(running && node.owner.is_empty(), "{title}");
    }
    assert_quiet(&rig, &source, "after RunReady").await;
    rig.tick().await;
    assert_quiet(&rig, &source, "after RunReady and ticks").await;
    let rig = rig.reopen().await;
    assert_quiet(&rig, &source, "after RunReady and a reopen").await;
}

/// The open Send intents of `agent`, and the open intents of everyone else.
async fn intents(rig: &Rig, agent: &Agent) -> (i64, i64) {
    let id = agent.id.clone();
    let read = rig.daemon.query_ledger(move |sql| {
        let ours =
            "SELECT COUNT(*) FROM outbox WHERE state != 'done' AND target_id = ?1 AND kind = ?2";
        let ours = sql.query_row(ours, params![id, crate::outbox::OUTBOX_KIND_SEND], |r| {
            r.get(0)
        })?;
        let all = "SELECT COUNT(*) FROM outbox WHERE state != 'done'";
        let all: i64 = sql.query_row(all, [], |r| r.get(0))?;
        Ok((ours, all - ours))
    });
    within("intents", read).await.expect("intents")
}

#[tokio::test]
async fn an_auto_send_queues_one_turn_for_exactly_the_agent_it_names() {
    let source = Source::full("send");
    for (thread, state, own) in [
        ("r", AgentState::Waiting, "Build the importer"),
        ("a", AgentState::Done, "Write part a"),
        ("b", AgentState::Failed, "Write part b"),
    ] {
        let rig = Rig::new("send").await;
        let imported = rig.import(&source, DuplicatePolicy::Skip, &[]).await;
        let agent = rig.agent(&imported.mission("r"), thread).await;
        assert_eq!(rig.state_of(&agent), state, "{thread}");
        let before = rig.texts(&agent);
        let note = before.last().expect("note");
        assert_eq!(before[0], own, "{thread}");
        assert!(note.starts_with("Imported from Umcode"), "{note}");

        rig.send(&agent, "Carry on", v1::SendDeliveryMode::Auto, vec![])
            .await;
        assert_eq!(intents(&rig, &agent).await, (1, 0), "{thread}");
        let pins: Vec<String> = rig
            .daemon
            .read(|s| s.rows::<v1::Pin>().keys().cloned().collect());
        assert_eq!(pins, std::slice::from_ref(&agent.id), "{thread}");
        let mut after = rig.texts(&agent);
        assert_eq!(after.pop().as_deref(), Some("Carry on"), "{thread}");
        assert_eq!(after, before, "{thread}");
        let origin = &rig.origins(&agent.mission).await[&agent.id];
        assert_eq!(origin.source_thread_id, thread);
        assert_eq!(origin.imported_through_ordinal, before.len() as u64);
    }
}

fn node_target(node: &v1::PlanNode) -> v1::Target {
    v1::Target {
        node_id: Some(node.id.clone()),
        ..Default::default()
    }
}

#[tokio::test]
async fn an_imported_lane_never_lands_its_open_pr() {
    let source = Source::full("land");
    let rig = Rig::new("land").await;
    let imported = rig.import(&source, DuplicatePolicy::Skip, &[]).await;
    let mission = imported.mission("r");
    let lane = || rig.node(&mission, "#1 Fix · open");
    let pr_id = "pr-acme/app-1";

    let target = v1::Target {
        entity_id: Some(pr_id.into()),
        ..Default::default()
    };
    rig.ok(v1::WatchPrRequest {
        meta: rig.meta(target, 0),
        enabled: true,
    })
    .await;
    assert_eq!(forge_calls(&rig, &source.head).await, ["poll acme/app#1"]);
    let lane_id = lane().id;
    rig.daemon.read(|s| {
        let pr = s.get::<v1::PullRequest>(pr_id).expect("pr");
        assert_eq!(
            (pr.head_sha.as_str(), &pr.lane_id),
            (source.head.as_str(), &lane_id)
        );
        let checks = s.rows::<v1::PrCheck>().values();
        let checks: Vec<_> = checks.map(|c| (c.pr_id.as_str(), c.status())).collect();
        assert_eq!(checks, [(pr_id, v1::CheckStatus::Success)]);
    });

    rig.ok(v1::PlanVerifyLaneRequest {
        meta: rig.meta(node_target(&lane()), 0),
        baseline_ref: Some(v1::Ref {
            kind: "baselines".into(),
            id: source.head.clone(),
            ..Default::default()
        }),
        head_sha: source.head.clone(),
    })
    .await;
    let config = VerifyConfig::default();
    let verified = within("verify", run_one(&rig.daemon, &config, StopAt::Settled)).await;
    assert!(verified.expect("verify").is_some());
    let attested = rig.daemon.read(|s| {
        let meta = &s.internal.nodes[&lane_id];
        meta.attestation.clone().expect("attestation")
    });
    assert_eq!(
        (attested.passed, &attested.head_sha),
        (Some(true), &source.head)
    );

    let landed = rig
        .submit(v1::LandLaneRequest {
            meta: rig.meta(node_target(&lane()), lane().revision),
            head_sha: source.head.clone(),
            attestation_ref: None,
        })
        .await;
    assert_eq!(landed.phase(), v1::ReceiptPhase::Rejected, "{landed:?}");
    let code = landed.issue.expect("issue").code();
    assert_eq!(code, v1::IssueCode::InvalidArgument);
    assert!(rig.daemon.read(|s| s.rows::<v1::LandingStage>().is_empty()));
    let calls = forge_calls(&rig, &source.head).await;
    assert_eq!(calls, ["poll acme/app#1"], "never a merge");
}

#[tokio::test]
async fn an_imported_plan_accepts_new_nodes() {
    let source = Source::full("grow");
    let rig = Rig::new("grow").await;
    let imported = rig.import(&source, DuplicatePolicy::Skip, &[]).await;
    let added = rig.add_node(&imported.mission("r")).await;
    assert!(matches!(added, CommitDagOutcome::Accepted(_)), "{added:?}");
}
