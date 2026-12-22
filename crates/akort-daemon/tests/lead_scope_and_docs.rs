//! Wave 3C Track D lane D5: lead direct-work nudges, context rotation, scope criteria and project docs end to end.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_daemon::authz::CanonicalRole;
use akort_daemon::docs::DocHints;
use akort_daemon::error::Rejection;
use akort_daemon::fixture::ids;
use akort_daemon::mcp::advisories::{
    AdvisoryTracker, CommandSample, DirectWorkCounts, DirectWorkTelemetry, DirectWorkThreshold,
    LeadDelegationNudge, SampleSession, UsageSample,
};
use akort_daemon::mcp::auth::next_pin_generation;
use akort_daemon::mcp::preamble::{
    DocKind, RoleInstructionContext, build_role_instructions, estimate_tokens,
};
use akort_daemon::mcp::tools::list_tools_for_role;
use akort_daemon::mcp::{McpError, McpTokenAuthority, MintTokenSpec, dispatch_builtin_tool};
use akort_daemon::mission::rotation::{RotationSink, arm_rotation_in_tx, seed_line};
use akort_daemon::plan_engine::scope::{check_scope_criteria, completion_gate};
use akort_daemon::state::{AgentMeta, RotationState};
use akort_daemon::{Actor, AkortDaemon, v1};
use common::{TestDir, clock, open_plain, open_seeded, owner};
use parking_lot::Mutex;
use serde_json::{Value, json};

// ---------------------------------------------------------------- shared harness (patterns from mcp_gateway.rs)

async fn ensure_agent(daemon: &AkortDaemon, agent_id: &str, role: &str, mission_id: &str) {
    let (agent_id, role, mission_id) =
        (agent_id.to_owned(), role.to_owned(), mission_id.to_owned());
    daemon
        .host(move |tx| {
            if tx.get::<v1::Agent>(&agent_id).is_some() {
                return Ok(());
            }
            tx.internal().agents.insert(
                agent_id.clone(),
                AgentMeta {
                    mission_id,
                    turn_id: format!("turn-{agent_id}"),
                    ..Default::default()
                },
            );
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &agent_id, 0)),
                parent_id: None,
                thread_id: format!("thread-{agent_id}"),
                title: agent_id.clone(),
                role_key: role,
                state: Some(v1::AgentState::Running as i32),
                overlay: None,
                pin_ref: None,
                stage_ref: None,
                child_count: 0,
                wave_id: None,
                execution_environment_id: ids::ENV_LOCAL.into(),
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("insert agent");
}

async fn ensure_live_pin(daemon: &AkortDaemon, agent_id: &str) -> u64 {
    let agent_id = agent_id.to_owned();
    daemon
        .host(move |tx| {
            if let Some(pin) = tx.get::<v1::Pin>(&agent_id) {
                return Ok(pin.generation);
            }
            let generation = next_pin_generation(tx, &agent_id, 1)?;
            let pin_ref = tx.make_ref("pins", &agent_id, generation);
            tx.put(v1::Pin {
                r#ref: Some(pin_ref.clone()),
                agent_id: agent_id.clone(),
                generation,
                ..Default::default()
            });
            if let Some(mut agent) = tx.get::<v1::Agent>(&agent_id).cloned() {
                agent.pin_ref = Some(pin_ref);
                tx.put(agent);
            }
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("seed live pin")
}

/// An agent actor with a minted token and a live pin, creating the agent when the seed lacks it.
async fn agent_actor(daemon: &AkortDaemon, agent_id: &str, role: &str, mission: &str) -> Actor {
    ensure_agent(daemon, agent_id, role, mission).await;
    let pin = ensure_live_pin(daemon, agent_id).await;
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(mission)
            .expect("mission")
            .owner_epoch
    });
    let minted = McpTokenAuthority::new()
        .expect("authority")
        .mint_agent_token(
            daemon,
            MintTokenSpec {
                agent_id: agent_id.into(),
                role_key: role.into(),
                mission_id: mission.into(),
                owner_epoch,
                pin_generation: pin,
            },
        )
        .await
        .expect("mint token");
    Actor::agent(minted.token_id, agent_id, role, mission, owner_epoch, pin)
}

async fn tool(
    daemon: &AkortDaemon,
    actor: &Actor,
    name: &str,
    args: Value,
) -> Result<Value, McpError> {
    dispatch_builtin_tool(daemon, actor, name, args)
        .await
        .map(|result| result.payload)
}

async fn docs(daemon: &AkortDaemon, actor: &Actor, args: Value) -> Result<Value, McpError> {
    tool(daemon, actor, "akort.docs", args).await
}

fn rejected(result: &Result<Value, McpError>) -> bool {
    match result {
        Err(_) => true,
        Ok(payload) => payload["phase"] == "rejected",
    }
}

fn cmeta(actor: &Actor, target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(target),
        expected_revision,
        device_id: actor.device.clone(),
    })
}

fn project_target(project: &str) -> v1::Target {
    v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        project_id: Some(project.into()),
        ..Default::default()
    }
}

fn ledger_target(mission: &str, agent: &str) -> v1::Target {
    v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(mission.into()),
        entity_id: Some(agent.into()),
        ..Default::default()
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn new_repo(dir: &TestDir, name: &str) -> PathBuf {
    let root = dir.path().join(name);
    std::fs::create_dir_all(&root).expect("repo dir");
    git(&root, &["init", "-q"]);
    root
}

/// The Owner binds the project's repo root, as `SetProjectRepo` does.
async fn bind_repo(daemon: &AkortDaemon, project: &str, root: &Path) {
    let receipt = daemon
        .submit(
            &owner(),
            v1::SetProjectRepoRequest {
                meta: cmeta(&owner(), project_target(project), 0),
                project_id: project.into(),
                repo_root: root.to_string_lossy().into_owned(),
            },
        )
        .await
        .expect("bind repo");
    common::assert_accepted(&receipt);
}

fn doc_text(id: &str, kind: &str, owns: &str, body: &str) -> String {
    format!(
        "---\nid: {id}\nkind: {kind}\ntitle: Title {id}\nsummary: About {id}\nowns_paths: [{owns}]\ntags: [t]\nlast_verified_commit: \n---\n{body}"
    )
}

fn upsert_args(id: &str, kind: &str, owns: &[&str], body: &str, head_sha: &str, rev: u64) -> Value {
    json!({
        "action": "upsert",
        "expected_revision": rev,
        "id": id,
        "kind": kind,
        "title": format!("Title {id}"),
        "summary": format!("About {id}"),
        "owns_paths": owns,
        "tags": ["t"],
        "head_sha": head_sha,
        "body": body,
    })
}

async fn docs_host<R: Send + 'static>(
    daemon: &AkortDaemon,
    f: impl FnOnce(&mut akort_daemon::storage::Tx) -> Result<R, Rejection> + Send + 'static,
) -> Result<R, Rejection> {
    daemon.host(f).await.expect("host")
}

/// Lets queued sink tasks enqueue their writer transaction, then waits for the writer to pass them.
async fn flush(daemon: &AkortDaemon) {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    daemon.host(|_| Ok(())).await.expect("host").expect("noop");
}

// ---------------------------------------------------------------- 1. lead direct work

#[derive(Default)]
struct RecordingSink(Mutex<Vec<(String, DirectWorkThreshold, DirectWorkCounts)>>);

impl DirectWorkTelemetry for RecordingSink {
    fn lead_direct_work(&self, nudge: &LeadDelegationNudge, counts: DirectWorkCounts) {
        self.0
            .lock()
            .push((nudge.agent_id.clone(), nudge.threshold, counts));
    }
}

