//! Inline editing of queued prompts in an agent chat.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_client::QueueEdit;
use akort_client::shadow::atlas::{AGENT_EVENTS, AGENT_MAP_VIEW, MISSION_LIVE, THREAD_COORDINATOR};
use akort_gpui::session::{AgentTarget, WindowKey};
use akort_gpui::views::agent_chat::selectable_text;
use akort_gpui::views::popout::PopoutView;
use gpui::{Modifiers, TestAppContext, VisualTestContext, px, size};

use crate::harness::*;
use crate::refusing_client;

const COPY_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-c"
} else {
    "ctrl-c"
};

fn click_in(vcx: &mut VisualTestContext, id: &'static str) {
    let bounds = vcx.debug_bounds(id).unwrap_or_else(|| panic!("no {id}"));
    vcx.simulate_click(bounds.center(), Modifiers::none());
    vcx.run_until_parked();
}

fn click(h: &mut Harness, id: &'static str) {
    click_in(&mut h.vcx, id);
}

fn shows(h: &mut Harness, id: &'static str) -> bool {
    h.vcx.debug_bounds(id).is_some()
}

fn queue(h: &mut Harness, tid: &str, text: &str) {
    let before = queued(h, tid).len();
    let rpc = h
        .session
        .read_with(&h.vcx, |s, _| s.store.queue_message(tid, text));
    h.rt.block_on(rpc).expect("queued");
    pump_until(h, |s| {
        let entries = s.snapshot.queue_view(tid);
        entries.len() > before && entries.iter().all(|entry| !entry.tentative)
    });
    h.vcx.run_until_parked();
}

/// An agent chat with "First prompt" queued as its only prompt.
fn open_queued(h: &mut Harness) -> AgentTarget {
    let target = open_inline(h, AGENT_MAP_VIEW);
    assert_eq!(queued(h, &target.thread_id), Vec::<String>::new());
    queue(h, &target.thread_id, "First prompt");
    target
}

fn edit_first(h: &mut Harness, typed: &str) {
    click(h, "agent-chat-q-edit-0");
    click(h, "agent-chat-q-input-0");
    h.vcx.simulate_keystrokes("end");
    h.vcx.simulate_input(typed);
}

fn pump_queued(h: &mut Harness, tid: &str, text: &str) {
    pump_until(h, |s| {
        s.snapshot
            .queue
            .values()
            .any(|item| item.thread_id == tid && item.text_preview == text)
    });
}

/// Receipts settle a few turns after the change they confirm.
fn settle(h: &mut Harness) {
    for _ in 0..5 {
        pump_once(h);
        h.vcx.run_until_parked();
    }
}

fn copied(h: &Harness) -> Option<String> {
    h.vcx.read_from_clipboard().and_then(|item| item.text())
}

#[gpui::test]
fn an_agent_edit_is_saved_by_click_and_by_enter(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let tid = open_queued(&mut h).thread_id;
    set_draft(&mut h, &tid, "My draft");
    edit_first(&mut h, " clicked");
    click(&mut h, "agent-chat-q-save-0");
    pump_queued(&mut h, &tid, "First prompt clicked");
    settle(&mut h);
    assert!(!shows(&mut h, "agent-chat-q-input-0"), "saved and closed");

    edit_first(&mut h, " entered");
    h.vcx.simulate_keystrokes("enter");
    pump_queued(&mut h, &tid, "First prompt clicked entered");
    settle(&mut h);
    assert!(!shows(&mut h, "agent-chat-q-input-0"), "saved and closed");
    assert_eq!(draft(&h, &tid), "My draft", "Enter stays in the editor");
    assert_eq!(queued(&h, &tid), ["First prompt clicked entered"]);
}

#[gpui::test]
fn a_refused_agent_edit_keeps_the_editor_and_its_text(cx: &mut TestAppContext) {
    let faults = Arc::new(refusing_client::Faults::default());
    let mut h = open_harness_with(cx, |inner| {
        Arc::new(refusing_client::RefusingClient {
            inner,
            faults: faults.clone(),
        })
    });
    let tid = open_queued(&mut h).thread_id;
    edit_first(&mut h, " now");
    faults.refuse_next_edit.store(true, Ordering::SeqCst);
    h.vcx.simulate_keystrokes("enter");
    pump_until(&mut h, |s| s.last_error.is_some());
    assert_eq!(queued(&h, &tid), ["First prompt"]);
    assert!(shows(&mut h, "agent-chat-q-input-0"));

    click(&mut h, "agent-chat-q-save-0");
    pump_queued(&mut h, &tid, "First prompt now");
    settle(&mut h);
    assert!(!shows(&mut h, "agent-chat-q-input-0"));
}

