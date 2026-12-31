use std::collections::BTreeMap;
use std::sync::Arc;

use super::action_prompt::severity_kind;
use super::model::{approval_preview_lines, failed_ci_display};
use super::selection::CardMark;
use super::*;
use crate::v1::prompt_action::Behavior;
use akort_ui_kit::components::Tone;
use akort_ui_session::command_center::{RequestPlace, Reveal, primary_resolve_action};
use akort_ui_session::session::{CommandCenterView, PanelTab};
use akort_ui_session::test_support::test_session;
use gpui::{AssetSource, Entity, TestAppContext};

#[test]
fn needs_you_icons_exist_in_assets() {
    let assets = akort_ui_kit::assets::AkortAssets;
    for name in [
        "inbox",
        "circle-check",
        "chevron-right",
        "keyboard",
        "rotate-cw",
        "ban",
    ] {
        let path = components::icon_path(name);
        assert!(
            assets.load(&path).unwrap().is_some(),
            "missing needs_you icon: {path}"
        );
    }
}

#[test]
fn matches_filter_routes_request_kinds() {
    let blocking_decision = v1::OwnerRequest {
        blocking: true,
        body: Some(v1::owner_request::Body::Decision(
            v1::DecisionBody::default(),
        )),
        ..Default::default()
    };
    let approval = v1::OwnerRequest {
        blocking: false,
        body: Some(v1::owner_request::Body::Approval(
            v1::ApprovalBody::default(),
        )),
        ..Default::default()
    };
    let ci = v1::OwnerRequest {
        blocking: false,
        body: Some(v1::owner_request::Body::FailedCi(
            v1::FailedCiBody::default(),
        )),
        ..Default::default()
    };

    assert!(InboxFilter::All.matches(&blocking_decision));
    assert!(InboxFilter::Blocking.matches(&blocking_decision));
    assert!(!InboxFilter::Approvals.matches(&blocking_decision));

    assert!(InboxFilter::Approvals.matches(&approval));
    assert!(!InboxFilter::Blocking.matches(&approval));

    assert!(InboxFilter::Ci.matches(&ci));
    assert!(!InboxFilter::Approvals.matches(&ci));
}

