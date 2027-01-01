//! OpenCode's asks when the daemon restarts, or loses the event stream, while the host goes on.

use akort_providers::permission::Verdict;

use super::permissions_test_support::*;
use super::*;

#[tokio::test]
async fn an_answer_given_before_the_restart_is_sent_once_the_turn_is_adopted() {
    let rejected = json!({ "decision": "reject", "message": "no" });
    for (verdict, reply) in [(Verdict::Allow, once()), (deny("no"), rejected)] {
        let broker = ScriptedBroker::new();
        let mut rig = Rig::running(Some(broker.clone()), "t").await;
        rig.host.asks(&ask("per_1", "shell", &["ls"]));
        rig.heard("asked").await;
        rig.stop_daemon();
        broker.answer("per_1", verdict);

        let lists = rig.host.state.borrow().lists;
        rig.reattach().await.unwrap();
        rig.host
            .until("the list", |state| state.lists > lists)
            .await;
        assert!(rig.host.replies().is_empty(), "no turn is adopted yet");
        rig.adopt("t").await;
        rig.log
            .until(|seen| *seen == Seen::Delivered(ask_ref("per_1")))
            .await;
        assert_eq!(rig.host.replies(), [("per_1".to_owned(), reply)]);
        rig.no_open_asks().await;
        assert_eq!(rig.log.delivered(), 1);
    }
}

#[tokio::test]
async fn an_ask_lost_before_its_card_was_committed_is_recorded_from_the_list() {
    let broker = ScriptedBroker::new();
    broker.let_commit(false);
    let mut rig = Rig::running(Some(broker.clone()), "t").await;
    rig.host.asks(&ask("per_1", "shell", &["ls"]));
    rig.log.until(|seen| matches!(seen, Seen::Asked(_))).await;
    rig.stop_daemon();
    broker.let_commit(true);

    rig.reattach().await.unwrap();
    rig.adopt("t").await;
    let asked = |seen: &Seen| matches!(seen, Seen::Asked(_));
    in_time("the second record", async {
        while rig.log.count(asked) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    // The card exists by the time the answer task waits for it.
    rig.heard("recorded").await;
    in_time("the card", async {
        while broker.outstanding("a1", 1).await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    broker.answer("per_1", Verdict::Allow);
    rig.host
        .until("the reply", |state| {
            state.replies == [("per_1".to_owned(), once())]
        })
        .await;
}

#[tokio::test]
async fn a_card_whose_request_is_gone_is_closed_or_was_delivered() {
    let broker = ScriptedBroker::new();
    let mut rig = Rig::running(Some(broker.clone()), "t").await;
    rig.stop_daemon();
    broker.add_card("per_open", "t", None);
    broker.add_card("per_answered", "t", Some(Verdict::Allow));
    rig.reattach().await.unwrap();
    rig.adopt("t").await;
    rig.log
        .until(|seen| *seen == Seen::Cancelled(ask_ref("per_open")))
        .await;
    rig.log
        .until(|seen| *seen == Seen::Delivered(ask_ref("per_answered")))
        .await;
    assert_eq!(rig.log.delivered(), 1);
    assert!(rig.host.replies().is_empty());
}

#[tokio::test]
async fn an_ask_nobody_adopted_is_rejected_with_the_next_turn() {
    let broker = ScriptedBroker::new();
    let mut rig = Rig::new(Some(broker.clone())).await;
    rig.stop_daemon();
    let root = rig.host.root_session_id();
    rig.host.holds_for(&root, &ask("per_1", "shell", &["ls"]));
    rig.host.set(|state| state.deliver = false);
    let lists = rig.host.state.borrow().lists;
    rig.reattach().await.unwrap();
    rig.host
        .until("the list", |state| state.lists > lists)
        .await;
    assert!(rig.host.replies().is_empty());
    rig.deliver("t").await;
    rig.host
        .until("the reject", |state| !state.replies.is_empty())
        .await;
    assert_eq!(rig.host.replies()[0].1["decision"], "reject");
    assert!(broker.asks().is_empty());
}

#[tokio::test]
async fn a_new_event_stream_finds_the_asks_the_old_one_missed() {
    let broker = ScriptedBroker::new();
    let rig = Rig::running(Some(broker.clone()), "t").await;
    rig.host.cut_streams();
    rig.log
        .until(|seen| matches!(seen, Seen::Settled(TurnOutcome::Failed(_))))
        .await;
    let root = rig.host.root_session_id();
    rig.host.holds_for(&root, &ask("per_1", "shell", &["ls"]));
    rig.host.set(|state| state.deliver = false);
    rig.deliver("next").await;
    rig.host
        .until("the reject", |state| !state.replies.is_empty())
        .await;
    assert_eq!(rig.host.replies()[0].1["decision"], "reject");
    assert!(broker.asks().is_empty());
}

#[tokio::test]
async fn a_turn_whose_asks_cannot_be_listed_fails() {
    let broker = ScriptedBroker::new();
    let mut rig = Rig::running(Some(broker), "t").await;
    rig.stop_daemon();
    rig.host.set(|state| state.list_status = 400);
    rig.reattach().await.unwrap();
    rig.adopt("t").await;
    rig.log
        .until(|seen| matches!(seen, Seen::Settled(TurnOutcome::Failed(_))))
        .await;
    assert_eq!(rig.host.state.borrow().interrupts, 1);
}

#[tokio::test]
async fn child_session_ask_survives_restart_and_reconciles_to_child_session() {
    let broker = ScriptedBroker::new();
    let mut rig = Rig::running(Some(broker.clone()), "t").await;
    let root = rig.host.root_session_id();
    rig.host.add_child_session("ses_child", Some(&root));
    rig.host
        .asks_for("ses_child", &ask("per_child", "shell", &["ls"]));
    rig.log
        .until(|seen| *seen == Seen::Asked(ask_ref("per_child")))
        .await;
    in_time("child card", async {
        while broker.outstanding("a1", 1).await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    rig.stop_daemon();
    broker.answer("per_child", Verdict::Allow);

    rig.reattach().await.unwrap();
    rig.adopt("t").await;
    rig.log
        .until(|seen| *seen == Seen::Delivered(ask_ref("per_child")))
        .await;
    assert_eq!(
        rig.host.state.borrow().reply_sessions,
        [("ses_child".to_owned(), "per_child".to_owned(), once())]
    );
    rig.no_open_asks().await;
    assert_eq!(rig.log.delivered(), 1);
}
