mod drawn;
mod inbox;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use gpui::{Entity, TestAppContext};

use super::*;
use crate::command_center::NeedsKey;
use crate::command_center::scope::NeedsScope;
use crate::session::ExposedRows;
use crate::test_support::test_session;
use crate::v1;
use crate::v1::owner_request::Body;
use crate::v1::prompt_action::Behavior;

fn make_mission(id: &str, project_id: &str) -> v1::Mission {
    v1::Mission {
        r#ref: Some(v1::Ref {
            id: id.to_owned(),
            ..Default::default()
        }),
        title: format!("Mission {id}"),
        project_id: project_id.to_owned(),
        ..Default::default()
    }
}

fn make_request(
    id: &str,
    mission_id: Option<&str>,
    blocking: bool,
    created_at_secs: i64,
    body: Option<Body>,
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
        body,
        ..Default::default()
    }
}

fn prompt_action(
    id: &str,
    label: &str,
    style: Option<v1::PromptActionStyle>,
    behavior: Option<Behavior>,
) -> v1::PromptAction {
    v1::PromptAction {
        action_id: id.to_owned(),
        label: label.to_owned(),
        style: style.map(|s| s as i32),
        behavior,
        ..Default::default()
    }
}

fn prompt_body(surface: v1::PromptSurface, actions: Vec<v1::PromptAction>) -> Body {
    Body::ActionPrompt(v1::ActionPromptBody {
        title: "Action needed".to_owned(),
        surface: Some(surface as i32),
        actions,
        ..Default::default()
    })
}

fn make_recovery(id: &str, unresolved_count: u64, created_at_secs: i64) -> v1::RecoveryBatch {
    v1::RecoveryBatch {
        recovery_id: id.to_owned(),
        unresolved_count,
        total_leads: unresolved_count,
        created_at: Some(akort_proto::utc_to_timestamp(
            chrono::DateTime::from_timestamp(created_at_secs, 0).unwrap(),
        )),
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

#[gpui::test]
fn compact_list_promotes_open_thread_banner_and_modal_first(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a"), make_mission("m2", "proj-b")],
        vec![
            make_request("r1", Some("m1"), true, 1, None),
            make_request("r2", Some("m1"), true, 2, None),
            make_request("r3", Some("m1"), true, 3, None),
            make_request(
                "r-banner",
                Some("m1"),
                false,
                40,
                Some(prompt_body(v1::PromptSurface::Banner, Vec::new())),
            ),
            make_request(
                "r-modal",
                Some("m1"),
                false,
                50,
                Some(prompt_body(v1::PromptSurface::Modal, Vec::new())),
            ),
            make_request(
                "r-other-banner",
                Some("m2"),
                false,
                60,
                Some(prompt_body(v1::PromptSurface::Banner, Vec::new())),
            ),
        ],
        Vec::new(),
    );

    session.update(cx, |s, cx| {
        s.active_mission_id = "m1".to_owned();
        let compact = items(s, &NeedsScope::All, 3);
        assert_eq!(compact.total, 6);
        assert_eq!(
            compact.items,
            vec![
                NeedsKey::Request("r-modal".to_owned()),
                NeedsKey::Request("r-banner".to_owned()),
                NeedsKey::Request("r1".to_owned()),
            ]
        );

        // Marking the modal overlay dismissed hides only its dialog, not its promoted place.
        s.dismiss_action_prompt_overlay("r-modal", cx);
        let after_dismiss = items(s, &NeedsScope::All, 3);
        assert_eq!(
            after_dismiss.items,
            vec![
                NeedsKey::Request("r-modal".to_owned()),
                NeedsKey::Request("r-banner".to_owned()),
                NeedsKey::Request("r1".to_owned()),
            ]
        );

        // Under another project filter, m1's banner is excluded.
        let proj_b = items(s, &NeedsScope::Project("proj-b".to_owned()), 3);
        assert_eq!(proj_b.total, 1);
        assert_eq!(
            proj_b.items,
            vec![NeedsKey::Request("r-other-banner".to_owned())]
        );
    });
}

#[gpui::test]
fn paused_leads_add_one_item_under_all_only(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a")],
        vec![make_request("r1", Some("m1"), true, 1, None)],
        vec![
            make_recovery("rec-old", 1, 10),
            make_recovery("rec-new", 3, 20),
        ],
    );

    session.update(cx, |s, _| {
        let all = items(s, &NeedsScope::All, 5);
        assert_eq!(all.total, 2);
        assert_eq!(
            all.items,
            vec![
                NeedsKey::Request("r1".to_owned()),
                NeedsKey::Recovery("rec-new".to_owned()),
            ]
        );

        // Respects limit while preserving total.
        let capped = items(s, &NeedsScope::All, 1);
        assert_eq!(capped.total, 2);
        assert_eq!(capped.items, vec![NeedsKey::Request("r1".to_owned())]);

        // Project and Thread scopes never include paused leads.
        let proj = items(s, &NeedsScope::Project("proj-a".to_owned()), 5);
        assert_eq!(proj.total, 1);
        assert_eq!(proj.items, vec![NeedsKey::Request("r1".to_owned())]);

        let thread = items(s, &NeedsScope::Thread("m1".to_owned()), 5);
        assert_eq!(thread.total, 1);
        assert_eq!(thread.items, vec![NeedsKey::Request("r1".to_owned())]);

        // A seen banner is hidden, but its leads are still paused.
        s.center.seen_recoveries.insert("rec-new".to_owned());
        assert_eq!(items(s, &NeedsScope::All, 5), all);

        // Dismissing rec-new surfaces rec-old.
        let mut snapshot = (*s.snapshot).clone();
        Arc::make_mut(&mut snapshot.dismissed_recoveries).insert("rec-new".to_owned());
        s.snapshot = Arc::new(snapshot);
        let next = items(s, &NeedsScope::All, 5);
        assert_eq!(
            next.items,
            vec![
                NeedsKey::Request("r1".to_owned()),
                NeedsKey::Recovery("rec-old".to_owned()),
            ]
        );
    });
}

