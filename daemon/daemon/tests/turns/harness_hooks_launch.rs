//! Post-3C harness hooks H2, H5 and H6 through the production runner and `UpdateRole`.

use std::sync::Arc;

use crate::common;
use akort_daemon_authz::authz::{CanonicalRole, custom_roles, effective_role_class};
use akort_daemon_harness::doc_hints::DocHints;
use akort_daemon_harness::hibernation::Hibernator;
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::TurnLedger;
use akort_daemon_kernel::outbox::OUTBOX_KIND_SEND;
use akort_daemon_kernel::session::{
    DispatchBlock, HandleState, LaunchMarker, RuntimeClass, SessionBinding, SessionHandle,
    SessionKey,
};
use akort_daemon_kernel::state::AgentMeta;
use akort_daemon_kernel::tokens::estimate_tokens;
use akort_daemon_mcp::mcp::preamble::MAX_DOC_HINT_TOKENS;
use akort_daemon_mission::harness::session_store::{
    self as store, DispatchAuthorization, DispatchCheck,
};
use akort_daemon_mission::mission::{
    AgentDispatch, AgentDispatchAction, AgentOutboxPayload, AgentRunner, DispatchError,
    send_intent_key,
};
use akort_daemon_runtime::bound;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_workspace::docs;
use akort_daemon_workspace::docs::hints::{DocHint, DocHintSource, DocKind};
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_proto::v1;
use akort_providers::pool::{FakeAdapter, FakeCall, LaunchSpec, RuntimeAdapter};
use akort_providers::registry::RuntimeTable;
use common::{TestDir, entity, meta, owner};

struct Specs;

impl LaunchSpecSource for Specs {
    fn launch_spec(
        &self,
        _: &akort_daemon_kernel::state::DaemonState,
        _: &SessionKey,
    ) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec::default())
    }
}

struct Hints(Vec<DocHint>);

impl DocHintSource for Hints {
    fn matching_doc_ids(&self, _: &str, _: &[String]) -> Vec<DocHint> {
        self.0.clone()
    }
}

fn many_hints() -> Vec<DocHint> {
    let mut hints = vec![DocHint {
        id: "arch-invariants".into(),
        summary: "Never bypass the fence".into(),
        kind: DocKind::Invariant,
    }];
    hints.extend((0..40).map(|n| DocHint {
        id: format!("background-doc-{n:02}"),
        summary: "Long background explanation of a subsystem".into(),
        kind: DocKind::Background,
    }));
    hints
}

/// Revokes `a1`'s lease while turn 1's instructions are being assembled.
struct RevokingHints(Arc<AkortDaemon>);

impl DocHintSource for RevokingHints {
    fn matching_doc_ids(&self, _: &str, _: &[String]) -> Vec<DocHint> {
        tokio::runtime::Handle::current().block_on(revoke_lease(&self.0, "a1"));
        Vec::new()
    }
}

struct Rig {
    dir: TestDir,
    daemon: Arc<AkortDaemon>,
    adapter: Arc<FakeAdapter>,
    hibernator: Arc<Hibernator>,
    runner: PoolRunner,
    key: SessionKey,
}

async fn rig(label: &str, hints: Vec<DocHint>) -> Rig {
    rig_with(label, |_| Arc::new(Hints(hints))).await
}

async fn rig_with(
    label: &str,
    hints: impl FnOnce(Arc<AkortDaemon>) -> Arc<dyn DocHintSource>,
) -> Rig {
    rig_of(label, RuntimeClass::PerSessionSubprocess, hints).await
}

async fn rig_of(
    label: &str,
    class: RuntimeClass,
    hints: impl FnOnce(Arc<AkortDaemon>) -> Arc<dyn DocHintSource>,
) -> Rig {
    let dir = TestDir::new(label);
    let daemon = AkortDaemon::open(
        akort_daemon_runtime::daemon::DaemonConfig::new(dir.path()).with_clock(common::clock()),
    )
    .expect("open daemon");
    let key = SessionKey {
        agent_id: "a1".into(),
        harness_key: "claude".into(),
        provider_key: "claude".into(),
        account_key: "acct".into(),
    };
    bound::harness::write(&daemon, |tx| {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", "a1", 1)),
            thread_id: "thread-a1".into(),
            role_key: "implementer".into(),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        });
        tx.internal().agents.insert(
            "a1".into(),
            AgentMeta {
                mission_id: "mission-1".into(),
                turn_generation: 0,
                ..Default::default()
            },
        );
        Ok(())
    })
    .await
    .expect("seed agent");
    let adapter = Arc::new(FakeAdapter::new("claude", class));
    let registry = RuntimeTable::empty().with(adapter.clone());
    let hibernator = Arc::new(
        Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            common::clock(),
            Arc::new(akort_daemon_containment::process::ProcfsHost),
        )
        .with_registry(&registry)
        .with_launch_specs(Arc::new(Specs)),
    );
    let runner = PoolRunner::new(
        daemon.clone(),
        &registry,
        hibernator.clone(),
        Arc::new(TurnLedger::new(daemon.clone())),
    )
    .with_doc_hints(hints(daemon.clone()));
    let rig = Rig {
        dir,
        daemon,
        adapter,
        hibernator,
        runner,
        key,
    };
    rig.pin().await;
    rig
}

