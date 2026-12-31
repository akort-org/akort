use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::runtime::CancelStep;
use crate::session_test_support::{Rig, Script, ScriptedBroker, Seen, Told, attempt, within};

const ONCE: (&str, &str) = ("yes", "allow_once");
const ALWAYS: (&str, &str) = ("ever", "allow_always");
const REJECT: (&str, &str) = ("no", "reject_once");
const NEVER: (&str, &str) = ("never", "reject_always");

fn ask_for(id: &str, call: Value, options: &[(&str, &str)]) -> Value {
    let options: Vec<Value> = options
        .iter()
        .map(|(id, kind)| json!({ "optionId": id, "name": id, "kind": kind }))
        .collect();
    json!({
        "jsonrpc": "2.0", "id": id, "method": "session/request_permission",
        "params": { "sessionId": "s", "toolCall": call, "options": options },
    })
}

fn ask(id: &str, options: &[(&str, &str)]) -> Value {
    let call = json!({ "toolCallId": "c", "title": "run make", "kind": "execute" });
    ask_for(id, call, options)
}

fn chose(id: &str, option_id: &str) -> Value {
    answer_to(&json!(id), selected(option_id))
}

fn withdrawn(id: &str) -> Value {
    answer_to(&json!(id), cancelled())
}

fn reference(id: &str) -> String {
    json!(id).to_string()
}

async fn next(told: &mut UnboundedReceiver<Told>) -> Told {
    within("the broker", told.recv()).await.unwrap()
}

