//! OpenCode's asks while one daemon runs.

use akort_providers::permission::{ToolEffect, Verdict};
use akort_providers::pool::Ended;

use super::permissions::{effect_of, paths_of};
use super::permissions_test_support::*;
use super::*;

/// The turn ended, and the thread says that Akort ended it and why.
fn ended_by_akort(seen: &Seen) -> bool {
    *seen == Seen::Settled(TurnOutcome::Ended(Ended::PermissionRequestLost("OpenCode")))
}

#[tokio::test]
async fn an_ask_gets_the_owners_answer_once_and_output_streams_meanwhile() {
    let broker = ScriptedBroker::new();
    let rig = Rig::running(Some(broker.clone()), "t").await;
    let rejected = json!({ "decision": "reject", "message": "not on my machine" });
    for (id, verdict, reply) in [
        ("per_1", Verdict::Allow, once()),
        ("per_2", deny("not on my machine"), rejected),
    ] {
        rig.host.asks(&ask(id, "shell", &["ls"]));
        rig.heard(id).await;
        assert!(!rig.host.replies().iter().any(|(sent, _)| sent == id));

        rig.host.set(|state| state.hold_replies = true);
        broker.answer(id, verdict);
        rig.host
            .until("the reply", |state| {
                state.replies.contains(&(id.to_owned(), reply.clone()))
            })
            .await;
        let delivered = Seen::Delivered(ask_ref(id));
        assert_eq!(rig.log.count(|seen| *seen == delivered), 0, "too early");
        rig.host.set(|state| state.hold_replies = false);
        rig.log.until(|seen| *seen == delivered).await;
    }
    rig.no_open_asks().await;
    assert_eq!(rig.host.replies().len(), 2);
    assert_eq!(rig.log.delivered(), 2);
}

