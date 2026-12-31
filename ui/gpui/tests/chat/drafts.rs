//! Drafts across restarts: a message is in the composer, shown as unsent, or with the outbox, wherever the app stops.

mod device;

use akort_client::shadow::atlas::THREAD_COORDINATOR;
use akort_gpui::session::OutgoingPhase;
use gpui::{Modifiers, TestAppContext};
use tokio::sync::oneshot;

use crate::harness::*;
use crate::refusing_client::Fault;
use device::{App, Place, TEXT, Write};

fn click(app: &mut App, name: &'static str) {
    let bounds = app.h.vcx.debug_bounds(name);
    let at = bounds.unwrap_or_else(|| panic!("{name} is not drawn"));
    app.h.vcx.simulate_click(at.center(), Modifiers::none());
    app.h.vcx.run_until_parked();
}

fn is_submitting(app: &App) -> bool {
    app.h
        .session
        .read_with(&app.h.vcx, |s, cx| s.is_submitting(THREAD_COORDINATOR, cx))
}

fn shows_as_unsent(app: &App) -> bool {
    app.h.session.read_with(&app.h.vcx, |s, cx| {
        let mut rows = s.outgoing_in(THREAD_COORDINATOR);
        rows.any(|row| {
            let phase = s.outgoing_phase(row, cx);
            matches!(phase, OutgoingPhase::Failed(_) | OutgoingPhase::Unsent)
        })
    })
}

#[gpui::test]
fn a_quit_during_an_upload_keeps_the_message_and_names_the_file(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.h.vcx.simulate_input(TEXT);
    app.quote();
    app.upload();
    app.h.vcx.run_until_parked();
    assert!(app.files()[0].is_uploading());
    app.cx.quit();
    assert_eq!(app.place(TEXT), Some(Place::Composer));

    let mut app = app.restart();
    assert_eq!(app.draft(), TEXT);
    assert_eq!((app.quotes(), app.files().len()), (1, 0));
    let notices = app.read(|s| s.draft_notices(THREAD_COORDINATOR));
    assert_eq!(
        notices,
        ["`pasted-image.png` was not uploaded. Attach it again."]
    );
    assert!(app.h.vcx.debug_bounds("composer-draft-notices").is_some());

    // The numbers of a second session go on above those of the first, so storage still takes its drafts.
    app.h.vcx.simulate_input("!");
    app.save();
    let saved = app.device.state().drafts[THREAD_COORDINATOR].clone();
    assert_eq!(saved.text, format!("{TEXT}!"));
    app.stage();
    let notices = app.read(|s| s.draft_notices(THREAD_COORDINATOR));
    assert!(notices.is_empty(), "attached again");
}

#[gpui::test]
fn a_finished_upload_comes_back_as_a_chip_that_can_be_sent(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.h.vcx.simulate_input(TEXT);
    app.upload();
    app.wait_until_uploaded();
    let before = app.files().remove(0);
    app.save();

    let mut app = app.restart();
    let after = app.files().remove(0);
    assert_eq!((&after.name, &after.kind), (&before.name, &before.kind));
    assert!(after.is_uploaded() && after.bytes().is_empty());
    assert_eq!(after.artifact_ref(), before.artifact_ref());
    app.h.vcx.simulate_keystrokes("enter");
    app.wait_until_settled();
    assert_eq!(app.on_host(TEXT), 1);
    assert_eq!(app.read(|s| s.last_error.clone()), None);
    assert_eq!((app.files().len(), app.place(TEXT)), (0, None));
}

#[gpui::test]
fn a_receipt_leaves_the_same_text_typed_again_with_another_file(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let (release, held) = oneshot::channel();
    app.faults
        .next
        .lock()
        .unwrap()
        .push_back(Fault::HoldRequest(held));
    app.stage();
    app.send(TEXT);
    assert_eq!((app.draft().as_str(), app.files().len()), ("", 0));
    app.h.vcx.simulate_input(TEXT);
    app.stage();
    let faults = app.faults.clone();
    pump_until(&mut app.h, |_| !faults.sent.lock().unwrap().is_empty());
    release.send(()).expect("the request still waits");
    app.wait_until_settled();
    assert_eq!((app.draft().as_str(), app.files().len()), (TEXT, 1));
}