#[test]
fn approval_preview_never_fabricates_when_absent() {
    let empty = v1::ApprovalBody {
        summary: "Run snapshot".to_owned(),
        ..Default::default()
    };
    assert_eq!(approval_preview_lines(&empty), None);

    let populated = v1::ApprovalBody {
        summary: "Run snapshot".to_owned(),
        command_preview: Some("cargo test -p atlas".to_owned()),
        payload_preview: Some("{\"head\":\"abc123\"}".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        approval_preview_lines(&populated),
        Some(vec![
            ("cargo test -p atlas".to_owned(), true),
            ("{\"head\":\"abc123\"}".to_owned(), false),
        ])
    );
}

#[test]
fn failed_ci_never_fabricates_location_or_excerpt() {
    let empty = v1::FailedCiBody {
        pr_id: "pr-92".to_owned(),
        check_name: "usage_export_day".to_owned(),
        ..Default::default()
    };
    assert_eq!(failed_ci_display(&empty), (None, None));

    let populated = v1::FailedCiBody {
        pr_id: "pr-92".to_owned(),
        check_name: "usage_export_day".to_owned(),
        location: Some("src/export.rs:216".to_owned()),
        excerpt: Some("day boundary mismatch".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        failed_ci_display(&populated),
        (Some("src/export.rs:216"), Some("day boundary mismatch"))
    );
}

#[test]
fn decision_answer_never_submits_empty_phantom_text() {
    assert_eq!(build_decision_answer("", "   ", "env-1"), None);
    let custom = build_decision_answer("opt-a", "Every 10s", "env-1").unwrap();
    assert!(matches!(
        custom.answer,
        Some(v1::request_answer::Answer::CustomRef(ref r)) if r.id == "Every 10s"
    ));
    let opt = build_decision_answer("opt-a", "  ", "env-1").unwrap();
    assert!(matches!(
        opt.answer,
        Some(v1::request_answer::Answer::OptionKey(ref k)) if k == "opt-a"
    ));
}

#[test]
fn keyboard_steps_follow_the_chosen_card_and_stop_at_the_ends() {
    let cards: Vec<InboxCard> = ["a", "b", "c"]
        .map(|id| InboxCard::Request(id.to_owned()))
        .to_vec();
    let mut selection = InboxSelection::default();
    assert_eq!(selection.resolve(&cards), Some(0));
    assert_eq!(selection.mark(&cards[0]), CardMark::Highlighted);
    selection.step(1, &cards);
    assert_eq!(selection.resolve(&cards), Some(0), "lands on the highlight");
    assert_eq!(selection.mark(&cards[0]), CardMark::Chosen);
    let now = CardContent::Request(Box::default());
    let is_actionable = selection.is_actionable(&cards[0], Some(&now));
    assert!(!is_actionable, "not laid out yet");
    selection.step(-1, &cards);
    assert_eq!(selection.resolve(&cards), Some(0));
    selection.step(1, &cards);
    selection.step(1, &cards);
    selection.step(1, &cards);
    assert_eq!(selection.resolve(&cards), Some(2));
    assert_eq!(selection.resolve(&cards[1..]), Some(1));
    assert_eq!(selection.mark(&cards[2]), CardMark::Chosen);

    assert_eq!(selection.resolve(&cards[..2]), Some(1));
    assert_eq!(selection.mark(&cards[1]), CardMark::Highlighted);
    selection.step(1, &[]);
    assert_eq!(selection.resolve(&[]), None);

    assert_eq!(digit_key_to_option_index("1"), Some(0));
    assert_eq!(digit_key_to_option_index("9"), Some(8));
    assert_eq!(digit_key_to_option_index("0"), None);
    assert_eq!(digit_key_to_option_index("j"), None);
}

fn prompt_action(
    id: &str,
    style: v1::PromptActionStyle,
    behavior: Option<Behavior>,
) -> v1::PromptAction {
    v1::PromptAction {
        action_id: id.to_owned(),
        label: id.to_owned(),
        style: Some(style as i32),
        behavior,
        ..Default::default()
    }
}

fn confirmed_action_id(actions: Vec<v1::PromptAction>) -> Option<String> {
    let prompt = v1::ActionPromptBody {
        actions,
        ..Default::default()
    };
    primary_resolve_action(&prompt).map(|action| action.action_id.clone())
}

#[test]
fn prompt_confirmation_skips_links_and_invalid_actions() {
    use v1::PromptActionStyle::{Primary, Secondary};
    let links = vec![
        prompt_action(
            "route",
            Primary,
            Some(Behavior::NavigateRoute("settings:tools".to_owned())),
        ),
        prompt_action(
            "docs",
            Primary,
            Some(Behavior::OpenDocUrl("https://akort.dev/docs".to_owned())),
        ),
        prompt_action("refused", Primary, Some(Behavior::Resolve(false))),
        prompt_action("missing", Primary, None),
    ];
    assert_eq!(confirmed_action_id(links.clone()), None);

    let mut with_resolve = links;
    with_resolve.push(prompt_action(
        "done",
        Secondary,
        Some(Behavior::Resolve(true)),
    ));
    assert_eq!(confirmed_action_id(with_resolve).as_deref(), Some("done"));
}

#[test]
fn prompt_confirmation_prefers_single_primary_and_rejects_multiple_primaries() {
    use v1::PromptActionStyle::{Ghost, Primary, Secondary};
    let resolve = || Some(Behavior::Resolve(true));
    let single_primary = vec![
        prompt_action("later", Secondary, resolve()),
        prompt_action("retry", Primary, resolve()),
        prompt_action("deny", Ghost, resolve()),
    ];
    assert_eq!(
        confirmed_action_id(single_primary).as_deref(),
        Some("retry")
    );

    let multi_primary = vec![
        prompt_action("later", Secondary, resolve()),
        prompt_action("retry", Primary, resolve()),
        prompt_action("again", Primary, resolve()),
    ];
    assert_eq!(confirmed_action_id(multi_primary), None);
}

#[test]
fn prompt_confirmation_falls_back_only_to_a_sole_non_danger_resolve_action() {
    use v1::PromptActionStyle::{Danger, Ghost, Secondary};
    let resolve = || Some(Behavior::Resolve(true));
    let sole_secondary = vec![
        prompt_action("deny", Danger, resolve()),
        prompt_action("later", Secondary, resolve()),
    ];
    assert_eq!(
        confirmed_action_id(sole_secondary).as_deref(),
        Some("later")
    );

    let ambiguous = vec![
        prompt_action("skip", Ghost, resolve()),
        prompt_action("later", Secondary, resolve()),
    ];
    assert_eq!(confirmed_action_id(ambiguous), None);
    assert_eq!(confirmed_action_id(Vec::new()), None);
}

#[test]
fn prompt_confirmation_never_auto_grants_tab_picker_prompts() {
    use v1::PromptActionStyle::{Danger, Ghost, Primary, Secondary};
    let resolve = || Some(Behavior::Resolve(true));

    let single_tab_picker = vec![
        prompt_action("tab-1111111111111111", Secondary, resolve()),
        prompt_action("retry", Secondary, resolve()),
        prompt_action("deny", Ghost, resolve()),
    ];
    assert_eq!(confirmed_action_id(single_tab_picker), None);

    let multi_tab_picker = vec![
        prompt_action("tab-1111111111111111", Secondary, resolve()),
        prompt_action("tab-2222222222222222", Secondary, resolve()),
        prompt_action("retry", Secondary, resolve()),
        prompt_action("deny", Ghost, resolve()),
    ];
    assert_eq!(confirmed_action_id(multi_tab_picker), None);

    let extension_missing = vec![
        prompt_action(
            "setup_extension",
            Primary,
            Some(Behavior::NavigateRoute("settings:tools#browser".to_owned())),
        ),
        prompt_action("retry", Secondary, resolve()),
        prompt_action("deny", Danger, resolve()),
    ];
    assert_eq!(
        confirmed_action_id(extension_missing).as_deref(),
        Some("retry")
    );

    let no_tab_attached = vec![
        prompt_action("retry", Primary, resolve()),
        prompt_action("deny", Ghost, resolve()),
    ];
    assert_eq!(
        confirmed_action_id(no_tab_attached).as_deref(),
        Some("retry")
    );
}

#[test]
fn prompt_confirmation_never_picks_a_danger_action() {
    use v1::PromptActionStyle::{Danger, Secondary};
    let resolve = || Some(Behavior::Resolve(true));
    let danger = prompt_action("delete", Danger, resolve());
    assert_eq!(confirmed_action_id(vec![danger.clone()]), None);

    let actions = vec![danger, prompt_action("later", Secondary, resolve())];
    assert_eq!(confirmed_action_id(actions).as_deref(), Some("later"));
}

#[test]
fn prompt_confirmation_skips_missing_and_unknown_styles() {
    use v1::PromptActionStyle::{Ghost, Secondary};
    let resolve = || Some(Behavior::Resolve(true));
    let with_style = |style: Option<i32>| v1::PromptAction {
        style,
        ..prompt_action("odd", Secondary, resolve())
    };
    for style in [None, Some(99)] {
        assert_eq!(confirmed_action_id(vec![with_style(style)]), None);
        let actions = vec![with_style(style), prompt_action("skip", Ghost, resolve())];
        assert_eq!(confirmed_action_id(actions).as_deref(), Some("skip"));
    }
}

#[test]
fn prompt_severity_sets_the_pill_label_and_tone() {
    use v1::PromptSeverity::{ActionRequired, Error, Info, Warning};
    let kind = |severity: Option<i32>| {
        severity_kind(&v1::ActionPromptBody {
            severity,
            ..Default::default()
        })
    };
    for (severity, expected) in [
        (Info, ("Info", Tone::Info)),
        (Warning, ("Warning", Tone::Warn)),
        (Error, ("Error", Tone::Danger)),
        (ActionRequired, ("Action required", Tone::Warn)),
    ] {
        assert_eq!(kind(Some(severity as i32)), expected);
    }
    assert_eq!(kind(None), ("Info", Tone::Info));
    assert_eq!(kind(Some(99)), ("Info", Tone::Info));
}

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
    body: v1::owner_request::Body,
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
        body: Some(body),
        ..Default::default()
    }
}

