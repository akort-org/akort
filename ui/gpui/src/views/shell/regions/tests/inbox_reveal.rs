//! The inbox under a layer answers nothing, and a jump to a request ends when its inbox is left.

use gpui::{Context, FocusHandle, TestAppContext, VisualTestContext, point};

use super::*;
use crate::views::popout::PopoutView;
use akort_ui_chat::agent_chat::overlays::open_lightbox_for_window;
use akort_ui_kit::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use akort_ui_session::command_center::RequestPlace;
use akort_ui_session::session::{
    CommandCenterView, DesktopSession, ManagementView, PanelTab, WindowKey,
};
use akort_ui_session::test_support::scale::{coordinator_id, mission_id, row_id, text_row};
use akort_ui_work::needs_you::focused_request_id;

pub(super) const ONE: &str = "one";
/// A request without a thread, which only the page lists.
const ALONE: &str = "alone";

type Act = fn(&mut DesktopSession, &mut Context<DesktopSession>);

fn request(id: &str, thread: Option<usize>, body: v1::owner_request::Body) -> v1::OwnerRequest {
    v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            id: id.to_owned(),
            kind: "requests".to_owned(),
            revision: 1,
            ..Default::default()
        }),
        source_mission_id: thread.map(mission_id),
        body: Some(body),
        ..Default::default()
    }
}

pub(super) fn question(id: &str, thread: Option<usize>) -> v1::OwnerRequest {
    let option = |key: &str, recommended| v1::DecisionOption {
        option_key: key.to_owned(),
        label: format!("Choose {key}"),
        recommended,
    };
    let decision = v1::DecisionBody {
        options: vec![option("a", true), option("b", false)],
        ..Default::default()
    };
    request(id, thread, v1::owner_request::Body::Decision(decision))
}

fn approval(id: &str) -> v1::OwnerRequest {
    let body = v1::ApprovalBody {
        summary: "Run the snapshot".to_owned(),
        ..Default::default()
    };
    request(id, Some(0), v1::owner_request::Body::Approval(body))
}

pub(super) fn open_with(requests: Vec<v1::OwnerRequest>, cx: &mut TestAppContext) -> ScaleApp {
    let mut app = open(cx);
    app.vcx.update(|_, cx| cx.set_reduce_motion(true));
    app.publish(|snapshot| {
        let keyed = requests.into_iter().map(|request| {
            let id = request.r#ref.as_ref().expect("a ref").id.clone();
            (id, request)
        });
        snapshot.requests = Arc::new(keyed.collect());
    });
    app
}

/// The app has one main window, and the state of its inbox is shared by all windows of a test.
fn close(mut app: ScaleApp) {
    app.vcx.update(|window, _| window.remove_window());
    app.vcx.run_until_parked();
}

pub(super) fn press(app: &mut ScaleApp, keys: &str) {
    app.vcx.simulate_keystrokes(keys);
    app.vcx.run_until_parked();
}

pub(super) fn is_answering(app: &ScaleApp, id: &str) -> bool {
    app.session.read_with(&app.vcx, |s, _| s.is_answering(id))
}

fn reveal(app: &ScaleApp) -> Option<String> {
    app.session.read_with(&app.vcx, |s, _| {
        let reveal = s.center.reveal_request.clone();
        reveal.map(|reveal| reveal.request_id)
    })
}

/// The request that the answer keys act on.
pub(super) fn chosen(app: &mut ScaleApp) -> Option<String> {
    app.vcx.update(|window, cx| focused_request_id(window, cx))
}

fn focused(app: &mut ScaleApp) -> Option<FocusHandle> {
    app.vcx.update(|window, cx| window.focused(cx))
}

fn answer_field(app: &mut ScaleApp) -> gpui::Entity<TextInput> {
    app.vcx.update(|_, cx| {
        let config = TextInputConfig::single_line("Type a custom answer…");
        input_for("needs-you-answer-one", config, cx)
    })
}

fn open_context_menu(s: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    s.open_context_menu_in_window(coordinator_id(0), (300.0, 200.0), None, cx);
}

fn open_recovery(s: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    s.publish_edit_for_test(|next| add_recovery(next, "batch"), cx);
    s.open_recovery_drawer("batch".to_owned(), cx);
}