#[gpui::test]
fn a_message_that_cannot_be_saved_stays_in_the_composer_and_is_not_sent(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.quote();
    app.stage();
    app.device.refuse_next(Write::Begin);
    app.send(TEXT);
    app.pump();
    assert_eq!(app.draft(), TEXT);
    assert_eq!((app.quotes(), app.files().len()), (1, 1));
    assert!(app.files()[0].is_pending(), "nothing was uploaded");
    assert!(app.rows().is_empty() && app.faults.sent.lock().unwrap().is_empty());
    let error = app.read(|s| s.last_error.clone()).expect("the reason");
    assert!(error.contains("so it was not sent") && error.contains("disk full"));
    assert!(!is_submitting(&app));

    app.h.vcx.simulate_keystrokes("enter");
    app.wait_until_settled();
    assert_eq!(app.on_host(TEXT), 1);
    assert_eq!((app.quotes(), app.files().len()), (0, 0));
}

#[gpui::test]
fn nothing_leaves_the_composer_until_the_message_is_saved(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.quote();
    app.stage();
    let (started, release) = app.device.hold_next(Write::Begin);
    app.send(TEXT);
    app.wait_for_write(started);
    app.pump();
    assert!(app.read(|s| s.is_saving_message(THREAD_COORDINATOR)));
    assert_eq!(app.draft(), TEXT);
    assert_eq!((app.quotes(), app.files().len()), (1, 1));
    assert!(app.rows().is_empty() && app.faults.sent.lock().unwrap().is_empty());

    release.send(()).expect("the write still waits");
    app.h.vcx.run_until_parked();
    assert_eq!(app.rows(), [TEXT]);
    assert_eq!(app.draft(), "");
    assert_eq!((app.quotes(), app.files().len()), (0, 0));
    app.wait_until_settled();
    assert_eq!((app.on_host(TEXT), app.place(TEXT)), (1, None));
}

#[gpui::test]
fn a_message_the_outbox_cannot_record_goes_back_now_or_after_the_start(cx: &mut TestAppContext) {
    for is_end_refused in [false, true] {
        let mut app = App::open(&cx.new_app());
        app.device.refuse_next(Write::HandOver);
        if is_end_refused {
            app.device.refuse_next(Write::End);
        }
        app.send(TEXT);
        app.wait_for_error();
        assert!(app.faults.sent.lock().unwrap().is_empty());
        if is_end_refused {
            assert_eq!(app.draft(), "", "it is in one place only");
            assert!(shows_as_unsent(&app));
            assert_eq!(app.place(TEXT), Some(Place::Unsent));
        } else {
            assert_eq!((app.draft().as_str(), app.rows().len()), (TEXT, 0));
            assert_eq!(app.place(TEXT), Some(Place::Composer));
        }
        let app = app.restart();
        assert_eq!((app.draft().as_str(), app.rows().len()), (TEXT, 0));
        assert_eq!(app.place(TEXT), Some(Place::Composer));
    }
}

#[gpui::test]
fn a_stop_right_after_saving_brings_the_message_back(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.quote();
    let (started, _release) = app.device.hold_next(Write::Body);
    app.send(TEXT);
    app.wait_for_write(started);
    assert_eq!(app.place(TEXT), Some(Place::Unsent));

    let mut app = app.restart();
    assert_eq!((app.draft().as_str(), app.quotes()), (TEXT, 1));
    assert!(app.rows().is_empty());
    assert_eq!(app.place(TEXT), Some(Place::Composer));
    assert_eq!(app.on_host(TEXT), 0);
}

#[gpui::test]
fn a_stop_after_the_hand_over_or_the_answer_sends_once_and_shows_nothing_unsent(
    cx: &mut TestAppContext,
) {
    for is_answered in [false, true] {
        let mut app = App::open(&cx.new_app());
        let (_release, held) = oneshot::channel();
        if is_answered {
            app.device.refuse_next(Write::Settle);
        } else {
            let fault = Fault::HoldRequest(held);
            app.faults.next.lock().unwrap().push_back(fault);
        }
        app.send(TEXT);
        let faults = app.faults.clone();
        pump_until(&mut app.h, |_| !faults.sent.lock().unwrap().is_empty());
        if is_answered {
            pump_until(&mut app.h, |s| {
                let queue = s.snapshot.queue_view(THREAD_COORDINATOR);
                queue.iter().any(|item| item.text.as_deref() == Some(TEXT))
            });
            app.pump();
        }
        assert_eq!(app.place(TEXT), Some(Place::Outbox));

        let mut app = app.restart();
        pump_until(&mut app.h, |s| {
            let queue = s.snapshot.queue_view(THREAD_COORDINATOR);
            queue.iter().any(|item| item.text.as_deref() == Some(TEXT))
        });
        assert_eq!(app.on_host(TEXT), 1, "answered: {is_answered}");
        assert_eq!((app.draft().as_str(), app.rows().len()), ("", 0));
        assert_eq!(app.place(TEXT), None);
    }
}

