//! Answers that come late, or to another command.

use std::task::Poll;

use super::*;
use crate::events::Events;

/// Where the second command is when the first one's receipt arrives.
#[derive(Debug, Clone, Copy, PartialEq)]
enum At {
    BeforeSubmit,
    Shown,
    Submitted,
    AskedAgain,
    Dismissed,
}

/// F364: the receipt names the id and not the command, and the second command came under a used id.
#[tokio::test(start_paused = true)]
async fn a_late_receipt_of_another_command_never_takes_the_text() {
    use v1::ReceiptPhase::{Accepted, Completed, Failed};
    let mut variants = 0;
    for late in [Accepted, Completed, Failed] {
        for at in [
            At::BeforeSubmit,
            At::Shown,
            At::Submitted,
            At::AskedAgain,
            At::Dismissed,
        ] {
            let case = format!("{at:?} {late:?}");
            let rig = Streamed::start().await;
            let (id, first) = message(&rig.store).await;
            within(rig.store.submit(first.clone())).await.unwrap();
            within(rig.store.dismiss(&id)).await.unwrap();
            let held = held_message(&id);
            within(rig.store.begin_send(held.clone())).await.unwrap();
            let before = rig.calls();
            let mut second = first;
            if let Command::Send(send) = &mut second {
                send.fresh_context = true;
            }
            let arrives = async |now: At| {
                if now == at {
                    rig.push(receipt(&id, late)).await;
                }
            };
            arrives(At::BeforeSubmit).await;
            // If the second one went out after all, its call would hang.
            let call = rig.client.hold_next_call("send");
            let sending = rig.store.submit(second.clone());
            arrives(At::Shown).await;
            let sending = tokio::spawn(sending);
            settle_down().await;
            arrives(At::Submitted).await;
            let again = tokio::spawn(rig.store.submit(second));
            settle_down().await;
            arrives(At::AskedAgain).await;
            let is_kept = |when: &str| {
                let text = rig.storage.state().sending.get(&id).cloned();
                assert_eq!(text, Some(held.clone()), "{when} {case}");
            };
            is_kept("after the receipt");
            within(rig.store.dismiss(&id)).await.unwrap();
            arrives(At::Dismissed).await;
            drop(call);
            for answer in [sending, again] {
                let answer = within(answer).await.unwrap().unwrap();
                let code = answer.issue.and_then(|issue| issue.code);
                let conflict = v1::IssueCode::IdempotencyConflict as i32;
                assert_eq!(code, Some(conflict), "{case}");
            }
            is_kept("at the end");
            assert_eq!(rig.calls(), before, "the host is not asked: {case}");
            variants += 1;
        }
    }
    println!("variants: {variants}");
    assert_eq!(variants, 15);
}

/// A lookup for an id without an owner takes nothing from the one that came meanwhile.
#[tokio::test(start_paused = true)]
async fn a_lookup_without_an_owner_takes_nothing_off_the_device() {
    let rig = Streamed::start().await;
    let (id, command) = message(&rig.store).await;
    // The id was used elsewhere before, so the host has a receipt of it.
    let elsewhere = open(&rig.client, &TestStorage::new());
    within(elsewhere.submit(command.clone())).await.unwrap();
    let held = held_message(&id);
    within(rig.store.begin_send(held.clone())).await.unwrap();
    let silent = |_| -> Rpc<v1::Receipt> { Box::pin(std::future::pending()) };
    rig.hooked.hooks.send.set(silent);
    let mut lookup = rig.client.pause_next_reply("get_receipt");
    let looking = tokio::spawn(rig.store.reconcile_request(&id));
    within(lookup.arrived()).await;
    let sending = tokio::spawn(rig.store.submit(command));
    in_phase(&rig.store, &id, SentPhase::Sending).await;
    lookup.release();
    settle_down().await;
    assert!(!looking.is_finished() && !sending.is_finished());
    let local = rig.storage.state();
    assert!(local.intents.contains_key(&id));
    assert_eq!(local.handed_over.get(&id), Some(&held));
}