#[gpui::test]
fn text_typed_after_an_agent_save_survives_its_receipt(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let tid = open_queued(&mut h).thread_id;
    edit_first(&mut h, " one");
    h.vcx.simulate_keystrokes("enter");
    h.vcx.simulate_input(" two");
    pump_queued(&mut h, &tid, "First prompt one");
    settle(&mut h);
    h.vcx.simulate_keystrokes("enter");
    pump_queued(&mut h, &tid, "First prompt one two");
}

#[gpui::test]
fn an_agent_prompt_changed_elsewhere_is_not_overwritten(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let tid = open_queued(&mut h).thread_id;
    edit_first(&mut h, " mine");
    let rpc = h.session.read_with(&h.vcx, |s, _| {
        let item_id = s.snapshot.queue_view(&tid)[0].item_id.clone();
        let newer = QueueEdit::Replace("Newer from elsewhere".to_owned());
        s.store.edit_queue(&item_id, newer)
    });
    h.rt.block_on(rpc).expect("edited elsewhere");
    pump_queued(&mut h, &tid, "Newer from elsewhere");
    settle(&mut h);
    assert!(shows(&mut h, "agent-chat-q-changed-0"));
    assert!(!shows(&mut h, "agent-chat-q-save-0"), "Save is blocked");
    h.vcx.simulate_keystrokes("enter");
    settle(&mut h);
    assert_eq!(queued(&h, &tid), ["Newer from elsewhere"]);
}

#[gpui::test]
fn an_agent_prompt_known_only_in_part_cannot_be_edited(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let tid = open_inline(&mut h, AGENT_MAP_VIEW).thread_id;
    queue(&mut h, &tid, &"long prompt ".repeat(600));
    click(&mut h, "agent-chat-q-edit-0");
    assert!(!shows(&mut h, "agent-chat-q-input-0"));
}

#[gpui::test]
fn cancel_leaves_the_agent_prompt_and_forgets_the_text(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let tid = open_queued(&mut h).thread_id;
    edit_first(&mut h, " never");
    click(&mut h, "agent-chat-q-cancel-0");
    assert!(!shows(&mut h, "agent-chat-q-input-0"));
    settle(&mut h);
    assert_eq!(queued(&h, &tid), ["First prompt"]);
    edit_first(&mut h, " again");
    h.vcx.simulate_keystrokes("enter");
    pump_queued(&mut h, &tid, "First prompt again");
}

#[gpui::test]
fn an_edit_stays_with_its_agent_through_a_switch_and_escape(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let tid = open_queued(&mut h).thread_id;
    let other = open_inline(&mut h, AGENT_EVENTS).thread_id;
    queue(&mut h, &other, "Other prompt");
    open_inline(&mut h, AGENT_MAP_VIEW);
    edit_first(&mut h, " kept");

    open_inline(&mut h, AGENT_EVENTS);
    assert!(shows(&mut h, "agent-chat-q-edit-0"));
    assert!(!shows(&mut h, "agent-chat-q-input-0"), "no stale editor");
    edit_first(&mut h, " too");

    h.vcx.simulate_keystrokes("escape");
    assert!(!shows(&mut h, "agent-chat-q-input-0"), "the panel closed");
    for (agent, thread, text) in [
        (AGENT_MAP_VIEW, &tid, "First prompt kept"),
        (AGENT_EVENTS, &other, "Other prompt too"),
    ] {
        open_inline(&mut h, agent);
        click(&mut h, "agent-chat-q-save-0");
        pump_queued(&mut h, thread, text);
        settle(&mut h);
    }
}