fn open_picture(s: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    open_lightbox_for_window(s.main_window_id, shot(), cx);
}

fn open_prompt(s: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let prompt = v1::ActionPromptBody {
        title: "Sign in again".to_owned(),
        surface: Some(v1::PromptSurface::Modal as i32),
        severity: Some(v1::PromptSeverity::Warning as i32),
        ..Default::default()
    };
    let body = v1::owner_request::Body::ActionPrompt(prompt);
    let prompt = request("prompt", Some(0), body);
    let put = |next: &mut StoreSnapshot| {
        Arc::make_mut(&mut next.requests).insert("prompt".to_owned(), prompt);
    };
    s.publish_edit_for_test(put, cx);
}

/// Tries every key that answers, with the focus put back into the inbox before each.
fn assert_answers_nothing(app: &mut ScaleApp, inbox: &FocusHandle) {
    let field = answer_field(app);
    field.update(&mut app.vcx, |field, cx| field.set_text("a note", cx));
    for keys in ["2", "ctrl-enter"] {
        app.vcx.update(|window, cx| inbox.focus(window, cx));
        press(app, keys);
        assert!(!is_answering(app, ONE), "{keys}");
    }
    for submit in [TextInputEvent::Submit, TextInputEvent::SecondarySubmit] {
        field.update(&mut app.vcx, |_, cx| cx.emit(submit));
        app.vcx.run_until_parked();
        assert!(!is_answering(app, ONE), "Enter in the answer");
    }
    // Choosing an option empties the field.
    let text = field.read_with(&app.vcx, |field, _| field.text().to_owned());
    assert_eq!(text, "a note", "a number key");
}

fn check_layer(open: Act, on_page: bool, cx: &mut TestAppContext) {
    let thread = (!on_page).then_some(0);
    let mut app = open_with(vec![question(ONE, thread)], cx);
    app.act(|s, cx| s.open_request(ONE, cx));
    assert_eq!(chosen(&mut app).as_deref(), Some(ONE));
    let inbox = focused(&mut app).expect("the inbox has the focus");

    app.act(|s, cx| {
        open(s, cx);
        cx.notify();
    });
    assert_answers_nothing(&mut app, &inbox);
    press(&mut app, "escape");
    app.vcx.update(|window, cx| inbox.focus(window, cx));
    press(&mut app, "ctrl-enter");
    assert!(is_answering(&app, ONE), "the layer is gone");
}

/// One test for each layer and inbox, because the state of the inbox is shared by all windows of a test.
macro_rules! under_a_layer {
    ($on_page:literal: $($name:ident => $open:expr,)+) => {
        $(
            #[gpui::test]
            fn $name(cx: &mut TestAppContext) {
                check_layer($open, $on_page, cx);
            }
        )+
    };
}

mod no_key_answers_in_the_tab_under {
    use super::*;

    under_a_layer!(false:
        the_import_dialog => |s, _| s.import_modal_open = true,
        the_palette => |s, _| s.command_palette_open = true,
        the_route_picker => |s, _| s.route_picker_open = true,
        the_new_thread_popover => |s, _| s.new_thread_popover_open = true,
        the_account_popover => |s, _| s.account_popover_open = true,
        a_context_menu => open_context_menu,
        an_open_recovery_drawer => open_recovery,
        a_prompt_dialog => open_prompt,
        a_picture => open_picture,
        the_command_center_drawer => |s, cx| s.toggle_command_center(cx),
    );
}

mod no_key_answers_on_the_page_under {
    use super::*;

    under_a_layer!(true:
        the_import_dialog => |s, _| s.import_modal_open = true,
        the_palette => |s, _| s.command_palette_open = true,
        the_route_picker => |s, _| s.route_picker_open = true,
        the_new_thread_popover => |s, _| s.new_thread_popover_open = true,
        the_account_popover => |s, _| s.account_popover_open = true,
        a_context_menu => open_context_menu,
        an_open_recovery_drawer => open_recovery,
        a_prompt_dialog => open_prompt,
        a_picture => open_picture,
    );
}

