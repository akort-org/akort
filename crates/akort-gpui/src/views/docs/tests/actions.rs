//! Docs actions whose wrong answer misleads: search mode, guide loading and "Mark as checked".

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::{
    AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, StoreSnapshot, connect,
};
use gpui::{
    AppContext as _, Entity, IntoElement, Render, TestAppContext, VisualTestContext, Window,
};
use parking_lot::Mutex;

use super::super::model::{VerificationCommit, parse_file_paths, verification_commit};
use super::super::*;
use super::client::{LiveDocsTestClient, LiveDocsTestState};

pub(super) type State = Arc<Mutex<LiveDocsTestState>>;

pub(super) fn open(
    cx: &mut TestAppContext,
) -> (Arc<tokio::runtime::Runtime>, State, Entity<DesktopSession>) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let state = State::default();
    let (store, shadow) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let client = Arc::new(LiveDocsTestClient {
            inner: connected.client,
            state: state.clone(),
        });
        let scope = DeviceScope {
            environment_id: "env-docs-actions".to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-test".to_owned(),
        };
        let store = AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
        (store, connected.shadow)
    });
    let session = cx
        .new(|cx| DesktopSession::new(rt.clone(), store, shadow, "live", String::new(), false, cx));
    (rt, state, session)
}

pub(super) fn drain(rt: &tokio::runtime::Runtime, cx: &TestAppContext) {
    for _ in 0..20 {
        rt.block_on(tokio::task::yield_now());
        cx.run_until_parked();
    }
}

fn mission(project_id: &str, root_id: &str) -> v1::Mission {
    v1::Mission {
        project_id: project_id.to_owned(),
        root_id: root_id.to_owned(),
        ..Default::default()
    }
}

#[test]
fn file_paths_keep_their_spaces() {
    assert_eq!(
        parse_file_paths("docs/My Notes.md, Cargo.toml,,"),
        ["docs/My Notes.md", "Cargo.toml"]
    );
}

#[gpui::test]
fn path_shaped_queries_search_text_until_path_mode_is_chosen(cx: &mut TestAppContext) {
    let _serial = super::DOCS_UI.lock();
    let (rt, state, session) = open(cx);
    session.update(cx, |s, cx| {
        Arc::make_mut(&mut s.snapshot).missions = Arc::new(BTreeMap::from([(
            "m".to_owned(),
            mission("proj-search", "root"),
        )]));
        for query in ["CI/CD", "Node.js"] {
            submit_search(s, query, cx);
        }
    });
    drain(&rt, cx);
    assert_eq!(state.lock().searches, ["CI/CD", "Node.js"]);
    assert!(state.lock().file_lookups.is_empty());

    session.update(cx, |s, cx| {
        Arc::make_mut(&mut s.snapshot).missions = Arc::new(BTreeMap::from([(
            "m".to_owned(),
            mission("proj-search", "root"),
        )]));
        docs_ui_state().lock().search_input = "docs/My Notes.md".to_owned();
        set_find_by_path(s, true, cx);
    });
    drain(&rt, cx);
    assert_eq!(state.lock().file_lookups, [["docs/My Notes.md"]]);
    assert_eq!(state.lock().searches.len(), 2);
    session.update(cx, |s, cx| {
        docs_ui_state().lock().search_input.clear();
        set_find_by_path(s, false, cx);
    });
}

struct GuideHost(Entity<DesktopSession>);

impl Render for GuideHost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let guide = PrGuideSummaryRow {
            pr_id: "pr-1".to_owned(),
            pr_label: "#1 feat/x".to_owned(),
            head_sha: "abcdef1".to_owned(),
            entry_count: 0,
            stale: false,
            has_witness: false,
        };
        self.0
            .update(cx, |s, cx| guides::render_guide(s, &guide, 0.0, cx))
    }
}

