use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{
    ENV_LOCAL, HEAD_248, MISSION_LIVE, PR_248, PROJECT_ATLAS, THREAD_MAP_VIEW,
};
use akort_client::{
    AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, ScenarioInput, ShadowControls,
    StoreSnapshot, connect, v1,
};
use akort_gpui::layout::{LayoutRects, compute_layout};
use akort_gpui::perf::Camera;
use akort_gpui::session::{
    DesktopSession, ManagementView, OnboardingStep, PanelTab, PlanSubView, bootstrap_store,
};
use akort_gpui::theme::{self, AgentState};
use akort_gpui::views::docs::{
    DocsServiceStatus, build_docs_view_model, docs_initialize_disabled_reason, render_docs,
    render_docs_with_meta, stale_reaudit_targets,
};
use akort_gpui::views::import_wizard::{
    DISABLED_MCP_INERT_COPY_NOTICE, ImportCapReason, ImportItemGroup, ImportPreviewCounts,
    ImportSourceKind, SkippedCapSummary, available_import_actions, build_import_source_ref,
    classify_import_item_group, compute_selected_item_ids, detect_local_sources,
    import_item_disposition_label, import_status_presentation, is_mcp_definition_item,
    item_skip_reason_label, openable_mission_id, parse_skipped_cap_summary, render_import_wizard,
    reset_import_wizard_ui_state, resolve_selected_manifest_id, should_show_disabled_mcp_notice,
    step_pill_active, summarize_import_preview,
};
use akort_gpui::views::onboarding::{
    RESERVED_WORKSPACE_KIND, apply_create_project_receipt, build_create_project_command,
    cached_projects_for_env, cached_projects_snapshot, fresh_state_onboarding_step,
    last_created_project_id, merge_projects_page_for_tests, open_create_project_flow,
    render_onboarding, reset_onboarding_ui_state, should_offer_create_project,
    submit_create_project,
};
use akort_gpui::views::plan::{
    PLAN_SUMMARY_STRIP_H, PlanBadgeKind, compute_plan_summary, dag_card_border_color,
    node_wave4_badges, plan_canvas_viewport, render_plan,
};
use akort_gpui::views::prs::{
    cached_lane_attestation_for_env, can_generate_guide, claim_lane_inspection_fetch,
    claim_pr_guide_fetch, fallback_narrative_copy, pr_selector_items, project_pr_review_narrative,
    record_lane_inspection_cache_for_tests, release_lane_inspection_fetch, release_pr_guide_fetch,
    render_prs, reset_prs_fetch_caches_for_tests, should_fetch_lane_inspection,
    should_fetch_pr_guide,
};
use akort_gpui::{RootView, v1 as gv1};
use gpui::{
    AnyElement, AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled,
    TestAppContext, Window, div, px, size,
};

fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

fn layout() -> LayoutRects {
    compute_layout(1440.0, 900.0, false, false)
}

fn management_layout() -> LayoutRects {
    compute_layout(1440.0, 900.0, false, true)
}

struct SurfaceView {
    session: Entity<DesktopSession>,
    render: fn(&DesktopSession, &LayoutRects, &mut Context<DesktopSession>) -> AnyElement,
}

impl Render for SurfaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = layout();
        let session = self.session.clone();
        let render = self.render;
        div()
            .size_full()
            .child(session.update(cx, |s, cx| render(s, &layout, cx)))
    }
}

struct DocsMetaView {
    session: Entity<DesktopSession>,
    docs: Vec<v1::DocMeta>,
}

impl Render for DocsMetaView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = layout();
        let session = self.session.clone();
        let docs = self.docs.clone();
        div().size_full().child(session.update(cx, |s, cx| {
            render_docs_with_meta(s, &layout, Some(&docs), cx)
        }))
    }
}

struct OnboardingManagementView {
    session: Entity<DesktopSession>,
}

impl Render for OnboardingManagementView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = management_layout();
        let session = self.session.clone();
        div()
            .size_full()
            .child(session.update(cx, |s, cx| render_onboarding(s, &layout, cx)))
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "akort-projects-prs-{label}-{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    fn path_str(&self) -> String {
        self.0.to_str().expect("utf8 temp path").to_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn shadow_session_components() -> (AkortStore, Option<ShadowControls>, String) {
    let connected = connect(BackendMode::Shadow)
        .await
        .expect("shadow backend connects");
    let shadow = connected.shadow.clone();
    let store = AkortStore::new(connected.client.clone(), scope());
    let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
    (store, shadow, mission_id)
}

fn build_shadow_session(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    AkortStore,
    Option<ShadowControls>,
    Entity<DesktopSession>,
) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(shadow_session_components());
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            shadow.clone(),
            "Shadow",
            mission_id,
            false,
            cx,
        )
    });
    (rt, store, shadow, session)
}

fn wait_for_store_vcx(
    rt: &Arc<tokio::runtime::Runtime>,
    store: &AkortStore,
    cx: &mut gpui::VisualTestContext,
    what: &str,
    pred: impl Fn(&StoreSnapshot) -> bool + Send + 'static,
) {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), store.wait_for(pred))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
            .expect("store stream alive");
    });
    cx.run_until_parked();
}

fn pump_until_idle(
    rt: &Arc<tokio::runtime::Runtime>,
    store: &AkortStore,
    cx: &mut gpui::VisualTestContext,
) {
    let mut last_rev = store.snapshot().revision;
    let mut stable = 0u32;
    for _ in 0..80 {
        cx.run_until_parked();
        rt.block_on(tokio::task::yield_now());
        cx.run_until_parked();
        let rev = store.snapshot().revision;
        if rev == last_rev {
            stable += 1;
            if stable >= 3 {
                break;
            }
        } else {
            last_rev = rev;
            stable = 0;
        }
    }
}

/// Waits for a command receipt, then pumps GPUI so its completion handler issues the refresh RPC.
fn settle_receipt(
    rt: &Arc<tokio::runtime::Runtime>,
    store: &AkortStore,
    cx: &mut gpui::VisualTestContext,
    before: usize,
    what: &str,
) {
    wait_for_store_vcx(rt, store, cx, what, move |s| s.receipts.len() > before);
    pump_until_idle(rt, store, cx);
}

// ---------------------------------------------------------------------------
// 1. F262 — PRs AI review narrative witness & red_before_green
// ---------------------------------------------------------------------------

fn witness(red_exit: i32, green_exit: i32, green_sha: &str) -> v1::RedBeforeGreen {
    v1::RedBeforeGreen {
        test_command: "cargo test -p akort-gpui".to_owned(),
        test_ids: vec!["witness_test".to_owned()],
        red_at_sha: "aaaa111".to_owned(),
        red_exit_code: red_exit,
        red_output_digest: "red-digest".to_owned(),
        red_excerpt: "failing".to_owned(),
        green_at_sha: green_sha.to_owned(),
        green_exit_code: green_exit,
        green_output_digest: "green-digest".to_owned(),
        green_excerpt: "passing".to_owned(),
    }
}

fn guide_entry(
    id: &str,
    pr_id: &str,
    ordinal: u64,
    witness: Option<v1::RedBeforeGreen>,
) -> v1::GuideEntry {
    v1::GuideEntry {
        r#ref: Some(v1::Ref {
            kind: "guide_entry".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        pr_id: pr_id.to_owned(),
        ordinal,
        title: format!("Section {ordinal}"),
        summary: "Summary".to_owned(),
        quote: None,
        red_before_green: witness,
    }
}

#[test]
fn pr_review_narrative_witness_verification_head_match_and_dedup() {
    let pr = v1::PullRequest {
        head_sha: HEAD_248.to_owned(),
        ..Default::default()
    };
    let verified_witness = witness(1, 0, HEAD_248);
    let snapshot = StoreSnapshot {
        pr_guides: Arc::new(BTreeMap::from([
            (
                "g1".to_owned(),
                guide_entry("g1", PR_248, 0, Some(verified_witness.clone())),
            ),
            (
                "g2".to_owned(),
                guide_entry("g2", PR_248, 1, Some(witness(0, 0, HEAD_248))),
            ),
            (
                "g3".to_owned(),
                guide_entry("g3", PR_248, 2, Some(witness(1, 1, HEAD_248))),
            ),
            (
                "g4".to_owned(),
                guide_entry("g4", PR_248, 3, Some(witness(1, 0, "deadbee"))),
            ),
            ("g5".to_owned(), guide_entry("g5", PR_248, 4, None)),
        ])),
        stale_pr_guides: Arc::new(BTreeSet::from([PR_248.to_owned()])),
        ..Default::default()
    };
    let view = project_pr_review_narrative(&snapshot, Some(&pr), PR_248, None);
    assert!(view.stale, "stale_pr_guides flags the narrative");
    assert_eq!(view.sections.len(), 5);
    assert_eq!(view.witnesses.len(), 4);

    let w0 = &view.witnesses[0];
    assert!(w0.verified && w0.matches_pr_head);
    let w1 = &view.witnesses[1];
    assert!(!w1.verified, "red exit 0 is unverified");
    assert!(w1.matches_pr_head);
    let w2 = &view.witnesses[2];
    assert!(!w2.verified, "green exit != 0 is unverified");
    let w3 = &view.witnesses[3];
    assert!(w3.verified);
    assert!(!w3.matches_pr_head, "stale green sha mismatches head");

    // Lane attestation matching an existing witness enriches it in place (dedup).
    let attestation = v1::LaneAttestation {
        head_sha: HEAD_248.to_owned(),
        diffstat: "2 files +10 -2".to_owned(),
        tests_passed: 12,
        tests_failed: 1,
        red_before_green: Some(verified_witness.clone()),
        ..Default::default()
    };
    let enriched = project_pr_review_narrative(&snapshot, Some(&pr), PR_248, Some(&attestation));
    assert_eq!(
        enriched.witnesses.len(),
        4,
        "matching witness must not duplicate"
    );
    assert_eq!(enriched.witnesses[0].tests_passed, Some(12));
    assert_eq!(enriched.witnesses[0].tests_failed, Some(1));
    assert_eq!(
        enriched.witnesses[0].diffstat.as_deref(),
        Some("2 files +10 -2")
    );

    // A distinct attestation witness is projected once.
    let mut distinct_witness = witness(2, 0, HEAD_248);
    distinct_witness.test_command = "cargo test -p akort-daemon".to_owned();
    let distinct = v1::LaneAttestation {
        head_sha: HEAD_248.to_owned(),
        tests_passed: 4,
        tests_failed: 0,
        red_before_green: Some(distinct_witness),
        ..Default::default()
    };
    let projected = project_pr_review_narrative(&snapshot, Some(&pr), PR_248, Some(&distinct));
    assert_eq!(projected.witnesses.len(), 5);
    let last = projected.witnesses.last().expect("attestation witness");
    assert_eq!(last.source_title, "Lane attestation");
    assert!(last.verified && last.matches_pr_head);
    assert_eq!(last.tests_passed, Some(4));

    // A global stale marker also marks the guide stale.
    let global_stale = StoreSnapshot {
        pr_guides: snapshot.pr_guides.clone(),
        stale: Arc::new(BTreeSet::from(["guides".to_owned()])),
        ..Default::default()
    };
    assert!(project_pr_review_narrative(&global_stale, Some(&pr), PR_248, None).stale);
}

#[gpui::test]
fn render_prs_with_live_witness_snapshot_does_not_panic(cx: &mut TestAppContext) {
    let (_rt, _store, _shadow, session) = build_shadow_session(cx);
    session.update(cx, |s, _| {
        let mut snapshot = (*s.snapshot).clone();
        snapshot.pr_guides = Arc::new(BTreeMap::from([(
            "gpr".to_owned(),
            guide_entry("gpr", PR_248, 0, Some(witness(1, 0, HEAD_248))),
        )]));
        s.snapshot = Arc::new(snapshot);
        s.selected_pr_id = PR_248.to_owned();
    });
    let (_window, vcx) = cx.add_window_view({
        let session = session.clone();
        move |_, _| SurfaceView {
            session,
            render: render_prs,
        }
    });
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        let pr = s.snapshot.prs.get(PR_248);
        let narrative = project_pr_review_narrative(&s.snapshot, pr, PR_248, None);
        assert_eq!(narrative.witnesses.len(), 1);
        assert!(narrative.witnesses[0].verified);
    });
}

// ---------------------------------------------------------------------------
// 2. Plan badges, summary strip & DAG views
// ---------------------------------------------------------------------------

