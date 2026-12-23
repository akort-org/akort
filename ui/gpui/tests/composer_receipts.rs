//! What a composer does between a send and its receipt: one send per thread, drafts and modes that survive.

#[path = "chat_ux_trio/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "composer_receipts/refusing_client.rs"]
#[allow(dead_code)]
mod refusing_client;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_client::shadow::atlas::{
    AGENT_EVENTS, AGENT_MAP_VIEW, AGENT_PR_WATCH, THREAD_COORDINATOR,
};
use akort_client::{QueueEdit, SendOptions, ShadowControls};
use akort_gpui::session::{AgentAction, AgentTarget, PanelTab};
use akort_gpui::text_input::{self, TextInputConfig};
use akort_gpui::v1::{self, SendDeliveryMode as Mode};
use akort_gpui::views::agent_chat::{citations, stage_pasted_image, staged_attachments};
use gpui::{Image, ImageFormat, Modifiers, TestAppContext};

use harness::*;

const QUOTE: &str = "[quote src/[id].tsx:3-9 @ deadbeef]";

fn shadow(h: &Harness) -> ShadowControls {
    h.session
        .read_with(&h.vcx, |s, _| s.shadow.clone().expect("shadow controls"))
}

fn mode(h: &Harness, tid: &str) -> Mode {
    h.session
        .read_with(&h.vcx, |s, cx| s.delivery_mode(tid, cx))
}

fn select(h: &mut Harness, tid: &str, mode: Mode) {
    let picked = h
        .session
        .update(&mut h.vcx, |s, cx| s.select_delivery_mode(tid, mode, cx));
    assert!(picked, "a turn is running");
    h.vcx.run_until_parked();
}

fn submitting(h: &Harness, tid: &str) -> bool {
    h.session
        .read_with(&h.vcx, |s, cx| s.is_submitting(tid, cx))
}

fn settle(h: &mut Harness, tid: &str) {
    let session = h.session.clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        h.vcx.run_until_parked();
        if !h
            .vcx
            .update(|_, cx| session.read(cx).is_submitting(tid, cx))
        {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "no receipt");
        pump_once(h);
    }
}

fn turn(h: &Harness, tid: &str) -> Option<String> {
    h.session.read_with(&h.vcx, |s, _| s.current_turn(tid))
}

fn toasts(h: &Harness, needle: &str) -> usize {
    h.session.read_with(&h.vcx, |s, _| {
        s.toasts.iter().filter(|t| t.title.contains(needle)).count()
    })
}

/// A new turn started by another client, not by this window's composers.
fn restart_elsewhere(h: &mut Harness, tid: &str, text: &str) {
    let before = turn(h, tid);
    let rpc = h.session.read_with(&h.vcx, |s, _| {
        let options = SendOptions {
            delivery_mode: Some(Mode::Restart),
            ..Default::default()
        };
        s.store.send_message_with_options(tid, text, options)
    });
    h.rt.block_on(rpc).expect("restart accepted");
    pump_until(h, |s| {
        s.known_turn(tid).is_some() && s.current_turn(tid) != before
    });
}

fn click(h: &mut Harness, id: &'static str) {
    let bounds = h.vcx.debug_bounds(id).unwrap_or_else(|| panic!("no {id}"));
    h.vcx.simulate_click(bounds.center(), Modifiers::none());
    h.vcx.run_until_parked();
}

#[gpui::test]
fn a_selected_mode_is_used_once_and_only_on_its_turn(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let target = open_inline(&mut h, AGENT_MAP_VIEW);
    let tid = target.thread_id.as_str();
    pump_until(&mut h, |s| s.known_turn(tid).is_some());
    focus_inline(&mut h, tid);

    select(&mut h, tid, Mode::Restart);
    h.vcx.simulate_input("Restart once");
    h.vcx.simulate_keystrokes("enter");
    pump_text(&mut h, tid, "Restart once");
    settle(&mut h, tid);
    assert_eq!(mode(&h, tid), Mode::Queue, "consumed by the accepted send");

    let kept_turn = turn(&h, tid);
    h.vcx.simulate_input("Next message");
    h.vcx.simulate_keystrokes("enter");
    pump_until(&mut h, |s| {
        s.snapshot
            .queue_view(tid)
            .iter()
            .any(|q| q.text.as_deref() == Some("Next message"))
    });
    assert_eq!(turn(&h, tid), kept_turn, "queued, not restarted");

    for picked in [Mode::Restart, Mode::Steer] {
        select(&mut h, tid, picked);
        assert_eq!(mode(&h, tid), picked);
        restart_elsewhere(&mut h, tid, &format!("Other client {picked:?}"));
        assert_eq!(
            mode(&h, tid),
            Mode::Queue,
            "{picked:?} was for the old turn"
        );
    }

    select(&mut h, tid, Mode::Restart);
    h.session.update(&mut h.vcx, |s, cx| {
        s.stop_agent(&target.agent_id, cx);
    });
    pump_until(&mut h, |s| !s.is_thread_running(tid));
    assert_eq!(mode(&h, tid), Mode::Auto);
}

