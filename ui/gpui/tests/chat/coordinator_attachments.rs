//! Files pasted and dropped into the Coordinator's composer: staged, uploaded and sent like in an agent chat.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, AGENT_EVENTS, AGENT_MAP_VIEW, MISSION_LIVE, MISSION_SEARCH,
    THREAD_COORDINATOR,
};
use akort_gpui::session::AgentPresentation;
use akort_gpui::v1::{Agent, AgentState, SendDeliveryMode as Mode};
use akort_gpui::views::agent_chat::{
    IncomingAttachment, StagedComposerAttachment, prune_unmounted_composers, reading_attachments,
    stage_in_background, staged_attachments,
};
use gpui::{
    ClipboardItem, ExternalPaths, FileDropEvent, Image, ImageFormat, Modifiers, MouseButton,
    TestAppContext,
};

use crate::harness::*;
use crate::refusing_client::{Faults, RefusingClient};

const PASTE_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-v"
} else {
    "ctrl-v"
};
const CHANGED: &str = "The conversation changed; try again";
const NO_COORDINATOR: &str = "This thread has no coordinator to message";

fn staged(h: &mut Harness, tid: &str) -> Vec<StagedComposerAttachment> {
    h.vcx.update(|_, cx| staged_attachments(tid, cx))
}

fn dispatched(h: &Harness, method: &str) -> u64 {
    h.session.read_with(&h.vcx, |s, _| {
        let shadow = s.shadow.as_ref().expect("shadow controls");
        shadow.dispatch_count(method)
    })
}

/// The titles shown so far, dismissed so that no toast covers the composer.
fn take_toasts(h: &mut Harness) -> Vec<String> {
    let shown = h.session.update(&mut h.vcx, |s, cx| {
        let titles = s.toasts.iter().map(|t| t.title.to_string()).collect();
        s.clear_toasts_for_test();
        cx.notify();
        titles
    });
    h.vcx.run_until_parked();
    shown
}

fn paste_image(h: &mut Harness) {
    h.vcx.update(|_, cx| {
        let png = Image::from_bytes(ImageFormat::Png, PNG_1X1.to_vec());
        cx.write_to_clipboard(ClipboardItem::new_image(&png));
    });
    h.vcx.simulate_keystrokes(PASTE_KEY);
    h.vcx.run_until_parked();
}

fn click_send(h: &mut Harness) {
    let send = h.vcx.debug_bounds("composer-queue").expect("Send is drawn");
    h.vcx.simulate_click(send.center(), Modifiers::none());
    h.vcx.run_until_parked();
}

/// Drops `path` on the composer card, just left of its Send button.
fn drop_file(h: &mut Harness, path: PathBuf) {
    drop_file_after(h, path, |_| {});
}

/// Like `drop_file`, with `change` made while the file is held over the card.
fn drop_file_after(h: &mut Harness, path: PathBuf, change: impl FnOnce(&mut Harness)) {
    let send = h.vcx.debug_bounds("composer-queue").expect("Send is drawn");
    let mut position = send.center();
    position.x = send.left() - gpui::px(4.0);
    let mut paths = ExternalPaths::default();
    paths.0.push(path);
    // gpui drops nothing after a key press until the mouse has moved.
    h.vcx.simulate_mouse_move(position, None, Modifiers::none());
    h.vcx
        .simulate_event(FileDropEvent::Entered { position, paths });
    change(h);
    h.vcx.simulate_event(FileDropEvent::Submit { position });
    h.vcx.run_until_parked();
}

/// Lets the upload, which runs on the harness runtime only while it is pumped, finish.
fn finish_upload(h: &mut Harness, tid: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !staged(h, tid)
        .iter()
        .all(StagedComposerAttachment::is_uploaded)
    {
        assert!(Instant::now() < deadline, "the upload never finished");
        pump_once(h);
        h.vcx.run_until_parked();
    }
}

struct TempPng(PathBuf);

impl TempPng {
    fn new(label: &str) -> Self {
        let name = format!("akort-coordinator-{label}-{}.png", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, PNG_1X1).expect("write png");
        Self(path)
    }
}