impl Rig {
    /// Pins `a1` with the complete route identity the dispatch gate requires and a healthy account.
    async fn pin(&self) {
        let key = self.key.clone();
        bound::harness::write(&self.daemon, move |tx| {
            store::put_live_pin(tx, &key);
            let mut pin = tx.get::<v1::Pin>(&key.agent_id).cloned().expect("pin");
            if let Some(route) = pin.route.as_mut() {
                route.model_key = "claude-sonnet".into();
                route.pool_key = "claude-pool".into();
            }
            tx.put(pin);
            if tx.get::<v1::Account>(&key.account_key).is_none() {
                tx.put(v1::Account {
                    r#ref: Some(tx.make_ref("accounts", &key.account_key, 1)),
                    harness_key: key.harness_key.clone(),
                    label: key.account_key.clone(),
                    status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                    health: Some(v1::AccountHealth::Healthy as i32),
                    ..Default::default()
                });
                akort_daemon_routing::routing::accounts::register_source(
                    tx,
                    &key.harness_key,
                    &key.account_key,
                    &key.account_key,
                    0,
                    akort_daemon_routing::routing::accounts::SourceBinding::OwnHome,
                )
                .expect("source");
            }
            Ok(())
        })
        .await
        .expect("pin");
    }

    async fn warm(&self) {
        let spec = LaunchSpec::default();
        let binding = SessionBinding::fresh(
            self.adapter
                .prepare(&self.key, &spec)
                .await
                .expect("prepare"),
        );
        let launch = self
            .adapter
            .spawn(&self.key, &spec, &binding)
            .await
            .expect("spawn");
        let key = self.key.clone();
        bound::harness::write(&self.daemon, move |tx| {
            store::create_warm(tx, &key, &launch, 0)
        })
        .await
        .expect("create warm");
    }

    async fn revoke_lease(&self, holder: &str) {
        revoke_lease(&self.daemon, holder).await;
    }

    /// The live pin's session, hibernated with a native session a wake would resume.
    async fn hibernated(&self) {
        let key = self.key.clone();
        bound::harness::write(&self.daemon, move |tx| {
            store::put_handle(
                tx,
                &SessionHandle {
                    key,
                    external_session_id: Some("ext-cold".into()),
                    state: HandleState::Hibernated,
                    process_gen: 1,
                    session_gen: 1,
                    resume_attempt_id: None,
                    launch_marker: LaunchMarker::Idle,
                    control_channel_uri: None,
                    process_group_token: None,
                    session_bind_token: None,
                    last_delivered_ordinal: 0,
                    last_activity_ms: 0,
                    checkpoint_ref: None,
                },
            )
        })
        .await
        .expect("hibernated session");
    }

    /// A pending Send outbox intent for turn 1, as `SendRequest` writes one.
    async fn enqueue_send(&self, text: &str) {
        self.transcript(1).await;
        let mut payload = serde_json::to_value(AgentOutboxPayload::Send {
            agent_id: "a1".into(),
            thread_id: "thread-a1".into(),
            turn_id: "turn-a1-1".into(),
            turn_generation: 1,
            payload_text: text.into(),
            attachments: Vec::new(),
            command_id: "cmd-1".into(),
            actor: String::new(),
            device_id: String::new(),
            target_bytes: Vec::new(),
            result_ref_bytes: Vec::new(),
            revision: 0,
        })
        .expect("payload");
        bound::harness::write(&self.daemon, move |tx| {
            payload["origin"] = serde_json::to_value(store::turn_fence(tx, "a1")).expect("origin");
            tx.enqueue(
                send_intent_key("a1", "", "", "cmd-1"),
                OUTBOX_KIND_SEND,
                ("agents", "a1"),
                serde_json::to_vec(&payload).expect("payload"),
            );
            Ok(())
        })
        .await
        .expect("enqueue send");
    }