/// The stream answers a lost call while the lookup for it still hangs: everybody is told at once, and what the lookup
/// says later changes nothing.
#[tokio::test(start_paused = true)]
async fn the_stream_settles_a_command_during_its_lookup() {
    let mut variants = 0;
    for is_restored in [false, true] {
        let rig = Streamed::start().await;
        let (id, command) = message(&rig.store).await;
        within(rig.store.begin_send(held_message(&id)))
            .await
            .unwrap();
        rig.client.lose_next_reply("send");
        let (waiting, mut lookup) = if is_restored {
            let before = open(&rig.client, &rig.storage);
            rig.client.fail_next_call("get_receipt");
            within(before.submit(command)).await.unwrap_err();
            drop(before);
            let lookup = rig.client.pause_next_reply("get_receipt");
            let restoring = rig.store.restore_outbox();
            let restoring = async move { Ok(restoring.await?.remove(0)) };
            (tokio::spawn(restoring), lookup)
        } else {
            let lookup = rig.client.pause_next_reply("get_receipt");
            (tokio::spawn(rig.store.submit(command)), lookup)
        };
        within(lookup.arrived()).await;
        let asked_at = tokio::time::Instant::now();
        rig.push(receipt(&id, v1::ReceiptPhase::Completed)).await;
        let cleaned = Step::Cleaned(id.clone());
        rig.storage.wait_for(|s| s.contains(&cleaned)).await;
        let answer: v1::Receipt = within(waiting).await.unwrap().unwrap();
        assert_eq!(answer, receipt(&id, v1::ReceiptPhase::Completed));
        assert!(rig.storage.state().handed_over.is_empty());
        assert!(asked_at.elapsed() < Duration::from_secs(1));
        let known = || (rig.calls(), rig.store.snapshot().receipts.clone());
        let before = known();
        drop(lookup);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(known(), before);
        variants += 1;
    }
    println!("variants: {variants}");
    assert_eq!(variants, 2);
}

/// Accepted by the stream, then refused by it, and only then comes the older acceptance as the reply to the call.
#[tokio::test(start_paused = true)]
async fn a_refusal_during_the_cleaning_is_what_the_caller_hears() {
    use v1::ReceiptPhase::{Accepted, Failed};
    let mut variants = 0;
    for is_cleaned_first in [false, true] {
        let rig = Streamed::start().await;
        let (id, command) = message(&rig.store).await;
        rig.reply(Ok(receipt(&id, Accepted)));
        let mut reply = rig.client.pause_next_reply("send");
        let (cleaning, go) = rig.storage.hold_next(Write::Cleanup);
        let sending = tokio::spawn(rig.store.submit(command));
        within(reply.arrived()).await;
        rig.push(receipt(&id, Accepted)).await;
        within(cleaning).await.unwrap();
        // Letting go of it lets the cleaning end.
        let go = (!is_cleaned_first).then_some(go);
        settle_down().await;
        rig.push(receipt(&id, Failed)).await;
        drop(go);
        settle_down().await;
        reply.release();
        let answer = within(sending).await.unwrap().unwrap();
        assert_eq!(phase(&answer), Failed, "cleaned first: {is_cleaned_first}");
        let sent = rig.store.sent(&id).unwrap();
        assert!(matches!(sent.phase, SentPhase::Refused(_)));
        variants += 1;
    }
    println!("variants: {variants}");
    assert_eq!(variants, 2);
}

/// The stream has said that the host has it, so an error of the call itself is no refusal any more.
#[tokio::test(start_paused = true)]
async fn an_error_after_the_acceptance_refuses_nothing() {
    let rig = Streamed::start().await;
    let (id, command) = message(&rig.store).await;
    rig.reply(Err(ClientError::Unauthorized("no".into())));
    let mut reply = rig.client.pause_next_reply("send");
    let (cleaning, go) = rig.storage.hold_next(Write::Cleanup);
    let sending = tokio::spawn(rig.store.submit(command));
    within(reply.arrived()).await;
    let accepted = receipt(&id, v1::ReceiptPhase::Accepted);
    rig.push(accepted.clone()).await;
    within(cleaning).await.unwrap();
    reply.release();
    settle_down().await;
    drop(go);
    assert_eq!(within(sending).await.unwrap(), Ok(accepted));
    assert_eq!(rig.store.sent(&id).unwrap().phase, SentPhase::Accepted);
}