impl Drop for TempPng {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Changes the agents of the published snapshot; holds until the harness runtime is pumped.
fn edit_agents(h: &mut Harness, edit: impl FnOnce(&mut BTreeMap<String, Agent>)) {
    edit_agents_unseen(h, edit);
    h.session.update(&mut h.vcx, |_, cx| cx.notify());
    h.vcx.run_until_parked();
}

/// Like `edit_agents`, but the window still shows the frame before the change.
fn edit_agents_unseen(h: &mut Harness, edit: impl FnOnce(&mut BTreeMap<String, Agent>)) {
    h.session.update(&mut h.vcx, |s, _| {
        let mut next = (*s.snapshot).clone();
        next.revision += 1;
        edit(Arc::make_mut(&mut next.agents));
        s.snapshot = Arc::new(next);
    });
}

/// Points the Coordinator at another thread, or at none, before the window is drawn again.
fn rebind_unseen(h: &mut Harness, thread_id: &str) {
    edit_agents_unseen(h, |agents| {
        let coordinator = agents.get_mut(AGENT_COORDINATOR).expect("coordinator");
        thread_id.clone_into(&mut coordinator.thread_id);
    });
}

/// Puts the Coordinator back on its thread, focused and drawn.
fn restore_coordinator(h: &mut Harness) {
    rebind_unseen(h, THREAD_COORDINATOR);
    h.session.update(&mut h.vcx, |_, cx| cx.notify());
    focus_coordinator(h);
}

/// Presses the mouse on `selector`, makes `change`, and releases it.
fn click_after(h: &mut Harness, selector: &'static str, change: impl FnOnce(&mut Harness)) {
    let bounds = h.vcx.debug_bounds(selector).expect(selector);
    let mut position = bounds.center();
    position.x = bounds.left() + gpui::px(24.0);
    h.vcx.simulate_mouse_move(position, None, Modifiers::none());
    h.vcx
        .simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
    change(h);
    h.vcx
        .simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
    h.vcx.run_until_parked();
}

#[gpui::test]
fn an_image_pasted_into_the_coordinator_is_staged_and_sent(cx: &mut TestAppContext) {
    let faults = Arc::new(Faults::default());
    let shared = faults.clone();
    let mut h = open_harness_with(cx, |inner| {
        Arc::new(RefusingClient {
            inner,
            faults: shared,
        })
    });
    focus_coordinator(&mut h);
    paste_image(&mut h);
    assert_eq!(staged(&mut h, THREAD_COORDINATOR).len(), 1);
    finish_upload(&mut h, THREAD_COORDINATOR);

    h.vcx.simulate_input("Look at this");
    click_send(&mut h);
    assert!(staged(&mut h, THREAD_COORDINATOR).is_empty());
    assert_eq!(draft(&h, THREAD_COORDINATOR), "");
    let shown = h.session.read_with(&h.vcx, |s, _| {
        let sent = s.outgoing_in(THREAD_COORDINATOR);
        sent.map(|m| m.attachments.len()).collect::<Vec<_>>()
    });
    assert_eq!(shown, [1]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while dispatched(&h, "send") == 0 {
        assert!(Instant::now() < deadline, "the message never left");
        pump_once(&h);
        h.vcx.run_until_parked();
    }
    assert_eq!(faults.attachment_sends.load(Ordering::SeqCst), 1);

    h.vcx.update(|_, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string("plain".to_owned()));
    });
    focus_coordinator(&mut h);
    h.vcx.simulate_keystrokes(PASTE_KEY);
    assert_eq!(draft(&h, THREAD_COORDINATOR), "plain");
    assert!(staged(&mut h, THREAD_COORDINATOR).is_empty());
}

#[gpui::test]
fn a_file_dropped_on_the_coordinator_is_staged(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let png = TempPng::new("drop");
    drop_file(&mut h, png.0.clone());
    let names: Vec<String> = staged(&mut h, THREAD_COORDINATOR)
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(
        names,
        [png.0.file_name().unwrap().to_string_lossy().as_ref()]
    );

    assert!(h.vcx.debug_bounds("attachment-reading").is_none());
    h.session.update(&mut h.vcx, |_, cx| {
        let items = vec![IncomingAttachment::File(png.0.clone())];
        stage_in_background(&coord_target(), items, "Rejected", cx);
    });
    assert!(
        h.vcx.debug_bounds("attachment-reading").is_some(),
        "the composer shows a file while it is read"
    );
}