#[gpui::test]
fn write_guide_waits_for_a_read_that_found_nothing(cx: &mut TestAppContext) {
    let _serial = super::DOCS_UI.lock();
    let (rt, state, session) = open(cx);
    let (host, vcx) = cx.add_window_view(|_, _| GuideHost(session.clone()));
    let mut vcx = vcx.clone();
    let shown = |vcx: &mut VisualTestContext| {
        host.update(vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
        (
            vcx.debug_bounds("docs-guide-write").is_some(),
            vcx.debug_bounds("docs-guide-retry").is_some(),
        )
    };
    assert_eq!(shown(&mut vcx), (false, true), "never read");

    let gate = Arc::new(tokio::sync::Notify::new());
    state.lock().guide_gate = Some(gate.clone());
    state.lock().guide_failure = Some("offline".to_owned());
    session.update(&mut vcx, |s, cx| {
        s.refresh_pr_guide("pr-1", cx);
        s.refresh_pr_guide("pr-1", cx);
    });
    drain(&rt, &vcx);
    assert_eq!(state.lock().guide_calls, 1, "one read in flight");
    assert_eq!(shown(&mut vcx), (false, false), "loading");

    gate.notify_one();
    drain(&rt, &vcx);
    session.read_with(&vcx, |s, _| {
        assert!(matches!(
            s.pr_guide_load("pr-1"),
            Some(GuideLoad::Failed(reason)) if reason.contains("offline")
        ));
    });
    assert_eq!(shown(&mut vcx), (false, true), "failed");

    state.lock().guide_gate = None;
    state.lock().guide_failure = None;
    session.update(&mut vcx, |s, cx| s.refresh_pr_guide("pr-1", cx));
    drain(&rt, &vcx);
    assert_eq!(state.lock().guide_calls, 2);
    assert_eq!(shown(&mut vcx), (true, false), "confirmed empty");
}

fn project(kind: &str, workspace: &str) -> v1::Project {
    let r = |kind: &str, id: &str| {
        Some(v1::Ref {
            kind: kind.to_owned(),
            id: id.to_owned(),
            ..Default::default()
        })
    };
    v1::Project {
        r#ref: r("projects", "proj-a"),
        workspace_ref: r(kind, workspace),
        ..Default::default()
    }
}

fn snapshot(prs: &[(&str, &str, &str)]) -> StoreSnapshot {
    let named = |id: &str| id.to_owned();
    let owners = [("lane-a", "agent-a"), ("lane-b", "agent-b")];
    StoreSnapshot {
        missions: Arc::new(BTreeMap::from([
            (named("m-a"), mission("proj-a", "agent-a")),
            (named("m-b"), mission("proj-b", "agent-b")),
        ])),
        agents: Arc::new(
            owners
                .map(|(_, agent)| (named(agent), v1::Agent::default()))
                .into(),
        ),
        plan_nodes: Arc::new(
            owners
                .map(|(lane, agent)| {
                    let node = v1::PlanNode {
                        id: named(lane),
                        owner: named(agent),
                        ..Default::default()
                    };
                    (named(lane), node)
                })
                .into(),
        ),
        prs: Arc::new(
            prs.iter()
                .map(|(id, lane, repo)| {
                    let pr = v1::PullRequest {
                        number: 7,
                        branch: named("feat/x"),
                        forge_key: named("github"),
                        repo_id: named(repo),
                        lane_id: named(lane),
                        head_sha: format!("sha-{id}"),
                        ..Default::default()
                    };
                    (named(id), pr)
                })
                .collect(),
        ),
        ..Default::default()
    }
}

#[test]
fn mark_as_checked_only_offers_commits_from_the_docs_repository() {
    let bound = project("repo_binding", "git@github.com:org/app.git");
    let pick = |snapshot: &StoreSnapshot, project: &v1::Project, selected: &str| {
        verification_commit(snapshot, Some(project), selected)
    };
    let from = |id: &str| {
        Ok(VerificationCommit {
            sha: format!("sha-{id}"),
            source: "#7 feat/x".to_owned(),
        })
    };

    let foreign = snapshot(&[("1", "lane-b", "org/app"), ("2", "lane-a", "org/api")]);
    assert!(pick(&foreign, &bound, "1").is_err(), "another project's PR");
    assert!(pick(&foreign, &bound, "2").is_err(), "another repository");

    let one = snapshot(&[("1", "lane-b", "org/app"), ("3", "lane-a", "org/app")]);
    assert_eq!(pick(&one, &bound, "1"), from("3"));
    assert!(
        pick(
            &one,
            &project("workspace", "git@github.com:org/app.git"),
            "3"
        )
        .is_err()
    );
    assert!(verification_commit(&one, None, "3").is_err());

    let two = snapshot(&[("3", "lane-a", "org/app"), ("4", "lane-a", "org/app")]);
    assert!(pick(&two, &bound, "").is_err(), "ambiguous");
    assert_eq!(pick(&two, &bound, "4"), from("4"));

    let namesake = snapshot(&[("5", "lane-a", "fork/app"), ("6", "lane-a", "app")]);
    assert!(
        pick(&namesake, &bound, "5").is_err(),
        "same name, other owner"
    );
    assert!(pick(&namesake, &bound, "6").is_err(), "no owner on the PR");
    let folder = project("repo_binding", "/src/app");
    assert!(
        pick(&one, &folder, "3").is_err(),
        "a folder has no forge identity"
    );
    let both = snapshot(&[("3", "lane-a", "org/app"), ("5", "lane-a", "fork/app")]);
    assert_eq!(pick(&both, &bound, "5"), from("3"));
}
