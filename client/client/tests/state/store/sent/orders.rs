//! The events of a sent command in every order, each order checked against the rules of its owner.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Event {
    /// The call ends: with its reply, or without one.
    Call,
    /// The lookup that runs gets its answer.
    Look,
    Pause,
    /// A person presses Retry.
    Ask,
    /// The event stream brings the host's acceptance, or its refusal.
    Accept,
    Refuse,
    Dismiss,
    Close,
}

use Event::{Accept, Ask, Call, Close, Dismiss, Look, Pause, Refuse};
const EVENTS: [Event; 8] = [Call, Look, Pause, Ask, Accept, Refuse, Dismiss, Close];

#[derive(Debug, Clone, Copy)]
struct World {
    /// The host has the command before the first event; otherwise the call is still on its way.
    is_committed: bool,
    is_reply_lost: bool,
    /// The same message went out twice, as two payloads. The host took the first, so the call that hangs ends in a conflict.
    is_sent_twice: bool,
}

struct Asked {
    answer: Submitting,
    /// The host had refused the command before this was answered.
    hears_refusal: bool,
}

impl Asked {
    fn new(answer: Rpc<v1::Receipt>) -> Self {
        Self {
            answer: tokio::spawn(answer),
            hears_refusal: false,
        }
    }
}

struct Play {
    rig: Streamed,
    id: String,
    call: Option<PausedReply>,
    look: Option<PausedReply>,
    asked: Vec<Asked>,
}

impl Play {
    /// The command is saved, and its call hangs.
    async fn start(world: World) -> Self {
        let rig = Streamed::start().await;
        let (id, command) = message(&rig.store).await;
        let held = held_message(&id);
        within(rig.store.begin_send(held)).await.unwrap();
        // The first answer of this host is not its last word.
        let (host, is_lost) = (rig.host.clone(), Mutex::new(world.is_reply_lost));
        rig.hooked.hooks.send.set(move |request| {
            let is_lost = std::mem::take(&mut *is_lost.lock());
            let reply = (!is_lost || world.is_committed).then(|| host.send(request));
            Box::pin(async move {
                let lost = || ClientError::Transport("lost".into());
                let receipt = reply.ok_or_else(lost)?.await?;
                if phase(&receipt) == v1::ReceiptPhase::Rejected {
                    return Ok(receipt);
                }
                let accepted = v1::Receipt {
                    phase: Some(v1::ReceiptPhase::Accepted as i32),
                    committed_at: None,
                    ..receipt
                };
                (!is_lost).then_some(accepted).ok_or_else(lost)
            })
        });
        let mut asked = Vec::new();
        let mut first = None;
        if world.is_sent_twice {
            let mut payload = command.clone();
            if let Command::Send(send) = &mut payload {
                send.delivery_mode = Some(v1::SendDeliveryMode::Auto as i32);
            }
            let mut call = rig.client.hold_next_call("send");
            asked.push(Asked::new(rig.store.submit(payload)));
            within(call.arrived()).await;
            first = Some(call);
        }
        let mut call = match world.is_committed && !world.is_sent_twice {
            true => rig.client.pause_next_reply("send"),
            false => rig.client.hold_next_call("send"),
        };
        asked.push(Asked::new(rig.store.submit(command)));
        within(call.arrived()).await;
        let row = rig.store.snapshot().pending[&id].phase;
        assert!(row == PendingPhase::Sending || world.is_sent_twice);
        // The first of two arrives at the host before the second.
        drop(first);
        settle_down().await;
        let (call, look) = (Some(call), Some(rig.client.pause_next_reply("get_receipt")));
        Self {
            rig,
            id,
            call,
            look,
            asked,
        }
    }

    async fn apply(&mut self, event: Event, is_refused: bool) {
        let store = &self.rig.store;
        let told = |phase| receipt(&self.id, phase);
        match event {
            Call => self.call = None,
            Look => self.look = Some(self.rig.client.pause_next_reply("get_receipt")),
            Pause => tokio::time::sleep(Duration::from_secs(3)).await,
            Ask => self.asked.push(Asked {
                answer: tokio::spawn(store.retry(&self.id)),
                hears_refusal: is_refused,
            }),
            Accept => self.rig.push(told(v1::ReceiptPhase::Accepted)).await,
            Refuse => {
                for asked in &mut self.asked {
                    asked.hears_refusal = !asked.answer.is_finished();
                }
                self.rig.push(told(v1::ReceiptPhase::Failed)).await;
            }
            Dismiss => drop(tokio::spawn(store.dismiss(&self.id))),
            Close => store.close(),
        }
        settle_down().await;
    }
}

