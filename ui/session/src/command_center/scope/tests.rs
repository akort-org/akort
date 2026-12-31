use std::collections::BTreeMap;
use std::sync::Arc;

use gpui::{Entity, TestAppContext};

use super::*;
use crate::session::CommandCenterView;
use crate::test_support::test_session;
use crate::v1;
use crate::v1::owner_request::Body;

fn make_mission(id: &str, project_id: &str, archived: bool) -> v1::Mission {
    v1::Mission {
        r#ref: Some(v1::Ref {
            id: id.to_owned(),
            ..Default::default()
        }),
        title: format!("Mission {id}"),
        project_id: project_id.to_owned(),
        archived,
        ..Default::default()
    }
}

fn make_request(
    id: &str,
    mission_id: Option<&str>,
    blocking: bool,
    created_at_secs: i64,
) -> v1::OwnerRequest {
    v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            id: id.to_owned(),
            ..Default::default()
        }),
        blocking,
        created_at: Some(akort_proto::utc_to_timestamp(
            chrono::DateTime::from_timestamp(created_at_secs, 0).unwrap(),
        )),
        source_mission_id: mission_id.map(str::to_owned),
        body: Some(Body::Escalation(v1::EscalationBody {
            question: format!("Question {id}"),
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn make_recovery(id: &str, unresolved_count: u64) -> v1::RecoveryBatch {
    v1::RecoveryBatch {
        recovery_id: id.to_owned(),
        unresolved_count,
        total_leads: unresolved_count,
        ..Default::default()
    }
}

fn session_with(
    cx: &mut TestAppContext,
    missions: Vec<v1::Mission>,
    requests: Vec<v1::OwnerRequest>,
    recoveries: Vec<v1::RecoveryBatch>,
) -> Entity<DesktopSession> {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.publish_edit_for_test(
            |next| {
                next.missions = Arc::new(
                    missions
                        .into_iter()
                        .map(|m| (m.r#ref.as_ref().unwrap().id.clone(), m))
                        .collect::<BTreeMap<_, _>>(),
                );
                next.requests = Arc::new(
                    requests
                        .into_iter()
                        .map(|r| (request_id(&r).to_owned(), r))
                        .collect::<BTreeMap<_, _>>(),
                );
                next.recovery_batches = Arc::new(
                    recoveries
                        .into_iter()
                        .map(|b| (b.recovery_id.clone(), b))
                        .collect::<BTreeMap<_, _>>(),
                );
            },
            cx,
        );
    });
    session
}

#[test]
fn tab_scope_defaults_to_this_thread() {
    assert_eq!(TAB_SCOPE, TabScope::ThisThread);
}

#[gpui::test]
fn requests_in_filters_and_preserves_open_requests_order_and_counts(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![
            make_mission("m1", "proj-a", false),
            make_mission("m2", "proj-b", false),
            make_mission("m3", "", false),
        ],
        vec![
            make_request("r-nonblock-a", Some("m1"), false, 10),
            make_request("r-block-b", Some("m2"), true, 20),
            make_request("r-block-a", Some("m1"), true, 5),
            make_request("r-no-thread", None, false, 1),
            make_request("r-no-project", Some("m3"), true, 30),
        ],
        vec![make_recovery("rec-1", 2)],
    );

    session.update(cx, |s, cx| {
        let ids = |scope: &NeedsScope| -> Vec<String> {
            s.requests_in(scope)
                .into_iter()
                .map(|r| request_id(r).to_owned())
                .collect()
        };

        // Matches StoreSnapshot::open_requests order: blocking first, then created_at asc.
        let expected_all: Vec<String> = s
            .snapshot
            .open_requests()
            .into_iter()
            .map(|r| request_id(r).to_owned())
            .collect();
        assert_eq!(
            expected_all,
            vec![
                "r-block-a",
                "r-block-b",
                "r-no-project",
                "r-no-thread",
                "r-nonblock-a"
            ]
        );
        assert_eq!(ids(&NeedsScope::All), expected_all);
        assert_eq!(
            ids(&NeedsScope::Project("proj-a".to_owned())),
            vec!["r-block-a", "r-nonblock-a"]
        );
        assert_eq!(
            ids(&NeedsScope::Project("proj-b".to_owned())),
            vec!["r-block-b"]
        );
        assert_eq!(
            ids(&NeedsScope::Thread("m1".to_owned())),
            vec!["r-block-a", "r-nonblock-a"]
        );
        assert_eq!(ids(&NeedsScope::Thread("m2".to_owned())), vec!["r-block-b"]);

        // Trigger and sidebar use All (+1 paused leads).
        assert_eq!(trigger_needs_count(s), 6);
        assert_eq!(sidebar_needs_count(s), 6);

        // Page segment uses page_needs_scope (paused leads under All only).
        s.open_home(cx);
        s.center.project = None;
        assert_eq!(s.needs_scope(), NeedsScope::All);
        assert_eq!(page_needs_count(s), 6);

        s.center.project = Some("proj-a".to_owned());
        assert_eq!(s.needs_scope(), NeedsScope::Project("proj-a".to_owned()));
        assert_eq!(page_needs_count(s), 2);

        // Tab uses TAB_SCOPE (ThisThread, no paused leads).
        s.select_mission("m1".to_owned(), cx);
        s.set_tab(PanelTab::NeedsYou, cx);
        assert_eq!(s.needs_scope(), NeedsScope::Thread("m1".to_owned()));
        assert_eq!(tab_needs_count(s), 2);

        s.select_mission("m2".to_owned(), cx);
        assert_eq!(tab_needs_count(s), 1);
    });
}

#[gpui::test]
fn request_place_routes_threadless_unknown_and_archived_to_page(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![
            make_mission("m-live", "proj-a", false),
            make_mission("m-arch", "proj-a", true),
        ],
        vec![
            make_request("r-live", Some("m-live"), true, 1),
            make_request("r-arch", Some("m-arch"), true, 2),
            make_request("r-unknown", Some("m-missing"), true, 3),
            make_request("r-none", None, true, 4),
        ],
        Vec::new(),
    );

    session.read_with(cx, |s, _| {
        assert_eq!(
            s.request_place("r-live"),
            RequestPlace::ThreadTab("m-live".to_owned())
        );
        assert_eq!(s.request_place("r-arch"), RequestPlace::Page);
        assert_eq!(s.request_place("r-unknown"), RequestPlace::Page);
        assert_eq!(s.request_place("r-none"), RequestPlace::Page);
        assert_eq!(s.request_place("r-does-not-exist"), RequestPlace::Page);
    });
}

#[gpui::test]
fn open_request_navigates_clears_hiding_project_filter_and_reports_missing(
    cx: &mut TestAppContext,
) {
    let session = session_with(
        cx,
        vec![
            make_mission("m-live", "proj-a", false),
            make_mission("m-arch", "proj-a", true),
            make_mission("m-other", "proj-b", false),
        ],
        vec![
            make_request("r-live", Some("m-live"), true, 1),
            make_request("r-arch", Some("m-arch"), true, 2),
            make_request("r-none", None, true, 3),
        ],
        Vec::new(),
    );

    session.update(cx, |s, cx| {
        // Opening a threadless request while filtered to proj-a clears the filter and opens the page.
        s.select_mission("m-other".to_owned(), cx);
        s.center.project = Some("proj-a".to_owned());
        s.center.drawer_open = true;
        s.open_request("r-none", cx);
        assert_eq!(s.visible_management(), Some(ManagementView::Home));
        assert_eq!(s.center.view, CommandCenterView::NeedsYou);
        assert_eq!(s.center.project, None);
        assert!(!s.center.drawer_open);
        assert_eq!(s.take_reveal_request().as_deref(), Some("r-none"));
        assert_eq!(s.take_reveal_request(), None);

        // Opening an archived-thread request in proj-a keeps proj-a filter (it does not hide it).
        s.center.project = Some("proj-a".to_owned());
        s.open_request("r-arch", cx);
        assert_eq!(s.visible_management(), Some(ManagementView::Home));
        assert_eq!(s.center.view, CommandCenterView::NeedsYou);
        assert_eq!(s.center.project.as_deref(), Some("proj-a"));
        assert_eq!(s.take_reveal_request().as_deref(), Some("r-arch"));

        // Opening a live-thread request switches to that thread's Needs you tab.
        s.center.drawer_open = true;
        s.open_request("r-live", cx);
        assert_eq!(s.visible_management(), None);
        assert_eq!(s.active_mission_id, "m-live");
        assert_eq!(s.active_tab, PanelTab::NeedsYou);
        assert!(!s.center.drawer_open);
        assert_eq!(s.take_reveal_request().as_deref(), Some("r-live"));

        // Opening a missing request reports an error toast and sets no reveal.
        let toasts_before = s.toasts.len();
        s.open_request("r-gone", cx);
        assert_eq!(s.toasts.len(), toasts_before + 1);
        assert_eq!(s.take_reveal_request(), None);
    });
}

#[gpui::test]
fn open_request_reports_already_answered_request_and_opens_nothing(cx: &mut TestAppContext) {
    let mut answered = make_request("r-answered", Some("m-live"), true, 1);
    answered.resolution = Some(v1::RequestResolution {
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey("ack".to_owned())),
        }),
        ..Default::default()
    });
    let session = session_with(
        cx,
        vec![
            make_mission("m-live", "proj-a", false),
            make_mission("m-other", "proj-b", false),
        ],
        vec![answered],
        Vec::new(),
    );

    session.update(cx, |s, cx| {
        s.select_mission("m-other".to_owned(), cx);
        s.set_tab(PanelTab::Tree, cx);
        s.center.project = Some("proj-b".to_owned());
        s.center.drawer_open = true;

        let toasts_before = s.toasts.len();
        s.open_request("r-answered", cx);

        assert_eq!(s.toasts.len(), toasts_before + 1);
        assert_eq!(s.visible_management(), None);
        assert_eq!(s.active_mission_id, "m-other");
        assert_eq!(s.active_tab, PanelTab::Tree);
        assert_eq!(s.center.project.as_deref(), Some("proj-b"));
        assert!(s.center.drawer_open);
        assert_eq!(s.take_reveal_request(), None);
    });
}