fn escalation_body(question: &str) -> v1::owner_request::Body {
    v1::owner_request::Body::Escalation(v1::EscalationBody {
        question: question.to_owned(),
        ..Default::default()
    })
}

fn session_with(
    cx: &mut TestAppContext,
    missions: Vec<v1::Mission>,
    requests: Vec<v1::OwnerRequest>,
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
                        .map(|r| (request_id(&r), r))
                        .collect::<BTreeMap<_, _>>(),
                );
            },
            cx,
        );
    });
    session
}

#[gpui::test]
fn visible_cards_matches_requests_in_for_page_project_filter_and_thread_tab(
    cx: &mut TestAppContext,
) {
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a"), make_mission("m2", "proj-b")],
        vec![
            make_request("r-a-nonblock", Some("m1"), false, 10, escalation_body("a1")),
            make_request("r-b-block", Some("m2"), true, 20, escalation_body("b1")),
            make_request("r-a-block", Some("m1"), true, 5, escalation_body("a2")),
            make_request("r-global", None, false, 1, escalation_body("g1")),
        ],
    );

    let assert_matches_scope = |s: &DesktopSession, expected_ids: &[&str]| {
        let scope = s.needs_scope();
        let expected: Vec<String> = s.requests_in(&scope).into_iter().map(request_id).collect();
        let cards = visible_cards(s, s.center.inbox_filter);
        let actual: Vec<String> = cards.requests.iter().map(|r| request_id(r)).collect();
        let order_ids: Vec<String> = cards
            .order
            .iter()
            .filter_map(|card| match card {
                InboxCard::Request(id) => Some(id.clone()),
                InboxCard::Failback(_) => None,
            })
            .collect();
        assert_eq!(actual, expected);
        assert_eq!(order_ids, expected);
        assert_eq!(
            actual,
            expected_ids
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>()
        );
    };

    session.update(cx, |s, cx| {
        // Page without project filter lists all requests.
        s.center.project = None;
        s.open_command_center(CommandCenterView::NeedsYou, cx);
        assert_eq!(s.needs_scope(), NeedsScope::All);
        assert_matches_scope(s, &["r-a-block", "r-b-block", "r-global", "r-a-nonblock"]);

        // Page with project filter lists only that project's requests.
        s.center.project = Some("proj-a".to_owned());
        assert_eq!(s.needs_scope(), NeedsScope::Project("proj-a".to_owned()));
        assert_matches_scope(s, &["r-a-block", "r-a-nonblock"]);

        // Thread tab lists only that thread's requests.
        s.select_mission("m1".to_owned(), cx);
        s.set_tab(PanelTab::NeedsYou, cx);
        assert_eq!(s.needs_scope(), NeedsScope::Thread("m1".to_owned()));
        assert_matches_scope(s, &["r-a-block", "r-a-nonblock"]);

        s.select_mission("m2".to_owned(), cx);
        s.set_tab(PanelTab::NeedsYou, cx);
        assert_eq!(s.needs_scope(), NeedsScope::Thread("m2".to_owned()));
        assert_matches_scope(s, &["r-b-block"]);
    });
}