#[gpui::test]
fn a_selected_mode_does_not_follow_the_composer_to_another_agent(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let first = open_inline(&mut h, AGENT_MAP_VIEW);
    let tid = first.thread_id.as_str();
    pump_until(&mut h, |s| s.known_turn(tid).is_some());
    select(&mut h, tid, Mode::Restart);
    let second = open_inline(&mut h, AGENT_EVENTS);
    assert_ne!(mode(&h, &second.thread_id), Mode::Restart);
    open_inline(&mut h, AGENT_MAP_VIEW);
    assert_eq!(mode(&h, tid), Mode::Queue);
}

#[gpui::test]
fn a_failed_send_keeps_mode_and_draft_and_can_be_retried(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let target = open_inline(&mut h, AGENT_MAP_VIEW);
    let tid = target.thread_id.as_str();
    pump_until(&mut h, |s| s.known_turn(tid).is_some());
    focus_inline(&mut h, tid);
    select(&mut h, tid, Mode::Steer);
    h.vcx.simulate_input("Steer me");

    let refused = v1::MessageCitation {
        source_item_id: "m-1".into(),
        quoted_text: "q".into(),
        start_offset: 9,
        end_offset: 1,
        ..Default::default()
    };
    let refused_id = h.vcx.update(|_, cx| {
        cx.default_global::<citations::ComposerCitationsState>()
            .attach_citation(tid, refused)
            .expect("citation attached")
    });
    h.vcx.simulate_keystrokes("enter");
    assert!(submitting(&h, tid));
    pump_until(&mut h, |s| s.last_error.is_some());
    assert!(!submitting(&h, tid), "an error releases the composer");
    assert_eq!(mode(&h, tid), Mode::Steer);
    assert_eq!(draft(&h, tid), "Steer me");

    h.vcx.update(|_, cx| {
        cx.global_mut::<citations::ComposerCitationsState>()
            .remove_citation(tid, &refused_id)
    });
    h.vcx.simulate_keystrokes("enter");
    pump_text(&mut h, tid, "Steer me");
    settle(&mut h, tid);
    assert_eq!(mode(&h, tid), Mode::Queue);
    assert_eq!(draft(&h, tid), "");
}

#[gpui::test]
fn steer_now_from_the_agent_menu_is_bound_to_the_turn(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let resolve = |h: &Harness, agent: &str| {
        h.session
            .read_with(&h.vcx, |s, _| s.resolve_agent_target(agent).unwrap())
    };
    let steer_now = |h: &mut Harness, target: &AgentTarget| {
        h.session.update(&mut h.vcx, |s, cx| {
            s.dispatch_agent_action_without_window(target.clone(), AgentAction::SteerNow, cx);
        });
        h.vcx.run_until_parked();
    };
    let target = resolve(&h, AGENT_MAP_VIEW);
    let tid = target.thread_id.as_str();
    steer_now(&mut h, &target);
    assert_eq!(toasts(&h, "Loading this turn"), 1);
    pump_until(&mut h, |s| s.known_turn(tid).is_some());
    assert_eq!(mode(&h, tid), Mode::Queue, "nothing was picked for a turn");
    steer_now(&mut h, &target);
    assert_eq!(mode(&h, tid), Mode::Steer);

    let before = turn(&h, tid);
    focus_inline(&mut h, tid);
    h.vcx.simulate_input("From the menu");
    h.vcx.simulate_keystrokes("enter");
    assert_eq!(
        Some(pump_text(&mut h, tid, "From the menu").turn_id),
        before
    );
    settle(&mut h, tid);
    assert_eq!(mode(&h, tid), Mode::Queue);

    steer_now(&mut h, &target);
    assert_eq!(mode(&h, tid), Mode::Steer);
    restart_elsewhere(&mut h, tid, "New turn");
    assert_eq!(mode(&h, tid), Mode::Queue);

    let idle = resolve(&h, AGENT_PR_WATCH);
    steer_now(&mut h, &idle);
    assert_eq!(mode(&h, &idle.thread_id), Mode::Auto);
    assert_eq!(toasts(&h, "No turn is running"), 1);
}