/// Plays `order`, lets everything still on its way arrive, and checks what the owner may never do.
async fn play(world: World, order: &[Event]) {
    let case = format!("{world:?} {order:?}");
    let mut play = Play::start(world).await;
    let (mut sends_at_dismiss, mut calls_at_close) = (None, None);
    for (at, event) in order.iter().enumerate() {
        play.apply(*event, order[..at].contains(&Refuse)).await;
        match event {
            Dismiss => sends_at_dismiss = Some(play.rig.calls().0),
            Close => calls_at_close = Some(play.rig.calls()),
            _ => {}
        }
        if calls_at_close.is_some() && play.call.is_none() {
            let is_told = play.asked.iter().all(|asked| asked.answer.is_finished());
            assert!(is_told, "waits for a lookup after the close: {case}");
        }
    }
    (play.call, play.look) = (None, None);
    settle_down().await;
    tokio::time::sleep(Duration::from_secs(200)).await;
    settle_down().await;

    let (sends, lookups) = play.rig.calls();
    let repeats = if world.is_committed { 0 } else { lookups };
    let most = 1 + repeats + usize::from(world.is_sent_twice);
    assert!(sends <= most, "sent again without an absence: {case}");
    assert!(play.rig.controls.dispatch_count("send") <= 1, "{case}");
    if let Some(before) = sends_at_dismiss {
        assert_eq!(sends, before, "sent after a dismissal: {case}");
        assert_eq!(play.rig.store.sent(&play.id), None, "{case}");
    }
    if let Some(before) = calls_at_close {
        assert_eq!((sends, lookups), before, "a call after the close: {case}");
    }
    let local = play.rig.storage.state();
    let is_text_here =
        local.sending.contains_key(&play.id) || local.handed_over.contains_key(&play.id);
    let is_answered = play.rig.store.snapshot().receipts.contains_key(&play.id);
    assert!(
        is_text_here || is_answered,
        "an unsent text is lost: {case}"
    );
    if order.contains(&Refuse) {
        let phase = play.rig.store.sent(&play.id).map(|sent| sent.phase);
        let may_be_gone = order.contains(&Dismiss) || order.contains(&Look);
        let is_shown = matches!(phase, Some(SentPhase::Refused(_)));
        let is_gone = phase.is_none() && may_be_gone;
        assert!(
            is_shown || is_gone,
            "a refusal is not shown: {phase:?} {case}"
        );
        assert!(
            order[0] != Refuse || is_text_here,
            "a refused text is lost: {case}"
        );
    }
    for asked in play.asked {
        assert!(asked.answer.is_finished(), "somebody still waits: {case}");
        let answer = asked.answer.await.unwrap();
        let told = answer.as_ref().ok().map(phase);
        let is_rejected = told == Some(v1::ReceiptPhase::Rejected);
        assert!(!is_rejected, "told the conflict: {answer:?} {case}");
        let is_accepted = told.is_some_and(|told| told != v1::ReceiptPhase::Failed);
        let is_wrong = asked.hears_refusal && is_accepted;
        assert!(!is_wrong, "told an acceptance after the refusal: {case}");
    }
}

/// All ordered pairs and triples of `events`.
fn orders<T: Copy + PartialEq>(events: &[T]) -> Vec<Vec<T>> {
    let mut orders = Vec::new();
    for a in events {
        for b in events.iter().filter(|b| *b != a) {
            orders.push(vec![*a, *b]);
            let third = events.iter().filter(|c| *c != a && *c != b);
            orders.extend(third.map(|c| vec![*a, *b, *c]));
        }
    }
    orders
}

#[tokio::test(start_paused = true)]
async fn every_order_of_events_keeps_the_rules() {
    let mut variants = 0;
    let world = |is_committed, is_reply_lost, is_sent_twice| World {
        is_committed,
        is_reply_lost,
        is_sent_twice,
    };
    let worlds = [
        world(true, true, false),
        world(true, false, false),
        world(false, true, false),
        world(false, false, false),
        world(true, false, true),
    ];
    for world in worlds {
        for order in orders(&EVENTS) {
            // The stream can't answer a command that the host never got.
            let is_told = order.iter().any(|e| matches!(e, Accept | Refuse));
            if world.is_committed || !is_told {
                play(world, &order).await;
                variants += 1;
            }
        }
    }
    println!("variants: {variants}");
    assert_eq!(variants, 1476);
}

/// While its text still uploads a message is only shown; whatever comes before the end of the upload ends it there.
#[tokio::test(start_paused = true)]
async fn a_message_that_ends_during_its_upload_is_never_sent() {
    let mut variants = 0;
    for order in orders(&["upload", "dismiss", "close"]) {
        let (host, controls) = shadow();
        let (client, storage) = (FaultClient::wrap(host), TestStorage::new());
        let store = open(&client, &storage);
        let mut upload = client.pause_next_reply("stage_batch");
        let sending = tokio::spawn(store.queue_message(THREAD_COORDINATOR, "Check the links"));
        within(upload.arrived()).await;
        let is_ours = |row: &&PendingCommand| row.method == "send";
        let row = store.snapshot().pending.values().find(is_ours).cloned();
        let id = row.expect("it is shown").client_request_id;
        let mut upload = Some(upload);
        for event in &order {
            match *event {
                "upload" => upload = None,
                "dismiss" => within(store.dismiss(&id)).await.unwrap(),
                _ => store.close(),
            }
            settle_down().await;
        }
        drop(upload);
        let answer = within(sending).await.unwrap();
        let is_sent = order[0] == "upload";
        assert_eq!(answer.is_ok(), is_sent, "{order:?}");
        let sends = (client.calls("send"), controls.dispatch_count("send"));
        assert_eq!(
            sends,
            (usize::from(is_sent), u64::from(is_sent)),
            "{order:?}"
        );
        let snapshot = store.snapshot();
        assert!(is_sent || !snapshot.pending.contains_key(&id), "{order:?}");
        let saved = Step::Recorded(id);
        assert_eq!(storage.steps().contains(&saved), is_sent, "{order:?}");
        variants += 1;
    }
    println!("variants: {variants}");
    assert_eq!(variants, 12);
}