#[gpui::test]
fn no_key_answers_under_the_pause_menu(cx: &mut TestAppContext) {
    let mut app = open_with(vec![question(ONE, Some(0))], cx);
    app.act(|s, cx| s.open_request(ONE, cx));
    let inbox = focused(&mut app).expect("the inbox has the focus");
    press(&mut app, "ctrl-shift-.");
    assert_answers_nothing(&mut app, &inbox);
    press(&mut app, "escape");
    press(&mut app, "ctrl-enter");
    assert!(is_answering(&app, ONE));
}

#[gpui::test]
fn the_sidebar_drawer_covers_the_inbox_only_in_portrait(cx: &mut TestAppContext) {
    let mut app = open_with(vec![question(ONE, Some(0))], cx);
    resize(&mut app, 899.0, 1200.0);
    app.act(|s, cx| s.open_request(ONE, cx));
    let inbox = focused(&mut app).expect("the inbox has the focus");
    press(&mut app, "ctrl-b");
    assert!(app.session.read_with(&app.vcx, |s, _| s.drawer_open));
    assert_answers_nothing(&mut app, &inbox);
    press(&mut app, "escape");
    app.vcx.update(|window, cx| inbox.focus(window, cx));
    press(&mut app, "ctrl-enter");
    assert!(is_answering(&app, ONE));
}

/// Clicks `Review` in the last row of the pop-out's chat, whose place in the row depends on the width.
fn click_review(app: &mut ScaleApp, popout: &mut VisualTestContext, row: &str) {
    let selector = Box::leak(format!("agent-chat-row-{row}").into_boxed_str());
    let row = popout.debug_bounds(selector).expect("the row is drawn");
    let mut x = row.right() - px(4.0);
    while x > row.left() {
        popout.simulate_click(point(x, row.center().y), Default::default());
        popout.run_until_parked();
        if app.session.read_with(&app.vcx, |s, _| s.active_tab) == PanelTab::NeedsYou {
            return;
        }
        x -= px(16.0);
    }
    panic!("the row has no Review button");
}

#[gpui::test]
fn a_review_from_a_pop_out_waits_for_the_import_dialog(cx: &mut TestAppContext) {
    let mut app = open_with(vec![approval(ONE)], cx);
    app.publish(|snapshot| {
        let mut row = text_row(0, 20, String::new());
        row.body = Some(v1::transcript_item::Body::Approval(v1::ApprovalNotice {
            request_id: ONE.to_owned(),
            summary: "Run the snapshot".to_owned(),
        }));
        Arc::make_mut(&mut snapshot.transcript).insert(row_id(0, 20), row);
    });
    let popout = cx.open_window(size(px(1100.0), px(820.0)), {
        let session = app.session.clone();
        let key = WindowKey::agent(mission_id(0), coordinator_id(0));
        move |window, cx| PopoutView::new(session, key, window, cx)
    });
    let mut popout = VisualTestContext::from_window(popout.into(), cx);
    popout.run_until_parked();
    resize(&mut app, 1000.0, 800.0);
    app.act(|s, cx| s.open_import_modal(cx));

    click_review(&mut app, &mut popout, &row_id(0, 20));
    app.vcx.update(|window, _| window.activate_window());
    let dialog_open = |app: &ScaleApp| app.session.read_with(&app.vcx, |s, _| s.import_modal_open);
    assert!(dialog_open(&app));
    assert_eq!(chosen(&mut app), None, "the inbox has no focus");
    press(&mut app, "ctrl-enter");
    assert!(!is_answering(&app, ONE), "nobody has seen the request");

    press(&mut app, "escape");
    assert!(!dialog_open(&app));
    assert_eq!(chosen(&mut app).as_deref(), Some(ONE), "now it is shown");
    press(&mut app, "ctrl-enter");
    assert!(is_answering(&app, ONE));
}

#[gpui::test]
fn a_reveal_under_the_pause_menu_takes_effect_when_it_closes(cx: &mut TestAppContext) {
    let mut app = open_with(vec![question(ONE, Some(0))], cx);
    press(&mut app, "ctrl-shift-.");
    app.act(|s, cx| s.open_request(ONE, cx));
    assert_eq!(chosen(&mut app), None);
    press(&mut app, "escape");
    assert_eq!(chosen(&mut app).as_deref(), Some(ONE));
}