#[tokio::test]
async fn an_ask_carries_its_turn_tool_effect_and_files() {
    let broker = ScriptedBroker::new();
    let rig = Rig::running(Some(broker.clone()), "t").await;
    rig.host.emit(
        "session.tool.input.started",
        json!({ "id": "call_1", "name": "write" }),
    );
    rig.host.asks(&ask("per_1", "read", &["/etc/.env"]));
    rig.host
        .asks(&ask("per_2", "external_directory", &["/etc/*"]));
    rig.heard("both").await;
    let asks = broker.asks();
    assert_eq!(asks.len(), 2);
    let (read, outside) = (&asks[0], &asks[1]);
    assert_eq!(read.key.agent_id, "a1");
    assert_eq!(read.key.session_gen, 1);
    assert_eq!(read.key.attempt, attempt("t"));
    assert_eq!(read.key.provider_request_ref, r#""per_1""#);
    assert_eq!(
        (read.tool.as_str(), read.effect),
        ("read", ToolEffect::Read)
    );
    assert_eq!(read.paths, [PathBuf::from("/etc/.env")]);
    let input: Value = serde_json::from_str(&read.input_json).unwrap();
    assert_eq!(
        input,
        json!({ "action": "read", "resources": ["/etc/.env"] })
    );
    assert_eq!(outside.effect, ToolEffect::Write, "that of its tool");
    assert!(outside.paths.is_empty(), "a pattern is not a path");
}

#[tokio::test]
async fn an_ask_is_rejected_when_nobody_can_decide_it() {
    let broker = ScriptedBroker::new();
    let idle = Rig::running(Some(broker.clone()), "t").await;
    idle.host.emit("session.execution.succeeded", json!({}));
    let unwired = Rig::running(None, "t").await;
    for (case, rig) in [("no turn", idle), ("no broker", unwired)] {
        rig.host.asks(&ask("per_1", "shell", &["ls"]));
        rig.host
            .until(case, |state| !state.replies.is_empty())
            .await;
        let (id, reply) = rig.host.replies().remove(0);
        assert_eq!(
            (id.as_str(), &reply["decision"]),
            ("per_1", &json!("reject"))
        );
        assert!(!reply["message"].as_str().unwrap().is_empty(), "{case}");
        rig.no_open_asks().await;
    }
    assert!(broker.asks().is_empty());
}

#[tokio::test]
async fn an_ask_while_our_prompt_still_waits_is_an_older_executions() {
    let broker = ScriptedBroker::new();
    let rig = Rig::new(Some(broker.clone())).await;
    rig.host.set(|state| state.deliver = false);
    rig.deliver("t").await;
    rig.host.asks(&ask("per_1", "shell", &["ls"]));
    rig.host
        .until("the reject", |state| !state.replies.is_empty())
        .await;
    assert_eq!(rig.host.replies()[0].1["decision"], "reject");
    assert!(broker.asks().is_empty());
}

#[tokio::test]
async fn a_cancel_right_after_the_ask_closes_the_card_and_sends_nothing() {
    let broker = ScriptedBroker::new();
    let rig = Rig::running(Some(broker.clone()), "t").await;
    rig.host.asks(&ask("per_1", "shell", &["ls"]));
    rig.host.closes("per_1", "reject");
    rig.log
        .until(|seen| *seen == Seen::Cancelled(ask_ref("per_1")))
        .await;
    broker.answer("per_1", Verdict::Allow);
    rig.no_open_asks().await;

    rig.host.asks(&ask("per_2", "shell", &["ls"]));
    rig.heard("second").await;
    broker.answer("per_2", Verdict::Allow);
    rig.log
        .until(|seen| *seen == Seen::Delivered(ask_ref("per_2")))
        .await;
    assert_eq!(rig.host.replies(), [("per_2".to_owned(), once())]);
    assert_eq!(rig.log.delivered(), 1);
}

#[tokio::test]
async fn an_answer_after_the_turn_is_not_sent() {
    let broker = ScriptedBroker::new();
    let rig = Rig::running(Some(broker.clone()), "t").await;
    rig.host.asks(&ask("per_1", "shell", &["ls"]));
    rig.host.emit("session.execution.succeeded", json!({}));
    rig.log
        .until(|seen| *seen == Seen::Settled(TurnOutcome::Completed))
        .await;
    broker.answer("per_1", Verdict::Allow);
    rig.no_open_asks().await;
    assert!(rig.host.replies().is_empty());
    assert_eq!(rig.log.delivered(), 0);
}

#[tokio::test]
async fn a_reply_the_host_could_not_take_is_sent_again() {
    // The second case is a reply whose answer was lost: the host took it, so it no longer knows the request.
    for script in [vec![503], vec![503, 404]] {
        let broker = ScriptedBroker::new();
        let rig = Rig::running(Some(broker.clone()), "t").await;
        rig.host
            .set(|state| state.reply_script = script.clone().into());
        rig.host.asks(&ask("per_1", "shell", &["ls"]));
        rig.heard("asked").await;
        broker.answer("per_1", Verdict::Allow);
        rig.log
            .until(|seen| *seen == Seen::Delivered(ask_ref("per_1")))
            .await;
        assert_eq!(rig.host.replies().len(), 2, "{script:?}");
        assert_eq!(rig.log.count(|seen| matches!(seen, Seen::Settled(_))), 0);
    }
}

#[tokio::test]
async fn a_reply_the_host_never_takes_fails_the_turn_and_is_not_delivered() {
    let mut variants = 0;
    for script in [vec![500, 500, 500], vec![400]] {
        let broker = ScriptedBroker::new();
        let rig = Rig::running(Some(broker.clone()), "t").await;
        rig.host
            .set(|state| state.reply_script = script.clone().into());
        rig.host.asks(&ask("per_1", "shell", &["ls"]));
        rig.heard("asked").await;
        broker.answer("per_1", Verdict::Allow);
        rig.log.until(ended_by_akort).await;
        assert_eq!(rig.host.state.borrow().interrupts, 1);
        assert_eq!(rig.host.replies().len(), script.len());
        assert_eq!(rig.log.delivered(), 0);
        rig.no_open_asks().await;
        variants += 1;
    }
    assert_eq!(variants, 2);
    println!("variants: {variants}");
}

#[tokio::test]
async fn a_reply_to_a_request_the_host_dropped_closes_the_card() {
    let broker = ScriptedBroker::new();
    let rig = Rig::running(Some(broker.clone()), "t").await;
    rig.host.asks(&ask("per_1", "shell", &["ls"]));
    rig.heard("asked").await;
    rig.host.set(|state| state.open.clear());
    broker.answer("per_1", Verdict::Allow);
    rig.log
        .until(|seen| *seen == Seen::Cancelled(ask_ref("per_1")))
        .await;
    assert_eq!(rig.log.delivered(), 0);
    assert_eq!(rig.log.count(|seen| matches!(seen, Seen::Settled(_))), 0);
}

#[test]
fn only_provable_effects_are_named() {
    for (tool, effect) in [
        ("read", ToolEffect::Read),
        ("grep", ToolEffect::Read),
        ("edit", ToolEffect::Write),
        ("patch", ToolEffect::Write),
        ("shell", ToolEffect::Execute),
        ("bash", ToolEffect::Execute),
        ("akort_send_message", ToolEffect::Other),
        ("execute", ToolEffect::Other),
        ("external_directory", ToolEffect::Other),
    ] {
        assert_eq!(effect_of(tool), effect, "{tool}");
    }
}

#[cfg(unix)]
#[test]
fn paths_are_named_only_when_every_one_is_a_whole_path() {
    let named = |action, resources: &[&str]| paths_of(&ask("per_1", action, resources));
    assert_eq!(
        named("read", &["/a", "/b"]),
        [PathBuf::from("/a"), PathBuf::from("/b")]
    );
    for (action, resources) in [
        ("read", vec!["/a", "src/b"]),
        ("read", vec!["/a", "/b/*"]),
        ("read", vec!["box:/a"]),
        ("read", vec![]),
        ("shell", vec!["/bin/rm"]),
        ("external_directory", vec!["/a"]),
    ] {
        assert!(
            named(action, &resources).is_empty(),
            "{action} {resources:?}"
        );
    }
}

#[tokio::test]
async fn child_and_grandchild_session_asks_route_to_root_and_reply_to_child() {
    let broker = ScriptedBroker::new();
    let rig = Rig::running(Some(broker.clone()), "t").await;
    let root = rig.host.root_session_id();
    rig.host.add_child_session("ses_child", Some(&root));
    rig.host
        .add_child_session("ses_grandchild", Some("ses_child"));

    rig.host
        .asks_for("ses_child", &ask("per_child", "shell", &["ls"]));
    rig.log
        .until(|seen| *seen == Seen::Asked(ask_ref("per_child")))
        .await;
    broker.answer("per_child", Verdict::Allow);
    rig.log
        .until(|seen| *seen == Seen::Delivered(ask_ref("per_child")))
        .await;

    rig.host
        .asks_for("ses_grandchild", &ask("per_grand", "read", &["/etc/hosts"]));
    rig.log
        .until(|seen| *seen == Seen::Asked(ask_ref("per_grand")))
        .await;
    rig.host.closes_for("ses_grandchild", "per_grand", "reject");
    rig.log
        .until(|seen| *seen == Seen::Cancelled(ask_ref("per_grand")))
        .await;
    rig.no_open_asks().await;

    let asks = broker.asks();
    assert_eq!(asks.len(), 2);
    assert_eq!(asks[0].key.agent_id, "a1");
    assert_eq!(asks[0].key.attempt, attempt("t"));
    assert_eq!(asks[1].key.agent_id, "a1");
    assert_eq!(
        rig.host.state.borrow().reply_sessions,
        [("ses_child".to_owned(), "per_child".to_owned(), once())]
    );
}

#[tokio::test]
async fn unowned_session_ask_is_rejected_never_ignored() {
    let broker = ScriptedBroker::new();
    let rig = Rig::running(Some(broker.clone()), "t").await;
    rig.host.add_child_session("ses_cyc_a", Some("ses_cyc_b"));
    rig.host.add_child_session("ses_cyc_b", Some("ses_cyc_a"));
    for (sid, ask_id) in [("ses_missing", "per_1"), ("ses_cyc_a", "per_2")] {
        rig.host.asks_for(sid, &ask(ask_id, "shell", &["rm"]));
        rig.host
            .until(sid, |state| {
                state
                    .reply_sessions
                    .iter()
                    .any(|(s, id, _)| s == sid && id == ask_id)
            })
            .await;
        let reply = rig
            .host
            .state
            .borrow()
            .reply_sessions
            .iter()
            .find(|(s, id, _)| s == sid && id == ask_id)
            .unwrap()
            .2
            .clone();
        assert_eq!(reply["decision"], "reject");
        assert!(!reply["message"].as_str().unwrap().is_empty());
    }
    assert!(broker.asks().is_empty());
}

#[tokio::test]
async fn child_ask_before_root_registration_is_left_open_then_answered() {
    let broker = ScriptedBroker::new();
    let rig = Rig::running(Some(broker.clone()), "t").await;
    rig.host.add_child_session("ses_b", None);
    rig.host.add_child_session("ses_b_child", Some("ses_b"));
    rig.host
        .asks_for("ses_b_child", &ask("per_early", "shell", &["ls"]));
    rig.host
        .until("parent lookup", |state| {
            state.session_gets.iter().any(|s| s == "ses_b")
        })
        .await;
    assert!(rig.host.state.borrow().reply_sessions.is_empty());
    assert!(broker.asks().is_empty());

    let root_slot = rig.adapter.slot(&rig.host.root_session_id()).unwrap();
    let key2 = akort_daemon_kernel::test_support::key("a2", "opencode", "acct");
    let binding2 = SessionBinding {
        resume_attempt_id: "r2".into(),
        session_gen: 1,
        session_bind_token: "tok2".into(),
        control_channel_uri: rig.binding.control_channel_uri.clone(),
    };
    let _ = rig.adapter.register(
        &key2,
        &binding2,
        root_slot.host.clone(),
        "ses_b",
        Permissions::opened(),
    );
    let slot2 = rig.adapter.slot("ses_b").unwrap();
    slot2.turn.lock().active = Some(ActiveTurn {
        attempt: attempt("t2"),
        message_id: "msg2".into(),
        delivered: true,
        speculative: false,
        stream: None,
    });
    rig.adapter.shared.reconcile("ses_b", &slot2);
    rig.log
        .until(|seen| *seen == Seen::Asked(ask_ref("per_early")))
        .await;
    broker.answer("per_early", Verdict::Allow);
    rig.log
        .until(|seen| *seen == Seen::Delivered(ask_ref("per_early")))
        .await;
    assert_eq!(
        rig.host.state.borrow().reply_sessions,
        [("ses_b_child".to_owned(), "per_early".to_owned(), once())]
    );
    assert_eq!(broker.asks()[0].key.agent_id, "a2");
}

#[tokio::test]
async fn transient_5xx_on_parent_lookup_retries_and_routes_the_ask() {
    let broker = ScriptedBroker::new();
    let rig = Rig::running(Some(broker.clone()), "t").await;
    let root = rig.host.root_session_id();
    rig.host.add_child_session("ses_child", Some(&root));
    rig.host
        .set(|state| state.session_get_script = vec![503].into());

    rig.host
        .asks_for("ses_child", &ask("per_retry", "shell", &["ls"]));
    rig.log
        .until(|seen| *seen == Seen::Asked(ask_ref("per_retry")))
        .await;
    broker.answer("per_retry", Verdict::Allow);
    rig.log
        .until(|seen| *seen == Seen::Delivered(ask_ref("per_retry")))
        .await;
    assert_eq!(
        rig.host.state.borrow().reply_sessions,
        [("ses_child".to_owned(), "per_retry".to_owned(), once())]
    );
}

#[tokio::test]
async fn failed_host_or_child_list_cancels_no_card() {
    let mut variants = 0;
    for (host_status, child_status) in [(500, None), (404, Some(500))] {
        let broker = ScriptedBroker::new();
        let rig = Rig::running(Some(broker.clone()), "t").await;
        let root = rig.host.root_session_id();
        rig.host.add_child_session("ses_child", Some(&root));
        rig.host
            .asks_for("ses_child", &ask("per_child", "shell", &["ls"]));
        rig.log
            .until(|seen| *seen == Seen::Asked(ask_ref("per_child")))
            .await;
        rig.host.set(|state| {
            state.host_list_status = Some(host_status);
            state.child_list_status = child_status;
        });
        let slot = rig.adapter.slot(&root).unwrap();
        rig.adapter.shared.reconcile(&root, &slot);
        rig.log.until(ended_by_akort).await;
        assert_eq!(
            rig.log
                .count(|seen| *seen == Seen::Cancelled(ask_ref("per_child"))),
            0
        );
        variants += 1;
    }
    assert_eq!(variants, 2);
    println!("variants: {variants}");
}

#[tokio::test]
async fn text_events_keep_flowing_while_parent_lookup_hangs() {
    let broker = ScriptedBroker::new();
    let rig = Rig::running(Some(broker.clone()), "t").await;
    let root = rig.host.root_session_id();
    rig.host.add_child_session("ses_child", Some(&root));
    rig.host.set(|state| state.hold_session_get = true);

    rig.host
        .asks_for("ses_child", &ask("per_slow", "shell", &["ls"]));
    rig.host
        .until("lookup started", |state| {
            state.session_gets.iter().any(|s| s == "ses_child")
        })
        .await;
    rig.host
        .emit("session.text.delta", json!({ "delta": "still streaming" }));
    rig.log
        .until(|seen| *seen == Seen::Text("still streaming".into()))
        .await;

    rig.host.set(|state| state.hold_session_get = false);
    rig.log
        .until(|seen| *seen == Seen::Asked(ask_ref("per_slow")))
        .await;
    broker.answer("per_slow", Verdict::Allow);
    rig.log
        .until(|seen| *seen == Seen::Delivered(ask_ref("per_slow")))
        .await;
}