#[test]
fn lead_direct_work_nudges_once_per_crossing_and_spares_trivial_fixes_and_read_only_checks() {
    let sink = Arc::new(RecordingSink::default());
    let tracker = AdvisoryTracker::new().with_telemetry(sink.clone());
    let lead = CanonicalRole::Lead;

    assert_eq!(
        tracker.record_file_edit("agent-trivial", lead, "src/a.rs", 30),
        None
    );
    assert_eq!(
        tracker.record_file_edit("agent-trivial", lead, "src/a.rs", 10),
        None,
        "40 changed lines in one file is still within bounds"
    );
    assert_eq!(tracker.take_nudge("agent-trivial"), None);
    assert!(
        sink.0.lock().is_empty(),
        "a trivial surgical fix is neither nudged nor recorded"
    );

    let agent = "agent-direct";
    assert_eq!(tracker.record_file_edit(agent, lead, "src/a.rs", 10), None);
    assert_eq!(tracker.record_file_edit(agent, lead, "src/b.rs", 20), None);
    let files = tracker
        .record_file_edit(agent, lead, "src/c.rs", 5)
        .expect("third file crosses the file threshold");
    assert_eq!(files.threshold, DirectWorkThreshold::FileEdits);
    assert!(
        files.hint().starts_with("lead_delegation_nudge:"),
        "{}",
        files.hint()
    );
    assert_eq!(
        tracker.record_file_edit(agent, lead, "src/d.rs", 1),
        None,
        "once per crossing"
    );
    let loc = tracker
        .record_file_edit(agent, lead, "src/a.rs", 10)
        .expect("more than 40 changed lines crosses the loc threshold");
    assert_eq!(loc.threshold, DirectWorkThreshold::ChangedLoc);
    assert_eq!(tracker.record_file_edit(agent, lead, "src/a.rs", 99), None);

    for command in [
        "git status",
        "git diff --stat",
        "rg lead_delegation src",
        "ls -la",
    ] {
        let heavy = CommandSample {
            command: command.into(),
            output_bytes: 1 << 20,
            elapsed: Duration::from_secs(60),
        };
        assert_eq!(
            tracker.record_command(agent, lead, &heavy),
            None,
            "{command}"
        );
    }
    let build = |output_bytes, secs| CommandSample {
        command: "cargo test -p akort-daemon".into(),
        output_bytes,
        elapsed: Duration::from_secs(secs),
    };
    let output = tracker
        .record_command(agent, lead, &build(5 * 1024, 1))
        .expect("more than 4 KiB of output");
    assert_eq!(output.threshold, DirectWorkThreshold::CommandOutput);
    assert_eq!(
        tracker.record_command(agent, lead, &build(9 * 1024, 1)),
        None
    );
    let duration = tracker
        .record_command(agent, lead, &build(0, 11))
        .expect("longer than 10s");
    assert_eq!(duration.threshold, DirectWorkThreshold::CommandDuration);
    assert_eq!(
        tracker.record_command(agent, CanonicalRole::Implementer, &build(1 << 20, 99)),
        None,
        "only leads are nudged"
    );

    let queued: Vec<_> = std::iter::from_fn(|| tracker.take_nudge(agent))
        .map(|nudge| nudge.threshold)
        .collect();
    assert_eq!(
        queued,
        [
            DirectWorkThreshold::FileEdits,
            DirectWorkThreshold::ChangedLoc,
            DirectWorkThreshold::CommandOutput,
            DirectWorkThreshold::CommandDuration
        ]
    );
    let recorded = sink.0.lock().clone();
    assert_eq!(recorded.len(), 4);
    assert_eq!(
        recorded[0].2,
        DirectWorkCounts {
            edited_files: 3,
            changed_loc: 35
        }
    );
    assert_eq!(
        recorded[1].2,
        DirectWorkCounts {
            edited_files: 4,
            changed_loc: 46
        }
    );
}

#[tokio::test]
async fn lead_direct_work_counters_persist_real_edited_files_and_changed_loc() {
    let dir = TestDir::new("lsd-direct");
    let daemon = open_seeded(&dir, clock());
    let lead = ids::AGENT_LOCATION_STREAM;
    let tracker = AdvisoryTracker::new();
    tracker.set_direct_work_sink(Arc::new(RotationSink::new(daemon.clone())));
    for (path, loc) in [("a.rs", 10), ("b.rs", 20), ("c.rs", 5), ("a.rs", 10)] {
        tracker.record_file_edit(lead, CanonicalRole::Lead, path, loc);
    }
    flush(&daemon).await;
    let row = |threshold: &str, column: &str| {
        common::count(
            &daemon,
            &format!(
                "SELECT {column} FROM lead_direct_work_counters WHERE agent_id = '{lead}' AND threshold = '{threshold}'"
            ),
        )
    };
    assert_eq!(row("file_edits", "edited_files"), 3);
    assert_eq!(row("file_edits", "changed_loc"), 35);
    assert_eq!(row("changed_loc", "edited_files"), 3);
    assert_eq!(row("changed_loc", "changed_loc"), 45);
    assert_eq!(
        common::count(
            &daemon,
            "SELECT SUM(crossings) FROM lead_direct_work_counters"
        ),
        2,
        "one crossing per threshold, not per edit"
    );
    common::shutdown(daemon);
}

// ---------------------------------------------------------------- 2. rotation

const OBJECTIVE: &str = "ship the courier stream rotation";
const ROT_MISSION: &str = "mission-rot";
const ROT_WAVE: &str = "wave-rot";
const ROT_LOCK: &str = "lock-rot";

fn session(session_gen: u64) -> SampleSession {
    SampleSession {
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: "acct".into(),
        session_gen,
    }
}

fn usage(tokens: u64, session_gen: u64) -> UsageSample {
    UsageSample {
        context_tokens: tokens,
        session: Some(session(session_gen)),
        ..Default::default()
    }
}

struct Rotation {
    _dir: TestDir,
    daemon: Arc<AkortDaemon>,
    tracker: AdvisoryTracker,
    lead: String,
    thread: String,
    role: CanonicalRole,
}