/// Only its withdrawal may take the place of an open preview.
#[tokio::test(start_paused = true)]
async fn a_preview_of_another_folder_is_another_command() {
    let rig = Streamed::start().await;
    let preview = |kind: &str, folder: &str, id: &str| {
        let mut meta = meta(target(), 0);
        meta.as_mut().unwrap().client_request_id = id.to_owned();
        Command::PreviewImport(v1::PreviewImportRequest {
            meta,
            source_ref: Some(v1::Ref {
                kind: kind.to_owned(),
                id: folder.to_owned(),
                ..Default::default()
            }),
        })
    };
    let id = akort_proto::new_request_id();
    rig.client.fail_next_call("preview_import");
    rig.client.fail_next_call("get_receipt");
    let one = within(rig.store.submit(preview("folder", "/one", &id))).await;
    one.unwrap_err();
    let other = within(rig.store.submit(preview("folder", "/two", &id))).await;
    let code = other.unwrap().issue.and_then(|issue| issue.code);
    assert_eq!(code, Some(v1::IssueCode::IdempotencyConflict as i32));
    let kept = rig.store.sent(&id).unwrap();
    assert_eq!(*kept.command, preview("folder", "/one", &id));
    assert_eq!(rig.client.calls("preview_import"), 1);

    let _ = within(rig.store.submit(preview("withdrawn", "withdrawn", &id))).await;
    assert_eq!(rig.client.calls("preview_import"), 2);
    // Settled: the id stays that of the original, whichever of the two the host took.
    within(rig.store.dismiss(&id)).await.unwrap();
    let known = rig.store.snapshot().receipts[&id].clone();
    let original = within(rig.store.submit(preview("folder", "/one", &id))).await;
    assert_eq!(original, Ok(known));
    let withdrawal = within(rig.store.submit(preview("withdrawn", "withdrawn", &id))).await;
    let code = withdrawal.unwrap().issue.and_then(|issue| issue.code);
    assert_eq!(code, Some(v1::IssueCode::IdempotencyConflict as i32));
}

/// A receipt that came after a restart has no command here to compare with, so nobody knows whose it is.
#[tokio::test(start_paused = true)]
async fn a_known_receipt_without_its_command_answers_unknown() {
    let rig = Streamed::start().await;
    let (id, command) = message(&rig.store).await;
    let elsewhere = open(&rig.client, &TestStorage::new());
    within(elsewhere.submit(command.clone())).await.unwrap();
    let held = held_message(&id);
    within(rig.store.begin_send(held.clone())).await.unwrap();
    rig.push(receipt(&id, v1::ReceiptPhase::Completed)).await;
    let error = within(rig.store.submit(command)).await.unwrap_err();
    assert!(error.is_transport(), "{error}");
    assert_eq!(rig.calls(), (1, 0));
    assert!(within(rig.store.retry(&id)).await.is_err());
    // Who asks what the host says still gets it.
    within(rig.store.reconcile_request(&id)).await.unwrap();
    assert_eq!(rig.calls().0, 1);
    assert_eq!(rig.storage.state().sending.get(&id), Some(&held));
    assert!(rig.store.snapshot().pending.is_empty());
}

/// Dismissed after `submit` has shown it and before anybody polls that future.
#[tokio::test(start_paused = true)]
async fn a_command_dismissed_before_its_first_step_is_never_sent() {
    let rig = Streamed::start().await;
    let (id, command) = message(&rig.store).await;
    let held = held_message(&id);
    within(rig.store.begin_send(held.clone())).await.unwrap();
    let sending = rig.store.submit(command);
    assert!(rig.store.snapshot().pending.contains_key(&id));
    within(rig.store.dismiss(&id)).await.unwrap();
    assert!(rig.store.snapshot().pending.is_empty());
    within(sending).await.unwrap_err();
    assert_eq!(rig.calls(), (0, 0));
    assert!(!rig.storage.steps().contains(&Step::Recorded(id.clone())));
    assert_eq!(rig.storage.state().sending.get(&id), Some(&held));
}