#[gpui::test]
fn a_coordinator_without_a_thread_takes_nothing_and_says_why(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let png = TempPng::new("blocked");
    focus_coordinator(&mut h);
    edit_agents(&mut h, |agents| {
        let coordinator = agents.get_mut(AGENT_COORDINATOR).expect("coordinator");
        coordinator.thread_id.clear();
    });

    paste_image(&mut h);
    assert_eq!(take_toasts(&mut h), [NO_COORDINATOR]);
    drop_file(&mut h, png.0.clone());
    assert_eq!(take_toasts(&mut h), [NO_COORDINATOR]);
    focus_coordinator(&mut h);
    h.vcx.simulate_input("typed");
    for key in ["enter", STEER_KEY] {
        h.vcx.simulate_keystrokes(key);
        assert_eq!(take_toasts(&mut h), [NO_COORDINATOR], "{key}");
    }
    click_send(&mut h);
    assert_eq!(take_toasts(&mut h), [NO_COORDINATOR]);

    for tid in ["", THREAD_COORDINATOR] {
        assert!(staged(&mut h, tid).is_empty());
        assert!(
            h.vcx
                .update(|_, cx| reading_attachments(tid, cx).is_empty())
        );
        assert_eq!(draft(&h, tid), "");
    }
}

#[gpui::test]
fn steering_the_coordinator_never_sends_a_staged_file(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    pump_until(&mut h, |s| s.known_turn(THREAD_COORDINATOR).is_some());
    focus_coordinator(&mut h);
    paste_image(&mut h);
    finish_upload(&mut h, THREAD_COORDINATOR);
    h.vcx.simulate_input("Steer with a file");
    assert!(h.vcx.debug_bounds("composer-queue-enabled").is_some());
    edit_agents(&mut h, |agents| {
        let coordinator = agents.get_mut(AGENT_COORDINATOR).expect("coordinator");
        coordinator.state = Some(AgentState::Running as i32);
    });
    let picked = h.session.update(&mut h.vcx, |s, cx| {
        s.select_delivery_mode(THREAD_COORDINATOR, Mode::Steer, cx)
    });
    assert!(picked, "a turn is running");
    h.vcx.run_until_parked();

    assert!(h.vcx.debug_bounds("composer-queue-disabled").is_some());
    assert!(h.vcx.debug_bounds("composer-queue-enabled").is_none());
    click_send(&mut h);
    let is_submitting = h
        .session
        .read_with(&h.vcx, |s, cx| s.is_submitting(THREAD_COORDINATOR, cx));
    assert!(!is_submitting);
    assert_eq!(staged(&mut h, THREAD_COORDINATOR).len(), 1);
    assert_eq!(draft(&h, THREAD_COORDINATOR), "Steer with a file");
}

#[gpui::test]
fn agent_chats_that_come_and_go_leave_a_coordinator_upload_alone(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    focus_coordinator(&mut h);
    paste_image(&mut h);
    let is_uploading = |h: &mut Harness| staged(h, THREAD_COORDINATOR)[0].is_uploading();
    assert!(is_uploading(&mut h));

    for agent in [AGENT_MAP_VIEW, AGENT_COORDINATOR, AGENT_EVENTS] {
        open_inline(&mut h, agent);
        assert!(is_uploading(&mut h), "opening {agent} cancelled the upload");
    }
    h.session.update(&mut h.vcx, |s, cx| s.back_to_tree(cx));
    h.vcx.run_until_parked();
    h.vcx.update(|_, cx| {
        prune_unmounted_composers(AgentPresentation::Inline, Some("another-thread"), cx);
        prune_unmounted_composers(AgentPresentation::Inline, None, cx);
    });
    assert!(is_uploading(&mut h), "pruning cancelled the upload");
    finish_upload(&mut h, THREAD_COORDINATOR);
}