#[tokio::test]
async fn full_access_picks_allow_once_and_reports_the_delivery() {
    let (broker, mut told) = ScriptedBroker::new(Script::Decide(Verdict::Allow));
    let mut rig = Rig::running(Some(broker.clone())).await;
    let call = json!({
        "toolCallId": "c", "title": "Edit a.rs", "kind": "edit",
        "rawInput": { "text": "x" }, "locations": [{ "path": "/work/a.rs", "line": 3 }],
    });
    rig.agent_says(ask_for("r1", call, &[ALWAYS, ONCE, REJECT]))
        .await;
    assert_eq!(rig.agent_reads().await, chose("r1", "yes"));
    assert_eq!(next(&mut told).await, Told::Recorded(reference("r1")));
    assert_eq!(next(&mut told).await, Told::Delivered(reference("r1")));

    let ask = broker.asks.lock().pop().unwrap();
    let key = AskKey {
        agent_id: "a".into(),
        session_gen: 7,
        attempt: attempt("one"),
        provider_request_ref: reference("r1"),
    };
    assert_eq!(ask.key, key);
    assert_eq!(
        (ask.tool.as_str(), ask.effect),
        ("Edit a.rs", ToolEffect::Write)
    );
    assert_eq!(ask.paths, [PathBuf::from("/work/a.rs")]);
    assert_eq!(ask.input_json, r#"{"text":"x"}"#);
}

#[tokio::test]
async fn allow_always_is_never_chosen_and_a_mode_change_reaches_the_next_ask() {
    let (broker, mut told) = ScriptedBroker::new(Script::Decide(Verdict::Allow));
    let mut rig = Rig::running(Some(broker.clone())).await;
    rig.agent_says(ask("r1", &[ALWAYS, REJECT])).await;
    assert_eq!(rig.agent_reads().await, chose("r1", "no"));
    assert_eq!(next(&mut told).await, Told::Delivered(reference("r1")));
    assert!(broker.asks.lock().is_empty(), "nobody is asked in vain");

    rig.agent_says(ask("r2", &[ALWAYS, ONCE, REJECT])).await;
    assert_eq!(rig.agent_reads().await, chose("r2", "yes"));
    *broker.script.lock() = Script::Card;
    rig.agent_says(ask("r3", &[ALWAYS, ONCE, REJECT])).await;
    assert_eq!(broker.open_cards(), 1);
    rig.agent_has_read_all().await;
    assert!(broker.owner_says(&reference("r3"), Verdict::Allow));
    assert_eq!(rig.agent_reads().await, chose("r3", "yes"));
}

#[tokio::test]
async fn a_denial_takes_a_reject_option_or_else_cancelled() {
    let denied = Verdict::Deny {
        reason: "no".into(),
    };
    let (broker, _told) = ScriptedBroker::new(Script::Decide(denied));
    let mut rig = Rig::running(Some(broker)).await;
    let cases = [
        (vec![ONCE, NEVER, REJECT], chose("r", "no")),
        (vec![ONCE, NEVER], chose("r", "never")),
        (vec![ONCE], withdrawn("r")),
    ];
    for (options, expected) in cases {
        rig.agent_says(ask("r", &options)).await;
        assert_eq!(rig.agent_reads().await, expected);
    }
}

#[tokio::test]
async fn a_cancel_right_after_the_ask_closes_the_card_and_sends_no_decision() {
    let (broker, mut told) = ScriptedBroker::new(Script::Card);
    let mut rig = Rig::running(Some(broker.clone())).await;
    rig.agent_says(ask("r1", &[ONCE, REJECT])).await;
    assert_eq!(next(&mut told).await, Told::Recorded(reference("r1")));
    assert_eq!(rig.cancel().await, CancelStep::Signalled);
    assert_eq!(rig.agent_reads().await["method"], "session/cancel");
    assert_eq!(rig.agent_reads().await, withdrawn("r1"));
    assert_eq!(next(&mut told).await, Told::Cancelled(reference("r1")));
    assert_eq!(broker.open_cards(), 0);

    // The agent wrote this one before it read the cancel.
    rig.agent_says(ask("r2", &[ONCE, REJECT])).await;
    assert_eq!(rig.agent_reads().await, withdrawn("r2"));
    rig.agent_has_read_all().await;
    assert_eq!(
        broker.asks.lock().len(),
        1,
        "a cancelled turn raises no card"
    );
    assert!(told.try_recv().is_err());
}

#[tokio::test]
async fn a_cancel_while_the_card_is_written_still_closes_it() {
    let (broker, mut told) = ScriptedBroker::new(Script::Card);
    let mut rig = Rig::running(Some(broker.clone())).await;
    let (open_gate, gate) = oneshot::channel();
    *broker.gate.lock() = Some(gate);
    let conn = rig.conn.clone();
    let reader = tokio::spawn(async move {
        handle_message(&conn, ask("r1", &[ONCE, REJECT])).await;
    });
    assert_eq!(next(&mut told).await, Told::Recorded(reference("r1")));
    rig.cancel().await;
    assert_eq!(rig.agent_reads().await["method"], "session/cancel");
    assert_eq!(rig.agent_reads().await, withdrawn("r1"));
    assert!(told.try_recv().is_err(), "there is no card to close yet");
    open_gate.send(()).unwrap();
    within("the reader", reader).await.unwrap();
    assert_eq!(next(&mut told).await, Told::Cancelled(reference("r1")));
    assert_eq!(broker.open_cards(), 0);
    rig.agent_has_read_all().await;
}

#[tokio::test]
async fn the_end_of_the_turn_closes_its_cards_and_a_late_answer_goes_nowhere() {
    let (broker, mut told) = ScriptedBroker::new(Script::Card);
    let mut rig = Rig::running(Some(broker.clone())).await;
    rig.agent_says(ask("r1", &[ONCE, REJECT])).await;
    assert_eq!(next(&mut told).await, Told::Recorded(reference("r1")));
    rig.agent_ends("one", "end_turn").await;
    assert_eq!(rig.next_seen().await, Seen::Settled(TurnOutcome::Completed));
    assert_eq!(next(&mut told).await, Told::Cancelled(reference("r1")));
    assert_eq!(rig.agent_reads().await, withdrawn("r1"));
    assert!(!broker.owner_says(&reference("r1"), Verdict::Allow));

    rig.start("two").await;
    rig.agent_has_read_all().await;
    assert!(told.try_recv().is_err());
}

#[tokio::test]
async fn an_answer_for_a_replaced_session_is_not_sent() {
    let (broker, mut told) = ScriptedBroker::new(Script::Card);
    let mut rig = Rig::running(Some(broker.clone())).await;
    rig.agent_says(ask("r1", &[ONCE, REJECT])).await;
    assert_eq!(next(&mut told).await, Told::Recorded(reference("r1")));
    rig.conn.sessions.lock().clear();
    let (conn, session) = (Arc::downgrade(&rig.conn), Arc::downgrade(&rig.session));
    let key = broker.asks.lock()[0].key.clone();
    let choices = Choices::of(&ask("r1", &[ONCE, REJECT])["params"]);
    answer(&conn, &session, &key, &choices, Verdict::Allow).await;
    rig.agent_has_read_all().await;
    assert!(told.try_recv().is_err(), "nothing was delivered");
}

#[tokio::test]
async fn an_ask_without_a_running_turn_is_rejected_and_never_recorded() {
    let (broker, _told) = ScriptedBroker::new(Script::Decide(Verdict::Allow));
    let mut rig = Rig::idle(Some(broker.clone()));
    rig.agent_says(ask("r1", &[ONCE, REJECT])).await;
    assert_eq!(rig.agent_reads().await, chose("r1", "no"));
    let mut foreign = ask("r2", &[ONCE, REJECT]);
    foreign["params"]["sessionId"] = json!("elsewhere");
    rig.agent_says(foreign).await;
    assert_eq!(rig.agent_reads().await, chose("r2", "no"));
    assert!(broker.asks.lock().is_empty());
}

#[tokio::test]
async fn without_a_broker_or_a_tool_name_nothing_is_allowed() {
    let mut rig = Rig::running(None).await;
    rig.agent_says(ask("r1", &[ONCE, REJECT])).await;
    assert_eq!(rig.agent_reads().await, chose("r1", "no"));

    let (broker, _told) = ScriptedBroker::new(Script::Decide(Verdict::Allow));
    let mut rig = Rig::running(Some(broker.clone())).await;
    let unnamed = || json!({ "toolCallId": "c", "kind": "read" });
    rig.agent_says(ask_for("r2", unnamed(), &[ONCE, REJECT]))
        .await;
    assert_eq!(rig.agent_reads().await, chose("r2", "no"));
    let call = json!({ "sessionUpdate": "tool_call", "toolCallId": "c", "title": "Read a.rs" });
    let params = json!({ "sessionId": "s", "update": call });
    rig.agent_says(json!({ "method": "session/update", "params": params }))
        .await;
    rig.agent_says(ask_for("r3", unnamed(), &[ONCE, REJECT]))
        .await;
    assert_eq!(rig.agent_reads().await, chose("r3", "yes"));
    assert_eq!(broker.asks.lock()[0].tool, "Read a.rs");
}

#[test]
fn effects_follow_the_kind_and_anything_else_is_other() {
    let table = [
        ("read", ToolEffect::Read),
        ("search", ToolEffect::Read),
        ("edit", ToolEffect::Write),
        ("delete", ToolEffect::Write),
        ("move", ToolEffect::Write),
        ("execute", ToolEffect::Execute),
        ("fetch", ToolEffect::Other),
        ("think", ToolEffect::Other),
        ("mcp__akort__send", ToolEffect::Other),
    ];
    for (kind, effect) in table {
        assert_eq!(effect_of(Some(kind)), effect, "{kind}");
    }
    assert_eq!(effect_of(None), ToolEffect::Other);
}

#[test]
fn one_unusable_location_empties_the_path_list() {
    let paths = |locations: Value| paths_of(&json!({ "locations": locations }));
    assert_eq!(
        paths(json!([{ "path": "/a" }, { "path": "/b" }])),
        [PathBuf::from("/a"), PathBuf::from("/b")]
    );
    assert!(paths(json!([{ "path": "/a" }, { "path": "b" }])).is_empty());
    assert!(paths(json!([{ "path": "/a" }, { "line": 1 }])).is_empty());
    assert!(paths_of(&json!({})).is_empty());
}