#[gpui::test]
fn a_receipt_never_erases_a_draft_edited_after_sending(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let inline = open_inline(&mut h, AGENT_PR_WATCH);
    for (tid, with_upload) in [
        (THREAD_COORDINATOR, false),
        (THREAD_COORDINATOR, true),
        (inline.thread_id.as_str(), false),
        (inline.thread_id.as_str(), true),
    ] {
        let text = format!("Look {with_upload}");
        let quoted = format!("{text} {QUOTE}");
        for (sent, edited) in [(text.as_str(), quoted.as_str()), (&quoted, &text)] {
            set_draft(&mut h, tid, "");
            h.vcx.run_until_parked();
            if tid == THREAD_COORDINATOR {
                focus_coordinator(&mut h);
            } else {
                focus_inline(&mut h, tid);
            }
            h.vcx.simulate_input(&text);
            set_draft(&mut h, tid, sent);
            h.vcx.run_until_parked();
            if with_upload {
                h.vcx.update(|_, cx| {
                    let png = Image::from_bytes(ImageFormat::Png, PNG_1X1.to_vec());
                    stage_pasted_image(tid, &png, cx).expect("stage png");
                });
            }
            h.vcx.simulate_keystrokes("enter");
            assert!(submitting(&h, tid));
            set_draft(&mut h, tid, edited);
            settle(&mut h, tid);
            assert_eq!(
                h.session.read_with(&h.vcx, |s, _| s.last_error.clone()),
                None
            );
            assert!(h.vcx.update(|_, cx| staged_attachments(tid, cx).is_empty()));
            assert_eq!(draft(&h, tid), edited);

            h.vcx.simulate_input("!");
            let typed = edited.replacen(&text, &format!("{text}!"), 1);
            assert_eq!(draft(&h, tid), typed, "the input still held the text");
        }
        h.vcx.simulate_keystrokes("enter");
        settle(&mut h, tid);
        assert_eq!(draft(&h, tid), "");
        h.vcx.simulate_input("x");
        assert_eq!(draft(&h, tid), "x", "an unchanged draft leaves the input");
    }
}

#[gpui::test]
fn two_quick_submits_send_once_per_thread(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let target = open_inline(&mut h, AGENT_MAP_VIEW);
    let tid = target.thread_id.as_str();
    pump_until(&mut h, |s| s.known_turn(tid).is_some());
    focus_inline(&mut h, tid);
    let sends = |h: &Harness| {
        let shadow = shadow(h);
        shadow.dispatch_count("send") + shadow.dispatch_count("steer")
    };

    for keys in [
        ["enter", "enter"],
        [STEER_KEY, "enter"],
        ["enter", STEER_KEY],
    ] {
        let before = sends(&h);
        select(&mut h, tid, Mode::Restart);
        h.vcx.simulate_input("Only once");
        for key in keys {
            h.vcx.simulate_keystrokes(key);
        }
        settle(&mut h, tid);
        assert_eq!(sends(&h), before + 1, "{keys:?}");
        assert_eq!(draft(&h, tid), "");
    }

    let before = sends(&h);
    h.vcx.simulate_input("Inline");
    h.vcx.simulate_keystrokes("enter");
    focus_coordinator(&mut h);
    h.vcx.simulate_input("Coordinator");
    h.vcx.simulate_keystrokes("enter enter");
    assert!(submitting(&h, tid) && submitting(&h, THREAD_COORDINATOR));
    settle(&mut h, tid);
    settle(&mut h, THREAD_COORDINATOR);
    assert_eq!(sends(&h), before + 2, "one per thread, neither blocked");
}