#[gpui::test]
fn an_edit_ends_when_its_prompt_leaves_the_queue(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let tid = open_queued(&mut h).thread_id;
    queue(&mut h, &tid, "Second prompt");
    edit_first(&mut h, " gone");
    let rpc = h.session.read_with(&h.vcx, |s, _| {
        let item_id = s.snapshot.queue_view(&tid)[0].item_id.clone();
        s.store.edit_queue(&item_id, QueueEdit::Remove)
    });
    h.rt.block_on(rpc).expect("removed elsewhere");
    pump_until(&mut h, |s| s.snapshot.queue_view(&tid).len() == 1);
    settle(&mut h);
    assert!(!shows(&mut h, "agent-chat-q-input-0"));
    h.vcx.simulate_keystrokes("enter");
    settle(&mut h);
    assert_eq!(queued(&h, &tid), ["Second prompt"]);
}

#[gpui::test]
fn copy_in_the_queue_editor_takes_the_editor_text(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let tid = open_queued(&mut h).thread_id;
    let full_text = "Selected in the transcript".to_owned();
    h.vcx.update(|_, cx| {
        let selection = selectable_text::ActiveAssistantSelection {
            thread_id: tid.clone(),
            source_item_id: "ti-any".into(),
            block_id: "p-0".into(),
            anchor_offset: 0,
            head_offset: full_text.len(),
            full_text: full_text.clone(),
            dragging: false,
        };
        assert!(selectable_text::select_in_thread(selection, cx));
    });
    focus_inline(&mut h, &tid);
    h.vcx.simulate_keystrokes(COPY_KEY);
    assert_eq!(copied(&h), Some(full_text), "the composer selects nothing");

    edit_first(&mut h, " copied");
    h.vcx.simulate_keystrokes("shift-home");
    h.vcx.simulate_keystrokes(COPY_KEY);
    assert_eq!(copied(&h).as_deref(), Some("First prompt copied"));
}

#[gpui::test]
fn a_popout_and_the_panel_edit_one_prompt_apart(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let tid = open_queued(&mut h).thread_id;
    let session = h.session.clone();
    let key = WindowKey::agent(MISSION_LIVE, AGENT_MAP_VIEW);
    let window = cx.add_window(|window, cx| PopoutView::new(session, key, window, cx));
    let mut popout = VisualTestContext::from_window(window.into(), cx);
    // Low enough for the compact list, which must still fit an editor.
    popout.simulate_resize(size(px(700.0), px(480.0)));
    popout.run_until_parked();

    edit_first(&mut h, " here");
    assert!(popout.debug_bounds("agent-chat-q-input-0").is_none());
    click_in(&mut popout, "agent-chat-q-edit-0");
    click_in(&mut popout, "agent-chat-q-input-0");
    popout.simulate_keystrokes("end");
    popout.simulate_input(" there");
    click_in(&mut popout, "agent-chat-q-save-0");
    pump_queued(&mut h, &tid, "First prompt there");
    settle(&mut h);
    assert!(
        popout.debug_bounds("agent-chat-q-input-0").is_none(),
        "the receipt repaints the pop-out"
    );
    assert!(shows(&mut h, "agent-chat-q-changed-0"));
    assert!(shows(&mut h, "agent-chat-q-input-0"));
}

#[gpui::test]
fn a_prompt_still_being_sent_has_no_actions(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let tid = open_queued(&mut h).thread_id;
    let coordinator = queued(&h, THREAD_COORDINATOR).len();
    h.session.update(&mut h.vcx, |s, cx| {
        s.queue_editor_open = true;
        cx.notify();
    });
    let sending = [tid.as_str(), THREAD_COORDINATOR].map(|thread| {
        h.session
            .read_with(&h.vcx, |s, _| s.store.queue_message(thread, "On its way"))
    });
    pump_until(&mut h, |s| {
        [tid.as_str(), THREAD_COORDINATOR].iter().all(|thread| {
            let entries = s.snapshot.queue_view(thread);
            entries.last().is_some_and(|entry| entry.tentative)
        })
    });
    h.vcx.run_until_parked();
    let last = |control: &str| -> &'static str {
        Box::leak(format!("q-{control}-{coordinator}").into_boxed_str())
    };
    let previous: &'static str = Box::leak(format!("q-down-{}", coordinator - 1).into_boxed_str());
    for control in ["edit", "hold", "steer", "rm", "up", "down"] {
        assert!(!shows(&mut h, last(control)), "{control}");
    }
    assert!(!shows(&mut h, previous), "nothing to move below");
    assert!(shows(&mut h, "agent-chat-q-edit-0"));
    assert!(!shows(&mut h, "agent-chat-q-edit-1"));
    drop(sending);
}