/// A lead (or sub_coordinator) with a child, a wave, a FileLock, a live session handle and a scope ledger.
async fn rotation_rig(role_key: &str, role: CanonicalRole) -> Rotation {
    let dir = TestDir::new("lsd-rotation");
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());
    let (lead, child) = ("agent-rot-lead".to_owned(), "agent-rot-child".to_owned());
    let thread = "thread-rot-lead".to_owned();
    let (rig_lead, rig_child, rig_role, rig_thread) = (
        lead.clone(),
        child.clone(),
        role_key.to_owned(),
        thread.clone(),
    );
    daemon
        .host(move |tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", ROT_MISSION, 1)),
                ..Default::default()
            });
            for (id, parent, thread, role_key) in [
                (&rig_lead, "agent-rot-root", &rig_thread, rig_role.as_str()),
                (&rig_child, rig_lead.as_str(), &"thread-rot-child".to_owned(), "implementer"),
            ] {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", id, 1)),
                    parent_id: Some(parent.into()),
                    thread_id: thread.clone(),
                    role_key: role_key.into(),
                    state: Some(v1::AgentState::Running as i32),
                    child_count: u64::from(id == &rig_lead),
                    wave_id: Some(ROT_WAVE.into()),
                    ..Default::default()
                });
                tx.internal().agents.insert(
                    id.clone(),
                    AgentMeta {
                        mission_id: ROT_MISSION.into(),
                        turn_id: format!("turn-{id}"),
                        turn_generation: 1,
                        ..Default::default()
                    },
                );
            }
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", &rig_lead, 1)),
                agent_id: rig_lead.clone(),
                route: Some(v1::RouteTarget {
                    harness_key: "claude".into(),
                    model_key: "opus".into(),
                    ..Default::default()
                }),
                account_key: "acct".into(),
                generation: 3,
                ..Default::default()
            });
            tx.put(v1::FileLock {
                r#ref: Some(tx.make_ref("file_locks", ROT_LOCK, 1)),
                canonical_path: "src/lib.rs".into(),
                holder_lane_id: rig_lead.clone(),
                ownership_version: 4,
                ..Default::default()
            });
            tx.sql
                .execute(
                    "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, session_gen)
                     VALUES (?1, 'claude', 'anthropic', 'acct', 'warm', 2)",
                    rusqlite::params![rig_lead],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed rotation rig");
    let receipt = daemon
        .submit(
            &owner(),
            v1::UpdateScopeRequest {
                meta: cmeta(&owner(), ledger_target(ROT_MISSION, &lead), 0),
                expected_revision: 0,
                patch: Some(v1::LeadScopePatch {
                    objective: Some(OBJECTIVE.into()),
                    criteria: vec![v1::ScopeCriterion {
                        id: "c-open".into(),
                        description: "rotation applies".into(),
                        state: Some(v1::ScopeCriterionState::Open as i32),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("scope ledger");
    common::assert_accepted(&receipt);
    let tracker = AdvisoryTracker::new();
    tracker.set_context_sink(Arc::new(RotationSink::new(daemon.clone())));
    Rotation {
        _dir: dir,
        daemon,
        tracker,
        lead,
        thread,
        role,
    }
}

impl Rotation {
    async fn sample(&self, tokens: u64, session_gen: u64) {
        self.tracker
            .record_usage(&self.lead, self.role, usage(tokens, session_gen));
        flush(&self.daemon).await;
    }

    /// Arms through the Wave 3C arming seam; production arms nowhere until Wave 4's settle-transaction state machine.
    async fn arm(&self, tokens: u64, session_gen: Option<u64>) {
        let lead = self.lead.clone();
        self.daemon
            .host(move |tx| {
                arm_rotation_in_tx(tx, &lead, tokens, session_gen.map(session).as_ref()).map(|_| ())
            })
            .await
            .expect("host")
            .expect("arm");
    }

    fn meta(&self) -> AgentMeta {
        self.daemon
            .read(|s| s.internal.agents.get(&self.lead).cloned().expect("meta"))
    }

    fn markers(&self) -> Vec<v1::TranscriptItem> {
        self.daemon.read(|s| {
            let mut items: Vec<_> = s
                .rows::<v1::TranscriptItem>()
                .values()
                .filter(|item| item.thread_id == self.thread)
                .cloned()
                .collect();
            items.sort_by_key(|item| item.ordinal);
            items
        })
    }

    fn marker_ids(&self, prefix: &str) -> Vec<String> {
        self.markers()
            .iter()
            .filter_map(|item| match &item.body {
                Some(v1::transcript_item::Body::Marker(m)) if m.marker_id.starts_with(prefix) => {
                    Some(m.marker_id.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn identity(&self) -> (v1::Agent, v1::Agent, v1::FileLock) {
        self.daemon.read(|s| {
            (
                s.get::<v1::Agent>(&self.lead).cloned().expect("lead"),
                s.get::<v1::Agent>("agent-rot-child")
                    .cloned()
                    .expect("child"),
                s.get::<v1::FileLock>(ROT_LOCK).cloned().expect("lock"),
            )
        })
    }
}

fn label(item: &v1::TranscriptItem) -> &str {
    match &item.body {
        Some(v1::transcript_item::Body::Marker(m)) => &m.label,
        _ => "",
    }
}

async fn rotation_preserves_identity(role_key: &str, role: CanonicalRole) {
    let rig = rotation_rig(role_key, role).await;
    let daemon = &rig.daemon;
    let (agent_before, child_before, lock_before) = rig.identity();

    rig.sample(100_000, 2).await;
    assert_eq!(
        rig.meta().last_context_tokens,
        100_000,
        "below 160k only tokens persist"
    );
    assert!(rig.meta().rotation.is_none());
    assert!(rig.marker_ids("advisory:").is_empty());

    rig.sample(161_000, 2).await;
    rig.sample(170_000, 2).await;
    assert_eq!(
        rig.marker_ids("advisory:rotation_advisory:").len(),
        1,
        "one advisory past 160k"
    );
    assert!(
        rig.meta().rotation.is_none(),
        "no intent before the hard cap"
    );

    rig.sample(191_000, 2).await;
    assert!(
        rig.meta().rotation.is_none(),
        "past 190k the sink advises but never arms"
    );
    rig.arm(191_000, Some(2)).await;
    let intent = rig.meta().rotation.expect("pending intent past 190k");
    assert_eq!(
        (intent.rotation_gen, intent.state, intent.target_session_gen),
        (1, RotationState::Pending, 3)
    );
    assert_eq!(rig.marker_ids("advisory:rotation_advisory:").len(), 1);
    assert!(
        daemon.apply_rotation(&rig.lead, 1).await.is_err(),
        "an unsettled turn is never rotated"
    );

    common::end_turn(daemon, &rig.lead)
        .await
        .expect("settle the turn");
    daemon
        .apply_rotation(&rig.lead, 1)
        .await
        .expect("apply rotation");
    assert_eq!(
        rig.meta().rotation.expect("intent").state,
        RotationState::Applied
    );

    let markers = rig.markers();
    let tail: Vec<_> = markers.iter().rev().take(2).rev().collect();
    assert_eq!(
        tail.iter().map(|item| label(item)).collect::<Vec<_>>(),
        ["restarted:compact", "rotation_seed:1"]
    );
    let seed = daemon
        .read(|s| seed_line(s, tail[1]))
        .expect("seed line resolves from the seed marker");
    assert!(seed.contains(&format!("Objective: {OBJECTIVE}")), "{seed}");
    assert!(seed.contains("c-open: rotation applies"), "{seed}");
    assert!(
        estimate_tokens(&seed) <= 512,
        "{} tokens",
        estimate_tokens(&seed)
    );

    let (agent_after, child_after, lock_after) = rig.identity();
    assert_eq!(agent_after.thread_id, agent_before.thread_id);
    assert_eq!(agent_after.parent_id, agent_before.parent_id);
    assert_eq!(agent_after.role_key, agent_before.role_key);
    assert_eq!(agent_after.child_count, agent_before.child_count);
    assert_eq!(agent_after.wave_id.as_deref(), Some(ROT_WAVE));
    assert_eq!(child_after.parent_id, child_before.parent_id);
    assert_eq!(child_after.wave_id, child_before.wave_id);
    assert_eq!(
        (
            &lock_after.canonical_path,
            &lock_after.holder_lane_id,
            lock_after.ownership_version
        ),
        (
            &lock_before.canonical_path,
            &lock_before.holder_lane_id,
            lock_before.ownership_version
        )
    );
    assert!(tail.iter().all(|item| item.wave_id == ROT_WAVE));
    common::shutdown(rig.daemon.clone());
}

#[tokio::test]
async fn rotation_preserves_identity_children_waves_locks() {
    rotation_preserves_identity("lead", CanonicalRole::Lead).await;
}

#[tokio::test]
async fn rotation_preserves_identity_children_waves_locks_for_sub_coordinator() {
    rotation_preserves_identity("sub_coordinator", CanonicalRole::SubCoordinator).await;
}

#[tokio::test]
async fn a_stale_sample_from_before_a_fresh_restart_never_arms_the_new_session() {
    let rig = rotation_rig("lead", CanonicalRole::Lead).await;
    // A FRESH restart opens the next session row; the live handle moves to generation 3.
    rig.daemon
        .host(|tx| {
            tx.sql
                .execute(
                    "UPDATE session_handles SET session_gen = 3 WHERE agent_id = 'agent-rot-lead'",
                    [],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("fresh session");
    rig.sample(195_000, 2).await;
    assert_eq!(
        rig.meta().last_context_tokens,
        195_000,
        "tokens still persist"
    );
    assert!(
        rig.meta().rotation.is_none(),
        "the old session's sample never arms a rotation"
    );
    assert!(rig.marker_ids("advisory:").is_empty());

    rig.arm(195_000, Some(2)).await;
    assert!(
        rig.meta().rotation.is_none(),
        "nor does it arm through the arming seam"
    );

    rig.sample(191_000, 3).await;
    assert!(rig.meta().rotation.is_none(), "the sink never arms");
    rig.arm(191_000, Some(3)).await;
    let intent = rig.meta().rotation.expect("the live session arms");
    assert_eq!(intent.target_session_gen, 4);

    let unsigned = UsageSample {
        context_tokens: 230_000,
        ..Default::default()
    };
    rig.tracker.record_usage(&rig.lead, rig.role, unsigned);
    flush(&rig.daemon).await;
    rig.arm(230_000, None).await;
    assert_eq!(
        rig.meta().rotation.expect("intent").rotation_gen,
        1,
        "an unsigned sample changes nothing"
    );
    common::shutdown(rig.daemon.clone());
}

// ---------------------------------------------------------------- 3. scope criteria

/// "completion_gate"/"CheckScopeCriteria" are tested directly: the `MarkDone` wiring that consumes them belongs to Track A.
fn gate_reasons(daemon: &AkortDaemon) -> Vec<String> {
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("ledger");
    daemon
        .read(|state| completion_gate(state, &conn, ids::ENV_LOCAL, ids::NODE_MAP_VIEW))
        .expect("completion gate")
        .into_iter()
        .map(|blocker| blocker.reason_code)
        .collect()
}

fn criteria_report(daemon: &AkortDaemon, agent: &str) -> v1::ScopeCriteriaReport {
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("ledger");
    check_scope_criteria(&conn, &ledger_target(ids::MISSION_LIVE, agent)).expect("report")
}

fn ledger_revision(daemon: &AkortDaemon, agent: &str) -> u64 {
    criteria_report(daemon, agent);
    common::count(
        daemon,
        &format!("SELECT revision FROM scope_ledgers WHERE agent_id = '{agent}'"),
    ) as u64
}

/// `completed`, `rejected:<code>` or `status:<code>` for one scope write.
async fn scope_write(
    daemon: &AkortDaemon,
    actor: &Actor,
    agent: &str,
    revision: u64,
    patch: v1::LeadScopePatch,
) -> String {
    let request = v1::UpdateScopeRequest {
        meta: cmeta(actor, ledger_target(ids::MISSION_LIVE, agent), revision),
        expected_revision: revision,
        patch: Some(patch),
    };
    match daemon.submit(actor, request).await {
        Ok(receipt) if common::phase(&receipt) == v1::ReceiptPhase::Completed => "completed".into(),
        Ok(receipt) => format!("rejected:{:?}", common::issue(&receipt)),
        Err(status) => format!("status:{:?}", status.code()),
    }
}

fn criterion(id: &str) -> v1::ScopeCriterion {
    v1::ScopeCriterion {
        id: id.into(),
        description: format!("criterion {id}"),
        state: Some(v1::ScopeCriterionState::Open as i32),
        ..Default::default()
    }
}

fn criteria_patch(criteria: Vec<v1::ScopeCriterion>) -> v1::LeadScopePatch {
    v1::LeadScopePatch {
        criteria,
        ..Default::default()
    }
}

#[tokio::test]
async fn open_scope_criteria_block_completion_until_verified_or_waived() {
    let dir = TestDir::new("lsd-scope");
    let daemon = open_seeded(&dir, clock());
    let lead_id = ids::AGENT_CLIENT;
    let lead = agent_actor(&daemon, lead_id, "lead", ids::MISSION_LIVE).await;
    let root = agent_actor(
        &daemon,
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
    )
    .await;
    assert!(
        gate_reasons(&daemon).is_empty(),
        "no ledger, no scope blocker"
    );

    let bind = v1::LeadScopePatch {
        objective: Some("map view parity".into()),
        plan_node_id: Some(ids::NODE_MAP_VIEW.into()),
        criteria: vec![criterion("c1"), criterion("c2"), criterion("c3")],
        ..Default::default()
    };
    assert_eq!(
        scope_write(&daemon, &lead, lead_id, 0, bind).await,
        "completed"
    );
    assert_eq!(gate_reasons(&daemon), ["scope_criteria_open"]);
    let report = criteria_report(&daemon, lead_id);
    assert_eq!((report.open.len(), report.complete), (3, false));

    let verified = |id: &str, evidence: Option<v1::Ref>| v1::ScopeCriterion {
        state: Some(v1::ScopeCriterionState::Verified as i32),
        evidence_ref: evidence,
        ..criterion(id)
    };
    let rev = ledger_revision(&daemon, lead_id);
    assert_eq!(
        scope_write(
            &daemon,
            &lead,
            lead_id,
            rev,
            criteria_patch(vec![verified("c1", None)])
        )
        .await,
        "rejected:Some(InvalidArgument)",
        "verified needs an evidence_ref"
    );
    let evidence = v1::Ref {
        kind: "artifacts".into(),
        id: "evidence-1".into(),
        ..Default::default()
    };
    assert_eq!(
        scope_write(
            &daemon,
            &lead,
            lead_id,
            rev,
            criteria_patch(vec![verified("c1", Some(evidence))])
        )
        .await,
        "completed"
    );
    assert_eq!(
        gate_reasons(&daemon),
        ["scope_criteria_open"],
        "c2 and c3 are still open"
    );

    let waived = |id: &str, by: &str, reason: &str| v1::ScopeCriterion {
        state: Some(v1::ScopeCriterionState::Waived as i32),
        waived_by: Some(by.into()),
        reason: Some(reason.into()),
        ..criterion(id)
    };
    let rev = ledger_revision(&daemon, lead_id);
    let lead_waive = scope_write(
        &daemon,
        &lead,
        lead_id,
        rev,
        criteria_patch(vec![waived("c2", &lead.principal, "not needed")]),
    )
    .await;
    assert!(
        lead_waive.contains("PermissionDenied"),
        "a lead cannot waive its own criteria: {lead_waive}"
    );
    assert_eq!(
        scope_write(
            &daemon,
            &root,
            lead_id,
            rev,
            criteria_patch(vec![waived("c2", &root.principal, "  ")])
        )
        .await,
        "rejected:Some(InvalidArgument)",
        "waiver needs a reason"
    );
    assert_eq!(
        scope_write(
            &daemon,
            &root,
            lead_id,
            rev,
            criteria_patch(vec![waived("c2", &root.principal, "superseded")])
        )
        .await,
        "completed",
        "a Root agent may waive"
    );
    assert_eq!(
        gate_reasons(&daemon),
        ["scope_criteria_open"],
        "c3 is still open"
    );
    let rev = ledger_revision(&daemon, lead_id);
    assert_eq!(
        scope_write(
            &daemon,
            &owner(),
            lead_id,
            rev,
            criteria_patch(vec![waived("c3", "owner", "owner call")])
        )
        .await,
        "completed",
        "the Owner may waive"
    );
    assert!(
        gate_reasons(&daemon).is_empty(),
        "verified and waived criteria no longer block"
    );
    let report = criteria_report(&daemon, lead_id);
    assert_eq!(
        (
            report.open.len(),
            report.verified.len(),
            report.waived.len(),
            report.complete
        ),
        (0, 1, 2, true)
    );
    common::shutdown(daemon);
}

// ---------------------------------------------------------------- 4. docs over MCP, end to end

fn commit_file(root: &Path, rel: &str, text: &str, message: &str) -> String {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, text).expect("write");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", message]);
    git(root, &["rev-parse", "HEAD"])
}

fn ids_of(payload: &Value, key: &str) -> Vec<String> {
    payload[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key}: {payload}"))
        .iter()
        .map(|doc| doc["id"].as_str().expect("id").to_owned())
        .collect()
}

#[tokio::test]
async fn docs_over_mcp_end_to_end() {
    let dir = TestDir::new("lsd-docs");
    let daemon = open_seeded(&dir, clock());
    let root = new_repo(&dir, "repo");
    commit_file(&root, "crates/stream/src/lib.rs", "fn a() {}\n", "c1");
    let c1 = commit_file(&root, "crates/stale/src/lib.rs", "fn s() {}\n", "c1b");
    bind_repo(&daemon, ids::PROJECT_ATLAS, &root).await;
    let lead_id = ids::AGENT_LOCATION_STREAM;
    let lead = agent_actor(&daemon, lead_id, "lead", ids::MISSION_LIVE).await;

    let written = docs(
        &daemon,
        &lead,
        upsert_args(
            "stream.inv",
            "invariant",
            &["crates/stream/"],
            "# Stream invariants\nPositions are never reordered.\n",
            "",
            0,
        ),
    )
    .await
    .expect("upsert invariant");
    assert_eq!(written["phase"], "completed", "{written}");
    assert!(
        root.join(".akort/docs/invariants/stream.inv.md").is_file(),
        "rel_path defaults to <kind>s/<id>.md (overview.md at the root) under .akort/docs"
    );
    docs(
        &daemon,
        &lead,
        upsert_args(
            "stream.dom",
            "domain",
            &["crates/stream/"],
            "# Courier stream\nPositions are batched before fan-out.\n",
            "",
            0,
        ),
    )
    .await
    .expect("upsert domain");

    let index = docs(&daemon, &lead, json!({ "action": "index" }))
        .await
        .expect("index");
    let mut indexed = ids_of(&index, "docs");
    indexed.sort();
    assert_eq!(indexed, ["stream.dom", "stream.inv"]);

    let matched = docs(
        &daemon,
        &lead,
        json!({ "action": "for_files", "paths": ["crates/stream/src/lib.rs"] }),
    )
    .await
    .expect("for_files");
    assert_eq!(
        ids_of(&matched, "docs")[0],
        "stream.inv",
        "invariants first: {matched}"
    );
    assert!(
        matched["docs"]
            .as_array()
            .expect("docs")
            .iter()
            .all(|doc| doc.get("body").is_none()),
        "for_files is metadata only: {matched}"
    );

    for i in 0..34 {
        docs(
            &daemon,
            &lead,
            upsert_args(
                &format!("bulk{i:02}"),
                "domain",
                &["crates/stream/"],
                "# Bulk\nx\n",
                "",
                0,
            ),
        )
        .await
        .expect("bulk upsert");
    }
    let wide = docs(
        &daemon,
        &lead,
        json!({ "action": "for_files", "paths": ["crates/stream/src/lib.rs"] }),
    )
    .await
    .expect("wide for_files");
    assert_eq!(ids_of(&wide, "docs").len(), 32);
    assert_eq!(wide["truncated"], true);
    assert_eq!(ids_of(&wide, "docs")[0], "stream.inv");

    let hits = docs(
        &daemon,
        &lead,
        json!({ "action": "search", "query": "batched fan-out" }),
    )
    .await
    .expect("search");
    assert_eq!(hits["hits"][0]["doc_id"], "stream.dom", "{hits}");

    let small = docs(
        &daemon,
        &lead,
        json!({ "action": "read", "id": "stream.dom" }),
    )
    .await
    .expect("read");
    assert!(small["body"].as_str().expect("body").contains("batched"));

    let big_body: String = "# Big\n".to_owned()
        + &(0..5)
            .map(|i| format!("## Part {i}\n{}\n", "word ".repeat(225)))
            .collect::<String>();
    docs(
        &daemon,
        &lead,
        upsert_args("big.doc", "domain", &["crates/big/"], &big_body, "", 0),
    )
    .await
    .expect("a doc under 1500 tokens is accepted");
    let big = docs(&daemon, &lead, json!({ "action": "read", "id": "big.doc" }))
        .await
        .expect("read big");
    assert!(
        big.get("body").is_none() && big["toc"].as_array().is_some_and(|t| t.len() == 6),
        "TOC over 1,200 tokens: {big}"
    );
    let section = docs(
        &daemon,
        &lead,
        json!({ "action": "read", "id": "big.doc", "section": "part-2" }),
    )
    .await
    .expect("read section");
    assert!(section["body"].as_str().expect("section body").len() / 4 <= 1_200);

    let monolith = "# Monolith\n".to_owned() + &"x".repeat(6_100);
    let over = docs(
        &daemon,
        &lead,
        upsert_args("mono", "domain", &["crates/mono/"], &monolith, "", 0),
    )
    .await;
    assert!(
        rejected(&over),
        "an upsert over 1,500 tokens is rejected: {over:?}"
    );
    assert!(!root.join(".akort/docs/domains/mono.md").exists());

    let hints = DocHints::new(daemon.clone());
    let ctx = RoleInstructionContext {
        mission_id: ids::MISSION_LIVE.into(),
        agent_id: lead_id.into(),
        thread_id: "thread-lead".into(),
        depth: 1,
        worktree_path: None,
        owned_files: vec!["crates/stream/src/lib.rs".into()],
        interaction_mode: None,
        stages: vec![],
    };
    let instructions = build_role_instructions(CanonicalRole::Lead, &[]).for_turn_one(&ctx, &hints);
    let section = instructions
        .sections
        .iter()
        .find(|s| s.id == "matching_doc_ids")
        .expect("turn-1 doc hint section");
    assert!(
        section.body.starts_with("- [kind=invariant] stream.inv"),
        "the invariant leads the hint even though 36 docs match: {}",
        section.body
    );
    assert!(
        section.body.lines().count() > 1,
        "background pointers follow: {}",
        section.body
    );
    assert!(
        !section.body.contains("batched before fan-out"),
        "pointers only, never bodies"
    );
    let _ = DocKind::Invariant;

    docs(
        &daemon,
        &lead,
        upsert_args(
            "stale.doc",
            "domain",
            &["crates/stale/"],
            "# Stale\nowned code\n",
            &c1,
            0,
        ),
    )
    .await
    .expect("verified doc");
    let none_stale = docs(&daemon, &lead, json!({ "action": "list_stale" }))
        .await
        .expect("list_stale");
    assert_eq!(none_stale["docs"], json!([]));
    let c2 = commit_file(&root, "crates/stale/src/lib.rs", "fn s() { 1; }\n", "c2");
    let head = c2.clone();
    docs_host(&daemon, move |tx| {
        akort_daemon::docs::stale::on_head_advanced(tx, ids::NODE_MAP_VIEW, &head)
    })
    .await
    .expect("head advanced");
    let stale = docs(&daemon, &lead, json!({ "action": "list_stale" }))
        .await
        .expect("list_stale");
    assert_eq!(ids_of(&stale, "docs"), ["stale.doc"], "{stale}");
    assert_eq!(
        stale["docs"][0]["stale_files"],
        json!(["crates/stale/src/lib.rs"])
    );
    let verified = docs(
        &daemon,
        &lead,
        json!({ "action": "mark_verified", "id": "stale.doc", "head_sha": c2 }),
    )
    .await
    .expect("mark_verified");
    assert_eq!(verified["phase"], "completed", "{verified}");
    let cleared = docs(&daemon, &lead, json!({ "action": "list_stale" }))
        .await
        .expect("list_stale");
    assert_eq!(cleared["docs"], json!([]));
    common::shutdown(daemon);
}

// ---------------------------------------------------------------- 5. crash reconcile

async fn put(
    daemon: &AkortDaemon,
    project: &str,
    rel: &str,
    body: &str,
    expected: u64,
) -> Result<v1::Receipt, tonic::Status> {
    daemon
        .submit(
            &owner(),
            v1::DocsUpsertRequest {
                meta: cmeta(&owner(), project_target(project), 0),
                rel_path: rel.into(),
                body: body.as_bytes().to_vec(),
                expected_revision: expected,
            },
        )
        .await
}

async fn search_ids(daemon: &AkortDaemon, project: &str, query: &str) -> Vec<String> {
    let request = v1::DocsSearchRequest {
        window: Some(v1::Window {
            target: Some(project_target(project)),
            ..Default::default()
        }),
        query: query.into(),
        kind: None,
    };
    daemon
        .query_ledger(move |sql| akort_daemon::docs::search(sql, &request))
        .await
        .expect("search")
        .rows
        .into_iter()
        .map(|hit| format!("{}#{}", hit.doc_id, hit.section_slug))
        .collect()
}

async fn indexed_revision(daemon: &AkortDaemon, rel: &str) -> u64 {
    let rel = rel.to_owned();
    daemon
        .query_ledger(move |sql| {
            Ok(sql.query_row(
                "SELECT revision FROM project_docs WHERE project_id = 'proj-atlas' AND rel_path = ?1",
                [rel],
                |row| row.get::<_, i64>(0),
            )? as u64)
        })
        .await
        .expect("revision")
}

#[tokio::test]
async fn docs_upsert_crash_reconciles_disk_wins() {
    let dir = TestDir::new("lsd-crash");
    let daemon = open_seeded(&dir, clock());
    let root = new_repo(&dir, "repo");
    bind_repo(&daemon, ids::PROJECT_ATLAS, &root).await;
    let docs_dir = root.join(".akort/docs");
    let old = doc_text("a", "domain", "src", "# A\nwalrus\n");
    put(&daemon, ids::PROJECT_ATLAS, "a.md", &old, 0)
        .await
        .expect("v1");
    let second = doc_text("b", "domain", "lib", "# B\nheron\n");
    put(&daemon, ids::PROJECT_ATLAS, "b.md", &second, 0)
        .await
        .expect("b");

    // Window 1: the file was renamed into place but the index transaction never committed.
    let new = old.replace("walrus", "narwhal");
    let request = v1::DocsUpsertRequest {
        meta: cmeta(&owner(), project_target(ids::PROJECT_ATLAS), 0),
        rel_path: "a.md".into(),
        body: new.clone().into_bytes(),
        expected_revision: 1,
    };
    let rolled = docs_host(&daemon, move |tx| {
        akort_daemon::docs::upsert(tx, &request)?;
        Err::<(), _>(akort_daemon::error::issue(v1::IssueCode::Unsupported))
    })
    .await;
    assert!(rolled.is_err());
    assert_eq!(
        std::fs::read_to_string(docs_dir.join("a.md")).expect("a"),
        new
    );
    assert_eq!(
        indexed_revision(&daemon, "a.md").await,
        1,
        "the index still describes the old file"
    );
    assert_eq!(
        search_ids(&daemon, ids::PROJECT_ATLAS, "walrus").await,
        ["a#a"]
    );
    let clobber = put(&daemon, ids::PROJECT_ATLAS, "a.md", &old, 1).await;
    assert!(
        clobber.is_err()
            || common::phase(clobber.as_ref().expect("receipt")) == v1::ReceiptPhase::Rejected,
        "an unreconciled disk edit is never clobbered by a CAS write: {clobber:?}"
    );
    assert_eq!(
        std::fs::read_to_string(docs_dir.join("a.md")).expect("a"),
        new
    );
    akort_daemon::docs::reconcile(&daemon)
        .await
        .expect("reconcile window 1");
    assert_eq!(indexed_revision(&daemon, "a.md").await, 2);
    assert!(
        search_ids(&daemon, ids::PROJECT_ATLAS, "walrus")
            .await
            .is_empty()
    );
    assert_eq!(
        search_ids(&daemon, ids::PROJECT_ATLAS, "narwhal").await,
        ["a#a"]
    );

    // Window 2: the index committed, then the file changed on disk before the next reconcile.
    let edited = second.replace("heron", "ibis");
    std::fs::write(docs_dir.join("b.md"), &edited).expect("disk edit");
    assert_eq!(
        search_ids(&daemon, ids::PROJECT_ATLAS, "heron").await,
        ["b#b"]
    );
    akort_daemon::docs::reconcile(&daemon)
        .await
        .expect("reconcile window 2");
    assert_eq!(indexed_revision(&daemon, "b.md").await, 2);
    assert!(
        search_ids(&daemon, ids::PROJECT_ATLAS, "heron")
            .await
            .is_empty()
    );
    assert_eq!(
        search_ids(&daemon, ids::PROJECT_ATLAS, "ibis").await,
        ["b#b"]
    );
    assert_eq!(
        std::fs::read_to_string(docs_dir.join("b.md")).expect("b"),
        edited,
        "disk is never rewritten"
    );
    akort_daemon::docs::reconcile(&daemon)
        .await
        .expect("idempotent");
    assert_eq!(indexed_revision(&daemon, "a.md").await, 2);

    let sub = docs_dir.join("sub");
    std::fs::create_dir_all(&sub).expect("sub");
    let age = |name: &str, minutes: u64| {
        let file = std::fs::File::create(sub.join(name)).expect("temp file");
        file.set_modified(
            std::time::SystemTime::from(daemon.now()) - Duration::from_secs(minutes * 60),
        )
        .expect("mtime");
    };
    age(".old.md.tmp-1", 61);
    age(".fresh.md.tmp-2", 59);
    akort_daemon::docs::reconcile(&daemon).await.expect("gc");
    let left: Vec<_> = std::fs::read_dir(&sub)
        .expect("sub")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        left,
        [".fresh.md.tmp-2"],
        "temp files older than 1h are collected"
    );
    common::shutdown(daemon);
}

// ---------------------------------------------------------------- 6. binding

#[tokio::test]
async fn docs_reads_and_writes_never_cross_projects() {
    let dir = TestDir::new("lsd-bind-docs");
    let daemon = open_seeded(&dir, clock());
    let root = new_repo(&dir, "repo");
    bind_repo(&daemon, ids::PROJECT_ATLAS, &root).await;
    let lead = agent_actor(
        &daemon,
        ids::AGENT_LOCATION_STREAM,
        "lead",
        ids::MISSION_LIVE,
    )
    .await;
    docs(
        &daemon,
        &lead,
        upsert_args(
            "atlas.only",
            "domain",
            &["a/"],
            "# Atlas\nsecret-atlas-term\n",
            "",
            0,
        ),
    )
    .await
    .expect("atlas doc");

    let write = daemon
        .submit(
            &lead,
            v1::DocsUpsertRequest {
                meta: cmeta(&lead, project_target(ids::PROJECT_BEACON), 0),
                rel_path: "x.md".into(),
                body: doc_text("x", "domain", "a", "x").into_bytes(),
                expected_revision: 0,
            },
        )
        .await
        .expect_err("cross-project write");
    assert_eq!(write.code(), tonic::Code::PermissionDenied);
    for args in [
        json!({ "action": "upsert", "expected_revision": 0, "id": "x", "kind": "domain", "title": "t", "summary": "s", "project_id": ids::PROJECT_BEACON }),
        json!({ "action": "search", "query": "secret", "project_id": ids::PROJECT_BEACON }),
    ] {
        let attempt = docs(&daemon, &lead, args)
            .await
            .expect_err("no project selector exists on the MCP tool");
        assert_eq!(attempt.code(), "INVALID_ARGUMENT");
    }
    let usage_mission_project = daemon
        .read(|s| {
            s.get::<v1::Mission>(ids::MISSION_USAGE)
                .map(|m| m.project_id.clone())
        })
        .expect("mission");
    let outsider = agent_actor(&daemon, "agent-other-project", "lead", ids::MISSION_USAGE).await;
    let seen = docs(
        &daemon,
        &outsider,
        json!({ "action": "search", "query": "secret-atlas-term" }),
    )
    .await;
    let leaked = seen
        .as_ref()
        .is_ok_and(|v| v["hits"].as_array().is_some_and(|h| !h.is_empty()));
    assert!(
        !leaked || usage_mission_project == ids::PROJECT_ATLAS,
        "an agent of another project must not read atlas docs: {seen:?}"
    );
    common::shutdown(daemon);
}

#[tokio::test]
async fn update_scope_without_plan_edit_is_permission_denied_over_grpc_and_mcp() {
    let dir = TestDir::new("lsd-bind-scope");
    let daemon = open_seeded(&dir, clock());
    let reviewer = agent_actor(&daemon, "agent-rev-scope", "reviewer", ids::MISSION_LIVE).await;
    let target = ledger_target(ids::MISSION_LIVE, ids::AGENT_LOCATION_STREAM);
    let denied = daemon
        .submit(
            &reviewer,
            v1::UpdateScopeRequest {
                meta: cmeta(&reviewer, target, 0),
                expected_revision: 0,
                patch: Some(v1::LeadScopePatch {
                    objective: Some("x".into()),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect_err("gRPC UpdateScope without PlanEdit");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    let over_mcp = tool(
        &daemon,
        &reviewer,
        "akort.scope_manage",
        json!({ "action": "update", "agent_id": ids::AGENT_LOCATION_STREAM, "expected_revision": 0, "objective": "x" }),
    )
    .await
    .expect_err("MCP scope_manage update without PlanEdit");
    assert_eq!(over_mcp.code(), "PERMISSION_DENIED");
    common::shutdown(daemon);
}

#[tokio::test]
async fn turn_one_preamble_includes_the_doc_hint() {
    let dir = TestDir::new("lsd-bind-hint");
    let daemon = open_seeded(&dir, clock());
    let root = new_repo(&dir, "repo");
    bind_repo(&daemon, ids::PROJECT_ATLAS, &root).await;
    let lead_id = ids::AGENT_LOCATION_STREAM;
    let lead = agent_actor(&daemon, lead_id, "lead", ids::MISSION_LIVE).await;
    docs(
        &daemon,
        &lead,
        upsert_args(
            "hint.inv",
            "invariant",
            &["crates/hint/"],
            "# Hint\nbody text\n",
            "",
            0,
        ),
    )
    .await
    .expect("invariant doc");
    let ctx = RoleInstructionContext {
        mission_id: ids::MISSION_LIVE.into(),
        agent_id: lead_id.into(),
        thread_id: "thread-lead".into(),
        depth: 1,
        worktree_path: None,
        owned_files: vec!["crates/hint/src/lib.rs".into()],
        interaction_mode: None,
        stages: vec![],
    };
    let with = build_role_instructions(CanonicalRole::Lead, &[])
        .for_turn_one(&ctx, &DocHints::new(daemon.clone()));
    with.verify_bounds().expect("bounded");
    let rendered = with.render();
    assert!(rendered.contains("[kind=invariant] hint.inv"), "{rendered}");
    assert!(!rendered.contains("body text"));
    let unmatched = RoleInstructionContext {
        owned_files: vec!["elsewhere/x.rs".into()],
        ..ctx
    };
    let without = build_role_instructions(CanonicalRole::Lead, &[])
        .for_turn_one(&unmatched, &DocHints::new(daemon.clone()));
    assert!(
        without.sections.iter().all(|s| s.id != "matching_doc_ids"),
        "no hint without a matching doc"
    );
    common::shutdown(daemon);
}

// ---------------------------------------------------------------- 7. role isolation

fn action_enum(tools: &[akort_daemon::mcp::ToolDefinition], name: &str) -> Option<Vec<String>> {
    let tool = tools.iter().find(|tool| tool.name == name)?;
    Some(
        tool.input_schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum")
            .iter()
            .map(|v| v.as_str().expect("action").to_owned())
            .collect(),
    )
}

#[test]
fn scope_manage_and_docs_surfaces_are_isolated_per_role() {
    const READ_ONLY_DOCS: [&str; 4] = ["index", "for_files", "search", "read"];
    const FULL_DOCS: [&str; 8] = [
        "index",
        "for_files",
        "search",
        "read",
        "upsert",
        "mark_verified",
        "list_stale",
        "rebuild_index",
    ];
    const SCHEDULE_TOOLS: [&str; 3] = [
        "akort.schedule_task",
        "akort.list_scheduled_tasks",
        "akort.delete_scheduled_task",
    ];
    let mut counts = Vec::new();
    for role in CanonicalRole::ALL {
        let tools = list_tools_for_role(role);
        counts.push(tools.len());
        let scope = action_enum(&tools, "akort.scope_manage");
        let docs = action_enum(&tools, "akort.docs");
        let coordinator = matches!(
            role,
            CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead
        );
        for name in SCHEDULE_TOOLS {
            assert_eq!(
                tools.iter().any(|tool| tool.name == name),
                coordinator,
                "{role:?} {name}"
            );
        }
        let scope_reader = matches!(role, CanonicalRole::Reviewer | CanonicalRole::SpecReviewer);
        match (coordinator, scope_reader) {
            (true, _) => {
                assert_eq!(
                    scope.as_deref(),
                    Some(&["get".into(), "update".into(), "check_criteria".into()][..]),
                    "{role:?}"
                );
                assert_eq!(
                    docs.as_deref(),
                    Some(&FULL_DOCS.map(String::from)[..]),
                    "{role:?}"
                );
            }
            (false, true) => {
                assert_eq!(
                    scope.as_deref(),
                    Some(&["get".into(), "check_criteria".into()][..]),
                    "{role:?}"
                );
            }
            (false, false) => assert_eq!(scope, None, "{role:?} must not list scope_manage"),
        }
        if !coordinator {
            let docs = docs.unwrap_or_default();
            assert!(
                !docs
                    .iter()
                    .any(|a| matches!(a.as_str(), "upsert" | "rebuild_index" | "mark_verified")),
                "{role:?} {docs:?}"
            );
            if !matches!(role, CanonicalRole::Tester | CanonicalRole::Watcher) {
                assert_eq!(docs, READ_ONLY_DOCS, "{role:?}");
            }
        }
    }
    assert_eq!(counts, common::ROLE_TOOL_COUNTS);
}

// ---------------------------------------------------------------- 8. external baseline

#[tokio::test]
async fn rebuild_index_baselines_the_real_architecture_docs_as_external() {
    let dir = TestDir::new("lsd-external");
    let daemon = open_seeded(&dir, clock());
    let root = new_repo(&dir, "repo");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/architecture");
    let target = root.join("docs/architecture");
    std::fs::create_dir_all(&target).expect("target");
    let mut copied = 0;
    for entry in std::fs::read_dir(&source)
        .expect("docs/architecture")
        .flatten()
    {
        if entry.path().extension().is_some_and(|ext| ext == "md") {
            std::fs::copy(entry.path(), target.join(entry.file_name())).expect("copy");
            copied += 1;
        }
    }
    bind_repo(&daemon, ids::PROJECT_ATLAS, &root).await;
    let lead = agent_actor(
        &daemon,
        ids::AGENT_LOCATION_STREAM,
        "lead",
        ids::MISSION_LIVE,
    )
    .await;
    let rebuilt = docs(&daemon, &lead, json!({ "action": "rebuild_index" }))
        .await
        .expect("rebuild");
    assert_eq!(rebuilt["phase"], "completed", "{rebuilt}");
    let files = common::count(
        &daemon,
        "SELECT COUNT(*) FROM project_docs WHERE kind = 'external'",
    );
    let sections = common::count(
        &daemon,
        "SELECT COUNT(*) FROM project_doc_sections s JOIN project_docs d ON d.doc_id = s.doc_id WHERE d.kind = 'external' AND s.level IN (2, 3)",
    );
    let all_sections = common::count(
        &daemon,
        "SELECT COUNT(*) FROM project_doc_sections s JOIN project_docs d ON d.doc_id = s.doc_id WHERE d.kind = 'external'",
    );
    eprintln!(
        "external baseline: {copied} source files, {files} indexed, {sections} H2-H3 sections ({all_sections} incl. H1)"
    );
    assert_eq!(
        (files, sections),
        (10, 94),
        "expected baseline 10 files / 94 H2-H3 sections"
    );
    let hits = docs(
        &daemon,
        &lead,
        json!({ "action": "search", "query": "delegation nudge" }),
    )
    .await
    .expect("search");
    assert!(
        hits["hits"].as_array().is_some_and(|h| !h.is_empty()),
        "external docs are searchable: {hits}"
    );
    let external = docs(
        &daemon,
        &lead,
        json!({ "action": "index", "kind": "external", "limit": 50 }),
    )
    .await
    .expect("index");
    assert_eq!(ids_of(&external, "docs").len(), 10);
    let refuse = docs(
        &daemon,
        &lead,
        upsert_args("arch.x", "domain", &["a/"], "x", "", 0),
    )
    .await;
    assert!(refuse.is_ok(), "ordinary docs still write beside externals");
    common::shutdown(daemon);
}

// ---------------------------------------------------------------- 9. budget bench

fn p95(samples: &mut [Duration]) -> Duration {
    samples.sort();
    samples[(samples.len() * 95).div_ceil(100) - 1]
}

#[tokio::test]
#[ignore = "budget bench: cargo test --release -p akort-daemon --test lead_scope_and_docs -- --ignored --nocapture"]
async fn docs_budget_bench_at_300_docs_by_8_sections() {
    let dir = TestDir::new("lsd-bench");
    let daemon = open_seeded(&dir, clock());
    let root = new_repo(&dir, "repo");
    let docs_dir = root.join(".akort/docs");
    std::fs::create_dir_all(&docs_dir).expect("docs dir");
    let mut bytes = 0;
    for d in 0..300 {
        let mut body = String::new();
        for s in 0..8 {
            body.push_str(&format!(
                "## Section {s} of {d}\nword{d} topic{s} shared text about leases and locks {}\n",
                "filler ".repeat(290)
            ));
        }
        let text = doc_text(
            &format!("d{d}"),
            "overview",
            &format!("crates/c{}/src", d % 50),
            &body,
        );
        bytes += text.len();
        std::fs::write(docs_dir.join(format!("d{d}.md")), text).expect("doc");
    }
    bind_repo(&daemon, ids::PROJECT_ATLAS, &root).await;
    let started = Instant::now();
    let receipt = daemon
        .submit(
            &owner(),
            v1::DocsRebuildIndexRequest {
                meta: cmeta(&owner(), project_target(ids::PROJECT_ATLAS), 0),
            },
        )
        .await
        .expect("rebuild");
    let rebuild = started.elapsed();
    common::assert_accepted(&receipt);
    let sections = common::count(&daemon, "SELECT COUNT(*) FROM project_docs_fts");

    let mut search = Vec::new();
    for i in 0..200 {
        let request = v1::DocsSearchRequest {
            window: Some(v1::Window {
                target: Some(project_target(ids::PROJECT_ATLAS)),
                ..Default::default()
            }),
            query: format!("leases topic{} word{}", i % 8, i * 7 % 300),
            kind: None,
        };
        search.push(
            daemon
                .query_ledger(move |sql| {
                    let start = Instant::now();
                    akort_daemon::docs::search(sql, &request)?;
                    Ok(start.elapsed())
                })
                .await
                .expect("search"),
        );
    }
    let search_p95 = p95(&mut search);
    let request = v1::DocsForFilesRequest {
        target: Some(project_target(ids::PROJECT_ATLAS)),
        paths: (0..64)
            .map(|i| format!("crates/c{i}/src/deep/mod{i}.rs"))
            .collect(),
    };
    let for_files = daemon
        .query_ledger(move |sql| {
            let start = Instant::now();
            akort_daemon::docs::for_files(sql, &request)?;
            Ok(start.elapsed())
        })
        .await
        .expect("for_files");
    let mut holds = Vec::new();
    for i in 0..20u64 {
        let request = v1::DocsUpsertRequest {
            meta: cmeta(&owner(), project_target(ids::PROJECT_ATLAS), 0),
            rel_path: "leaf.md".into(),
            body: doc_text(
                "leaf",
                "domain",
                "src",
                &format!(
                    "# L\n{}\n",
                    if i % 2 == 0 { "y" } else { "z" }.repeat(5_000)
                ),
            )
            .into_bytes(),
            expected_revision: i,
        };
        holds.push(
            docs_host(&daemon, move |tx| {
                let start = Instant::now();
                akort_daemon::docs::upsert(tx, &request).map(|_| start.elapsed())
            })
            .await
            .expect("upsert"),
        );
    }
    holds.sort();
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    eprintln!(
        "docs budgets [{profile}] corpus {:.1} MB / 300 docs / {sections} sections: rebuild {rebuild:?} (<=3s), search p95 {search_p95:?} (<=20ms), for_files(64) {for_files:?} (<=5ms), upsert hold p50 {:?} max {:?} (~22ms accepted)",
        bytes as f64 / 1e6,
        holds[10],
        holds[19],
    );
    assert_eq!(sections, 2400);
    common::shutdown(daemon);
}