#[gpui::test]
fn a_coordinator_draft_and_its_files_survive_a_visit_to_another_thread(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    focus_coordinator(&mut h);
    paste_image(&mut h);
    h.vcx.simulate_input("Unsent");
    for mission in [MISSION_SEARCH, MISSION_LIVE] {
        h.session
            .update(&mut h.vcx, |s, cx| s.select_mission(mission.to_owned(), cx));
        h.vcx.run_until_parked();
    }
    assert!(staged(&mut h, THREAD_COORDINATOR)[0].is_uploading());
    assert_eq!(draft(&h, THREAD_COORDINATOR), "Unsent");
    focus_coordinator(&mut h);
    h.vcx.simulate_input("!");
    assert_eq!(draft(&h, THREAD_COORDINATOR), "Unsent!");
}

#[gpui::test]
fn a_file_dropped_after_the_coordinator_moved_on_is_staged_nowhere(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let png = TempPng::new("rebound");
    for (rebound_to, reason) in [("", NO_COORDINATOR), ("thread-b", CHANGED)] {
        restore_coordinator(&mut h);
        drop_file_after(&mut h, png.0.clone(), |h| rebind_unseen(h, rebound_to));
        for tid in [THREAD_COORDINATOR, rebound_to] {
            assert!(staged(&mut h, tid).is_empty(), "{tid} after {rebound_to:?}");
        }
        assert_eq!(take_toasts(&mut h), [reason]);

        restore_coordinator(&mut h);
        h.vcx.update(|_, cx| {
            let png = Image::from_bytes(ImageFormat::Png, PNG_1X1.to_vec());
            cx.write_to_clipboard(ClipboardItem::new_image(&png));
        });
        h.vcx.simulate_keystrokes("shift-left");
        rebind_unseen(&mut h, rebound_to);
        h.vcx.simulate_keystrokes(PASTE_KEY);
        assert!(staged(&mut h, THREAD_COORDINATOR).is_empty());
        assert_eq!(take_toasts(&mut h), [reason]);
    }
}

#[gpui::test]
fn a_message_sent_after_the_coordinator_moved_on_stays_a_draft(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    focus_coordinator(&mut h);
    h.vcx.simulate_input("For thread A");
    for key in ["enter", STEER_KEY] {
        restore_coordinator(&mut h);
        h.vcx.simulate_keystrokes("shift-left");
        rebind_unseen(&mut h, "thread-b");
        h.vcx.simulate_keystrokes(key);
        assert_eq!(take_toasts(&mut h), [CHANGED], "{key}");
        assert_eq!(draft(&h, THREAD_COORDINATOR), "For thread A", "{key}");
    }
    restore_coordinator(&mut h);
    click_after(&mut h, "composer-queue", |h| rebind_unseen(h, "thread-b"));
    assert_eq!(take_toasts(&mut h), [CHANGED]);
    assert_eq!(draft(&h, THREAD_COORDINATOR), "For thread A");

    restore_coordinator(&mut h);
    set_draft(&mut h, THREAD_COORDINATOR, "/cl");
    h.vcx.run_until_parked();
    click_after(&mut h, "composer-slash-popup", |h| {
        rebind_unseen(h, "thread-b");
    });
    assert_eq!(take_toasts(&mut h), [CHANGED]);
    assert_eq!(draft(&h, THREAD_COORDINATOR), "/cl");
}

#[gpui::test]
fn a_message_sent_after_the_inline_agent_was_switched_stays_a_draft(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let other = open_inline(&mut h, AGENT_EVENTS);
    let shown = open_inline(&mut h, AGENT_MAP_VIEW);
    focus_inline(&mut h, &shown.thread_id);
    h.vcx.simulate_input("For the map");
    h.session
        .update(&mut h.vcx, |s, _| s.inline_agent = Some(other));
    h.vcx.simulate_keystrokes("enter");
    assert_eq!(take_toasts(&mut h), [CHANGED]);
    assert_eq!(draft(&h, &shown.thread_id), "For the map");
}