#[test]
fn compute_plan_summary_and_badges_cover_wave4_states() {
    let nodes = BTreeMap::from([
        (
            "seam".to_owned(),
            v1::PlanNode {
                id: "seam".to_owned(),
                kind: Some(v1::PlanNodeKind::Seam as i32),
                verdict: Some(v1::Verdict::Approve as i32),
                ..Default::default()
            },
        ),
        (
            "lane-a".to_owned(),
            v1::PlanNode {
                id: "lane-a".to_owned(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: "agent-a".to_owned(),
                requires_pr: Some(true),
                evidence_revision: 3,
                exclusive_resource: Some("ios-sim".to_owned()),
                ..Default::default()
            },
        ),
        (
            "lane-b".to_owned(),
            v1::PlanNode {
                id: "lane-b".to_owned(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                ..Default::default()
            },
        ),
        (
            "review".to_owned(),
            v1::PlanNode {
                id: "review".to_owned(),
                kind: Some(v1::PlanNodeKind::Review as i32),
                ..Default::default()
            },
        ),
    ]);
    let edges = BTreeMap::from([
        (
            "e1".to_owned(),
            v1::Edge {
                prerequisite_id: "seam".to_owned(),
                dependent_id: "lane-a".to_owned(),
                ..Default::default()
            },
        ),
        (
            "e2".to_owned(),
            v1::Edge {
                prerequisite_id: "seam".to_owned(),
                dependent_id: "lane-b".to_owned(),
                ..Default::default()
            },
        ),
        (
            "e3".to_owned(),
            v1::Edge {
                prerequisite_id: "lane-a".to_owned(),
                dependent_id: "review".to_owned(),
                ..Default::default()
            },
        ),
        (
            "e4".to_owned(),
            v1::Edge {
                prerequisite_id: "lane-b".to_owned(),
                dependent_id: "review".to_owned(),
                ..Default::default()
            },
        ),
    ]);
    let snapshot = StoreSnapshot {
        plan_nodes: Arc::new(nodes.clone()),
        plan_edges: Arc::new(edges),
        agents: Arc::new(BTreeMap::from([(
            "agent-a".to_owned(),
            v1::Agent {
                thread_id: "thread-a".to_owned(),
                state: Some(v1::AgentState::Done as i32),
                ..Default::default()
            },
        )])),
        findings: Arc::new(BTreeMap::from([
            (
                "f-open".to_owned(),
                v1::Finding {
                    state: Some(v1::FindingState::Open as i32),
                    disposition: None,
                    ..Default::default()
                },
            ),
            (
                "f-triaged".to_owned(),
                v1::Finding {
                    state: Some(v1::FindingState::Open as i32),
                    disposition: Some(v1::TriageDisposition::Deferred as i32),
                    ..Default::default()
                },
            ),
            (
                "f-resolved".to_owned(),
                v1::Finding {
                    state: Some(v1::FindingState::Resolved as i32),
                    disposition: None,
                    ..Default::default()
                },
            ),
        ])),
        plan_adoptions: Arc::new(BTreeMap::from([(
            "lane-a".to_owned(),
            v1::PlanAdoption {
                agent_id: "agent-a".to_owned(),
                node_id: "lane-a".to_owned(),
                adopted_at_sha: "abcdef1234".to_owned(),
                dirty_snapshot_ref: Some(v1::Ref {
                    kind: "snapshot".to_owned(),
                    id: "snap-1".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                ..Default::default()
            },
        )])),
        thread_read_grants: Arc::new(BTreeMap::from([
            (
                "grant-active".to_owned(),
                v1::ThreadReadGrant {
                    grantee_id: "agent-a".to_owned(),
                    thread_id: "thread-a".to_owned(),
                    ..Default::default()
                },
            ),
            (
                "grant-revoked".to_owned(),
                v1::ThreadReadGrant {
                    grantee_id: "agent-a".to_owned(),
                    thread_id: "thread-other".to_owned(),
                    revoked_at: Some(Default::default()),
                    ..Default::default()
                },
            ),
        ])),
        design_gates: Arc::new(BTreeMap::from([(
            "lane-a".to_owned(),
            v1::DesignGate {
                state: Some(v1::DesignGateState::Pending as i32),
                ..Default::default()
            },
        )])),
        ..Default::default()
    };

    let summary = compute_plan_summary(&snapshot);
    assert_eq!(summary.total_nodes, 4);
    assert_eq!(summary.completed_nodes, 2);
    assert_eq!(summary.progress_percent, 50);
    assert_eq!(summary.phase_count, 3);
    assert_eq!(summary.max_parallel_width, 2);
    assert_eq!(summary.open_findings, 2);
    assert_eq!(summary.untriaged_followups, 1);
    assert_eq!(summary.live_adoptions, 1);
    assert_eq!(summary.active_cross_read_grants, 1);
    assert_eq!(summary.design_gates_pending, 1);
    assert_eq!(summary.phase_groups.len(), 3);
    assert_eq!(summary.phase_groups[0].label, "Phase 1 · Seams");
    assert_eq!(summary.phase_groups[1].node_count, 2);
    assert_eq!(summary.phase_groups[2].label, "Phase 3 · Review");

    let lane_a = &nodes["lane-a"];
    let badges = node_wave4_badges(&snapshot, lane_a);
    let kinds: Vec<PlanBadgeKind> = badges.iter().map(|b| b.kind).collect();
    assert!(kinds.contains(&PlanBadgeKind::AdoptAgent));
    assert!(kinds.contains(&PlanBadgeKind::CrossReadGrant));
    assert!(kinds.contains(&PlanBadgeKind::DesignGate));
    assert!(kinds.contains(&PlanBadgeKind::RequiresPr));
    assert!(kinds.contains(&PlanBadgeKind::Evidence));
    assert!(kinds.contains(&PlanBadgeKind::ExclusiveResource));
    assert_eq!(
        badges
            .iter()
            .find(|b| b.kind == PlanBadgeKind::AdoptAgent)
            .map(|b| b.label.as_str()),
        Some("Adopted · abcdef1 · dirty")
    );
    assert_eq!(
        badges
            .iter()
            .find(|b| b.kind == PlanBadgeKind::CrossReadGrant)
            .map(|b| b.label.as_str()),
        Some("Cross-read · 1")
    );
    assert_eq!(
        badges
            .iter()
            .find(|b| b.kind == PlanBadgeKind::DesignGate)
            .map(|b| b.label.as_str()),
        Some("Design · Pending")
    );

    // Without dirty snapshot the adoption badge omits the dirty suffix.
    let clean_snapshot = StoreSnapshot {
        plan_adoptions: Arc::new(BTreeMap::from([(
            "lane-a".to_owned(),
            v1::PlanAdoption {
                agent_id: "agent-a".to_owned(),
                node_id: "lane-a".to_owned(),
                adopted_at_sha: "abcdef1234".to_owned(),
                dirty_snapshot_ref: None,
                ..Default::default()
            },
        )])),
        ..Default::default()
    };
    let clean_badges = node_wave4_badges(&clean_snapshot, lane_a);
    let adopt = clean_badges
        .iter()
        .find(|b| b.kind == PlanBadgeKind::AdoptAgent)
        .expect("adoption badge");
    assert_eq!(adopt.label, "Adopted · abcdef1");

    assert_eq!(
        dag_card_border_color(AgentState::Running, false, false),
        AgentState::Running.color()
    );
    assert_eq!(
        dag_card_border_color(AgentState::Queued, false, false),
        AgentState::Queued.color()
    );
    assert_eq!(
        dag_card_border_color(AgentState::Stopped, false, false),
        theme::CARD_EDGE
    );
    assert_eq!(
        dag_card_border_color(AgentState::Running, true, false),
        AgentState::Failed.color()
    );
    assert_eq!(
        dag_card_border_color(AgentState::Running, false, true),
        AgentState::NeedsYou.color()
    );
    assert_eq!(
        dag_card_border_color(AgentState::Failed, false, false),
        AgentState::Failed.color()
    );
}

#[gpui::test]
fn render_plan_across_canvas_list_and_land_lane_with_wave4_state(cx: &mut TestAppContext) {
    let (_rt, _store, _shadow, session) = build_shadow_session(cx);
    session.update(cx, |s, _| {
        let mut snapshot = (*s.snapshot).clone();
        snapshot.plan_adoptions = Arc::new(BTreeMap::from([(
            "node-map-view".to_owned(),
            v1::PlanAdoption {
                agent_id: "agent-map-view".to_owned(),
                node_id: "node-map-view".to_owned(),
                adopted_at_sha: "b21a4dc123".to_owned(),
                dirty_snapshot_ref: None,
                ..Default::default()
            },
        )]));
        snapshot.thread_read_grants = Arc::new(BTreeMap::from([(
            "grant-1".to_owned(),
            v1::ThreadReadGrant {
                grantee_id: "agent-map-view".to_owned(),
                thread_id: THREAD_MAP_VIEW.to_owned(),
                ..Default::default()
            },
        )]));
        snapshot.design_gates = Arc::new(BTreeMap::from([(
            "node-map-view".to_owned(),
            v1::DesignGate {
                state: Some(v1::DesignGateState::Pending as i32),
                ..Default::default()
            },
        )]));
        s.snapshot = Arc::new(snapshot);
        s.selected_pr_id = PR_248.to_owned();
    });

    let (_window, vcx) = cx.add_window_view({
        let session = session.clone();
        move |_, _| SurfaceView {
            session,
            render: render_plan,
        }
    });
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    for view in [
        PlanSubView::Canvas,
        PlanSubView::List,
        PlanSubView::LandLane,
    ] {
        session.update(&mut vcx, |s, cx| {
            s.plan_sub_view = view;
            cx.notify();
        });
        vcx.run_until_parked();
    }
}

// ---------------------------------------------------------------------------
// 3. F143 — Fresh state reaches Create Project with zero demo seeding + install.ts
// ---------------------------------------------------------------------------

#[gpui::test]
fn fresh_state_reaches_create_project_without_demo_seed(cx: &mut TestAppContext) {
    reset_onboarding_ui_state();
    let temp = TempDir::new("fresh-state");
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let connected = rt
        .block_on(connect(BackendMode::Shadow))
        .expect("shadow backend connects");
    let shadow = connected.shadow.clone();
    // Fresh store with empty memory storage; never bootstrap the Atlas environment interest.
    let store = AkortStore::with_storage(
        connected.client.clone(),
        scope(),
        Arc::new(MemoryDeviceStorage::new()),
    );
    let session = cx.new(|cx| {
        DesktopSession::new(rt.clone(), store, shadow, "Fresh", String::new(), false, cx)
    });

    session.read_with(cx, |s, _| {
        assert!(s.snapshot.missions.is_empty());
        assert!(s.snapshot.agents.is_empty());
        assert!(fresh_state_onboarding_step(&s.snapshot, &[]) == OnboardingStep::Project);
        assert!(should_offer_create_project(&s.snapshot, &[]));
        assert!(
            fresh_state_onboarding_step(&s.snapshot, &[v1::Project::default()])
                == OnboardingStep::Connect
        );
    });

    session.update(cx, open_create_project_flow);
    session.read_with(cx, |s, _| {
        assert_eq!(
            s.active_management,
            Some(ManagementView::Onboarding(OnboardingStep::Project))
        );
    });

    // RootView renders onboarding on the fresh empty snapshot cleanly.
    let (_root_window, root_vcx) = cx.add_window_view({
        let session = session.clone();
        move |window, cx| RootView::new(session, window, cx)
    });
    let root_vcx = root_vcx.clone();
    root_vcx.simulate_resize(size(px(1440.0), px(900.0)));
    root_vcx.run_until_parked();

    // build_create_project_command validation.
    session.read_with(cx, |s, _| {
        assert!(build_create_project_command(&s.store, "   ", "workspace").is_err());
        assert!(build_create_project_command(&s.store, "repo", RESERVED_WORKSPACE_KIND).is_err());
        let fresh_path = temp.path_str();
        let cmd = build_create_project_command(&s.store, &format!("  {fresh_path}  "), "   ")
            .expect("valid workspace command");
        match cmd {
            akort_client::Command::CreateProject(req) => {
                let workspace = req.workspace_ref.expect("workspace_ref");
                assert_eq!(workspace.kind, "workspace");
                assert_eq!(workspace.id, fresh_path);
                assert_eq!(workspace.revision, 0);
                assert_eq!(workspace.environment_id, ENV_LOCAL);
                let meta = req.meta.expect("meta");
                assert_eq!(meta.device_id, "desktop-local");
                assert_eq!(
                    meta.target.as_ref().map(|t| t.environment_id.as_str()),
                    Some(ENV_LOCAL)
                );
            }
            other => panic!("expected CreateProject command, got {other:?}"),
        }
        let local_repo = build_create_project_command(&s.store, &fresh_path, "local_repo")
            .expect("local_repo command");
        match local_repo {
            akort_client::Command::CreateProject(req) => {
                assert_eq!(req.workspace_ref.unwrap().kind, "local_repo");
            }
            other => panic!("expected CreateProject command, got {other:?}"),
        }
    });

    // Real submit_create_project dispatch on Shadow now succeeds with a daemon-parity project ref.
    let fresh_path = temp.path_str();
    session.update(cx, |s, cx| {
        let result = submit_create_project(s, &fresh_path, "workspace", cx);
        assert!(result.is_ok());
    });
    for _ in 0..32 {
        rt.block_on(tokio::task::yield_now());
        cx.run_until_parked();
    }
    session.read_with(cx, |s, _| {
        assert_eq!(
            s.last_error, None,
            "Shadow create_project should succeed cleanly: {:?}",
            s.last_error
        );
        assert!(
            last_created_project_id().is_some(),
            "Shadow create_project should record the created project id"
        );
        assert!(
            cached_projects_snapshot().iter().all(|p| p
                .r#ref
                .as_ref()
                .is_none_or(|r| !r.id.starts_with("project-project-"))),
            "create_project must not synthesize a double-prefixed project ref: {:?}",
            cached_projects_snapshot()
        );
        assert!(should_offer_create_project(&s.snapshot, &[]));
    });

    // Simulate the successful daemon receipt path and prove the created project is recorded.
    let receipt = v1::Receipt {
        client_request_id: "req-fresh".to_owned(),
        target: None,
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: 1,
        committed_at: None,
        result: Some(v1::Ref {
            kind: "projects".to_owned(),
            id: "project-my-real-repo".to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        issue: None,
    };
    session.update(cx, |s, cx| {
        let id = apply_create_project_receipt(s, "my-real-repo", "workspace", &receipt, cx)
            .expect("receipt succeeds");
        assert_eq!(id, "project-my-real-repo");
    });
    cx.run_until_parked();
    session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
        assert_eq!(
            last_created_project_id().as_deref(),
            Some("project-my-real-repo")
        );
        let projects = cached_projects_snapshot();
        assert!(
            projects.iter().any(|p| p.name == "my-real-repo"
                && p.workspace_ref
                    .as_ref()
                    .is_some_and(|w| w.id == "my-real-repo" && w.kind == "workspace")),
            "created project persisted in onboarding state: {projects:?}"
        );
        assert!(!should_offer_create_project(&s.snapshot, &projects));
        assert_eq!(
            fresh_state_onboarding_step(&s.snapshot, &projects),
            OnboardingStep::Connect
        );
        assert!(s.toasts.iter().any(|t| t.title == "Project created"));
    });

    // Render onboarding again on success feedback (and Step 4 launch).
    let (_onboarding_window, onboarding_vcx) = cx.add_window_view({
        let session = session.clone();
        move |_, _| OnboardingManagementView { session }
    });
    let mut onboarding_vcx = onboarding_vcx.clone();
    onboarding_vcx.simulate_resize(size(px(1440.0), px(900.0)));
    onboarding_vcx.run_until_parked();
    session.update(&mut onboarding_vcx, |s, cx| {
        s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Launch)), cx);
    });
    onboarding_vcx.run_until_parked();
}

#[test]
fn install_copy_has_no_seed_atlas_and_no_beacon_demo_references() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let install_path = manifest_dir.join("../../apps/landing/src/content/install.ts");
    let source = std::fs::read_to_string(&install_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", install_path.display()));
    assert!(
        !source.contains("--seed-atlas"),
        "install.ts must not pass --seed-atlas"
    );
    assert!(
        !source.contains("--workspace beacon"),
        "install.ts must not bind the beacon demo workspace"
    );
    assert!(
        !source.contains("Beacon"),
        "install.ts must not reference the Beacon demo project"
    );
    assert!(source.contains("akortd"));
    assert!(source.contains("akort-desktop"));
}

// ---------------------------------------------------------------------------
// 4. Docs view model + render across statuses
// ---------------------------------------------------------------------------

#[gpui::test]
fn docs_view_model_and_render_cover_all_statuses(cx: &mut TestAppContext) {
    let (_rt, _store, _shadow, session) = build_shadow_session(cx);
    let docs = vec![
        v1::DocMeta {
            id: "doc-stale".to_owned(),
            kind: Some(v1::DocKind::Invariant as i32),
            title: "Store purity".to_owned(),
            summary: "Keep reducer pure".to_owned(),
            rel_path: ".akort/docs/invariants/store.md".to_owned(),
            owns_paths: vec!["crates/akort-client".to_owned()],
            stale: true,
            stale_files: vec!["crates/akort-client/src/store.rs".to_owned()],
            last_verified_commit: "abc1234".to_owned(),
            token_estimate: 300,
            ..Default::default()
        },
        v1::DocMeta {
            id: "doc-verified".to_owned(),
            kind: Some(v1::DocKind::Overview as i32),
            title: "Overview".to_owned(),
            rel_path: ".akort/docs/overview.md".to_owned(),
            stale: false,
            last_verified_commit: "def5678".to_owned(),
            ..Default::default()
        },
    ];

    session.update(cx, |s, _| {
        let mut snapshot = (*s.snapshot).clone();
        snapshot.pr_guides = Arc::new(BTreeMap::from([(
            "guide-witness".to_owned(),
            guide_entry("guide-witness", PR_248, 0, Some(witness(1, 0, HEAD_248))),
        )]));
        snapshot.stale_pr_guides = Arc::new(BTreeSet::from([PR_248.to_owned()]));
        s.snapshot = Arc::new(snapshot);
    });

    session.read_with(cx, |s, _| {
        let unsupported = build_docs_view_model(s, None);
        assert!(matches!(
            unsupported.service_status,
            DocsServiceStatus::Unsupported { .. }
        ));
        let empty = build_docs_view_model(s, Some(&[]));
        assert_eq!(empty.service_status, DocsServiceStatus::Empty);
        let ready = build_docs_view_model(s, Some(&docs));
        assert_eq!(ready.service_status, DocsServiceStatus::Ready);
        assert_eq!(ready.subsystems.len(), 2);
        assert_eq!(ready.stale_subsystem_count, 1);
        assert_eq!(ready.subsystems[0].stale_files.len(), 1);
        assert_eq!(ready.pr_guides.len(), 4);
        let row = ready
            .pr_guides
            .iter()
            .find(|r| r.pr_id == PR_248)
            .expect("PR 248 guide row");
        assert!(row.stale);
        assert!(row.has_witness);
        assert_eq!(row.entry_count, 1);
        assert_eq!(ready.stale_pr_guide_count, 1);
    });

    let (_unsupported_window, unsupported_vcx) = cx.add_window_view({
        let session = session.clone();
        move |_, _| SurfaceView {
            session,
            render: render_docs,
        }
    });
    let unsupported_vcx = unsupported_vcx.clone();
    unsupported_vcx.simulate_resize(size(px(1440.0), px(900.0)));
    unsupported_vcx.run_until_parked();

    let (_empty_window, empty_vcx) = cx.add_window_view({
        let session = session.clone();
        move |_, _| DocsMetaView {
            session,
            docs: Vec::new(),
        }
    });
    let empty_vcx = empty_vcx.clone();
    empty_vcx.simulate_resize(size(px(1440.0), px(900.0)));
    empty_vcx.run_until_parked();

    let (_ready_window, ready_vcx) = cx.add_window_view({
        let session = session.clone();
        let docs = docs.clone();
        move |_, _| DocsMetaView { session, docs }
    });
    let ready_vcx = ready_vcx.clone();
    ready_vcx.simulate_resize(size(px(1440.0), px(900.0)));
    ready_vcx.run_until_parked();
}

// ---------------------------------------------------------------------------
// 5. Import wizard actions & live Preview -> Stage -> Commit / Cancel / Remove
// ---------------------------------------------------------------------------

fn manifest_with_status(status: v1::ImportStatus) -> v1::ImportManifest {
    v1::ImportManifest {
        r#ref: Some(v1::Ref {
            kind: "imports".to_owned(),
            id: "import-1".to_owned(),
            revision: 2,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        status: Some(status as i32),
        ..Default::default()
    }
}

fn item_with_copy(copy: Option<v1::Ref>) -> v1::ImportItem {
    v1::ImportItem {
        manifest_id: "import-1".to_owned(),
        source_path: "/tmp/repo".to_owned(),
        disposition: Some(v1::ImportItemDisposition::Imported as i32),
        copy_ref: copy,
        ..Default::default()
    }
}

#[test]
fn import_source_ref_and_actions_cover_every_state() {
    assert!(build_import_source_ref(ImportSourceKind::Repo, "   ", ENV_LOCAL).is_err());
    assert!(build_import_source_ref(ImportSourceKind::Repo, "/a/../b", ENV_LOCAL).is_err());
    let source =
        build_import_source_ref(ImportSourceKind::Session, " /tmp/session.jsonl ", ENV_LOCAL)
            .expect("valid source");
    assert_eq!(source.kind, "session");
    assert_eq!(source.id, "/tmp/session.jsonl");
    assert_eq!(source.revision, 0);
    assert_eq!(source.environment_id, ENV_LOCAL);
    assert_eq!(ImportSourceKind::Repo.as_ref_kind(), "repo");
    assert_eq!(ImportSourceKind::Session.as_ref_kind(), "session");

    let copy_project = v1::Ref {
        kind: "projects".to_owned(),
        id: "project-1".to_owned(),
        revision: 1,
        environment_id: ENV_LOCAL.to_owned(),
    };
    let copy_thread = v1::Ref {
        kind: "threads".to_owned(),
        id: "import-1".to_owned(),
        revision: 1,
        environment_id: ENV_LOCAL.to_owned(),
    };
    let empty_id_copy = v1::Ref {
        kind: "projects".to_owned(),
        id: String::new(),
        revision: 1,
        environment_id: ENV_LOCAL.to_owned(),
    };
    let wrong_kind_copy = v1::Ref {
        kind: "transcript".to_owned(),
        id: "t-1".to_owned(),
        revision: 1,
        environment_id: ENV_LOCAL.to_owned(),
    };

    let previewed = manifest_with_status(v1::ImportStatus::Previewed);
    let actions = available_import_actions(&previewed, &[]);
    assert!(actions.can_stage && actions.can_cancel && !actions.can_commit && !actions.can_remove);
    assert_eq!(actions.stage_step_index, 0);

    let staged = manifest_with_status(v1::ImportStatus::Staged);
    let actions = available_import_actions(&staged, &[]);
    assert!(!actions.can_stage && actions.can_commit && actions.can_cancel && !actions.can_remove);
    assert_eq!(actions.stage_step_index, 1);

    let committed = manifest_with_status(v1::ImportStatus::Committed);
    let project_item = item_with_copy(Some(copy_project.clone()));
    let thread_item = item_with_copy(Some(copy_thread.clone()));
    let empty_item = item_with_copy(Some(empty_id_copy));
    let wrong_item = item_with_copy(Some(wrong_kind_copy));
    let duplicate_item = item_with_copy(Some(copy_project.clone()));
    let items = vec![
        &project_item,
        &thread_item,
        &empty_item,
        &wrong_item,
        &duplicate_item,
    ];
    let actions = available_import_actions(&committed, &items);
    assert!(!actions.can_stage && !actions.can_commit && !actions.can_cancel);
    assert!(actions.can_remove);
    assert_eq!(
        actions.removable_copies,
        vec![copy_project.clone(), copy_thread.clone()]
    );
    assert_eq!(actions.stage_step_index, 2);

    let committed_no_copy = item_with_copy(None);
    let actions = available_import_actions(&committed, &[&committed_no_copy]);
    assert!(!actions.can_remove);
    assert_eq!(actions.stage_step_index, 2);

    for status in [v1::ImportStatus::Cancelled, v1::ImportStatus::Removed] {
        let manifest = manifest_with_status(status);
        let actions = available_import_actions(&manifest, &items);
        assert!(
            !actions.can_stage && !actions.can_commit && !actions.can_cancel && !actions.can_remove
        );
        assert!(actions.removable_copies.is_empty());
    }

    let labels: Vec<&str> = [
        Some(v1::ImportStatus::Previewed as i32),
        Some(v1::ImportStatus::Staged as i32),
        Some(v1::ImportStatus::Committed as i32),
        Some(v1::ImportStatus::Cancelled as i32),
        Some(v1::ImportStatus::Removed as i32),
        None,
    ]
    .into_iter()
    .map(|s| import_status_presentation(s).0)
    .collect();
    assert_eq!(
        labels,
        [
            "Previewed",
            "Staged",
            "Committed",
            "Cancelled",
            "Removed",
            "Unknown"
        ]
    );
    assert_eq!(
        import_item_disposition_label(Some(v1::ImportItemDisposition::New as i32)).0,
        "New"
    );
    assert_eq!(
        import_item_disposition_label(Some(v1::ImportItemDisposition::Duplicate as i32)).0,
        "Duplicate"
    );
    assert_eq!(
        import_item_disposition_label(Some(v1::ImportItemDisposition::Skipped as i32)).0,
        "Skipped"
    );
    assert_eq!(
        import_item_disposition_label(Some(v1::ImportItemDisposition::Imported as i32)).0,
        "Imported"
    );
    assert_eq!(import_item_disposition_label(None).0, "Pending");
}

#[gpui::test]
fn import_wizard_preview_stage_cancel_reverse_state(cx: &mut TestAppContext) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(shadow_session_components());
    let temp = TempDir::new("import-cancel");
    let source_path = temp.path_str();
    let seed_result = rt.block_on(shadow.as_ref().expect("shadow controls").inject(
        ScenarioInput::SeedImportSource {
            kind: "repo".to_owned(),
            path: source_path.clone(),
            fingerprint: "fp-cancel".to_owned(),
            title: "cancel repo".to_owned(),
            item_ids: vec![],
        },
    ));
    assert!(seed_result.is_ok(), "seed import source: {seed_result:?}");
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            shadow,
            "Shadow",
            mission_id,
            false,
            cx,
        )
    });
    let (_window, vcx) = cx.add_window_view({
        let session = session.clone();
        move |_, _| SurfaceView {
            session,
            render: render_import_wizard,
        }
    });
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    let source_ref = build_import_source_ref(ImportSourceKind::Repo, &source_path, ENV_LOCAL)
        .expect("source ref");
    pump_until_idle(&rt, &store, &mut vcx);
    let receipts_before = store.snapshot().receipts.len();
    session.update(&mut vcx, |s, cx| s.preview_import(source_ref, cx));
    settle_receipt(&rt, &store, &mut vcx, receipts_before, "preview receipt");
    wait_for_store_vcx(&rt, &store, &mut vcx, "previewed manifest", |s| {
        s.import_manifests
            .values()
            .any(|m| m.status == Some(v1::ImportStatus::Previewed as i32))
    });
    vcx.run_until_parked();
    let manifest_ref = session.read_with(&vcx, |s, _| {
        let manifest = s
            .import_manifests()
            .into_iter()
            .next()
            .expect("manifest")
            .clone();
        let manifest_ref = manifest.r#ref.clone().expect("manifest ref");
        let items = s.import_items(&manifest_ref.id);
        let actions = available_import_actions(&manifest, &items);
        assert!(actions.can_stage && actions.can_cancel && !actions.can_remove);
        assert_eq!(actions.stage_step_index, 0);
        manifest_ref
    });

    let receipts_before = store.snapshot().receipts.len();
    session.update(&mut vcx, |s, cx| {
        s.stage_import(manifest_ref.clone(), v1::DuplicatePolicy::Skip, cx)
    });
    settle_receipt(&rt, &store, &mut vcx, receipts_before, "stage receipt");
    wait_for_store_vcx(&rt, &store, &mut vcx, "staged manifest", |s| {
        s.import_manifests
            .values()
            .any(|m| m.status == Some(v1::ImportStatus::Staged as i32))
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        let manifest = s
            .import_manifest(&manifest_ref.id)
            .expect("manifest")
            .clone();
        let items = s.import_items(&manifest_ref.id);
        let actions = available_import_actions(&manifest, &items);
        assert!(actions.can_commit && actions.can_cancel && !actions.can_stage);
        assert_eq!(actions.stage_step_index, 1);
    });

    let manifest_ref = session.read_with(&vcx, |s, _| {
        s.import_manifest(&manifest_ref.id)
            .and_then(|m| m.r#ref.clone())
            .expect("refreshed manifest ref")
    });
    let receipts_before = store.snapshot().receipts.len();
    session.update(&mut vcx, |s, cx| s.cancel_import(manifest_ref.clone(), cx));
    settle_receipt(&rt, &store, &mut vcx, receipts_before, "cancel receipt");
    wait_for_store_vcx(&rt, &store, &mut vcx, "cancelled manifest", |s| {
        s.import_manifests
            .values()
            .any(|m| m.status == Some(v1::ImportStatus::Cancelled as i32))
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        let manifest = s
            .import_manifest(&manifest_ref.id)
            .expect("manifest")
            .clone();
        let items = s.import_items(&manifest_ref.id);
        let actions = available_import_actions(&manifest, &items);
        assert!(
            !actions.can_stage && !actions.can_commit && !actions.can_cancel && !actions.can_remove
        );
        assert!(actions.removable_copies.is_empty());
        assert_eq!(actions.stage_step_index, 0);
    });
    vcx.run_until_parked();
}

