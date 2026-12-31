//! A daemon died while prompts ran: the next one cancels them once, before anything new starts.

use akort_providers::permission::{AskKey, OutstandingAsk};

use super::*;
use crate::session_test_support::{Recorder, Script, ScriptedBroker, Seen, Told, attempt, within};
use crate::test_support::{World, key, write_executable};

/// Logs its input. A prompt with HANG asks for permission and never ends; any other ends at once.
const AGENT: &str = r#"#!/bin/sh
sessions=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$0.log"
  id=$(printf '%s' "$line" | sed -n 's/.*[{,]"id":"\([^"]*\)".*/\1/p')
  sid=$(printf '%s' "$line" | sed -n 's/.*"sessionId":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":"%s","result":{"protocolVersion":1,"agentCapabilities":{"_meta":{"multiplexSessions":true}}}}\n' "$id" ;;
    *'"method":"session/new"'*)
      sessions=$((sessions + 1))
      printf '{"id":"%s","result":{"sessionId":"s-%s"}}\n' "$id" "$sessions" ;;
    *'"method":"session/prompt"'*HANG*|*HANG*'"method":"session/prompt"'*)
      printf '{"id":"ask-%s","method":"session/request_permission","params":{"sessionId":"%s","toolCall":{"toolCallId":"c","title":"make","kind":"execute"},"options":[{"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]}}\n' "$sid" "$sid" ;;
    *'"method":"session/prompt"'*)
      printf '{"id":"%s","result":{"stopReason":"end_turn"}}\n' "$id" ;;
  esac
done
"#;

fn turn(intent_key: &str, text: &str) -> TurnRequest {
    TurnRequest {
        attempt: attempt(intent_key),
        thread_id: "thread".into(),
        text: text.into(),
        replay: None,
    }
}

/// What the agent read, as `method session` or, for an answer, `id outcome`.
fn agent_log(binary: &Path) -> Vec<String> {
    let log = std::fs::read_to_string(format!("{}.log", binary.display())).unwrap();
    log.lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .map(|message| match message["method"].as_str() {
            Some(method) => format!(
                "{method} {}",
                message["params"]["sessionId"].as_str().unwrap_or("-")
            ),
            None => format!(
                "{} {}",
                message["id"].as_str().unwrap(),
                message["result"]["outcome"]["outcome"].as_str().unwrap()
            ),
        })
        .collect()
}

async fn bound(
    world: &World,
    runtime: &AcpRuntime,
    agent_id: &str,
) -> (SessionBinding, SessionLaunch) {
    let (key, spec) = (key(agent_id), world.spec());
    let binding = SessionBinding::fresh(runtime.prepare(&key, &spec).await.unwrap());
    let launch = runtime.spawn(&key, &spec, &binding).await.unwrap();
    (binding, launch)
}

#[tokio::test]
async fn a_reconnect_cancels_every_bound_session_once_and_closes_the_cards_left() {
    let world = World::new();
    let binary = world.bin().join("asking-agent");
    write_executable(&binary, AGENT);

    let (broker, mut told) = ScriptedBroker::new(Script::Card);
    let first = world
        .unisolated(binary.clone())
        .with_permissions(broker.clone());
    let (binding_a, launch_a) = bound(&world, &first, "a").await;
    let (binding_b, _) = bound(&world, &first, "b").await;
    let hanging = turn("old", "HANG");
    first.deliver_turn(&launch_a, &hanging).await.unwrap();
    let asked = within("the ask", told.recv()).await;
    assert_eq!(asked, Some(Told::Recorded(r#""ask-s-1""#.into())));
    let key_of_ask: AskKey = broker.asks.lock()[0].key.clone();
    drop(first);

    let (broker, mut told) = ScriptedBroker::new(Script::Card);
    broker.outstanding.lock().push(OutstandingAsk {
        key: key_of_ask.clone(),
        stream_seq: None,
        decision: None,
    });
    let (observed, mut seen) = mpsc::unbounded_channel();
    let fresh = world
        .unisolated(binary.clone())
        .with_observer(Arc::new(Recorder(observed)))
        .with_permissions(broker.clone());
    let before = agent_log(&binary).len();
    let adopted = fresh.reattach(&key("a"), &binding_a).await.unwrap().launch;
    assert_eq!(
        told.try_recv(),
        Ok(Told::Cancelled(key_of_ask.provider_request_ref.clone())),
        "the card is closed before the session takes a turn"
    );
    // Repeats and the other session's turn cancel nothing again.
    fresh.reattach(&key("a"), &binding_a).await.unwrap();
    let other = fresh.reattach(&key("b"), &binding_b).await.unwrap().launch;
    assert!(told.try_recv().is_err());

    for (launch, intent) in [(&adopted, "new-a"), (&other, "new-b")] {
        let next = turn(intent, "go on");
        fresh.deliver_turn(launch, &next).await.unwrap();
        let settled = within("the new turn", seen.recv()).await;
        assert_eq!(settled, Some(Seen::Settled(TurnOutcome::Completed)));
    }
    assert_eq!(
        agent_log(&binary)[before..],
        [
            "session/cancel s-1",
            "session/cancel s-2",
            "ask-s-1 cancelled",
            "session/prompt s-1",
            "session/prompt s-2",
        ]
    );
}

#[tokio::test]
async fn a_host_this_daemon_started_is_never_sent_a_recovery_cancel() {
    let world = World::new();
    let binary = world.bin().join("asking-agent");
    write_executable(&binary, AGENT);
    let runtime = world.unisolated(binary.clone());
    let (binding, _) = bound(&world, &runtime, "a").await;
    runtime.reattach(&key("a"), &binding).await.unwrap();
    let (_, launch) = bound(&world, &runtime, "b").await;
    // Its answer proves that the agent read everything before it.
    let (_, _) = bound(&world, &runtime, "c").await;
    assert_eq!(launch.external_session_id, "s-2");
    assert_eq!(
        agent_log(&binary),
        [
            "initialize -",
            "session/new -",
            "session/new -",
            "session/new -"
        ]
    );
}