    async fn drain(&self) -> akort_daemon_mission::mission::AgentOutboxReport {
        let report = self
            .daemon
            .drain_agent_outbox_gated(&self.runner, self.hibernator.clone())
            .await
            .expect("drain");
        self.hibernator.join_resumes().await;
        report
    }

    fn processes(&self) -> usize {
        self.daemon.read(|s| {
            s.rows::<v1::OwnedProcess>()
                .values()
                .filter(|process| process.agent_id == "a1")
                .count()
        })
    }

    fn launches(&self) -> usize {
        self.adapter
            .calls()
            .iter()
            .filter(|call| matches!(call, FakeCall::Spawn(_) | FakeCall::Resume { .. }))
            .count()
    }

    async fn clear_leases(&self) {
        bound::harness::write(&self.daemon, |tx| {
            tx.remove::<v1::Lease>("lease-1");
            Ok(())
        })
        .await
        .expect("clear lease");
    }

    async fn transcript(&self, turn: u64) {
        bound::harness::write(&self.daemon, move |tx| {
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &format!("item-{turn}"), 1)),
                thread_id: "thread-a1".into(),
                turn_id: format!("turn-a1-{turn}"),
                ordinal: turn,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("transcript");
    }

    async fn authorize(&self) -> DispatchAuthorization {
        bound::harness::write(&self.daemon, |tx| {
            Ok(match store::check_dispatch(tx, "a1") {
                DispatchCheck::Authorized(auth) => auth,
                other => panic!("not authorized: {other:?}"),
            })
        })
        .await
        .expect("authorize")
    }

    async fn dispatch(&self, turn: u64, text: &str) -> Result<(), DispatchError> {
        let authorization = self.authorize().await;
        self.dispatch_as(authorization, turn, text).await
    }

    /// Delivers turn `turn` under a claim authorized earlier, as the outbox worker hands it over.
    async fn dispatch_as(
        &self,
        authorization: DispatchAuthorization,
        turn: u64,
        text: &str,
    ) -> Result<(), DispatchError> {
        self.transcript(turn).await;
        let intent_key = format!("intent-{turn}");
        // LD2: delivery reserves against a claimed row (a refused, requeued one is re-claimed at the next generation, as the worker does).
        let claim_generation = self
            .daemon
            .host(move |tx| {
                let payload = serde_json::json!({ "origin": store::turn_fence(tx, "a1") });
                tx.sql
                    .execute(
                        "INSERT INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
                         VALUES (?1, 'send_agent', ?2, 'claimed', 1, 0, 'agents', 'a1')
                         ON CONFLICT(intent_key) DO UPDATE SET state = 'claimed', claim_generation = claim_generation + 1
                         WHERE state = 'pending'",
                        rusqlite::params![intent_key, payload.to_string().into_bytes()],
                    )
                    .unwrap();
                let generation: i64 = tx
                    .sql
                    .query_row(
                        "SELECT claim_generation FROM outbox WHERE intent_key = ?1",
                        [&intent_key],
                        |row| row.get(0),
                    )
                    .unwrap();
                if let Some(meta) = tx.internal().agents.get_mut("a1") {
                    meta.active_attempt = None;
                }
                Ok(generation as u64)
            })
            .await
            .unwrap()
            .unwrap();
        self.runner
            .dispatch(AgentDispatch {
                intent_key: format!("intent-{turn}"),
                claim_generation,
                agent_id: "a1".into(),
                thread_id: "thread-a1".into(),
                turn_id: format!("turn-a1-{turn}"),
                turn_generation: turn,
                command_id: format!("cmd-{turn}"),
                action: AgentDispatchAction::Send {
                    payload_text: text.into(),
                },
                attachments: Vec::new(),
                origin: store::TurnFence {
                    turn_gen: authorization.turn_gen,
                    pin_gen: authorization.pin_gen,
                },
                authorization: Some(authorization),
            })
            .await
            .map(drop)
    }

    fn spawned(&self) -> usize {
        self.adapter
            .calls()
            .iter()
            .filter(|call| matches!(call, FakeCall::Spawn(_)))
            .count()
    }
}