#[test]
fn safe_primary_action_matches_decision_and_action_prompt_only() {
    let decision = make_request(
        "d1",
        None,
        true,
        1,
        Some(Body::Decision(v1::DecisionBody {
            question: "Pick".to_owned(),
            options: vec![
                v1::DecisionOption {
                    option_key: "a".to_owned(),
                    label: "Option A".to_owned(),
                    recommended: false,
                    ..Default::default()
                },
                v1::DecisionOption {
                    option_key: "b".to_owned(),
                    label: "  Every 5s  ".to_owned(),
                    recommended: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        })),
    );
    assert_eq!(
        safe_primary_action(&decision),
        Some(RequestPrimaryAction::DecisionOption {
            option_key: "b".to_owned(),
            label: "Every 5s".to_owned(),
        })
    );

    let unrecommended = make_request(
        "d2",
        None,
        true,
        1,
        Some(Body::Decision(v1::DecisionBody {
            options: vec![v1::DecisionOption {
                option_key: "a".to_owned(),
                label: "Option A".to_owned(),
                recommended: false,
                ..Default::default()
            }],
            ..Default::default()
        })),
    );
    assert_eq!(safe_primary_action(&unrecommended), None);

    let blank_recommended = make_request(
        "d3",
        None,
        true,
        1,
        Some(Body::Decision(v1::DecisionBody {
            options: vec![v1::DecisionOption {
                option_key: "a".to_owned(),
                label: "   ".to_owned(),
                recommended: true,
                ..Default::default()
            }],
            ..Default::default()
        })),
    );
    assert_eq!(safe_primary_action(&blank_recommended), None);

    let single_primary = prompt_action(
        "ok",
        "Retry",
        Some(v1::PromptActionStyle::Primary),
        Some(Behavior::Resolve(true)),
    );
    let secondary = prompt_action(
        "alt",
        "Skip",
        Some(v1::PromptActionStyle::Secondary),
        Some(Behavior::Resolve(true)),
    );
    let danger = prompt_action(
        "wipe",
        "Delete",
        Some(v1::PromptActionStyle::Danger),
        Some(Behavior::Resolve(true)),
    );
    let nav = prompt_action(
        "open",
        "Settings",
        Some(v1::PromptActionStyle::Primary),
        Some(Behavior::NavigateRoute("settings:app".to_owned())),
    );
    let unknown_style = prompt_action("unk", "Go", None, Some(Behavior::Resolve(true)));

    let ap_primary = make_request(
        "p1",
        None,
        false,
        1,
        Some(prompt_body(
            v1::PromptSurface::NeedsYou,
            vec![single_primary.clone(), secondary.clone(), nav.clone()],
        )),
    );
    assert_eq!(
        safe_primary_action(&ap_primary),
        Some(RequestPrimaryAction::ActionPrompt(single_primary.clone()))
    );

    let ap_single_secondary = make_request(
        "p2",
        None,
        false,
        1,
        Some(prompt_body(
            v1::PromptSurface::NeedsYou,
            vec![secondary.clone(), nav],
        )),
    );
    assert_eq!(
        safe_primary_action(&ap_single_secondary),
        Some(RequestPrimaryAction::ActionPrompt(secondary.clone()))
    );

    let ap_ambiguous = make_request(
        "p3",
        None,
        false,
        1,
        Some(prompt_body(
            v1::PromptSurface::NeedsYou,
            vec![single_primary.clone(), single_primary],
        )),
    );
    assert_eq!(safe_primary_action(&ap_ambiguous), None);

    let ap_danger = make_request(
        "p4",
        None,
        false,
        1,
        Some(prompt_body(v1::PromptSurface::NeedsYou, vec![danger])),
    );
    assert_eq!(safe_primary_action(&ap_danger), None);

    let ap_unknown_style = make_request(
        "p5",
        None,
        false,
        1,
        Some(prompt_body(
            v1::PromptSurface::NeedsYou,
            vec![unknown_style],
        )),
    );
    assert_eq!(safe_primary_action(&ap_unknown_style), None);

    for body in [
        Body::Approval(v1::ApprovalBody::default()),
        Body::Grant(v1::GrantBody::default()),
        Body::FailedCi(v1::FailedCiBody::default()),
        Body::Escalation(v1::EscalationBody::default()),
        Body::ModelApproval(v1::ModelApprovalBody::default()),
        Body::BrowserOrigin(v1::BrowserOriginApprovalBody::default()),
    ] {
        let req = make_request("other", None, true, 1, Some(body));
        assert_eq!(safe_primary_action(&req), None);
    }
    assert_eq!(
        safe_primary_action(&make_request("none", None, true, 1, None)),
        None
    );
}

#[test]
fn primary_resolve_action_returns_none_for_secondary_and_ghost_without_primary() {
    let prompt = v1::ActionPromptBody {
        title: "Choose a browser tab to attach".to_owned(),
        surface: Some(v1::PromptSurface::NeedsYou as i32),
        actions: vec![
            prompt_action(
                "tab-1",
                "Attach tab",
                Some(v1::PromptActionStyle::Secondary),
                Some(Behavior::Resolve(true)),
            ),
            prompt_action(
                "skip",
                "Continue without browser",
                Some(v1::PromptActionStyle::Ghost),
                Some(Behavior::Resolve(true)),
            ),
        ],
        ..Default::default()
    };

    assert_eq!(primary_resolve_action(&prompt), None);
    let req = make_request("p-tabs", None, false, 1, Some(Body::ActionPrompt(prompt)));
    assert_eq!(safe_primary_action(&req), None);
}

#[gpui::test]
fn request_is_listed_in_drawer_covers_first_three_only(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a")],
        vec![
            make_request("r1", Some("m1"), true, 1, None),
            make_request("r2", Some("m1"), true, 2, None),
            make_request("r3", Some("m1"), true, 3, None),
            make_request("r4", Some("m1"), true, 4, None),
        ],
        Vec::new(),
    );

    session.update(cx, |s, _| {
        s.active_mission_id = "m1".to_owned();
        assert!(!s.request_is_listed(""));
        assert!(!s.request_is_listed("r1"));
        assert!(!s.request_is_listed("r3"));
        assert!(!s.request_is_listed("r4"));

        s.center.drawer_open = true;
        assert!(s.request_is_listed("r1"));
        assert!(s.request_is_listed("r2"));
        assert!(s.request_is_listed("r3"));
        assert!(!s.request_is_listed("r4"));

        s.center.drawer_open = false;
        assert!(!s.request_is_listed("r1"));
    });
}

#[gpui::test]
fn request_is_listed_on_page_respects_view_limit_and_project_filter(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a"), make_mission("m2", "proj-b")],
        vec![
            make_request("a1", Some("m1"), true, 1, None),
            make_request("a2", Some("m1"), true, 2, None),
            make_request("a3", Some("m1"), true, 3, None),
            make_request("a4", Some("m1"), true, 4, None),
            make_request("a5", Some("m1"), true, 5, None),
            make_request("b1", Some("m2"), true, 6, None),
        ],
        Vec::new(),
    );

    session.update(cx, |s, cx| {
        s.active_mission_id = "m1".to_owned();
        s.open_command_center(CommandCenterView::Overview, cx);
        assert!(s.request_is_listed("a1"));
        assert!(s.request_is_listed("a4"));
        assert!(!s.request_is_listed("a5"));
        assert!(!s.request_is_listed("b1"));

        s.center.view = CommandCenterView::NeedsYou;
        assert!(s.request_is_listed("a1"));
        assert!(s.request_is_listed("a5"));
        assert!(s.request_is_listed("b1"));

        s.center.view = CommandCenterView::Ongoing;
        assert!(!s.request_is_listed("a1"));
        assert!(!s.request_is_listed("b1"));

        s.center.view = CommandCenterView::Recent;
        assert!(!s.request_is_listed("a1"));
        assert!(!s.request_is_listed("b1"));

        s.center.project = Some("proj-b".to_owned());
        s.center.view = CommandCenterView::Overview;
        assert!(s.request_is_listed("b1"));
        assert!(!s.request_is_listed("a1"));

        s.center.view = CommandCenterView::NeedsYou;
        assert!(s.request_is_listed("b1"));
        assert!(!s.request_is_listed("a1"));

        s.center.view = CommandCenterView::Ongoing;
        assert!(!s.request_is_listed("b1"));

        s.center.view = CommandCenterView::Recent;
        assert!(!s.request_is_listed("b1"));
    });
}

