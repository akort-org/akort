//! Action prompts: their buttons in Needs you, and the banner and dialog that show them elsewhere.

use crate::home_support::*;
use akort_client::ScenarioInput;
use akort_client::shadow::atlas::AGENT_CLIENT;
use akort_client::v1;
use akort_client::v1::prompt_action::Behavior;
use akort_client::v1::request_answer::Answer;
use akort_gpui::session::{DesktopSession, PanelTab, SettingsAnchor, SettingsPage};
use akort_gpui::views::needs_you::reveal_request;
use gpui::{Entity, TestAppContext, VisualTestContext};

const ID: &str = "req-extension-missing";
const DOC_URL: &str = "https://akort.dev/docs/browser";

struct Prompts {
    session: Entity<DesktopSession>,
    vcx: VisualTestContext,
}

impl Prompts {
    /// Home with one open prompt that asks for the browser extension.
    fn open(cx: &mut TestAppContext, surface: v1::PromptSurface) -> Self {
        let (session, mut vcx) = open_home(cx, true, |_| {});
        let (rt, seeded) = session.read_with(&vcx, |s, _| {
            let shadow = s.shadow.as_ref().expect("shadow controls");
            let request = extension_missing(surface);
            let seeded = shadow.inject(ScenarioInput::SeedActionPrompt(Box::new(request)));
            (s.rt.clone(), seeded)
        });
        rt.block_on(seeded).expect("the prompt is valid");
        settle(&session, &mut vcx, is_open);
        Self { session, vcx }
    }

    fn click(&mut self, selector: &str) {
        click(&mut self.vcx, leak(selector.to_owned()));
    }

    fn shows(&mut self, selector: &'static str) -> bool {
        self.vcx.debug_bounds(selector).is_some()
    }

    fn read<T>(&self, read: impl FnOnce(&DesktopSession) -> T) -> T {
        self.session.read_with(&self.vcx, |s, _| read(s))
    }

    /// The page draws the request's own row, so a banner shows only over a thread.
    fn leave_the_page_for_a_thread(&mut self) {
        assert!(self.shows(leak(format!("home-review-{ID}"))));
        assert!(!self.shows("action-prompt-banner"), "its row is drawn");
        self.session
            .update(&mut self.vcx, |s, cx| s.open_management(None, cx));
        self.vcx.run_until_parked();
        assert!(self.shows("action-prompt-banner"));
    }

    fn reveal_in_needs_you(&mut self) {
        self.session.update(&mut self.vcx, |s, cx| {
            s.set_tab(PanelTab::NeedsYou, cx);
            reveal_request(ID, cx);
        });
        self.vcx.run_until_parked();
    }

    fn assert_still_in_needs_you(&mut self) {
        assert!(self.read(is_open), "hiding the prompt answers nothing");
        self.reveal_in_needs_you();
        assert!(self.shows(leak(format!("inbox-card-{ID}"))));
    }
}

fn is_open(session: &DesktopSession) -> bool {
    let open = session.owner_requests();
    open.iter()
        .any(|r| r.r#ref.as_ref().is_some_and(|r| r.id == ID))
}

fn action(
    id: &str,
    label: &str,
    style: v1::PromptActionStyle,
    behavior: Behavior,
) -> v1::PromptAction {
    v1::PromptAction {
        action_id: id.to_owned(),
        label: label.to_owned(),
        style: Some(style as i32),
        keeps_open: !matches!(behavior, Behavior::Resolve(_)),
        behavior: Some(behavior),
    }
}

fn extension_missing(surface: v1::PromptSurface) -> v1::OwnerRequest {
    use v1::PromptActionStyle::{Ghost, Primary, Secondary};
    let route = Behavior::NavigateRoute("settings:tools#browser".to_owned());
    let prompt = v1::ActionPromptBody {
        dedup_key: "browser.extension_missing:test".to_owned(),
        category: "browser.extension_missing".to_owned(),
        severity: Some(v1::PromptSeverity::ActionRequired as i32),
        surface: Some(surface as i32),
        title: "Browser extension is not connected".to_owned(),
        body: "Install the extension, then retry.".to_owned(),
        details: vec![v1::PromptDetail {
            label: "Tool".to_owned(),
            value: "navigate".to_owned(),
            monospace: true,
        }],
        actions: vec![
            action("setup", "Set up extension", Primary, route),
            action("retry", "Retry", Secondary, Behavior::Resolve(true)),
            action(
                "docs",
                "Read the guide",
                Ghost,
                Behavior::OpenDocUrl(DOC_URL.to_owned()),
            ),
        ],
    };
    v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            kind: "owner_request".to_owned(),
            id: ID.to_owned(),
            revision: 1,
            ..Default::default()
        }),
        source_id: AGENT_CLIENT.to_owned(),
        blocking: true,
        body: Some(v1::owner_request::Body::ActionPrompt(prompt)),
        ..Default::default()
    }
}