async fn revoke_lease(daemon: &AkortDaemon, holder: &str) {
    let holder = holder.to_owned();
    bound::harness::write(daemon, move |tx| {
        tx.put(v1::Lease {
            r#ref: Some(tx.make_ref("leases", "lease-1", 1)),
            holder_id: holder,
            state: Some(v1::LeaseState::Revoking as i32),
            ..Default::default()
        });
        Ok(())
    })
    .await
    .expect("revoke lease");
}

fn fenced(error: &DispatchError) -> bool {
    matches!(error, DispatchError::Transient(reason) if reason.contains("AdmissionFenced") || reason.contains("Revoking"))
}

#[tokio::test]
async fn revoking_lease_refuses_launch_and_active_lease_allows_it() {
    let rig = rig("hooks-h6-launch", Vec::new()).await;
    let claimed = rig.authorize().await;
    rig.revoke_lease("a1").await;
    assert!(
        matches!(
            bound::harness::write(&rig.daemon, |tx| Ok(store::check_dispatch(tx, "a1")))
                .await
                .expect("check"),
            DispatchCheck::Blocked(DispatchBlock::AdmissionFenced)
        ),
        "the claim gate takes no new work while the lease is revoking"
    );

    let refused = rig
        .dispatch_as(claimed, 1, "hello")
        .await
        .expect_err("fenced launch");
    assert!(fenced(&refused), "{refused:?}");
    assert_eq!(rig.spawned(), 0, "no process starts under a REVOKING lease");
    assert_eq!(rig.processes(), 0);
    assert!(rig.adapter.delivered_turns().is_empty());

    rig.clear_leases().await;
    rig.dispatch(1, "hello")
        .await
        .expect("active lease allows launch");
    assert_eq!(rig.spawned(), 1);
    assert_eq!(rig.adapter.delivered_turns().len(), 1);
}

#[tokio::test]
async fn revoking_lease_blocks_warm_reuse_without_touching_the_process() {
    let rig = rig("hooks-h6-warm", Vec::new()).await;
    rig.warm().await;
    let claimed = rig.authorize().await;
    rig.revoke_lease("a1").await;

    let refused = rig
        .dispatch_as(claimed, 1, "hello")
        .await
        .expect_err("fenced reuse");
    assert!(fenced(&refused), "{refused:?}");
    assert!(rig.adapter.delivered_turns().is_empty());
    assert_eq!(rig.adapter.live_sessions(&rig.key), 1, "live process kept");
    assert!(
        !rig.adapter
            .calls()
            .iter()
            .any(|call| matches!(call, FakeCall::Terminate(_)))
    );

    rig.clear_leases().await;
    rig.dispatch(1, "hello")
        .await
        .expect("active lease allows reuse");
    assert_eq!(rig.adapter.delivered_turns().len(), 1);
}