#[gpui::test]
fn a_refused_message_goes_back_or_waits_as_unsent_and_a_start_changes_nothing(
    cx: &mut TestAppContext,
) {
    for typed in ["", "Newer"] {
        let mut app = App::open(&cx.new_app());
        let refusal = Fault::reject_invalid();
        app.faults.next.lock().unwrap().push_back(refusal);
        app.send(TEXT);
        app.h.vcx.simulate_input(typed);
        app.wait_for_error();
        app.save();
        for is_restarted in [false, true] {
            if is_restarted {
                app = app.restart();
            }
            if typed.is_empty() {
                assert_eq!((app.draft().as_str(), app.rows().len()), (TEXT, 0));
                assert_eq!(app.place(TEXT), Some(Place::Composer));
            } else {
                assert_eq!(app.draft(), typed);
                assert!(shows_as_unsent(&app), "restarted: {is_restarted}");
                assert_eq!(app.place(TEXT), Some(Place::Unsent));
            }
        }
        if typed.is_empty() {
            continue;
        }
        click(&mut app, "outgoing-put-back");
        assert_eq!(app.draft(), format!("{typed}\n\n{TEXT}"));
        assert_eq!(app.place(TEXT), Some(Place::Composer));
        assert!(app.rows().is_empty());
    }
}

#[gpui::test]
fn a_dismissed_message_is_gone_after_the_start_and_a_refused_dismissal_keeps_it(
    cx: &mut TestAppContext,
) {
    let mut app = App::open(cx);
    let refusal = Fault::reject_invalid();
    app.faults.next.lock().unwrap().push_back(refusal);
    app.send(TEXT);
    app.h.vcx.simulate_input("Newer");
    app.wait_for_error();
    app.save();

    let mut app = app.restart();
    app.device.refuse_next(Write::End);
    click(&mut app, "outgoing-dismiss");
    assert!(shows_as_unsent(&app));
    assert_eq!(app.place(TEXT), Some(Place::Unsent));
    app.h.session.update(&mut app.h.vcx, |s, _| {
        s.clear_last_error();
        s.clear_toasts_for_test();
    });
    app.h.vcx.update(|window, _| window.refresh());
    app.h.vcx.run_until_parked();
    click(&mut app, "outgoing-dismiss");
    assert!(app.rows().is_empty());
    assert_eq!((app.place(TEXT), app.draft().as_str()), (None, "Newer"));
}

/// Sends `TEXT`, types while it is saved, and returns the app once it was sent.
fn type_while_saving(cx: &TestAppContext, act: impl FnOnce(&mut App)) -> App {
    let mut app = App::open(&cx.new_app());
    let (started, release) = app.device.hold_next(Write::Begin);
    app.send(TEXT);
    app.wait_for_write(started);
    act(&mut app);
    release.send(()).expect("the write still waits");
    app.h.vcx.run_until_parked();
    app.wait_until_settled();
    assert_eq!(app.on_host(TEXT), 1);
    app.save();
    app
}

#[gpui::test]
fn text_typed_while_the_message_is_saved_stays_without_the_sent_part(cx: &mut TestAppContext) {
    let mut app = type_while_saving(cx, |app| app.h.vcx.simulate_input(" and more"));
    assert_eq!(app.draft(), " and more");
    let stored = |app: &App| app.device.state().drafts[THREAD_COORDINATOR].text.clone();
    assert_eq!(stored(&app), " and more");
    app.h.vcx.simulate_input("!");
    assert_eq!(app.draft(), " and more!", "the input shows the same");
    assert_eq!(app.restart().draft(), " and more");
}

#[gpui::test]
fn the_same_words_typed_again_while_the_message_is_saved_stay(cx: &mut TestAppContext) {
    let select_all = if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    };
    let app = type_while_saving(cx, |app| {
        app.h.vcx.simulate_keystrokes(select_all);
        app.h.vcx.simulate_keystrokes("backspace");
        assert_eq!(app.draft(), "");
        app.h.vcx.simulate_input(TEXT);
    });
    assert_eq!(app.draft(), TEXT);
    let is_told = app.read(|s| {
        let mut toasts = s.toasts.iter();
        toasts.any(|toast| toast.title.contains("so it is still here"))
    });
    assert!(is_told);
    assert_eq!(app.place(TEXT), Some(Place::Composer));
}

#[gpui::test]
fn a_quote_and_a_file_added_while_the_message_is_saved_stay(cx: &mut TestAppContext) {
    let mut app = type_while_saving(cx, |app| {
        app.quote();
        app.stage();
    });
    assert_eq!(app.draft(), "");
    assert_eq!((app.quotes(), app.files().len()), (1, 1));
}
