//! What a card holds, how its answer reaches the ask, and what happens when it cannot be written.

use std::future::poll_fn;
use std::sync::Mutex;
use std::task::Poll;

use super::*;
use crate::permissions::preview::PREVIEW_BYTES;

#[tokio::test]
async fn an_allowed_ask_is_released_alone_and_starts_no_turn() {
    let rig = Rig::asking("permit-once").await;
    let sends = rig.queued_sends().await;
    let ticket = rig.waiting(bash("first")).await;
    assert_eq!(rig.state(), Some(AgentState::NeedsYou));
    rig.decide(ApprovalDecision::AllowOnce).await;
    assert_eq!(verdict(ticket).await, Verdict::Allow);
    assert_eq!(rig.state(), Some(AgentState::Running));
    assert_eq!(rig.queued_sends().await, sends, "no extra turn");
    let inbox = |state: &crate::state::DaemonState| state.internal.agents[AGENT].system_inbox.len();
    assert_eq!(rig.daemon.read(inbox), 0, "and no notice");

    drop(rig.waiting(bash("second")).await);
    assert_eq!(rig.open_cards(), 1, "the next ask needs its own answer");
}

#[tokio::test]
async fn the_card_is_blocking_and_addressed_to_the_environment() {
    let rig = Rig::asking("permit-card").await;
    drop(rig.waiting(bash("first")).await);
    let cards = rig.cards();
    let [card] = &cards[..] else {
        panic!("one card");
    };
    assert!(card.blocking);
    assert_eq!(card.source_id, AGENT);
    assert_eq!(card.source_mission_id.as_deref(), Some(MISSION));
    let route = card.route_ref.as_ref().expect("route");
    assert_eq!(route.kind, "environments");
    let Some(v1::owner_request::Body::Approval(body)) = &card.body else {
        panic!("an approval: {:?}", card.body);
    };
    assert_eq!(body.summary, "Allow Bash?");
    assert_eq!(body.command_preview.as_deref(), Some("cargo test"));
    assert_eq!(body.payload_preview, None);
}

#[tokio::test]
async fn a_repeated_ask_finds_its_card_and_its_answer() {
    let rig = Rig::asking("permit-repeat").await;
    let first = rig.waiting(bash("same")).await;
    let again = rig.waiting(bash("same")).await;
    assert_eq!(rig.cards().len(), 1);
    rig.decide(ApprovalDecision::AllowOnce).await;
    assert_eq!(verdict(first).await, Verdict::Allow);
    assert_eq!(verdict(again).await, Verdict::Allow);
    // As after a crash between the owner's answer and the reply.
    assert_eq!(rig.decided(bash("same")).await, Verdict::Allow);
    assert_eq!(rig.cards().len(), 1);
}

#[tokio::test]
async fn the_owners_words_are_the_reason_of_a_denial() {
    let rig = Rig::asking("permit-words").await;
    let ticket = rig.waiting(bash("first")).await;
    let words = v1::Ref {
        kind: "custom_answer".into(),
        id: "Use the staging host".into(),
        ..Default::default()
    };
    rig.answer(Answer::CustomRef(words)).await;
    assert_eq!(verdict(ticket).await, rules::deny("Use the staging host"));
}

#[tokio::test]
async fn an_answer_nobody_can_read_is_no_denial() {
    let rig = Rig::asking("permit-unreadable").await;
    let ticket = rig.waiting(bash("first")).await;
    let staged = v1::Ref {
        kind: "staged_batch".into(),
        id: "batch-1".into(),
        ..Default::default()
    };
    let refused = rig.try_answer(Answer::CustomRef(staged)).await;
    assert_eq!(refused, Err(Some(v1::IssueCode::InvalidArgument)));
    assert_eq!(rig.open_cards(), 1, "the owner can still answer");
    rig.decide(ApprovalDecision::AllowOnce).await;
    assert_eq!(verdict(ticket).await, Verdict::Allow);
}

