use super::action_prompt::{primary_resolve_action, severity_kind};
use super::model::{approval_preview_lines, failed_ci_display};
use super::selection::CardMark;
use super::*;
use crate::v1::prompt_action::Behavior;
use akort_ui_kit::components::Tone;
use gpui::AssetSource;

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

    assert!(matches_filter(&blocking_decision, InboxFilter::All));
    assert!(matches_filter(&blocking_decision, InboxFilter::Blocking));
    assert!(!matches_filter(&blocking_decision, InboxFilter::Approvals));

    assert!(matches_filter(&approval, InboxFilter::Approvals));
    assert!(!matches_filter(&approval, InboxFilter::Blocking));

    assert!(matches_filter(&ci, InboxFilter::Ci));
    assert!(!matches_filter(&ci, InboxFilter::Approvals));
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
    assert!(!selection.is_actionable(&cards[0]), "not laid out yet");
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
    assert_eq!(confirmed_action_id(single_primary).as_deref(), Some("retry"));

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
    assert_eq!(confirmed_action_id(sole_secondary).as_deref(), Some("later"));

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