#[gpui::test]
fn seen_recovery_banners_still_count_until_dismissed(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a", false)],
        vec![make_request("r1", Some("m1"), true, 1)],
        vec![make_recovery("rec-1", 2), make_recovery("rec-2", 1)],
    );

    session.update(cx, |s, cx| {
        s.open_home(cx);
        s.center.project = None;

        s.center.seen_recoveries.insert("rec-1".to_owned());
        s.center.seen_recoveries.insert("rec-2".to_owned());
        assert_eq!(s.active_recovery_banner(), None);
        assert_eq!(trigger_needs_count(s), 2);
        assert_eq!(sidebar_needs_count(s), 2);
        assert_eq!(page_needs_count(s), 2);

        let mut snapshot = (*s.snapshot).clone();
        let dismissed = Arc::make_mut(&mut snapshot.dismissed_recoveries);
        dismissed.insert("rec-1".to_owned());
        dismissed.insert("rec-2".to_owned());
        s.snapshot = Arc::new(snapshot);

        assert_eq!(trigger_needs_count(s), 1);
        assert_eq!(sidebar_needs_count(s), 1);
        assert_eq!(page_needs_count(s), 1);
    });
}

#[gpui::test]
fn inbox_requests_hides_prompt_filtered_out_while_requests_in_keeps_it(cx: &mut TestAppContext) {
    let mut prompt = make_request("r-prompt", Some("m1"), false, 10);
    prompt.body = Some(Body::ActionPrompt(v1::ActionPromptBody {
        title: "Need sign-in".to_owned(),
        ..Default::default()
    }));
    let mut ci = make_request("r-ci", Some("m1"), false, 20);
    ci.body = Some(Body::FailedCi(v1::FailedCiBody::default()));

    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a", false)],
        vec![prompt, ci],
        vec![],
    );

    session.update(cx, |s, cx| {
        s.open_command_center(CommandCenterView::NeedsYou, cx);
        s.set_inbox_filter(InboxFilter::Ci, cx);

        let scope = s.needs_scope();
        let all_ids: Vec<&str> = s.requests_in(&scope).into_iter().map(request_id).collect();
        let inbox_ids: Vec<&str> = s.inbox_requests().into_iter().map(request_id).collect();

        assert!(all_ids.contains(&"r-prompt"));
        assert!(all_ids.contains(&"r-ci"));
        assert!(!inbox_ids.contains(&"r-prompt"));
        assert_eq!(inbox_ids, vec!["r-ci"]);

        // open_request clears a hiding inbox filter so the target becomes listed.
        s.open_request("r-prompt", cx);
        assert_eq!(s.center.inbox_filter, InboxFilter::All);
        let after_ids: Vec<&str> = s.inbox_requests().into_iter().map(request_id).collect();
        assert!(after_ids.contains(&"r-prompt"));
    });
}