#[gpui::test]
fn two_quick_submits_from_a_grid_pane_send_once(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let target = open_inline(&mut h, AGENT_MAP_VIEW);
    let tid = target.thread_id.as_str();
    pump_until(&mut h, |s| s.known_turn(tid).is_some());
    h.session.update(&mut h.vcx, |s, cx| {
        if !s.pinned_grid_ids.iter().any(|id| id == AGENT_MAP_VIEW) {
            s.pin_to_grid(AGENT_MAP_VIEW, cx);
        }
        s.set_tab(PanelTab::Grid, cx);
    });
    h.vcx.run_until_parked();
    let count = |h: &Harness| {
        let shadow = shadow(h);
        ["send", "queue", "steer"].map(|method| shadow.dispatch_count(method))
    };
    for (key, method) in [("enter", 0), (STEER_KEY, 2)] {
        h.vcx.update(|w, cx| {
            let key = format!("grid-draft:main:{AGENT_MAP_VIEW}");
            text_input::input_for(&key, TextInputConfig::composer("Message agent…"), cx)
                .update(cx, |input, cx| input.focus(w, cx));
        });
        h.vcx.run_until_parked();
        let mut expected = count(&h);
        expected[method] += 1;
        h.vcx.simulate_input("From the pane");
        assert_eq!(draft(&h, tid), "From the pane");
        h.vcx.simulate_keystrokes(key);
        h.vcx.simulate_keystrokes(key);
        settle(&mut h, tid);
        assert_eq!(count(&h), expected);
        assert_eq!(draft(&h, tid), "");
    }
}

#[gpui::test]
fn a_quote_inserted_before_the_prose_is_sent_after_it(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    focus_coordinator(&mut h);
    let expected = format!("why this {QUOTE}");
    for raw in [format!("{QUOTE} why this"), expected.clone()] {
        let before = queued(&h, THREAD_COORDINATOR);
        set_draft(&mut h, THREAD_COORDINATOR, &raw);
        h.vcx.run_until_parked();
        h.vcx.simulate_keystrokes("enter");
        settle(&mut h, THREAD_COORDINATOR);
        pump_until(&mut h, |s| {
            s.snapshot.queue_view(THREAD_COORDINATOR).len() > before.len()
        });
        assert_eq!(queued(&h, THREAD_COORDINATOR).last(), Some(&expected));
        assert_eq!(draft(&h, THREAD_COORDINATOR), "", "sent from {raw:?}");
    }
}

#[gpui::test]
fn a_failed_queue_edit_keeps_the_editor_and_its_text(cx: &mut TestAppContext) {
    let faults = Arc::new(refusing_client::Faults::default());
    let mut h = open_harness_with(cx, |inner| {
        Arc::new(refusing_client::RefusingClient {
            inner,
            faults: faults.clone(),
        })
    });
    h.session.update(&mut h.vcx, |s, cx| {
        s.queue_editor_open = true;
        cx.notify();
    });
    h.vcx.run_until_parked();
    let original = queued(&h, THREAD_COORDINATOR)[0].clone();
    click(&mut h, "q-edit-0");
    click(&mut h, "q-input-0");
    h.vcx.simulate_keystrokes("end");
    h.vcx.simulate_input(" now");

    faults.refuse_next_edit.store(true, Ordering::SeqCst);
    h.vcx.simulate_keystrokes("enter");
    pump_until(&mut h, |s| s.last_error.is_some());
    assert_eq!(toasts(&h, "edit queue"), 1);
    assert_eq!(queued(&h, THREAD_COORDINATOR)[0], original);
    assert!(
        h.vcx.debug_bounds("q-save-0").is_some(),
        "editor stays open"
    );

    click(&mut h, "q-save-0");
    let edited = format!("{original} now");
    pump_until(&mut h, |s| {
        s.snapshot.queue_view(THREAD_COORDINATOR)[0].text.as_deref() == Some(&edited)
    });
    pump_once(&h);
    h.vcx.run_until_parked();
    assert!(
        h.vcx.debug_bounds("q-save-0").is_none(),
        "accepted edit closes"
    );
}

