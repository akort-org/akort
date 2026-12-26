use std::sync::Arc;

use akort_client::shadow::atlas::THREAD_COORDINATOR;
use akort_ui_session::test_support::{shadow_session, wait_until};
use gpui::{TestAppContext, WindowHandle};

use super::*;

const ITEM: &str = "queue-001";

fn begin(surface: &EditSurface, item_id: &str, cx: &mut Context<DesktopSession>) {
    let base = QueueItemBase {
        item_id: item_id.to_owned(),
        revision: 1,
        preview: "Opened text".to_owned(),
    };
    open(surface.clone(), base, input_config(200.0, 0.0), cx);
}

fn type_text(surface: &EditSurface, text: &str, cx: &mut Context<DesktopSession>) {
    let input = edit_on(surface, cx).expect("open").input.clone();
    input.update(cx, |input, cx| input.set_text(text, cx));
}

fn begin_real(session: &DesktopSession, surface: &EditSurface, cx: &mut Context<DesktopSession>) {
    let base = QueueItemBase::of(&session.snapshot, ITEM).expect("seeded prompt");
    open(surface.clone(), base, input_config(200.0, 0.0), cx);
}

fn lose_item(session: &mut DesktopSession) {
    let mut snapshot = (*session.snapshot).clone();
    Arc::make_mut(&mut snapshot.queue).remove(ITEM);
    session.snapshot = Arc::new(snapshot);
}

fn unsaved_toasts(session: &DesktopSession) -> usize {
    let is_it = |title: &str| title == "Your edit wasn't saved";
    session.toasts.iter().filter(|t| is_it(&t.title)).count()
}

/// "queue-001" starts "queue-0010", so its input stays registered while the longer one is open.
#[gpui::test]
fn a_receipt_leaves_an_editor_reopened_on_the_same_input_alone(cx: &mut TestAppContext) {
    let (rt, _, session) = shadow_session(cx);
    let surface = EditSurface::coordinator(THREAD_COORDINATOR);
    let other = EditSurface::coordinator("thread-other");
    let base = session.update(cx, |session, cx| {
        begin_real(session, &surface, cx);
        begin(&other, "queue-0010", cx);
        type_text(&surface, "Saved text", cx);
        let input = edit_on(&surface, cx).unwrap().input.clone();
        save(session, &surface, cx);
        close(&surface, cx);
        begin_real(session, &surface, cx);
        let reopened = edit_on(&surface, cx).unwrap();
        assert_eq!(reopened.input, input, "the case under test");
        reopened.base.clone()
    });
    wait_until(cx, &rt, &session, |session| {
        session.snapshot.queue[ITEM].text_preview == "Saved text"
    });
    for _ in 0..5 {
        rt.block_on(async { tokio::time::sleep(std::time::Duration::from_millis(5)).await });
        cx.run_until_parked();
    }
    session.update(cx, |session, cx| {
        let reopened = edit_on(&surface, cx).expect("still open");
        assert_eq!(reopened.base, base, "the old save says nothing about it");
        assert!(reopened.base.is_superseded(&session.snapshot));
    });
}

#[gpui::test]
fn losing_the_prompt_is_told_once_and_only_about_unsaved_text(cx: &mut TestAppContext) {
    let (_rt, _, session) = shadow_session(cx);
    let surface = EditSurface::coordinator(THREAD_COORDINATOR);
    let mut lose = |prepare: &dyn Fn(&mut DesktopSession, &mut Context<DesktopSession>)| {
        session.update(cx, |session, cx| {
            let before = session.snapshot.clone();
            begin_real(session, &surface, cx);
            prepare(session, cx);
            lose_item(session);
            drop_ended(session, cx);
            drop_ended(session, cx);
            assert!(edit_on(&surface, cx).is_none());
            session.snapshot = before;
        });
        cx.run_until_parked();
        session.read_with(cx, |session, _| unsaved_toasts(session))
    };
    assert_eq!(lose(&|_, _| {}), 0, "nothing typed");
    let saved = lose(&|session, cx| {
        type_text(&surface, "Being saved", cx);
        save(session, &surface, cx);
    });
    assert_eq!(saved, 0, "its receipt tells how the save ended");
    assert_eq!(lose(&|_, cx| type_text(&surface, "Typed", cx)), 1);
}

struct Blank;

impl gpui::Render for Blank {
    fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

#[gpui::test]
fn an_edit_ends_with_its_window(cx: &mut TestAppContext) {
    let (_rt, _, session) = shadow_session(cx);
    let window: WindowHandle<Blank> = cx.add_window(|_, _| Blank);
    let id = Some(window.window_id());
    let surface = EditSurface::agent(AgentPresentation::Detached, id, THREAD_COORDINATOR);
    let is_open = |cx: &mut TestAppContext| {
        session.update(cx, |session, cx| {
            drop_ended(session, cx);
            edit_on(&surface, cx).is_some()
        })
    };
    session.update(cx, |session, cx| begin_real(session, &surface, cx));
    assert!(is_open(cx));
    window
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    assert!(!is_open(cx));
}