/// The close comes while the lookup hangs. Nothing goes out any more, and the next start follows the command up.
#[tokio::test(start_paused = true)]
async fn a_lookup_that_ends_after_the_close_sends_nothing_until_the_next_start() {
    let rig = Streamed::start().await;
    let (id, command) = message(&rig.store).await;
    rig.client.fail_next_call("send");
    rig.client.fail_next_call("get_receipt");
    within(rig.store.submit(command)).await.unwrap_err();
    let mut lookup = rig.client.pause_next_reply("get_receipt");
    within(lookup.arrived()).await;
    rig.store.close();
    // Who asks now does not wait for the lookup.
    let asked = within(rig.store.reconcile_request(&id)).await;
    asked.unwrap_err();
    lookup.release();
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(rig.calls(), (1, 2));
    assert!(rig.storage.state().intents.contains_key(&id));

    let next = open(&rig.client, &rig.storage);
    within(next.restore_outbox()).await.unwrap();
    assert_eq!(rig.calls(), (2, 3));
    assert!(rig.storage.state().intents.is_empty());
}

/// The close comes between the decision to send and the call itself.
#[tokio::test(start_paused = true)]
async fn a_call_that_has_not_begun_at_the_close_never_does() {
    let rig = Streamed::start().await;
    let (id, command) = message(&rig.store).await;
    let sending = tokio::spawn(rig.store.submit(command));
    let (store, client, sent) = (rig.store.clone(), rig.client.clone(), id.clone());
    // Awake all the time, it has its turn between the task that decides and the call that it spawns.
    let closing = tokio::spawn(std::future::poll_fn(move |cx| {
        cx.waker().wake_by_ref();
        if store.sent(&sent).is_none() {
            return Poll::Pending;
        }
        store.close();
        Poll::Ready(client.calls("send"))
    }));
    let begun = within(closing).await.unwrap();
    assert_eq!(begun, 0, "the call is decided and has not begun");
    assert!(within(sending).await.unwrap().unwrap_err().is_transport());
    assert_eq!(rig.calls(), (0, 0));
    assert!(rig.storage.state().intents.contains_key(&id));
}

/// Lookups that fail are repeated on a timer. The log tells where a row of them begins and ends, and only in fixed words:
/// the text of an error comes from the host and may hold anything.
#[tokio::test(start_paused = true)]
async fn failed_lookups_are_logged_once_for_each_row() {
    let events = Events::default();
    let _recording = events.record();
    let rig = Streamed::start().await;
    let (id, command) = message(&rig.store).await;
    let began = "a receipt could not be looked up";
    let failed = [
        ("client_request_id", id.as_str()),
        ("code", "receipt_lookup_failed"),
        ("is_permanent", "false"),
        ("is_transport", "true"),
        ("message", began),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()));
    rig.client.fail_next_call("send");
    rig.client.fail_next_call("get_receipt");
    // Who waits still gets the whole error.
    let error = within(rig.store.submit(command)).await.unwrap_err();
    assert!(error.to_string().contains("connection lost"), "{error}");
    assert_eq!(events.only(began), failed.clone().into());
    for _ in 0..2 {
        rig.client.fail_next_call("get_receipt");
        let asked = within(rig.store.reconcile_request(&id)).await;
        asked.unwrap_err();
    }
    assert_eq!((rig.calls(), events.count(began)), ((1, 3), 1));
    let over = "the failed lookups of a command are over";
    assert_eq!(events.count(over), 0);
    within(rig.store.reconcile_request(&id)).await.unwrap();
    let ended = events.only(over);
    assert_eq!(ended["code"], "receipt_lookup_over");
    assert_eq!((&ended["client_request_id"], ended.len()), (&id, 3));
    assert_eq!(events.only(began), failed.into());
}