#[gpui::test]
fn request_is_listed_handles_recovery_batch(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a")],
        vec![
            make_request("r1", Some("m1"), true, 1, None),
            make_request("r2", Some("m1"), true, 2, None),
        ],
        vec![make_recovery("rec-1", 2, 10)],
    );

    session.update(cx, |s, cx| {
        s.active_mission_id = "m1".to_owned();
        assert!(!s.request_is_listed("rec-1"));

        s.center.drawer_open = true;
        assert!(s.request_is_listed("rec-1"));

        s.publish_edit_for_test(
            |next| {
                Arc::make_mut(&mut next.requests).insert(
                    "r3".to_owned(),
                    make_request("r3", Some("m1"), true, 3, None),
                );
            },
            cx,
        );
        assert!(!s.request_is_listed("rec-1"));

        s.open_command_center(CommandCenterView::Overview, cx);
        assert!(s.request_is_listed("rec-1"));

        s.center.project = Some("proj-a".to_owned());
        assert!(!s.request_is_listed("rec-1"));

        s.center.project = None;
        s.center.view = CommandCenterView::NeedsYou;
        assert!(s.request_is_listed("rec-1"));

        s.center.view = CommandCenterView::Ongoing;
        assert!(!s.request_is_listed("rec-1"));

        s.center.view = CommandCenterView::Recent;
        assert!(!s.request_is_listed("rec-1"));
    });
}