#[gpui::test]
fn leaving_the_page_or_the_tab_ends_its_reveal_at_once(cx: &mut TestAppContext) {
    fn page(s: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
        s.center.project = None;
        s.open_command_center(CommandCenterView::NeedsYou, cx);
    }
    fn tab(s: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
        s.select_mission(mission_id(0), cx);
        s.set_tab(PanelTab::NeedsYou, cx);
    }
    // Each is one change of state, as a click on that control makes it.
    let ways: [(&str, &str, Act, Act); 9] = [
        (
            "another view",
            ALONE,
            |s, _| s.center.view = CommandCenterView::Ongoing,
            page,
        ),
        (
            "a project",
            ALONE,
            |s, _| s.center.project = Some("proj-001".to_owned()),
            page,
        ),
        (
            "Docs",
            ALONE,
            |s, cx| s.open_management(Some(ManagementView::Docs), cx),
            page,
        ),
        ("the tree", ONE, |s, cx| s.back_to_tree(cx), tab),
        (
            "a closed panel",
            ONE,
            |s, cx| s.set_panel_collapsed(true, cx),
            tab,
        ),
        (
            "another thread",
            ONE,
            |s, cx| s.select_mission(mission_id(1), cx),
            tab,
        ),
        ("Settings", ONE, |s, cx| s.reopen_settings(cx), tab),
        ("the page", ONE, page, tab),
        (
            "an agent",
            ONE,
            |s, cx| assert!(s.open_agent_inline_by_id("worker-0000", cx)),
            tab,
        ),
    ];
    for (name, id, leave, back) in ways {
        let mut app = open_with(vec![question(ONE, Some(0)), question(ALONE, None)], cx);
        // In one step, so that no frame draws the inbox between the two.
        app.act(|s, cx| {
            s.open_request(id, cx);
            let place = s.center.reveal_request.as_ref().map(|r| r.place.clone());
            let expected = match id {
                ALONE => RequestPlace::Page,
                _ => RequestPlace::ThreadTab(mission_id(0)),
            };
            assert_eq!(place, Some(expected));
            leave(s, cx);
            cx.notify();
        });
        assert_eq!(reveal(&app), None, "{name}");
        app.act(back);
        assert_eq!(chosen(&mut app), None, "{name}, back again");
        close(app);
    }
}

#[gpui::test]
fn a_thread_that_goes_takes_its_reveal_along(cx: &mut TestAppContext) {
    let mut app = open_with(vec![question(ONE, Some(0))], cx);
    let mission = app
        .session
        .read_with(&app.vcx, |s, _| s.snapshot.missions[&mission_id(0)].clone());
    app.act(|s, cx| {
        s.center.view = CommandCenterView::NeedsYou;
        s.open_request(ONE, cx);
        let remove = |next: &mut StoreSnapshot| {
            Arc::make_mut(&mut next.missions).remove(&mission_id(0));
        };
        s.publish_edit_for_test(remove, cx);
        assert_eq!(s.center.reveal_request, None, "before anything is drawn");
        assert_eq!(s.visible_management(), Some(ManagementView::Home));
    });
    assert!(app.vcx.debug_bounds("inbox-card-one").is_some());
    assert_eq!(chosen(&mut app), None, "the page has its own list");

    app.publish(|next| {
        Arc::make_mut(&mut next.missions).insert(mission_id(0), mission);
    });
    app.session.read_with(&app.vcx, |s, _| {
        assert_eq!(s.active_tab, PanelTab::NeedsYou)
    });
    assert_eq!(
        chosen(&mut app),
        None,
        "it does not come back with the thread"
    );
}

#[gpui::test]
fn an_archived_thread_keeps_its_tab_and_the_reveal_in_it(cx: &mut TestAppContext) {
    let mut app = open_with(vec![question(ONE, Some(0))], cx);
    app.act(|s, cx| {
        s.open_request(ONE, cx);
        let archive = |next: &mut StoreSnapshot| {
            let missions = Arc::make_mut(&mut next.missions);
            missions.get_mut(&mission_id(0)).expect("it").archived = true;
        };
        s.publish_edit_for_test(archive, cx);
        assert_eq!(s.visible_management(), None, "the tab stays on screen");
    });
    assert_eq!(chosen(&mut app).as_deref(), Some(ONE));
    assert_eq!(reveal(&app), None, "used once");
}