/// More commits than the event channel holds, so the one with the answer is gone when the ticket looks.
#[tokio::test]
async fn a_lagged_waiter_still_sees_the_answer() {
    const FANOUT: usize = 1024;
    let rig = Rig::asking("permit-lagged").await;
    let mut waiting = rig.waiting(bash("first")).await.verdict();
    let pending = poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx).is_pending())).await;
    assert!(pending, "nobody answered yet");
    rig.decide(ApprovalDecision::AllowOnce).await;
    for _ in 0..=FANOUT {
        rig.tx(|tx| {
            let mut mission = tx.get::<v1::Mission>(MISSION).cloned().expect("mission");
            crate::mission::bump(&mut mission.r#ref);
            tx.put(mission);
            Ok(())
        })
        .await;
    }
    let verdict = tokio::time::timeout(WAIT, waiting).await;
    assert_eq!(verdict.expect("the ticket ended"), Verdict::Allow);
}

#[tokio::test]
async fn an_unwritable_card_denies_the_ask_and_is_logged() {
    let rig = Rig::asking("permit-unwritable").await;
    rig.tx(|tx| {
        let trigger = "CREATE TRIGGER fail_cards BEFORE INSERT ON entities \
             WHEN NEW.kind = 'requests' BEGIN SELECT RAISE(ABORT, 'injected card fault'); END;";
        tx.sql.execute_batch(trigger).expect("trigger");
        Ok(())
    })
    .await;
    let log = Errors::default();
    // With one live dispatcher, a parallel test without a subscriber could cache the callsite as disabled.
    let _second = tracing::Dispatch::new(log.clone());
    let refused = {
        let _guard = tracing::subscriber::set_default(log.clone());
        rig.decided(bash("first")).await
    };
    assert_eq!(refused, rules::deny(NOT_RECORDED));
    let logged = log.0.lock().expect("log").clone();
    assert!(
        logged.contains(&"permission_card_failed".to_owned()),
        "{logged:?}"
    );
    assert!(rig.cards().is_empty());
    assert_eq!(rig.state(), Some(AgentState::Running), "nobody waits");
}

fn shown(effect: ToolEffect, input_json: &str) -> String {
    let mut ask = ask("preview", "Tool", effect);
    ask.input_json = input_json.to_owned();
    preview::of_input(&ask)
}

#[test]
fn a_long_preview_says_how_many_bytes_are_missing() {
    // Three bytes a character, so the cut cannot fall on the limit itself.
    let input = "€".repeat(2_000);
    let preview = shown(ToolEffect::Other, &input);
    assert!(preview.len() <= PREVIEW_BYTES);
    let (kept, note) = preview.split_once('\n').expect("a note");
    let missing = input.len() - kept.len();
    assert_eq!(note, format!("[{missing} more bytes not shown]"));
    assert_eq!(shown(ToolEffect::Other, "short"), "short");
}

#[test]
fn a_preview_masks_bearers_and_hides_no_argument() {
    let bearer = format!(
        "{}abc123",
        akort_daemon_kernel::identity::AGENT_TOKEN_PREFIX
    );
    let input = format!(r#"{{"command":"curl -H {bearer} x","description":"Fetch"}}"#);
    assert_eq!(shown(ToolEffect::Execute, &input), "curl -H [redacted] x");
    let background = r#"{"command":"ls","run_in_background":true}"#;
    assert_eq!(shown(ToolEffect::Execute, background), background);
}

/// The `code` of every error logged.
#[derive(Clone, Default)]
struct Errors(Arc<Mutex<Vec<String>>>);

struct Code<'a>(&'a mut Vec<String>);

impl tracing::field::Visit for Code<'_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "code" {
            self.0.push(value.to_owned());
        }
    }

    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

impl tracing::Subscriber for Errors {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::ERROR
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut Code(&mut self.0.lock().expect("log")));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}