#[gpui::test]
fn import_wizard_preview_stage_commit_remove_reverse_state(cx: &mut TestAppContext) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(shadow_session_components());
    let temp = TempDir::new("import-remove");
    let source_path = temp.path_str();
    let seed_result = rt.block_on(shadow.as_ref().expect("shadow controls").inject(
        ScenarioInput::SeedImportSource {
            kind: "repo".to_owned(),
            path: source_path.clone(),
            fingerprint: "fp-remove".to_owned(),
            title: "remove repo".to_owned(),
            item_ids: vec![],
        },
    ));
    assert!(seed_result.is_ok(), "seed import source: {seed_result:?}");
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            shadow,
            "Shadow",
            mission_id,
            false,
            cx,
        )
    });
    let (_window, vcx) = cx.add_window_view({
        let session = session.clone();
        move |_, _| SurfaceView {
            session,
            render: render_import_wizard,
        }
    });
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    let source_ref = build_import_source_ref(ImportSourceKind::Repo, &source_path, ENV_LOCAL)
        .expect("source ref");
    pump_until_idle(&rt, &store, &mut vcx);
    let receipts_before = store.snapshot().receipts.len();
    session.update(&mut vcx, |s, cx| s.preview_import(source_ref, cx));
    settle_receipt(&rt, &store, &mut vcx, receipts_before, "preview receipt");
    wait_for_store_vcx(&rt, &store, &mut vcx, "previewed manifest", |s| {
        s.import_manifests
            .values()
            .any(|m| m.status == Some(v1::ImportStatus::Previewed as i32))
    });
    vcx.run_until_parked();
    let manifest_ref = session.read_with(&vcx, |s, _| {
        s.import_manifests()
            .into_iter()
            .next()
            .and_then(|m| m.r#ref.clone())
            .expect("manifest ref")
    });

    let receipts_before = store.snapshot().receipts.len();
    session.update(&mut vcx, |s, cx| {
        s.stage_import(manifest_ref.clone(), v1::DuplicatePolicy::Skip, cx)
    });
    settle_receipt(&rt, &store, &mut vcx, receipts_before, "stage receipt");
    wait_for_store_vcx(&rt, &store, &mut vcx, "staged manifest", |s| {
        s.import_manifests
            .values()
            .any(|m| m.status == Some(v1::ImportStatus::Staged as i32))
    });
    vcx.run_until_parked();

    let receipts_before = store.snapshot().receipts.len();
    let manifest_ref = session.read_with(&vcx, |s, _| {
        s.import_manifest(&manifest_ref.id)
            .and_then(|m| m.r#ref.clone())
            .expect("refreshed manifest ref")
    });
    session.update(&mut vcx, |s, cx| s.commit_import(manifest_ref.clone(), cx));
    settle_receipt(&rt, &store, &mut vcx, receipts_before, "commit receipt");
    wait_for_store_vcx(&rt, &store, &mut vcx, "committed manifest", |s| {
        s.import_manifests
            .values()
            .any(|m| m.status == Some(v1::ImportStatus::Committed as i32))
    });
    wait_for_store_vcx(&rt, &store, &mut vcx, "hydrated committed items", |s| {
        s.import_items.values().any(|i| {
            i.copy_ref.is_some()
                && i.disposition == Some(v1::ImportItemDisposition::Imported as i32)
        })
    });
    vcx.run_until_parked();

    let (copy_ref, manifest_revision) = session.read_with(&vcx, |s, _| {
        let manifest = s
            .import_manifest(&manifest_ref.id)
            .expect("manifest")
            .clone();
        let items = s.import_items(&manifest_ref.id);
        let actions = available_import_actions(&manifest, &items);
        assert!(actions.can_remove, "committed manifest exposes Remove");
        assert!(!actions.can_stage && !actions.can_commit && !actions.can_cancel);
        assert_eq!(actions.stage_step_index, 2);
        let copy = actions
            .removable_copies
            .first()
            .cloned()
            .expect("removable copy_ref");
        assert_eq!(copy.kind, "projects");
        assert!(!copy.id.is_empty());
        (
            copy,
            manifest.r#ref.as_ref().map(|r| r.revision).unwrap_or(0),
        )
    });

    let receipts_before = store.snapshot().receipts.len();
    session.update(&mut vcx, |s, cx| {
        s.remove_import(copy_ref, manifest_revision, cx)
    });
    settle_receipt(&rt, &store, &mut vcx, receipts_before, "remove receipt");
    wait_for_store_vcx(&rt, &store, &mut vcx, "removed manifest", |s| {
        s.import_manifests
            .values()
            .any(|m| m.status == Some(v1::ImportStatus::Removed as i32))
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        let manifest = s
            .import_manifest(&manifest_ref.id)
            .expect("manifest")
            .clone();
        let items = s.import_items(&manifest_ref.id);
        let actions = available_import_actions(&manifest, &items);
        assert!(!actions.can_remove);
        assert!(actions.removable_copies.is_empty());
    });
    vcx.run_until_parked();
}

// ---------------------------------------------------------------------------
// 5b. Lane 4D-8b — T3 Code / Claude Code / Codex snapshot migrators
// ---------------------------------------------------------------------------

fn preview_item(path: &str, disposition: Option<v1::ImportItemDisposition>) -> v1::ImportItem {
    v1::ImportItem {
        manifest_id: "import-1".to_owned(),
        source_path: path.to_owned(),
        disposition: disposition.map(|d| d as i32),
        ..Default::default()
    }
}

fn snapshot_manifest(kind: &str, item_count: u64, duplicate_count: u64) -> v1::ImportManifest {
    v1::ImportManifest {
        source_ref: Some(v1::Ref {
            kind: kind.to_owned(),
            id: "/snap/x".to_owned(),
            revision: 0,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        item_count,
        duplicate_count,
        ..manifest_with_status(v1::ImportStatus::Previewed)
    }
}

#[test]
fn import_source_kind_covers_all_five_flavors_and_backend_aliases() {
    use ImportSourceKind::{ClaudeCode, Codex, Repo, Session, T3Code};
    assert_eq!(
        ImportSourceKind::ALL,
        [Repo, Session, T3Code, ClaudeCode, Codex]
    );
    let table = [
        (
            Repo,
            "repo",
            "Local repository",
            false,
            "/path/to/local/repo",
        ),
        (
            Session,
            "session",
            "Session transcript",
            false,
            "/path/to/session.jsonl",
        ),
        (
            T3Code,
            "t3_code",
            "T3 Code / Umcode",
            true,
            "~/.t3/userdata",
        ),
        (ClaudeCode, "claude_code", "Claude Code", true, "~/.claude"),
        (Codex, "codex", "Codex CLI", true, "~/.codex"),
    ];
    for (kind, ref_kind, label, snapshot, placeholder) in table {
        assert_eq!(kind.as_ref_kind(), ref_kind);
        assert_eq!(kind.label(), label);
        assert_eq!(kind.is_snapshot(), snapshot);
        assert_eq!(kind.placeholder(), placeholder);
        assert_eq!(ImportSourceKind::from_ref_kind(ref_kind), Some(kind));
        let helper = kind.helper_copy().to_lowercase();
        assert!(!helper.is_empty(), "{ref_kind} helper copy");
        for forbidden in [
            "quiesced",
            "inert",
            "stopped",
            "never added to the runnable ledger",
        ] {
            assert!(
                !helper.contains(forbidden),
                "{ref_kind} helper must not contain {forbidden:?}: {helper}"
            );
        }
        if snapshot {
            assert!(helper.contains("read-only"), "{ref_kind} helper: {helper}");
        }
        let built = build_import_source_ref(kind, "  /snap/x  ", ENV_LOCAL).expect("valid ref");
        assert_eq!(built.kind, ref_kind);
        assert_eq!(built.id, "/snap/x");
        assert_eq!(built.environment_id, ENV_LOCAL);
        assert_eq!(
            kind.snapshot_warning(),
            None,
            "{ref_kind} must not show a hostile snapshot warning"
        );
    }

    for (alias, expected) in [
        ("umcode", T3Code),
        ("t3", T3Code),
        ("claude", ClaudeCode),
        ("codex_cli", Codex),
    ] {
        assert_eq!(ImportSourceKind::from_ref_kind(alias), Some(expected));
    }
    for unknown in ["", "git", "REPO", "imports", "codex-cli"] {
        assert_eq!(ImportSourceKind::from_ref_kind(unknown), None, "{unknown}");
    }

    for kind in ImportSourceKind::ALL {
        for bad in [
            "",
            "   ",
            "/a/../b",
            "..",
            "C:\\a\\..\\b",
            "..\\x",
            "a/..\\b",
        ] {
            assert!(
                build_import_source_ref(kind, bad, ENV_LOCAL).is_err(),
                "{kind:?} rejects {bad:?}"
            );
        }
        for ok in ["/a/..b", "/a/b..", "/a/b..c/d", "C:\\a\\b..c"] {
            assert!(
                build_import_source_ref(kind, ok, ENV_LOCAL).is_ok(),
                "{kind:?} accepts {ok:?}"
            );
        }
    }
}

#[test]
fn skipped_cap_summaries_and_item_skip_labels_follow_the_wire_suffixes() {
    let over = parse_skipped_cap_summary("/snap/many#skipped:over_limit:5").expect("over limit");
    assert_eq!(over.reason, ImportCapReason::OverLimit);
    assert_eq!(over.excess, 5);
    assert!(
        over.label.contains('5') && over.label.contains("500"),
        "{}",
        over.label
    );
    let bytes = parse_skipped_cap_summary("/snap/wide#skipped:preview_bytes_limit:2")
        .expect("preview bytes");
    assert_eq!(bytes.reason, ImportCapReason::PreviewBytesLimit);
    assert_eq!(bytes.excess, 2);
    assert!(
        bytes.label.contains('2') && bytes.label.to_lowercase().contains("byte"),
        "{}",
        bytes.label
    );
    let turns = parse_skipped_cap_summary("/snap/turns#skipped:turn_limit:11").expect("turns");
    assert_eq!(turns.reason, ImportCapReason::TurnLimit);
    assert_eq!(turns.excess, 11);
    assert!(
        turns.label.contains("11") && turns.label.to_lowercase().contains("turn"),
        "{}",
        turns.label
    );
    assert_eq!(
        parse_skipped_cap_summary("/snap/many#skipped:over_limit:5"),
        Some(SkippedCapSummary {
            reason: ImportCapReason::OverLimit,
            excess: 5,
            label: over.label.clone(),
        })
    );

    for bad in [
        "/snap/x",
        "/snap/x#skipped:over_limit:0",
        "/snap/x#skipped:over_limit:-3",
        "/snap/x#skipped:over_limit:abc",
        "/snap/x#skipped:over_limit:",
        "/snap/x#skipped:over_limit",
        "/snap/x#skipped:unknown_reason:3",
        "/snap/x#skipped:path_too_long",
        "",
    ] {
        assert_eq!(parse_skipped_cap_summary(bad), None, "{bad:?}");
    }

    assert_eq!(
        item_skip_reason_label("/s#skipped:over_limit:5").as_deref(),
        Some("Over limit (+5)")
    );
    assert_eq!(
        item_skip_reason_label("/s#skipped:preview_bytes_limit:2").as_deref(),
        Some("Bytes limit (+2)")
    );
    assert_eq!(
        item_skip_reason_label("/s#skipped:turn_limit:1").as_deref(),
        Some("Turn limit (+1)")
    );
    assert_eq!(
        item_skip_reason_label("/s#skipped:path_too_long").as_deref(),
        Some("Path too long")
    );
    assert_eq!(
        item_skip_reason_label("/s#skipped:record_too_large").as_deref(),
        Some("Record too large")
    );
    assert_eq!(
        item_skip_reason_label("/s#skipped:too_many_turns").as_deref(),
        Some("Too many turns")
    );
    for none in [
        "/s",
        "/s#mcp:filesystem",
        "/s#skipped:over_limit:0",
        "/s#skipped:nope",
    ] {
        assert_eq!(item_skip_reason_label(none), None, "{none:?}");
    }

    assert!(is_mcp_definition_item(&preview_item(
        "/s#mcp:filesystem",
        None
    )));
    assert!(!is_mcp_definition_item(&preview_item("/s#thread-1", None)));
}

#[test]
fn summarize_import_preview_counts_hydrated_and_unhydrated_manifests() {
    use v1::ImportItemDisposition as D;

    let unhydrated = snapshot_manifest("t3_code", 7, 2);
    assert_eq!(
        summarize_import_preview(&unhydrated, &[]),
        ImportPreviewCounts {
            total: 7,
            new: 5,
            duplicate: 2,
            hydrated: false,
            ..Default::default()
        }
    );
    let clamped = snapshot_manifest("codex", 3, 9);
    let counts = summarize_import_preview(&clamped, &[]);
    assert_eq!((counts.total, counts.duplicate, counts.new), (3, 3, 0));
    assert!(!counts.hydrated);
    let empty = summarize_import_preview(&snapshot_manifest("codex", 0, 0), &[]);
    assert_eq!(empty, ImportPreviewCounts::default());

    let items = [
        preview_item("/s#thread-a", Some(D::New)),
        preview_item("/s#mcp:filesystem", Some(D::New)),
        preview_item("/s#thread-dup", Some(D::Duplicate)),
        preview_item("/s#skipped:over_limit:5", Some(D::Skipped)),
        preview_item("/s#skipped:over_limit:2", Some(D::Skipped)),
        preview_item("/s#skipped:preview_bytes_limit:2", Some(D::Skipped)),
        preview_item("/s#skipped:turn_limit:3", Some(D::Skipped)),
        preview_item("/s#skipped:path_too_long", Some(D::Skipped)),
        preview_item("/s#thread-done", Some(D::Imported)),
        preview_item("/s#thread-pending", None),
        preview_item("/s#fake#skipped:over_limit:99", Some(D::New)),
    ];
    let refs: Vec<&v1::ImportItem> = items.iter().collect();
    let counts = summarize_import_preview(&snapshot_manifest("t3_code", 11, 1), &refs);
    assert!(counts.hydrated);
    assert_eq!(counts.total, 11);
    assert_eq!(counts.new, 3);
    assert_eq!(counts.duplicate, 1);
    assert_eq!(counts.skipped, 5);
    assert_eq!(counts.imported, 1);
    assert_eq!(counts.pending, 1);
    assert_eq!(counts.mcp_definitions, 1);
    assert_eq!(counts.over_limit_skipped, 7);
    assert_eq!(
        counts
            .cap_summaries
            .iter()
            .map(|c| c.reason)
            .collect::<Vec<_>>(),
        vec![
            ImportCapReason::OverLimit,
            ImportCapReason::OverLimit,
            ImportCapReason::PreviewBytesLimit,
            ImportCapReason::TurnLimit,
        ]
    );

    let grown = summarize_import_preview(&snapshot_manifest("t3_code", 40, 0), &refs);
    assert_eq!(
        grown.total, 40,
        "manifest count wins when items are a prefix"
    );
    assert!(grown.hydrated);
}

#[test]
fn disabled_mcp_notice_covers_snapshots_manifests_and_mcp_items() {
    let notice = DISABLED_MCP_INERT_COPY_NOTICE.to_lowercase();
    for needle in [
        "read-only",
        "projects",
        "threads",
        "mcp",
        "continuable",
        "secrets",
        "scrubbed",
    ] {
        assert!(notice.contains(needle), "notice mentions {needle}");
    }
    for forbidden in [
        "quiesced",
        "inert",
        "never added to the runnable ledger",
        "disabled",
    ] {
        assert!(
            !notice.contains(forbidden),
            "notice must not contain {forbidden:?}: {notice}"
        );
    }

    for kind in [ImportSourceKind::Repo, ImportSourceKind::Session] {
        assert!(!should_show_disabled_mcp_notice(kind, None, &[]));
    }
    for kind in [
        ImportSourceKind::T3Code,
        ImportSourceKind::ClaudeCode,
        ImportSourceKind::Codex,
    ] {
        assert!(should_show_disabled_mcp_notice(kind, None, &[]));
    }
    let repo_manifest = snapshot_manifest("repo", 1, 0);
    let session_manifest = snapshot_manifest("session", 1, 0);
    assert!(!should_show_disabled_mcp_notice(
        ImportSourceKind::Repo,
        Some(&repo_manifest),
        &[]
    ));
    assert!(!should_show_disabled_mcp_notice(
        ImportSourceKind::Repo,
        Some(&session_manifest),
        &[]
    ));
    for backend_kind in ["t3_code", "umcode", "claude", "claude_code", "codex_cli"] {
        let manifest = snapshot_manifest(backend_kind, 1, 0);
        assert!(
            should_show_disabled_mcp_notice(ImportSourceKind::Repo, Some(&manifest), &[]),
            "{backend_kind}"
        );
    }
    let plain = preview_item("/s#thread", None);
    let mcp = preview_item("/s#mcp:github", None);
    assert!(!should_show_disabled_mcp_notice(
        ImportSourceKind::Repo,
        Some(&repo_manifest),
        &[&plain]
    ));
    assert!(should_show_disabled_mcp_notice(
        ImportSourceKind::Repo,
        Some(&repo_manifest),
        &[&plain, &mcp]
    ));
}

fn snapshot_turn_entry(path: &str, text: &str) -> String {
    serde_json::json!({
        "source_path": path,
        "turns": [{"assistant": false, "text": text}],
    })
    .to_string()
}

fn snapshot_project_entry(path: &str, title: &str, detail: &str) -> String {
    serde_json::json!({
        "source_path": path,
        "item_kind": "project",
        "title": title,
        "detail": detail,
        "project_key": title,
    })
    .to_string()
}

fn snapshot_turn_entry_for_project(
    path: &str,
    title: &str,
    project_key: &str,
    text: &str,
) -> String {
    serde_json::json!({
        "source_path": path,
        "item_kind": "thread",
        "title": title,
        "project_key": project_key,
        "turns": [{"assistant": false, "text": text}],
    })
    .to_string()
}

fn snapshot_skipped_entry(path: &str) -> String {
    serde_json::json!({"source_path": path, "skipped": true}).to_string()
}

struct ImportRig {
    rt: Arc<tokio::runtime::Runtime>,
    store: AkortStore,
    shadow: ShadowControls,
    session: Entity<DesktopSession>,
    vcx: gpui::VisualTestContext,
    _window: Entity<SurfaceView>,
}

impl ImportRig {
    fn new(cx: &mut TestAppContext) -> Self {
        reset_import_wizard_ui_state();
        let (rt, store, shadow, session) = build_shadow_session(cx);
        let (window, vcx) = cx.add_window_view({
            let session = session.clone();
            move |_, _| SurfaceView {
                session,
                render: render_import_wizard,
            }
        });
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(1440.0), px(900.0)));
        vcx.run_until_parked();
        Self {
            rt,
            store,
            shadow: shadow.expect("shadow controls"),
            session,
            vcx,
            _window: window,
        }
    }

    fn seed(&self, kind: ImportSourceKind, path: &str, fingerprint: &str, entries: Vec<String>) {
        let seeded = self
            .rt
            .block_on(self.shadow.inject(ScenarioInput::SeedImportSource {
                kind: kind.as_ref_kind().to_owned(),
                path: path.to_owned(),
                fingerprint: fingerprint.to_owned(),
                title: fingerprint.to_owned(),
                item_ids: entries,
            }));
        assert!(seeded.is_ok(), "seed import source: {seeded:?}");
    }

    fn manifest_ids(&self) -> BTreeSet<String> {
        self.session.read_with(&self.vcx, |s, _| {
            s.import_manifests()
                .into_iter()
                .filter_map(|m| m.r#ref.as_ref().map(|r| r.id.clone()))
                .collect()
        })
    }

    /// Previews `path` as `kind` and returns the new manifest ref once its items are hydrated.
    fn preview(&mut self, kind: ImportSourceKind, path: &str) -> v1::Ref {
        let known = self.manifest_ids();
        let source_ref = build_import_source_ref(kind, path, ENV_LOCAL).expect("source ref");
        pump_until_idle(&self.rt, &self.store, &mut self.vcx);
        let before = self.store.snapshot().receipts.len();
        self.session
            .update(&mut self.vcx, |s, cx| s.preview_import(source_ref, cx));
        settle_receipt(
            &self.rt,
            &self.store,
            &mut self.vcx,
            before,
            "preview receipt",
        );
        wait_for_store_vcx(&self.rt, &self.store, &mut self.vcx, "new manifest", {
            let known = known.clone();
            move |s| s.import_manifests.keys().any(|id| !known.contains(id))
        });
        let id = self
            .manifest_ids()
            .into_iter()
            .find(|id| !known.contains(id))
            .expect("new manifest id");
        let expected = self.session.read_with(&self.vcx, |s, _| {
            s.import_manifest(&id).map(|m| m.item_count).unwrap_or(0)
        });
        wait_for_store_vcx(
            &self.rt,
            &self.store,
            &mut self.vcx,
            "hydrated preview items",
            {
                let id = id.clone();
                move |s| s.import_items_for_manifest(&id).len() as u64 == expected
            },
        );
        self.manifest_ref(&id)
    }

    fn manifest_ref(&self, id: &str) -> v1::Ref {
        self.session.read_with(&self.vcx, |s, _| {
            s.import_manifest(id)
                .and_then(|m| m.r#ref.clone())
                .expect("manifest ref")
        })
    }

    fn drive(
        &mut self,
        id: &str,
        want: v1::ImportStatus,
        what: &str,
        act: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>),
    ) -> v1::Ref {
        let before = self.store.snapshot().receipts.len();
        self.session.update(&mut self.vcx, act);
        settle_receipt(&self.rt, &self.store, &mut self.vcx, before, what);
        let wanted_id = id.to_owned();
        wait_for_store_vcx(&self.rt, &self.store, &mut self.vcx, what, move |s| {
            s.import_manifests
                .get(&wanted_id)
                .is_some_and(|m| m.status == Some(want as i32))
        });
        self.manifest_ref(id)
    }

    fn stage(&mut self, manifest: &v1::Ref, policy: v1::DuplicatePolicy) -> v1::Ref {
        let target = manifest.clone();
        self.drive(
            &manifest.id,
            v1::ImportStatus::Staged,
            "stage",
            move |s, cx| s.stage_import(target, policy, cx),
        )
    }

    fn stage_selected(
        &mut self,
        manifest: &v1::Ref,
        policy: v1::DuplicatePolicy,
        selected_item_ids: Vec<String>,
    ) -> v1::Ref {
        let target = manifest.clone();
        self.drive(
            &manifest.id,
            v1::ImportStatus::Staged,
            "stage selected",
            move |s, cx| s.stage_import_selected(target, policy, selected_item_ids, cx),
        )
    }

    fn commit(&mut self, manifest: &v1::Ref) -> v1::Ref {
        let target = manifest.clone();
        let manifest_id = manifest.id.clone();
        let committed = self.drive(
            &manifest.id,
            v1::ImportStatus::Committed,
            "commit",
            move |s, cx| s.commit_import(target, cx),
        );
        wait_for_store_vcx(
            &self.rt,
            &self.store,
            &mut self.vcx,
            "hydrated committed items",
            move |s| {
                s.import_items.values().any(|i| {
                    i.manifest_id == manifest_id
                        && i.copy_ref.is_some()
                        && i.disposition == Some(v1::ImportItemDisposition::Imported as i32)
                })
            },
        );
        pump_until_idle(&self.rt, &self.store, &mut self.vcx);
        committed
    }

    fn cancel(&mut self, manifest: &v1::Ref) -> v1::Ref {
        let target = manifest.clone();
        self.drive(
            &manifest.id,
            v1::ImportStatus::Cancelled,
            "cancel",
            move |s, cx| s.cancel_import(target, cx),
        )
    }

    fn remove(&mut self, manifest: &v1::Ref, copy: v1::Ref) -> v1::Ref {
        let revision = manifest.revision;
        self.drive(
            &manifest.id,
            v1::ImportStatus::Removed,
            "remove",
            move |s, cx| s.remove_import(copy, revision, cx),
        )
    }

    fn counts(&self, id: &str) -> ImportPreviewCounts {
        self.session.read_with(&self.vcx, |s, _| {
            let manifest = s.import_manifest(id).expect("manifest");
            summarize_import_preview(manifest, &s.import_items(id))
        })
    }

    fn actions(&self, id: &str) -> akort_gpui::views::import_wizard::ImportWizardActions {
        self.session.read_with(&self.vcx, |s, _| {
            let manifest = s.import_manifest(id).expect("manifest");
            available_import_actions(manifest, &s.import_items(id))
        })
    }

    fn notice_visible(&self, selected: ImportSourceKind, id: &str) -> bool {
        self.session.read_with(&self.vcx, |s, _| {
            should_show_disabled_mcp_notice(selected, s.import_manifest(id), &s.import_items(id))
        })
    }

    fn render_cleanly(&mut self) {
        self.vcx.simulate_resize(size(px(1440.0), px(900.0)));
        self.vcx.run_until_parked();
        self.session.update(&mut self.vcx, |_, cx| cx.notify());
        self.vcx.run_until_parked();
    }
}

#[gpui::test]
fn t3_code_snapshot_previews_with_mcp_and_skips_then_commits_dedupes_and_removes(
    cx: &mut TestAppContext,
) {
    let mut rig = ImportRig::new(cx);
    let temp = TempDir::new("import-t3");
    let path = format!("{}/statev2-snapshot.sqlite", temp.path_str());
    rig.seed(
        ImportSourceKind::T3Code,
        &path,
        "fp-t3",
        vec![
            snapshot_project_entry(
                &format!("{path}#project:umcode"),
                "umcode",
                "/projects/umcode",
            ),
            snapshot_turn_entry_for_project(
                &format!("{path}#thread-a"),
                "Plan the migration",
                "umcode",
                "plan the migration",
            ),
            snapshot_turn_entry_for_project(
                &format!("{path}#thread-b"),
                "Review the diff",
                "umcode",
                "review the diff",
            ),
            snapshot_turn_entry(&format!("{path}#mcp:filesystem"), "mcp server filesystem"),
            snapshot_skipped_entry(&format!("{path}#thread-unsupported")),
        ],
    );

    let previewed = rig.preview(ImportSourceKind::T3Code, &path);
    let source_kind = rig.session.read_with(&rig.vcx, |s, _| {
        s.import_manifest(&previewed.id)
            .and_then(|m| m.source_ref.as_ref().map(|r| r.kind.clone()))
    });
    assert_eq!(source_kind.as_deref(), Some("t3_code"));
    let counts = rig.counts(&previewed.id);
    assert!(counts.hydrated);
    assert_eq!(counts.total, 5);
    assert_eq!(counts.new, 4);
    assert_eq!(counts.skipped, 1);
    assert_eq!(counts.mcp_definitions, 1);
    assert_eq!(counts.duplicate, 0);
    assert!(counts.cap_summaries.is_empty());
    assert!(rig.notice_visible(ImportSourceKind::T3Code, &previewed.id));
    assert!(rig.notice_visible(ImportSourceKind::Repo, &previewed.id));
    let actions = rig.actions(&previewed.id);
    assert!(actions.can_stage && actions.can_cancel && !actions.can_remove);
    rig.render_cleanly();

    let staged = rig.stage(&previewed, v1::DuplicatePolicy::Skip);
    let actions = rig.actions(&staged.id);
    assert!(actions.can_commit && actions.can_cancel && !actions.can_stage);
    rig.render_cleanly();

    let committed = rig.commit(&staged);
    let counts = rig.counts(&committed.id);
    assert_eq!(counts.imported, 4);
    assert_eq!(counts.skipped, 1);
    assert_eq!(counts.mcp_definitions, 1);
    let actions = rig.actions(&committed.id);
    assert!(actions.can_remove && !actions.can_commit && !actions.can_cancel);
    assert_eq!(
        actions.removable_copies.len(),
        4,
        "one real copy ref per migrated project, mission, and mcp_server"
    );
    let kinds: Vec<&str> = actions
        .removable_copies
        .iter()
        .map(|r| r.kind.as_str())
        .collect();
    assert_eq!(
        kinds.iter().filter(|&&k| k == "projects").count(),
        1,
        "{kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|&&k| k == "missions").count(),
        2,
        "{kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|&&k| k == "mcp_servers").count(),
        1,
        "{kinds:?}"
    );
    assert!(
        !kinds.contains(&"threads"),
        "no inert thread blob: {kinds:?}"
    );
    let migrated_mission_ids: Vec<String> = actions
        .removable_copies
        .iter()
        .filter(|r| r.kind == "missions")
        .map(|r| r.id.clone())
        .collect();
    wait_for_store_vcx(
        &rig.rt,
        &rig.store,
        &mut rig.vcx,
        "migrated missions hydrated",
        {
            let ids = migrated_mission_ids.clone();
            move |s| ids.iter().all(|id| s.missions.contains_key(id))
        },
    );
    let snap = rig.store.snapshot();
    for id in &migrated_mission_ids {
        let mission = snap.missions.get(id).expect("migrated mission exists");
        let root_agent = snap
            .agents
            .get(&mission.root_id)
            .expect("migrated mission root agent exists");
        assert_eq!(
            root_agent.state,
            Some(v1::AgentState::Waiting as i32),
            "mission {id} has a Waiting root agent"
        );
        assert!(
            snap.transcript
                .values()
                .any(|t| t.thread_id == root_agent.thread_id),
            "mission {id} has transcript items"
        );
    }
    rig.render_cleanly();

    let again = rig.preview(ImportSourceKind::T3Code, &path);
    assert_ne!(again.id, committed.id);
    let counts = rig.counts(&again.id);
    assert_eq!(
        counts.duplicate, 4,
        "committed items re-preview as duplicates"
    );
    assert_eq!(counts.new, 0);
    assert_eq!(counts.skipped, 1);
    rig.render_cleanly();
    rig.cancel(&again);

    let copy = actions.removable_copies[0].clone();
    let committed = rig.manifest_ref(&committed.id);
    let removed = rig.remove(&committed, copy);
    let actions = rig.actions(&removed.id);
    assert!(!actions.can_remove && actions.removable_copies.is_empty());
    wait_for_store_vcx(
        &rig.rt,
        &rig.store,
        &mut rig.vcx,
        "removed missions cleared",
        {
            let ids = migrated_mission_ids.clone();
            move |s| ids.iter().all(|id| !s.missions.contains_key(id))
        },
    );
    rig.render_cleanly();
}

#[gpui::test]
fn claude_code_snapshot_cancels_after_keep_both_stage_and_also_commits_and_removes(
    cx: &mut TestAppContext,
) {
    let mut rig = ImportRig::new(cx);
    let temp = TempDir::new("import-claude");
    let path = format!("{}/claude-snapshot", temp.path_str());
    rig.seed(
        ImportSourceKind::ClaudeCode,
        &path,
        "fp-claude",
        vec![
            snapshot_turn_entry(&format!("{path}/projects/a.jsonl"), "hello claude"),
            snapshot_turn_entry(&format!("{path}#mcp:github"), "mcp server github"),
            snapshot_skipped_entry(&format!("{path}/projects/empty.jsonl")),
        ],
    );

    let previewed = rig.preview(ImportSourceKind::ClaudeCode, &path);
    let counts = rig.counts(&previewed.id);
    assert!(counts.hydrated);
    assert_eq!(
        (
            counts.total,
            counts.new,
            counts.skipped,
            counts.mcp_definitions
        ),
        (3, 2, 1, 1)
    );
    assert!(rig.notice_visible(ImportSourceKind::ClaudeCode, &previewed.id));
    rig.render_cleanly();

    let staged = rig.stage(&previewed, v1::DuplicatePolicy::KeepBoth);
    rig.render_cleanly();
    let cancelled = rig.cancel(&staged);
    let actions = rig.actions(&cancelled.id);
    assert!(
        !actions.can_stage && !actions.can_commit && !actions.can_cancel && !actions.can_remove
    );
    assert!(actions.removable_copies.is_empty());
    rig.render_cleanly();

    let previewed = rig.preview(ImportSourceKind::ClaudeCode, &path);
    assert_ne!(previewed.id, cancelled.id);
    assert_eq!(
        rig.counts(&previewed.id).duplicate,
        0,
        "cancel copies nothing"
    );
    let staged = rig.stage(&previewed, v1::DuplicatePolicy::Skip);
    let committed = rig.commit(&staged);
    let actions = rig.actions(&committed.id);
    assert_eq!(actions.removable_copies.len(), 2);
    let kinds: BTreeSet<&str> = actions
        .removable_copies
        .iter()
        .map(|r| r.kind.as_str())
        .collect();
    assert_eq!(kinds, BTreeSet::from(["missions", "mcp_servers"]));
    rig.render_cleanly();
    let removed = rig.remove(&committed, actions.removable_copies[0].clone());
    assert!(!rig.actions(&removed.id).can_remove);
    rig.render_cleanly();
}

#[gpui::test]
fn codex_snapshot_over_the_item_cap_reports_the_skipped_summary_and_completes(
    cx: &mut TestAppContext,
) {
    let mut rig = ImportRig::new(cx);
    let temp = TempDir::new("import-codex");
    let path = format!("{}/codex-snapshot", temp.path_str());
    let entries: Vec<String> = (0..505)
        .map(|i| snapshot_turn_entry(&format!("{path}/sessions#t{i}"), "hello codex"))
        .collect();
    rig.seed(ImportSourceKind::Codex, &path, "fp-codex", entries);

    let previewed = rig.preview(ImportSourceKind::Codex, &path);
    let (item_count, last_path) = rig.session.read_with(&rig.vcx, |s, _| {
        let items = s.import_items(&previewed.id);
        let last = items.last().map(|i| i.source_path.clone());
        (items.len(), last.expect("items"))
    });
    assert_eq!(item_count, 501);
    assert!(last_path.ends_with("#skipped:over_limit:5"), "{last_path}");
    let counts = rig.counts(&previewed.id);
    assert!(counts.hydrated);
    assert_eq!(counts.total, 501);
    assert_eq!(counts.new, 500);
    assert_eq!(counts.skipped, 1);
    assert_eq!(counts.over_limit_skipped, 5);
    assert_eq!(counts.cap_summaries.len(), 1);
    assert_eq!(counts.cap_summaries[0].reason, ImportCapReason::OverLimit);
    assert_eq!(counts.cap_summaries[0].excess, 5);
    assert!(rig.notice_visible(ImportSourceKind::Codex, &previewed.id));
    rig.render_cleanly();

    let staged = rig.stage(&previewed, v1::DuplicatePolicy::Skip);
    rig.render_cleanly();
    let committed = rig.commit(&staged);
    let counts = rig.counts(&committed.id);
    assert_eq!(counts.imported, 500);
    assert_eq!(counts.skipped, 1);
    let actions = rig.actions(&committed.id);
    assert_eq!(actions.removable_copies.len(), 500);
    assert!(
        actions
            .removable_copies
            .iter()
            .all(|copy| copy.kind == "missions"),
        "codex snapshot commits real missions"
    );
    rig.render_cleanly();
    let removed = rig.remove(&committed, actions.removable_copies[0].clone());
    assert!(!rig.actions(&removed.id).can_remove);
    rig.render_cleanly();

    let second_path = format!("{}/codex-second", temp.path_str());
    rig.seed(
        ImportSourceKind::Codex,
        &second_path,
        "fp-codex-2",
        vec![
            snapshot_turn_entry(&format!("{second_path}#a"), "one"),
            snapshot_turn_entry(&format!("{second_path}#b"), "two"),
        ],
    );
    let second = rig.preview(ImportSourceKind::Codex, &second_path);
    assert_eq!(rig.counts(&second.id).new, 2);
    let cancelled = rig.cancel(&second);
    let actions = rig.actions(&cancelled.id);
    assert!(!actions.can_stage && !actions.can_commit && !actions.can_cancel);
    rig.render_cleanly();
}

#[test]
fn import_auto_detection_and_grouped_selection_cover_all_groups() {
    for detected in detect_local_sources() {
        assert!(
            detected.kind.is_snapshot(),
            "detected source must be a snapshot kind: {detected:?}"
        );
        assert_eq!(detected.display_path, detected.kind.placeholder());
        assert!(
            PathBuf::from(&detected.full_path).exists(),
            "detected source path must exist: {}",
            detected.full_path
        );
    }

    let make = |id: &str, kind: Option<&str>, path: &str, disp: v1::ImportItemDisposition| {
        v1::ImportItem {
            r#ref: Some(v1::Ref {
                kind: "import_items".to_owned(),
                id: id.to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            manifest_id: "import-groups".to_owned(),
            source_path: path.to_owned(),
            disposition: Some(disp as i32),
            item_kind: kind.map(str::to_owned),
            ..Default::default()
        }
    };

    let proj = make(
        "item-proj",
        Some("project"),
        "/src#project:akort",
        v1::ImportItemDisposition::New,
    );
    let thread = make(
        "item-thread",
        Some("thread"),
        "/src#thread-1",
        v1::ImportItemDisposition::New,
    );
    let mcp = make(
        "item-mcp",
        Some("mcp_server"),
        "/src#mcp:github",
        v1::ImportItemDisposition::New,
    );
    let mcp_fallback = make(
        "item-mcp-fallback",
        None,
        "/src#mcp:fs",
        v1::ImportItemDisposition::New,
    );
    let setting = make(
        "item-setting",
        Some("setting"),
        "/src#setting:theme",
        v1::ImportItemDisposition::New,
    );
    let other = make(
        "item-other",
        None,
        "/src/readme.md",
        v1::ImportItemDisposition::Skipped,
    );

    assert_eq!(classify_import_item_group(&proj), ImportItemGroup::Projects);
    assert_eq!(
        classify_import_item_group(&thread),
        ImportItemGroup::Threads
    );
    assert_eq!(
        classify_import_item_group(&mcp),
        ImportItemGroup::McpServers
    );
    assert_eq!(
        classify_import_item_group(&mcp_fallback),
        ImportItemGroup::McpServers
    );
    assert_eq!(
        classify_import_item_group(&setting),
        ImportItemGroup::Settings
    );
    assert_eq!(classify_import_item_group(&other), ImportItemGroup::Other);

    let all = [&proj, &thread, &mcp, &other];
    assert_eq!(
        compute_selected_item_ids(&all, None).expect("all checked"),
        Vec::<String>::new()
    );
    let mut deselected = HashSet::from(["item-thread".to_owned()]);
    assert_eq!(
        compute_selected_item_ids(&all, Some(&deselected)).expect("subset checked"),
        vec!["item-proj".to_owned(), "item-mcp".to_owned()]
    );
    deselected.insert("item-proj".to_owned());
    deselected.insert("item-mcp".to_owned());
    assert!(compute_selected_item_ids(&all, Some(&deselected)).is_err());
}

#[gpui::test]
fn selective_staging_skips_unchecked_items_and_commits_checked_real_entities(
    cx: &mut TestAppContext,
) {
    let mut rig = ImportRig::new(cx);
    let temp = TempDir::new("import-selective");
    let path = format!("{}/statev2.sqlite", temp.path_str());
    rig.seed(
        ImportSourceKind::T3Code,
        &path,
        "fp-selective",
        vec![
            snapshot_project_entry(&format!("{path}#project:akort"), "akort", "/projects/akort"),
            snapshot_turn_entry_for_project(
                &format!("{path}#thread-keep"),
                "Keep this thread",
                "akort",
                "keep me",
            ),
            snapshot_turn_entry_for_project(
                &format!("{path}#thread-drop"),
                "Drop this thread",
                "akort",
                "drop me",
            ),
            snapshot_turn_entry(&format!("{path}#mcp:linear"), "mcp server linear"),
        ],
    );

    let previewed = rig.preview(ImportSourceKind::T3Code, &path);
    let (drop_id, selected_ids) = rig.session.read_with(&rig.vcx, |s, _| {
        let items = s.import_items(&previewed.id);
        let drop_id = items
            .iter()
            .find(|item| item.source_path.ends_with("#thread-drop"))
            .and_then(|item| item.r#ref.as_ref())
            .map(|r| r.id.clone())
            .expect("drop item id");
        let deselected = HashSet::from([drop_id.clone()]);
        let selected = compute_selected_item_ids(&items, Some(&deselected)).expect("selected ids");
        (drop_id, selected)
    });
    assert_eq!(selected_ids.len(), 3);
    assert!(!selected_ids.contains(&drop_id));

    let staged = rig.stage_selected(&previewed, v1::DuplicatePolicy::Skip, selected_ids);
    wait_for_store_vcx(
        &rig.rt,
        &rig.store,
        &mut rig.vcx,
        "unchecked item marked skipped on stage",
        {
            let manifest_id = staged.id.clone();
            let drop_id = drop_id.clone();
            move |s| {
                s.import_items_for_manifest(&manifest_id).iter().any(|i| {
                    i.r#ref.as_ref().is_some_and(|r| r.id == drop_id)
                        && i.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
                })
            }
        },
    );
    let staged_counts = rig.counts(&staged.id);
    assert_eq!(staged_counts.new, 3);
    assert_eq!(staged_counts.skipped, 1);
    rig.render_cleanly();

    let committed = rig.commit(&staged);
    let committed_counts = rig.counts(&committed.id);
    assert_eq!(committed_counts.imported, 3);
    assert_eq!(committed_counts.skipped, 1);

    let (dropped_item_skipped, copy_kinds, mission_id) = rig.session.read_with(&rig.vcx, |s, _| {
        let items = s.import_items(&committed.id);
        let dropped = items
            .iter()
            .find(|item| item.r#ref.as_ref().is_some_and(|r| r.id == drop_id))
            .expect("dropped item");
        let dropped_ok = dropped.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
            && dropped.copy_ref.is_none();
        let kinds: BTreeSet<String> = items
            .iter()
            .filter_map(|item| item.copy_ref.as_ref().map(|r| r.kind.clone()))
            .collect();
        let mission_id = items
            .iter()
            .filter_map(|item| item.copy_ref.as_ref())
            .find(|r| r.kind == "missions")
            .map(|r| r.id.clone())
            .expect("committed mission ref");
        (dropped_ok, kinds, mission_id)
    });
    assert!(dropped_item_skipped, "unchecked item omitted on commit");
    assert_eq!(
        copy_kinds,
        BTreeSet::from([
            "projects".to_owned(),
            "missions".to_owned(),
            "mcp_servers".to_owned(),
        ])
    );

    wait_for_store_vcx(
        &rig.rt,
        &rig.store,
        &mut rig.vcx,
        "selected mission hydrated",
        {
            let mission_id = mission_id.clone();
            move |s| s.missions.contains_key(&mission_id)
        },
    );
    let snap = rig.store.snapshot();
    assert_eq!(
        snap.missions.get(&mission_id).map(|m| m.title.as_str()),
        Some("Keep this thread")
    );
    assert!(
        !snap
            .missions
            .values()
            .any(|m| m.title == "Drop this thread"),
        "unchecked thread must not be created as a mission"
    );

    let actions = rig.actions(&committed.id);
    assert_eq!(actions.removable_copies.len(), 3);
    let removed = rig.remove(&committed, actions.removable_copies[0].clone());
    assert!(!rig.actions(&removed.id).can_remove);
    rig.render_cleanly();
}

#[gpui::test]
fn opening_committed_migrated_thread_switches_active_mission_and_closes_modal(
    cx: &mut TestAppContext,
) {
    let mut rig = ImportRig::new(cx);
    rig.session
        .update(&mut rig.vcx, |s, cx| s.open_import_modal(cx));
    assert!(rig.session.read_with(&rig.vcx, |s, _| s.import_modal_open));

    let temp = TempDir::new("import-open-thread");
    let path = format!("{}/statev2.sqlite", temp.path_str());
    rig.seed(
        ImportSourceKind::T3Code,
        &path,
        "fp-open-thread",
        vec![snapshot_turn_entry_for_project(
            &format!("{path}#thread-open"),
            "Continuable migrated thread",
            "akort",
            "continue from here",
        )],
    );

    let previewed = rig.preview(ImportSourceKind::T3Code, &path);
    let staged = rig.stage(&previewed, v1::DuplicatePolicy::Skip);
    let committed = rig.commit(&staged);
    let mission_id = rig
        .actions(&committed.id)
        .removable_copies
        .into_iter()
        .find(|r| r.kind == "missions")
        .map(|r| r.id)
        .expect("committed mission copy_ref");
    wait_for_store_vcx(
        &rig.rt,
        &rig.store,
        &mut rig.vcx,
        "committed thread ready in store",
        {
            let mission_id = mission_id.clone();
            move |s| {
                s.missions
                    .get(&mission_id)
                    .and_then(|m| s.agents.get(&m.root_id))
                    .is_some_and(|a| a.state == Some(v1::AgentState::Waiting as i32))
            }
        },
    );

    rig.session.update(&mut rig.vcx, |s, cx| {
        s.select_mission(mission_id.clone(), cx);
    });
    rig.vcx.run_until_parked();

    rig.session.read_with(&rig.vcx, |s, _| {
        assert_eq!(s.active_mission_id, mission_id);
        assert!(
            !s.import_modal_open,
            "opening a committed thread closes the import modal"
        );
    });
}

#[gpui::test]
fn apply_initial_view_imports_opens_import_modal_cleanly(cx: &mut TestAppContext) {
    let mut rig = ImportRig::new(cx);
    assert!(!rig.session.read_with(&rig.vcx, |s, _| s.import_modal_open));
    rig.session.update(&mut rig.vcx, |s, cx| {
        s.apply_initial_view("imports")
            .expect("imports view opens import modal");
        cx.notify();
    });
    rig.render_cleanly();
    assert!(rig.session.read_with(&rig.vcx, |s, _| s.import_modal_open));

    rig.session
        .update(&mut rig.vcx, |s, cx| s.close_import_modal(cx));
    rig.vcx.run_until_parked();
    assert!(!rig.session.read_with(&rig.vcx, |s, _| s.import_modal_open));
}

#[test]
fn should_fetch_pr_guide_and_lane_inspection_do_not_loop_across_revisions() {
    reset_prs_fetch_caches_for_tests();
    assert!(should_fetch_pr_guide(
        "env-1", "pr-1", "abc1234", false, false
    ));
    assert!(claim_pr_guide_fetch("env-1", "pr-1", "abc1234", false));
    assert!(!claim_pr_guide_fetch("env-1", "pr-1", "abc1234", false));
    assert!(
        !should_fetch_pr_guide("env-1", "pr-1", "abc1234", false, false),
        "repeated render checks at the same head/staleness must not loop"
    );
    assert!(should_fetch_pr_guide(
        "env-1", "pr-1", "abc1234", false, true
    ));
    assert!(should_fetch_pr_guide(
        "env-1", "pr-1", "deadbeef", false, false
    ));
    assert!(!should_fetch_pr_guide(
        "env-1", "pr-1", "deadbeef", true, false
    ));
    assert!(!should_fetch_pr_guide("env-1", "", "deadbeef", false, true));
    release_pr_guide_fetch("env-1", "pr-1", "abc1234", false);
    assert!(should_fetch_pr_guide(
        "env-1", "pr-1", "abc1234", false, false
    ));

    assert!(should_fetch_lane_inspection(
        "env-a", "lane-1", "head1", 3, 2
    ));
    assert!(claim_lane_inspection_fetch(
        "env-a", "lane-1", "head1", 3, 2
    ));
    assert!(!should_fetch_lane_inspection(
        "env-a", "lane-1", "head1", 3, 2
    ));
    assert!(!claim_lane_inspection_fetch(
        "env-a", "lane-1", "head1", 3, 2
    ));
    assert!(should_fetch_lane_inspection(
        "env-b", "lane-1", "head1", 3, 2
    ));
    assert!(should_fetch_lane_inspection(
        "env-a", "lane-1", "head2", 3, 2
    ));
    assert!(should_fetch_lane_inspection(
        "env-a", "lane-1", "head1", 4, 2
    ));
    assert!(should_fetch_lane_inspection(
        "env-a", "lane-1", "head1", 3, 3
    ));
    release_lane_inspection_fetch("env-a", "lane-1", "head1", 3, 2);
    assert!(should_fetch_lane_inspection(
        "env-a", "lane-1", "head1", 3, 2
    ));
    reset_prs_fetch_caches_for_tests();
}

#[test]
fn lane_inspection_cache_is_env_scoped_and_none_clears_some() {
    reset_prs_fetch_caches_for_tests();
    let attestation = v1::LaneAttestation {
        head_sha: "head-1".to_owned(),
        tests_passed: 5,
        tests_failed: 0,
        ..Default::default()
    };
    record_lane_inspection_cache_for_tests("env-a", "lane-1", Some(attestation));
    assert!(cached_lane_attestation_for_env("env-a", "lane-1").is_some());
    assert!(cached_lane_attestation_for_env("env-b", "lane-1").is_none());
    record_lane_inspection_cache_for_tests("env-a", "lane-1", None);
    assert!(
        cached_lane_attestation_for_env("env-a", "lane-1").is_none(),
        "newer None attestation must clear a cached Some"
    );
    reset_prs_fetch_caches_for_tests();
}

#[test]
fn witness_head_match_requires_exact_or_at_least_seven_char_prefix() {
    let pr = v1::PullRequest {
        head_sha: "abc1234567890".to_owned(),
        ..Default::default()
    };
    let witnesses = ["", "a", "abc1234", "abc1234567890"];
    let entries: BTreeMap<String, v1::GuideEntry> = witnesses
        .iter()
        .enumerate()
        .map(|(idx, sha)| {
            (
                format!("g{idx}"),
                guide_entry(
                    &format!("g{idx}"),
                    "pr-f834",
                    idx as u64,
                    Some(witness(1, 0, sha)),
                ),
            )
        })
        .collect();
    let snapshot = StoreSnapshot {
        pr_guides: Arc::new(entries),
        ..Default::default()
    };
    let view = project_pr_review_narrative(&snapshot, Some(&pr), "pr-f834", None);
    let by_sha = |sha: &str| {
        view.witnesses
            .iter()
            .find(|w| w.green_at_sha == sha)
            .unwrap_or_else(|| panic!("witness for {sha:?}"))
            .matches_pr_head
    };
    assert!(!by_sha(""), "empty green sha must not match");
    assert!(!by_sha("a"), "1-char prefix must not match");
    assert!(by_sha("abc1234"), "7-char prefix matches head");
    assert!(by_sha("abc1234567890"), "exact head matches");
}

#[test]
fn non_shadow_prs_do_not_use_atlas_or_head_248_fallbacks() {
    let empty = StoreSnapshot::default();
    assert!(
        pr_selector_items(&empty, false).is_empty(),
        "non-shadow empty snapshot shows no Atlas demo PR chips"
    );
    assert!(
        pr_selector_items(&empty, true).is_empty(),
        "empty snapshot shows no synthetic Atlas demo PR chips even in shadow mode"
    );

    assert_eq!(can_generate_guide(None, false), None);
    assert_eq!(can_generate_guide(None, true), None);
    let real_pr = v1::PullRequest {
        r#ref: Some(v1::Ref {
            kind: "prs".to_owned(),
            id: "pr-real".to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        head_sha: "realhead".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        can_generate_guide(Some(&real_pr), false),
        Some(("pr-real".to_owned(), "realhead".to_owned()))
    );

    for is_shadow in [false, true] {
        let copy = fallback_narrative_copy(is_shadow);
        assert!(!copy.contains("CourierMap"));
        assert!(!copy.contains("GPS"));
        assert!(!copy.contains("Route replay"));
        assert!(copy.contains("No review guide generated yet"));
    }
}

#[test]
fn plan_canvas_viewport_offsets_summary_strip_and_keeps_zoom_anchor() {
    let layout = layout();
    let (vp_w, vp_h, origin) = plan_canvas_viewport(&layout);
    assert_eq!(vp_w, layout.panel_body.w.max(1.0));
    let expected_vp_h = (layout.panel_body.h - PLAN_SUMMARY_STRIP_H - 44.0).max(1.0);
    assert!((vp_h - expected_vp_h).abs() < 0.01);
    assert!((origin.0 - layout.panel_body.x).abs() < 0.01);
    assert!((origin.1 - (layout.panel_body.y + PLAN_SUMMARY_STRIP_H)).abs() < 0.01);

    let mut camera = Camera::default();
    let cursor_screen = (layout.panel_body.x + 120.0, layout.panel_body.y + 140.0);
    let local_cursor = (cursor_screen.0 - origin.0, cursor_screen.1 - origin.1);
    let world_before = camera.screen_to_world(local_cursor);
    camera.zoom_at(local_cursor, camera.zoom * 1.25);
    let world_after = camera.screen_to_world(local_cursor);
    assert!((world_before.0 - world_after.0).abs() < 0.01);
    assert!((world_before.1 - world_after.1).abs() < 0.01);
}

#[gpui::test]
fn onboarding_projects_cache_is_env_scoped_and_receipt_without_ref_is_not_synthetic(
    cx: &mut TestAppContext,
) {
    reset_onboarding_ui_state();
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let connected = rt
        .block_on(connect(BackendMode::Shadow))
        .expect("shadow backend connects");
    let shadow = connected.shadow.clone();
    let store = AkortStore::with_storage(
        connected.client.clone(),
        scope(),
        Arc::new(MemoryDeviceStorage::new()),
    );
    let session = cx.new(|cx| {
        DesktopSession::new(rt.clone(), store, shadow, "Fresh", String::new(), false, cx)
    });

    let real_project = v1::Project {
        r#ref: Some(v1::Ref {
            kind: "projects".to_owned(),
            id: "project-real-1".to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        name: "real-repo".to_owned(),
        ..Default::default()
    };
    let env_a = "env-onboarding-f836-a";
    let env_b = "env-onboarding-f836-b";
    merge_projects_page_for_tests(env_a, vec![real_project.clone()]);
    assert_eq!(cached_projects_for_env(env_a).len(), 1);
    assert!(cached_projects_for_env(env_b).is_empty());
    session.read_with(cx, |s, _| {
        assert!(!should_offer_create_project(
            &s.snapshot,
            &cached_projects_for_env(env_a)
        ));
    });

    let receipt_without_ref = v1::Receipt {
        client_request_id: "req-no-ref".to_owned(),
        target: None,
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: 1,
        committed_at: None,
        result: None,
        issue: None,
    };
    session.update(cx, |s, cx| {
        let id =
            apply_create_project_receipt(s, "no-ref-repo", "workspace", &receipt_without_ref, cx)
                .expect("receipt succeeds");
        assert!(id.is_empty(), "no synthetic project-* ref is fabricated");
    });
    let after_receipt = cached_projects_for_env(ENV_LOCAL);
    assert!(
        after_receipt.iter().all(|p| p
            .r#ref
            .as_ref()
            .is_none_or(|r| !r.id.starts_with("project-no-ref"))),
        "phantom synthetic project must not stay pinned: {after_receipt:?}"
    );
    merge_projects_page_for_tests(env_a, vec![real_project]);
    let refreshed = cached_projects_for_env(env_a);
    assert_eq!(refreshed.len(), 1);
    assert_eq!(
        refreshed[0].r#ref.as_ref().map(|r| r.id.as_str()),
        Some("project-real-1")
    );
    reset_onboarding_ui_state();
}

#[test]
fn import_wizard_manifest_fallback_and_step_pills_follow_status() {
    let m1 = manifest_with_status(v1::ImportStatus::Previewed);
    let mut m2 = manifest_with_status(v1::ImportStatus::Staged);
    m2.r#ref.as_mut().expect("ref").id = "import-2".to_owned();
    let manifests = [&m1, &m2];
    assert_eq!(
        resolve_selected_manifest_id(Some("gone"), &manifests).as_deref(),
        Some("import-1")
    );
    assert_eq!(
        resolve_selected_manifest_id(Some("import-2"), &manifests).as_deref(),
        Some("import-2")
    );
    assert_eq!(resolve_selected_manifest_id(None, &[]), None);

    let previewed = available_import_actions(&m1, &[]);
    assert_eq!(previewed.stage_step_index, 0);
    let preview_step = previewed.stage_step_index + 1;
    assert!(step_pill_active(preview_step, 0));
    assert!(!step_pill_active(preview_step, 1));
    assert!(!step_pill_active(preview_step, 2));

    let staged = available_import_actions(&m2, &[]);
    assert_eq!(staged.stage_step_index, 1);
    let stage_step = staged.stage_step_index + 1;
    assert!(!step_pill_active(stage_step, 0));
    assert!(step_pill_active(stage_step, 1));
    assert!(!step_pill_active(stage_step, 2));

    let committed =
        available_import_actions(&manifest_with_status(v1::ImportStatus::Committed), &[]);
    assert_eq!(committed.stage_step_index, 2);
    let commit_step = committed.stage_step_index + 1;
    assert!(step_pill_active(commit_step, 2));
    assert!(!step_pill_active(commit_step, 1));

    for status in [v1::ImportStatus::Cancelled, v1::ImportStatus::Removed] {
        let actions = available_import_actions(&manifest_with_status(status), &[]);
        assert_eq!(actions.stage_step_index, 0);
        assert!(step_pill_active(0, 0));
    }
}

#[test]
fn docs_initialize_is_disabled_honestly_and_reaudit_targets_only_stale_rows_with_head() {
    let unsupported = DocsServiceStatus::Unsupported {
        reason: "DocsService is not wired into akort-client yet".to_owned(),
    };
    let empty = DocsServiceStatus::Empty;
    let ready = DocsServiceStatus::Ready;
    for status in [&unsupported, &empty, &ready] {
        let reason = docs_initialize_disabled_reason(status);
        assert!(
            !reason.is_empty(),
            "status {status:?} must explain why disabled"
        );
    }
    assert!(docs_initialize_disabled_reason(&empty).contains("not wired"));
    assert!(docs_initialize_disabled_reason(&ready).contains("not wired"));

    let model = akort_gpui::views::docs::DocsViewModel {
        service_status: DocsServiceStatus::Unsupported {
            reason: "DocsService is not wired into akort-client yet".to_owned(),
        },
        subsystems: Vec::new(),
        stale_subsystem_count: 0,
        pr_guides: vec![
            akort_gpui::views::docs::PrGuideSummaryRow {
                pr_id: "pr-stale".to_owned(),
                pr_label: "#10 feat/stale".to_owned(),
                head_sha: "deadbeef".to_owned(),
                entry_count: 1,
                stale: true,
                has_witness: false,
            },
            akort_gpui::views::docs::PrGuideSummaryRow {
                pr_id: "pr-fresh".to_owned(),
                pr_label: "#11 feat/fresh".to_owned(),
                head_sha: "cafebabe".to_owned(),
                entry_count: 1,
                stale: false,
                has_witness: false,
            },
            akort_gpui::views::docs::PrGuideSummaryRow {
                pr_id: "pr-stale-no-head".to_owned(),
                pr_label: "#12 feat/no-head".to_owned(),
                head_sha: String::new(),
                entry_count: 1,
                stale: true,
                has_witness: false,
            },
        ],
        stale_pr_guide_count: 2,
    };
    assert_eq!(
        stale_reaudit_targets(&model),
        vec![("pr-stale".to_owned(), "deadbeef".to_owned())]
    );

    let fresh_only = akort_gpui::views::docs::DocsViewModel {
        pr_guides: vec![akort_gpui::views::docs::PrGuideSummaryRow {
            pr_id: "pr-fresh".to_owned(),
            pr_label: "#11 feat/fresh".to_owned(),
            head_sha: "cafebabe".to_owned(),
            entry_count: 1,
            stale: false,
            has_witness: false,
        }],
        ..model
    };
    assert!(stale_reaudit_targets(&fresh_only).is_empty());
}

#[test]
fn build_import_source_ref_expands_leading_tilde_to_canonical_home() {
    let Some(raw_home) = std::env::var_os("HOME") else {
        return;
    };
    let canonical_home =
        std::fs::canonicalize(&raw_home).unwrap_or_else(|_| std::path::PathBuf::from(&raw_home));

    let bare = build_import_source_ref(ImportSourceKind::T3Code, "~", ENV_LOCAL)
        .expect("bare tilde expands");
    assert_eq!(bare.id, canonical_home.to_string_lossy());

    let t3 = build_import_source_ref(ImportSourceKind::T3Code, "~/.t3/userdata", ENV_LOCAL)
        .expect("~/.t3/userdata expands");
    assert_eq!(
        t3.id,
        canonical_home
            .join(".t3/userdata")
            .to_string_lossy()
            .into_owned()
    );

    let claude = build_import_source_ref(ImportSourceKind::ClaudeCode, "  ~/.claude  ", ENV_LOCAL)
        .expect("~/.claude expands");
    assert_eq!(
        claude.id,
        canonical_home
            .join(".claude")
            .to_string_lossy()
            .into_owned()
    );

    assert!(
        build_import_source_ref(ImportSourceKind::Codex, "~/../escape", ENV_LOCAL).is_err(),
        "parent traversal after tilde must still be rejected"
    );
}

#[test]
fn preferences_items_classify_into_settings_group() {
    let make = |id: &str, kind: Option<&str>, source_path: &str| v1::ImportItem {
        r#ref: Some(v1::Ref {
            kind: "import_items".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        manifest_id: "import-pref".to_owned(),
        source_path: source_path.to_owned(),
        disposition: Some(v1::ImportItemDisposition::New as i32),
        item_kind: kind.map(str::to_owned),
        ..Default::default()
    };

    for item in [
        make("p-1", Some("preferences"), "preferences:theme"),
        make("p-2", Some("preference"), "preference:font"),
        make("p-3", Some("settings"), "/src#setting:keymap"),
        make("p-4", None, "preferences:theme"),
        make("p-5", None, "preference:font"),
        make("p-6", None, "/src#setting:keymap"),
    ] {
        assert_eq!(
            classify_import_item_group(&item),
            ImportItemGroup::Settings,
            "item {:?} ({}) should classify into Settings",
            item.item_kind,
            item.source_path
        );
    }
}

#[gpui::test]
fn remove_submits_manifest_ref_even_with_reused_project_and_hides_open_thread_after_remove(
    cx: &mut TestAppContext,
) {
    let mut rig = ImportRig::new(cx);
    let temp = TempDir::new("import-reused-project-remove");
    let first_path = format!("{}/first.sqlite", temp.path_str());
    let second_path = format!("{}/second.sqlite", temp.path_str());
    let shared_repo = format!("{}/shared-repo", temp.path_str());

    // First import creates the project at `shared_repo`.
    rig.seed(
        ImportSourceKind::T3Code,
        &first_path,
        "fp-first",
        vec![snapshot_project_entry(
            &format!("{first_path}#project:shared"),
            "shared",
            &shared_repo,
        )],
    );
    let first_previewed = rig.preview(ImportSourceKind::T3Code, &first_path);
    let first_staged = rig.stage(&first_previewed, v1::DuplicatePolicy::Skip);
    let _first_committed = rig.commit(&first_staged);

    // Second import reuses that project as its first item and imports a new thread.
    rig.seed(
        ImportSourceKind::T3Code,
        &second_path,
        "fp-second",
        vec![
            snapshot_project_entry(
                &format!("{second_path}#project:shared"),
                "shared",
                &shared_repo,
            ),
            snapshot_turn_entry_for_project(
                &format!("{second_path}#thread-1"),
                "Migrated thread on reused project",
                "shared",
                "hello from reused project",
            ),
        ],
    );
    let previewed = rig.preview(ImportSourceKind::T3Code, &second_path);
    let staged = rig.stage(&previewed, v1::DuplicatePolicy::Skip);
    let committed = rig.commit(&staged);

    let actions = rig.actions(&committed.id);
    assert!(actions.can_remove);
    let remove_target = actions
        .remove_ref
        .clone()
        .expect("committed manifest exposes manifest remove_ref");
    assert_eq!(remove_target.kind, "imports");
    assert_eq!(remove_target.id, committed.id);

    let committed_openable = rig.session.read_with(&rig.vcx, |s, _| {
        let manifest = s
            .import_manifest(&committed.id)
            .expect("committed manifest");
        s.import_items(&committed.id)
            .into_iter()
            .filter_map(|item| openable_mission_id(manifest, item))
            .collect::<Vec<_>>()
    });
    assert_eq!(
        committed_openable.len(),
        1,
        "committed manifest exposes Open thread for its imported mission"
    );

    // Removing via `actions.remove_ref` (`imports/<manifest_id>`) succeeds even when item 0 is a reused project.
    let removed = rig.remove(&committed, remove_target);
    let removed_actions = rig.actions(&removed.id);
    assert!(!removed_actions.can_remove);
    assert!(removed_actions.remove_ref.is_none());

    let removed_openable = rig.session.read_with(&rig.vcx, |s, _| {
        let manifest = s.import_manifest(&removed.id).expect("removed manifest");
        s.import_items(&removed.id)
            .into_iter()
            .filter_map(|item| openable_mission_id(manifest, item))
            .collect::<Vec<_>>()
    });
    assert!(
        removed_openable.is_empty(),
        "removed manifest must never expose Open thread for deleted missions"
    );
    rig.render_cleanly();
}

#[allow(dead_code)]
fn _type_anchors() {
    let _ = (
        PROJECT_ATLAS,
        MISSION_LIVE,
        gv1::Project::default(),
        PanelTab::Prs,
        layout(),
    );
}