#[tokio::test]
async fn revoking_lease_holds_a_cold_resume_at_the_real_outbox_gate() {
    let rig = rig("hooks-h6-cold", Vec::new()).await;
    rig.hibernated().await;
    rig.enqueue_send("hello").await;
    rig.revoke_lease("a1").await;

    let report = rig.drain().await;

    assert_eq!(report.claimed, 0, "{report:?}");
    assert_eq!(rig.launches(), 0, "no cold resume under a REVOKING lease");
    assert_eq!(rig.processes(), 0, "no process row");
    let key = rig.key.clone();
    let handle = bound::harness::write(&rig.daemon, move |tx| store::load(tx.sql, &key))
        .await
        .expect("load")
        .expect("handle");
    assert_eq!(
        (handle.state, handle.session_gen),
        (HandleState::Hibernated, 1)
    );

    rig.clear_leases().await;
    rig.drain().await;
    rig.drain().await;
    assert_eq!(
        rig.launches(),
        1,
        "the settled lease lets the resume through"
    );
    assert_eq!(rig.adapter.delivered_turns().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_during_turn_one_preparation_delivers_nothing() {
    let rig = rig_with("hooks-h6-prep", |daemon| Arc::new(RevokingHints(daemon))).await;
    rig.warm().await;

    let refused = rig.dispatch(1, "hello").await.expect_err("fenced delivery");

    assert!(fenced(&refused), "{refused:?}");
    assert!(
        rig.adapter.delivered_turns().is_empty(),
        "the lease and session are rechecked after the prompt is assembled"
    );
    assert_eq!(rig.adapter.live_sessions(&rig.key), 1, "live process kept");
}

fn git(root: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}");
}

#[tokio::test]
async fn turn_one_hints_docs_for_the_spawned_owned_files_before_any_lane_lock() {
    let rig = rig_with("hooks-h5-real", |daemon| Arc::new(DocHints::new(daemon))).await;
    let root = rig.dir.path().join("repo");
    std::fs::create_dir_all(&root).expect("repo dir");
    git(&root, &["init", "-q"]);
    bound::harness::write(&rig.daemon, |tx| {
        tx.put(v1::Project {
            r#ref: Some(tx.make_ref("projects", "proj-h5", 1)),
            ..Default::default()
        });
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", "mission-1", 1)),
            project_id: "proj-h5".into(),
            ..Default::default()
        });
        tx.internal().agents.get_mut("a1").expect("a1").owned_files =
            vec!["crates/hint/src/lib.rs".into()];
        Ok(())
    })
    .await
    .expect("project, mission and spawn record");
    let project = Some(v1::CommandMeta {
        target: Some(v1::Target {
            project_id: Some("proj-h5".into()),
            ..Default::default()
        }),
        ..Default::default()
    });
    let (bind, upsert) = (
        v1::SetProjectRepoRequest {
            meta: project.clone(),
            project_id: "proj-h5".into(),
            repo_root: root.to_string_lossy().into_owned(),
        },
        v1::DocsUpsertRequest {
            meta: project,
            rel_path: "hint.md".into(),
            body: "---\nid: hint.domain\nkind: domain\ntitle: Hint\nsummary: Never bypass the hint fence\nowns_paths: [crates/hint/]\ntags: [t]\nlast_verified_commit: \n---\n# Hint\nbody text\n".into(),
            expected_revision: 0,
        },
    );
    let admitted = bound::projects::read_repo_root(&bind.repo_root);
    rig.daemon
        .host(move |tx| {
            docs::set_project_repo(tx, &bind, admitted)?;
            docs::upsert(tx, &upsert)
        })
        .await
        .expect("host")
        .expect("indexed doc");
    rig.warm().await;

    rig.dispatch(1, "first task").await.expect("turn 1");

    let turns = rig.adapter.delivered_turns();
    let section = hint_section(&turns[0].text);
    assert!(
        section.contains("hint.domain"),
        "only a path match surfaces a non-invariant doc: {section}"
    );
    assert!(!turns[0].text.contains("body text"), "pointers only");
}

fn hint_section(text: &str) -> &str {
    let (_, tail) = text
        .split_once("## Matching Docs\n")
        .expect("turn-1 payload carries the doc pointer section");
    tail.split("\n\n").next().expect("section body")
}

#[tokio::test]
async fn turn_one_carries_bounded_tagged_doc_pointers_and_turn_two_does_not() {
    let rig = rig("hooks-h5", many_hints()).await;
    rig.warm().await;

    rig.dispatch(1, "first task").await.expect("turn 1");
    rig.dispatch(2, "second task").await.expect("turn 2");

    let turns = rig.adapter.delivered_turns();
    assert_eq!(turns.len(), 2);
    let first = &turns[0].text;
    assert!(first.contains("agent_id: a1"), "{first}");
    assert!(first.ends_with("## Message\nfirst task"), "{first}");
    let section = hint_section(first);
    assert!(estimate_tokens(section) <= MAX_DOC_HINT_TOKENS, "{section}");
    assert!(
        section.starts_with("- [kind=invariant] arch-invariants"),
        "invariants lead and are tagged: {section}"
    );
    assert!(
        section.lines().all(|line| line.starts_with("- ")),
        "pointers only, no doc bodies: {section}"
    );
    assert!(
        section.lines().count() < many_hints().len(),
        "truncated to budget"
    );
    assert_eq!(
        turns[1].text, "second task",
        "later turns carry neither instructions nor hints"
    );
}