#[gpui::test]
fn seen_fourth_prompt_stays_first_and_listed(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a")],
        vec![
            make_request("r1", Some("m1"), true, 1, None),
            make_request("r2", Some("m1"), true, 2, None),
            make_request("r3", Some("m1"), true, 3, None),
            make_request(
                "r-banner",
                Some("m1"),
                false,
                40,
                Some(prompt_body(v1::PromptSurface::Banner, Vec::new())),
            ),
        ],
        Vec::new(),
    );

    session.update(cx, |s, cx| {
        s.active_mission_id = "m1".to_owned();
        s.center.drawer_open = true;

        let before = items(s, &NeedsScope::All, DRAWER_NEEDS_LIMIT);
        assert_eq!(
            before.items,
            vec![
                NeedsKey::Request("r-banner".to_owned()),
                NeedsKey::Request("r1".to_owned()),
                NeedsKey::Request("r2".to_owned()),
            ]
        );
        assert!(s.request_is_listed("r-banner"));

        s.note_exposed(
            ExposedRows {
                requests: BTreeSet::from(["r-banner".to_owned()]),
                ..Default::default()
            },
            cx,
        );
        assert!(s.active_action_prompt_banner().is_none());

        let after = items(s, &NeedsScope::All, DRAWER_NEEDS_LIMIT);
        assert_eq!(after.items, before.items);
        assert!(s.request_is_listed("r-banner"));
    });
}