#[gpui::test]
fn reveal_clears_hiding_filter_once_and_waits_while_request_loads(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a")],
        vec![make_request(
            "r-ci",
            Some("m1"),
            false,
            10,
            v1::owner_request::Body::FailedCi(v1::FailedCiBody::default()),
        )],
    );

    let mut ui = NeedsYouUiState::default();

    session.update(cx, |s, cx| {
        s.select_mission("m1".to_owned(), cx);
        s.set_tab(PanelTab::NeedsYou, cx);
        s.center.inbox_filter = InboxFilter::Ci;
        // Simulate a reveal for a request that has not finished loading yet.
        s.center.reveal_request = Some(Reveal {
            request_id: "r-late".to_owned(),
            place: RequestPlace::ThreadTab("m1".to_owned()),
        });
        let scope = s.needs_scope();
        sync_scope(&mut ui, &scope);
        assert!(pending_reveal_target(s, &scope).is_none());
        assert_eq!(s.center.inbox_filter, InboxFilter::Ci);
        assert_eq!(s.pending_reveal(), Some("r-late"));

        // Once the request arrives, the hiding filter clears, the card is chosen, and reveal runs once.
        s.publish_edit_for_test(
            |next| {
                Arc::make_mut(&mut next.requests).insert(
                    "r-late".to_owned(),
                    make_request("r-late", Some("m1"), false, 20, escalation_body("late")),
                );
            },
            cx,
        );
        let scope = s.needs_scope();
        sync_scope(&mut ui, &scope);
        let target = pending_reveal_target(s, &scope).expect("loaded request is ready to reveal");
        let clear_filter = apply_reveal(target, s.center.inbox_filter, &mut ui);
        assert!(clear_filter);
        assert_eq!(s.take_reveal_request().as_deref(), Some("r-late"));
        s.set_inbox_filter(InboxFilter::All, cx);
        assert_eq!(s.center.inbox_filter, InboxFilter::All);
        let cards = visible_cards(s, s.center.inbox_filter);
        ui.selection.resolve(&cards.order);
        assert_eq!(
            ui.selection.mark(&InboxCard::Request("r-late".to_owned())),
            CardMark::Chosen
        );
        assert!(pending_reveal_target(s, &scope).is_none());
    });
}