async fn update_role(
    daemon: &AkortDaemon,
    role_key: &str,
    config: &akort_daemon_authz::role_config::RoleConfigOverride,
) -> v1::Receipt {
    let bytes = serde_json::to_vec(config).expect("config json");
    let staged = daemon
        .submit(
            &owner(),
            v1::StageBatchRequest {
                meta: meta(entity(role_key), 0),
                batch_id: common::rid(),
                purpose: Some(v1::StagePurpose::Config as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(&bytes),
                chunk: bytes,
                final_chunk: true,
            },
        )
        .await
        .expect("stage config")
        .result
        .expect("staged ref");
    daemon
        .submit(
            &owner(),
            v1::UpdateRoleRequest {
                meta: meta(entity(role_key), 0),
                config_ref: Some(staged),
            },
        )
        .await
        .expect("update role")
}

async fn class_of(daemon: &AkortDaemon, role_key: &str) -> Option<CanonicalRole> {
    let role_key = role_key.to_owned();
    daemon
        .query_ledger(move |sql| Ok(effective_role_class(sql, &role_key)))
        .await
        .expect("ledger read")
}

fn base_rows(daemon: &AkortDaemon) -> i64 {
    common::count(daemon, "SELECT COUNT(*) FROM custom_role_bases")
}

fn with_base(base: Option<&str>) -> akort_daemon_authz::role_config::RoleConfigOverride {
    akort_daemon_authz::role_config::RoleConfigOverride {
        base_role: base.map(str::to_owned),
        ..Default::default()
    }
}

#[tokio::test]
async fn update_role_writes_updates_and_removes_the_custom_role_base() {
    let dir = TestDir::new("hooks-h2");
    let daemon = common::open_seeded(&dir, common::clock());

    common::assert_accepted(&update_role(&daemon, "auditor", &with_base(None)).await);
    assert_eq!(base_rows(&daemon), 0);
    assert_eq!(
        class_of(&daemon, "auditor").await,
        Some(CanonicalRole::Researcher)
    );

    common::assert_accepted(&update_role(&daemon, "auditor", &with_base(Some("reviewer"))).await);
    assert_eq!(base_rows(&daemon), 1);
    assert_eq!(
        class_of(&daemon, "auditor").await,
        Some(CanonicalRole::Reviewer)
    );

    common::assert_accepted(&update_role(&daemon, "auditor", &with_base(Some("tester"))).await);
    assert_eq!(base_rows(&daemon), 1, "replacing the base updates the row");
    assert_eq!(
        class_of(&daemon, "auditor").await,
        Some(CanonicalRole::Tester)
    );

    common::assert_accepted(&update_role(&daemon, "auditor", &with_base(None)).await);
    assert_eq!(
        base_rows(&daemon),
        0,
        "a config without a base removes the row"
    );
    assert_eq!(
        class_of(&daemon, "auditor").await,
        Some(CanonicalRole::Researcher)
    );
}

#[tokio::test]
async fn update_role_rejects_forbidden_and_unknown_bases_and_keeps_the_row() {
    let dir = TestDir::new("hooks-h2-reject");
    let daemon = common::open_seeded(&dir, common::clock());
    common::assert_accepted(&update_role(&daemon, "auditor", &with_base(Some("lead"))).await);

    for forbidden in ["root", "sub_coordinator"] {
        common::assert_rejected(
            &update_role(&daemon, "auditor", &with_base(Some(forbidden))).await,
            v1::IssueCode::PermissionDenied,
        );
    }
    common::assert_rejected(
        &update_role(&daemon, "auditor", &with_base(Some("wizard"))).await,
        v1::IssueCode::InvalidArgument,
    );
    common::assert_rejected(
        &update_role(&daemon, "implementer", &with_base(Some("lead"))).await,
        v1::IssueCode::InvalidArgument,
    );

    assert_eq!(base_rows(&daemon), 1);
    assert_eq!(
        class_of(&daemon, "auditor").await,
        Some(CanonicalRole::Lead)
    );
    let direct = daemon
        .query_ledger(|sql| Ok(custom_roles::base_class(sql, "auditor")))
        .await
        .expect("ledger read");
    assert_eq!(direct, Some(CanonicalRole::Lead));
}

#[tokio::test]
async fn revoking_lease_starts_no_shared_host_for_an_authorized_fresh_launch() {
    let rig = rig_of("hooks-h6-shared-host", RuntimeClass::Multiplexed, |_| {
        Arc::new(Hints(Vec::new()))
    })
    .await;
    let claimed = rig.authorize().await;
    rig.revoke_lease("a1").await;

    let refused = rig
        .dispatch_as(claimed, 1, "hello")
        .await
        .expect_err("fenced launch");

    assert!(fenced(&refused), "{refused:?}");
    assert_eq!(
        rig.adapter.prepares(),
        0,
        "no shared host starts under a REVOKING lease"
    );
    assert_eq!(rig.launches(), 0);
    assert_eq!(rig.processes(), 0);

    rig.clear_leases().await;
    rig.dispatch(1, "hello")
        .await
        .expect("active lease allows launch");
    assert_eq!(rig.adapter.prepares(), 1);
    assert_eq!(rig.adapter.delivered_turns().len(), 1);
}