#[gpui::test]
fn answer_outcomes_and_resolved_requests_follow_scope(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![
            make_mission("m1", "proj-a", false),
            make_mission("m2", "proj-b", false),
        ],
        vec![
            make_request("r1", Some("m1"), false, 10),
            make_request("r2", Some("m2"), false, 20),
        ],
        vec![],
    );

    let answer = |key: &str| v1::RequestAnswer {
        answer: Some(v1::request_answer::Answer::OptionKey(key.to_owned())),
    };

    session.update(cx, |s, cx| {
        s.answer_request("r1", answer("sent"), cx);
        s.answer_request("r2", answer("sent"), cx);
        s.publish_edit_for_test(
            |next| {
                for id in ["r1", "r2"] {
                    if let Some(req) = Arc::make_mut(&mut next.requests).get_mut(id) {
                        req.resolution = Some(v1::RequestResolution {
                            answer: Some(answer("other")),
                            ..Default::default()
                        });
                    }
                }
            },
            cx,
        );

        let ids = |scope: &NeedsScope| -> Vec<&str> {
            s.answer_outcomes()
                .into_iter()
                .filter(|(id, _)| s.request_id_in_scope(id, scope))
                .map(|(id, _)| id)
                .collect()
        };
        assert_eq!(ids(&NeedsScope::All), vec!["r1", "r2"]);
        assert_eq!(ids(&NeedsScope::Project("proj-a".to_owned())), vec!["r1"]);
        assert_eq!(ids(&NeedsScope::Thread("m1".to_owned())), vec!["r1"]);
        assert_eq!(ids(&NeedsScope::Thread("m2".to_owned())), vec!["r2"]);

        let r1 = s.snapshot.requests.get("r1").unwrap();
        let r2 = s.snapshot.requests.get("r2").unwrap();
        assert!(s.request_in_scope(r1, &NeedsScope::Thread("m1".to_owned())));
        assert!(!s.request_in_scope(r2, &NeedsScope::Thread("m1".to_owned())));
        assert!(s.request_in_scope(r2, &NeedsScope::Project("proj-b".to_owned())));
        assert!(!s.request_in_scope(r1, &NeedsScope::Project("proj-b".to_owned())));
    });
}