#[gpui::test]
fn scope_change_restarts_selection_while_preserving_revealed_card(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a"), make_mission("m2", "proj-b")],
        vec![
            make_request("r-a", Some("m1"), true, 10, escalation_body("a")),
            make_request("r-global", None, false, 20, escalation_body("global")),
        ],
    );

    let mut ui = NeedsYouUiState::default();
    session.update(cx, |s, cx| {
        s.center.project = Some("proj-a".to_owned());
        s.open_command_center(CommandCenterView::NeedsYou, cx);
        let scope = s.needs_scope();
        sync_scope(&mut ui, &scope);
        let cards = visible_cards(s, s.center.inbox_filter);
        ui.selection.resolve(&cards.order);
        ui.selection.step(1, &cards.order);
        assert_eq!(
            ui.selection.mark(&InboxCard::Request("r-a".to_owned())),
            CardMark::Chosen
        );

        // Changing project filter restarts selection to highlighted (not chosen).
        s.center.project = None;
        let scope = s.needs_scope();
        sync_scope(&mut ui, &scope);
        let cards = visible_cards(s, s.center.inbox_filter);
        ui.selection.resolve(&cards.order);
        assert_eq!(
            ui.selection.mark(&InboxCard::Request("r-a".to_owned())),
            CardMark::Highlighted
        );

        // A reveal via open_request that clears the project filter still selects the revealed request.
        s.center.project = Some("proj-a".to_owned());
        let scope = s.needs_scope();
        sync_scope(&mut ui, &scope);
        s.open_request("r-global", cx);
        assert_eq!(s.center.project, None);
        let scope = s.needs_scope();
        assert_eq!(scope, NeedsScope::All);
        sync_scope(&mut ui, &scope);
        let target = pending_reveal_target(s, &scope).expect("revealed card is in scope");
        let _ = apply_reveal(target, s.center.inbox_filter, &mut ui);
        let _ = s.take_reveal_request();
        let cards = visible_cards(s, s.center.inbox_filter);
        ui.selection.resolve(&cards.order);
        assert_eq!(
            ui.selection
                .mark(&InboxCard::Request("r-global".to_owned())),
            CardMark::Chosen
        );
    });
}

#[gpui::test]
fn toolbar_summary_counts_shown_cards_under_each_filter(cx: &mut TestAppContext) {
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a")],
        vec![
            make_request(
                "r-block",
                Some("m1"),
                true,
                10,
                v1::owner_request::Body::Decision(v1::DecisionBody::default()),
            ),
            make_request(
                "r-approval",
                Some("m1"),
                false,
                20,
                v1::owner_request::Body::Approval(v1::ApprovalBody::default()),
            ),
        ],
    );

    session.update(cx, |s, cx| {
        s.open_command_center(CommandCenterView::NeedsYou, cx);
        for (filter, expected_count, expected_summary) in [
            (InboxFilter::All, 2, "2 requests · 1 blocking"),
            (InboxFilter::Blocking, 1, "1 request · 1 blocking"),
            (InboxFilter::Approvals, 1, "1 request"),
            (InboxFilter::Ci, 0, "No open requests"),
        ] {
            s.set_inbox_filter(filter, cx);
            let cards = visible_cards(s, s.center.inbox_filter);
            assert_eq!(cards.requests.len(), expected_count, "{filter:?}");
            assert_eq!(
                toolbar_summary(&cards.requests),
                expected_summary,
                "{filter:?}"
            );
        }
    });
}

#[test]
fn only_the_inbox_that_opened_last_releases_the_choice() {
    let card = || InboxCard::Request("one".to_owned());
    let mut selection = selection::InboxSelection::default();
    let older = selection.open_visit();
    let newer = selection.open_visit();
    selection.reveal_card(card());
    selection.close_visit(older);
    assert_eq!(selection.mark(&card()), CardMark::Chosen);
    selection.close_visit(newer);
    assert_eq!(selection.mark(&card()), CardMark::Highlighted);
}