#[gpui::test]
fn a_prompt_that_changed_during_an_edit_is_not_overwritten(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    h.session.update(&mut h.vcx, |s, cx| {
        s.queue_editor_open = true;
        cx.notify();
    });
    h.vcx.run_until_parked();
    let item_id = h.session.read_with(&h.vcx, |s, _| {
        s.snapshot.queue_view(THREAD_COORDINATOR)[0].item_id.clone()
    });
    let original = queued(&h, THREAD_COORDINATOR)[0].clone();
    click(&mut h, "q-edit-0");
    click(&mut h, "q-input-0");
    h.vcx.simulate_keystrokes("end");
    h.vcx.simulate_input(" mine");

    let elsewhere = QueueEdit::Replace("Newer from elsewhere".to_owned());
    let rpc = h
        .session
        .read_with(&h.vcx, |s, _| s.store.edit_queue(&item_id, elsewhere));
    h.rt.block_on(rpc).expect("edited elsewhere");
    let edits = shadow(&h).dispatch_count("edit_queue");
    pump_until(&mut h, |s| {
        s.snapshot.queue[&item_id].text_preview == "Newer from elsewhere"
    });
    h.vcx.run_until_parked();
    assert!(h.vcx.debug_bounds("q-changed-0").is_some());
    assert!(h.vcx.debug_bounds("q-save-0").is_none(), "Save is blocked");
    h.vcx.simulate_keystrokes("enter");
    for _ in 0..5 {
        pump_once(&h);
        h.vcx.run_until_parked();
    }
    assert_eq!(shadow(&h).dispatch_count("edit_queue"), edits);
    assert_eq!(
        queued(&h, THREAD_COORDINATOR)[0],
        "Newer from elsewhere",
        "the newer prompt stands"
    );
    let kept = h.vcx.update(|_, cx| {
        let config = TextInputConfig::single_line("Edit queued prompt…");
        text_input::input_for(&format!("queue-edit:{item_id}"), config, cx)
            .read(cx)
            .text()
            .to_owned()
    });
    assert_eq!(kept, format!("{original} mine"));
}

#[gpui::test]
fn a_removal_is_confirmed_first_and_never_sends_the_preview_back(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let events = open_inline(&mut h, AGENT_MAP_VIEW);
    let long = "long prompt ".repeat(600);
    let tid = events.thread_id.as_str();
    for thread in [THREAD_COORDINATOR, tid] {
        let rpc = h
            .session
            .read_with(&h.vcx, |s, _| s.store.queue_message(thread, &long));
        h.rt.block_on(rpc).expect("queued");
    }
    pump_until(&mut h, |s| !s.snapshot.queue_view(tid).is_empty());
    h.session.update(&mut h.vcx, |s, cx| {
        s.queue_editor_open = true;
        cx.notify();
    });
    h.vcx.run_until_parked();
    let sends = |h: &Harness| {
        let shadow = shadow(h);
        ["send", "queue"].map(|method| shadow.dispatch_count(method))
    };
    let sent = sends(&h);

    for (prefix, thread) in [("q", THREAD_COORDINATOR), ("agent-chat-q", tid)] {
        let last = queued(&h, thread).len() - 1;
        assert!(queued(&h, thread)[last].len() < long.len(), "a preview");
        let button = |name: &str| -> &'static str {
            Box::leak(format!("{prefix}-rm{name}-{last}").into_boxed_str())
        };
        let edits = shadow(&h).dispatch_count("edit_queue");
        click(&mut h, button(""));
        assert!(h.vcx.debug_bounds(button("-confirm")).is_some());
        click(&mut h, button("-keep"));
        assert!(h.vcx.debug_bounds(button("-confirm")).is_none());
        assert_eq!(shadow(&h).dispatch_count("edit_queue"), edits);

        click(&mut h, button(""));
        click(&mut h, button("-confirm"));
        pump_until(&mut h, |s| s.snapshot.queue_view(thread).len() == last);
        pump_until(&mut h, |s| {
            s.toasts.iter().any(|t| t.title == "Removed queued prompt")
        });
        h.session.update(&mut h.vcx, |s, cx| {
            assert!(s.toasts.iter().all(|t| t.undo.is_none()));
            while let Some(id) = s.toasts.last().map(|t| t.id) {
                s.trigger_toast_action(id, cx);
            }
        });
        pump_once(&h);
        h.vcx.run_until_parked();
        assert_eq!(sends(&h), sent, "{prefix}: nothing is sent again");
    }
}

#[gpui::test]
fn a_prompt_known_only_in_part_cannot_be_edited(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let before = queued(&h, THREAD_COORDINATOR).len();
    let long = "long prompt ".repeat(600);
    let rpc = h.session.read_with(&h.vcx, |s, _| {
        s.store.queue_message(THREAD_COORDINATOR, &long)
    });
    h.rt.block_on(rpc).expect("queued");
    pump_until(&mut h, |s| {
        s.snapshot.queue_view(THREAD_COORDINATOR).len() > before
    });
    h.session.update(&mut h.vcx, |s, cx| {
        s.queue_editor_open = true;
        cx.notify();
    });
    h.vcx.run_until_parked();
    let button =
        |name: &str| -> &'static str { Box::leak(format!("q-{name}-{before}").into_boxed_str()) };
    click(&mut h, button("edit"));
    assert!(h.vcx.debug_bounds(button("save")).is_none());
}
