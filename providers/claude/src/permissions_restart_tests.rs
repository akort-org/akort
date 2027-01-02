//! Claude's asks when the daemon restarts during an accepted turn.

use akort_providers::permission::Verdict;

use super::permissions_test_support::*;
use super::*;

const ALLOW: &str = include_str!("fixtures/permission/manual_allow.jsonl");
/// Where the shim's output put the ask.
const SEQ: u64 = 5;
const WRITE_ERROR: &str = "Broken pipe (os error 32)";

fn ask() -> Value {
    frames(ALLOW, "out", "control_request").remove(0)
}

fn message(sent: &Value) -> &str {
    assert_eq!(sent["response"]["response"]["behavior"], "deny", "{sent}");
    sent["response"]["response"]["message"].as_str().unwrap()
}

#[tokio::test]
async fn a_reply_that_was_written_is_confirmed_and_not_repeated() {
    // The second case also replays the ask, as when the daemon died before it acknowledged the line.
    for acked in [SEQ, SEQ - 1] {
        let broker = ScriptedBroker::new().with_card(&ask(), SEQ, Some(Verdict::Allow));
        let mut told = Told::running(acked);
        told.written.push(reply_tag(&ask()));
        let mut rig = Rig::resumed(Some(broker.clone()), told).await;
        assert_eq!(rig.log.delivered(), 1);
        if acked < SEQ {
            rig.shim.says(SEQ, &ask()).await;
            rig.shim.acknowledged(SEQ).await;
        }
        rig.assert_nothing_was_sent().await;
        assert!(broker.asks().is_empty());
    }
}

#[tokio::test]
async fn a_queued_reply_is_confirmed_only_once_it_is_written() {
    let broker = ScriptedBroker::new().with_card(&ask(), SEQ, Some(Verdict::Allow));
    let mut told = Told::running(SEQ);
    told.queued.push(reply_tag(&ask()));
    let mut rig = Rig::resumed(Some(broker), told).await;
    rig.assert_no_input_yet().await;
    assert_eq!(rig.log.delivered(), 0);
    rig.shim.wrote(&reply_tag(&ask())).await;
    rig.log
        .until(|seen| matches!(seen, Seen::Delivered(_)))
        .await;
    rig.assert_nothing_was_sent().await;
}

#[tokio::test]
async fn a_reply_whose_write_failed_fails_the_turn_before_and_after_the_reattach() {
    let mut variants = 0;
    for already in [true, false] {
        let broker = ScriptedBroker::new().with_card(&ask(), SEQ, Some(Verdict::Allow));
        let mut told = Told::running(SEQ);
        match already {
            true => told.failed.push(failure(&reply_tag(&ask()), WRITE_ERROR)),
            false => told.queued.push(reply_tag(&ask())),
        }
        let mut rig = Rig::resumed(Some(broker), told).await;
        if !already {
            rig.shim.failed(&reply_tag(&ask()), WRITE_ERROR).await;
        }
        rig.log
            .until(|seen| matches!(seen, Seen::Settled(TurnOutcome::Ended(_))))
            .await;
        assert_eq!(rig.log.delivered(), 0, "already failed: {already}");
        variants += 1;
    }
    assert_eq!(variants, 2);
    println!("variants: {variants}");
}

#[tokio::test]
async fn a_replayed_ask_gets_the_answer_given_before_the_restart() {
    let expected = frames(ALLOW, "in", "control_response").remove(0);
    let broker = ScriptedBroker::new().with_card(&ask(), SEQ, Some(Verdict::Allow));
    let mut rig = Rig::resumed(Some(broker), Told::running(SEQ - 1)).await;
    rig.assert_no_input_yet().await;
    rig.shim.says(SEQ, &ask()).await;
    let (tag, sent) = rig.shim.next_stdin().await;
    assert_eq!((tag.clone(), sent), (reply_tag(&ask()), expected));
    rig.shim.wrote(&tag).await;
    rig.log
        .until(|seen| matches!(seen, Seen::Delivered(_)))
        .await;
    rig.assert_nothing_was_sent().await;
}

#[tokio::test]
async fn an_ask_lost_before_its_card_was_committed_is_recorded_when_replayed() {
    let broker = ScriptedBroker::new();
    broker.let_commit(false);
    let mut first = Rig::resumed(Some(broker.clone()), Told::running(SEQ - 1)).await;
    first.shim.says(SEQ, &ask()).await;
    first.log.until(|seen| matches!(seen, Seen::Asked(_))).await;
    drop(first);
    broker.let_commit(true);

    let mut second = Rig::resumed(Some(broker.clone()), Told::running(SEQ - 1)).await;
    second.shim.says(SEQ, &ask()).await;
    second.shim.acknowledged(SEQ).await;
    broker.answer(&ask(), Verdict::Allow);
    let (tag, sent) = second.shim.next_stdin().await;
    assert_eq!(tag, reply_tag(&ask()));
    assert_eq!(sent["response"]["response"]["behavior"], "allow");
}

#[tokio::test]
async fn an_ask_whose_input_is_gone_is_denied_exactly_once() {
    for (decision, words) in [
        (Some(deny("not on my machine")), "not on my machine"),
        (Some(Verdict::Allow), "Akort restarted"),
        (None, "Akort restarted"),
    ] {
        let open = decision.is_none();
        let broker = ScriptedBroker::new().with_card(&ask(), SEQ, decision);
        let mut rig = Rig::resumed(Some(broker), Told::running(SEQ)).await;
        let (tag, sent) = rig.shim.next_stdin().await;
        assert_eq!(tag, reply_tag(&ask()));
        assert_eq!(sent["response"]["request_id"], ask()["request_id"]);
        assert!(message(&sent).starts_with(words), "{sent}");
        assert!(rig.log.all().is_empty(), "nothing before the write");
        rig.shim.wrote(&tag).await;
        rig.log
            .until(|seen| matches!(seen, Seen::Delivered(_)))
            .await;
        let cancelled = rig.log.all().contains(&Seen::Cancelled(ask_ref(&ask())));
        assert_eq!(cancelled, open, "only an open card is closed");
        rig.assert_nothing_was_sent().await;
        assert_eq!(rig.log.delivered(), 1);
    }
}