#[gpui::test]
fn a_needs_you_prompt_opens_its_page_and_is_answered_only_by_retry(cx: &mut TestAppContext) {
    let mut app = Prompts::open(cx, v1::PromptSurface::NeedsYou);
    assert!(!app.shows("action-prompt-banner"));
    assert!(!app.shows("action-prompt-modal"));
    app.reveal_in_needs_you();

    app.click(&format!("action-prompt-btn-{ID}-setup"));
    app.read(|s| {
        assert!(s.settings_open);
        assert_eq!(s.settings_page, SettingsPage::Tools);
        assert_eq!(s.settings_anchor, Some(SettingsAnchor::Section("browser")));
        assert!(is_open(s), "opening a page answers nothing");
    });

    app.reveal_in_needs_you();
    app.click(&format!("action-prompt-btn-{ID}-retry"));
    let Prompts { session, mut vcx } = app;
    settle(&session, &mut vcx, |s| {
        s.store.snapshot().requests[ID].resolution.is_some() && !is_open(s)
    });
    let answer = session.read_with(&vcx, |s, _| {
        let resolution = s.store.snapshot().requests[ID].resolution.clone();
        resolution.expect("answered").answer
    });
    assert_eq!(
        answer.and_then(|a| a.answer),
        Some(Answer::OptionKey("retry".to_owned()))
    );
}

#[gpui::test]
fn a_doc_link_opens_only_on_an_allowed_site(cx: &mut TestAppContext) {
    let mut app = Prompts::open(cx, v1::PromptSurface::Banner);
    let docs = format!("action-prompt-banner-btn-{ID}-docs");
    app.leave_the_page_for_a_thread();
    assert_eq!(cx.opened_url(), None);
    app.click(&docs);
    assert_eq!(cx.opened_url().as_deref(), Some(DOC_URL));
    assert!(app.read(|s| s.toasts.is_empty()));

    // The host refuses to send such a prompt, so it is put straight into the snapshot.
    app.session.update(&mut app.vcx, |s, cx| {
        s.detach_store_feed();
        s.publish_edit_for_test(
            |next| {
                let requests = std::sync::Arc::make_mut(&mut next.requests);
                let request = requests.get_mut(ID).expect("seeded");
                let Some(v1::owner_request::Body::ActionPrompt(prompt)) = &mut request.body else {
                    panic!("an action prompt");
                };
                let docs = prompt.actions.iter_mut().find(|a| a.action_id == "docs");
                docs.expect("a docs action").behavior =
                    Some(Behavior::OpenDocUrl("https://example.com/".to_owned()));
            },
            cx,
        );
    });
    app.vcx.run_until_parked();
    app.click(&docs);
    assert_eq!(cx.opened_url().as_deref(), Some(DOC_URL), "nothing new");
    app.read(|s| {
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].title.to_string(), "Could not open this link");
        assert!(is_open(s));
    });
}

#[gpui::test]
fn dismissing_the_banner_keeps_the_request_in_needs_you(cx: &mut TestAppContext) {
    let mut app = Prompts::open(cx, v1::PromptSurface::Banner);
    assert!(app.read(|s| s.active_action_prompt_banner().is_some()));
    app.leave_the_page_for_a_thread();
    assert!(!app.shows("action-prompt-modal"));

    app.click("action-prompt-banner-dismiss");
    assert!(app.read(|s| s.active_action_prompt_banner().is_none()));
    assert!(!app.shows("action-prompt-banner"));
    app.assert_still_in_needs_you();
}

fn modal_hides(cx: &mut TestAppContext, hide: impl FnOnce(&mut Prompts)) {
    let mut app = Prompts::open(cx, v1::PromptSurface::Modal);
    assert!(app.read(|s| s.active_action_prompt_modal().is_some()));
    assert!(app.shows("action-prompt-modal"));
    assert!(!app.shows("action-prompt-banner"));

    hide(&mut app);
    app.vcx.run_until_parked();
    assert!(app.read(|s| s.active_action_prompt_modal().is_none()));
    assert!(!app.shows("action-prompt-modal"));
    app.assert_still_in_needs_you();
}

#[gpui::test]
fn escape_hides_the_modal_and_keeps_the_request_in_needs_you(cx: &mut TestAppContext) {
    modal_hides(cx, |app| app.vcx.simulate_keystrokes("escape"));
}

#[gpui::test]
fn closing_the_modal_keeps_the_request_in_needs_you(cx: &mut TestAppContext) {
    modal_hides(cx, |app| app.click("action-prompt-modal-dismiss"));
}
