//! What an answer does to its asker: the notice always, a turn only once nothing blocks it.

use std::sync::Arc;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::storage::{OpenOptions, Store};
use akort_daemon_kernel::test_support::TempDir;
use tokio::sync::Notify;

use super::*;

fn open(dir: &TempDir) -> Store {
    let options = OpenOptions {
        state_dir: &dir.0,
        environment_id: Some("env"),
        clock: Arc::new(SystemClock),
        outbox_notify: Arc::new(Notify::new()),
        mesh: Default::default(),
    };
    Store::open(options, |_| Ok(())).expect("open store")
}

async fn run<R: Send + 'static>(
    store: &Store,
    work: impl FnOnce(&mut Tx) -> R + Send + 'static,
) -> R {
    let ran = store
        .run(|writer| writer.internal(move |tx| Ok::<R, Rejection>(work(tx))))
        .await;
    ran.expect("run").expect("storage").expect("work")
}

fn put_decision(tx: &mut Tx) {
    let options = vec![v1::DecisionOption {
        option_key: "go".into(),
        ..Default::default()
    }];
    tx.put(v1::OwnerRequest {
        r#ref: Some(tx.make_ref("requests", "decision", 1)),
        source_id: WORKER.into(),
        blocking: true,
        body: Some(Body::Decision(v1::DecisionBody {
            question: "Ship it?".into(),
            options,
        })),
        ..Default::default()
    });
}

fn put_permission(tx: &mut Tx, provider_request_ref: Option<&str>, turn_open: bool) {
    let meta = tx.internal().agents.get_mut(WORKER).expect("meta");
    meta.turn_settled = !turn_open;
    set_agent_state(tx, WORKER, AgentState::NeedsYou).expect("needs you");
    tx.put(v1::OwnerRequest {
        r#ref: Some(tx.make_ref("requests", "permission", 1)),
        source_id: WORKER.into(),
        blocking: true,
        body: Some(Body::Approval(v1::ApprovalBody {
            summary: "Run the build?".into(),
            provider_request_ref: provider_request_ref.map(str::to_owned),
            ..Default::default()
        })),
        ..Default::default()
    });
}

fn allow(tx: &mut Tx) {
    let once = Answer::Approval(v1::ApprovalDecision::AllowOnce as i32);
    answer(tx, "permission", once).expect("allowed");
}

fn sends(tx: &Tx) -> i64 {
    let sql = "SELECT COUNT(*) FROM outbox WHERE kind = ?1 AND target_id = ?2";
    let count = tx
        .sql
        .query_row(sql, params![OUTBOX_KIND_SEND, WORKER], |row| row.get(0));
    count.expect("outbox")
}

#[tokio::test]
async fn an_answer_beside_an_open_blocker_waits_through_a_restart_for_the_last_one() {
    let dir = TempDir::new("ask-two-answers");
    let store = open(&dir);
    let id = run(&store, |tx| {
        seed(tx);
        let id = ask(tx);
        put_decision(tx);
        set_agent_state(tx, WORKER, AgentState::NeedsYou).expect("needs you");
        id
    })
    .await;
    let first = id.clone();
    run(&store, move |tx| {
        answer(tx, &first, text("Tabs")).expect("first answer");
    })
    .await;
    store.shutdown();
    drop(store);

    let store = open(&dir);
    let key = format!("request_answer:{id}");
    let waiting = key.clone();
    run(&store, move |tx| {
        assert_eq!(told_keys(tx, WORKER), [waiting]);
        assert_eq!(sends(tx), 0, "the decision is still open");
        waves::wake_if_idle(tx, WORKER).expect("another wake");
    })
    .await;
    run(&store, |tx| {
        assert_eq!(sends(tx), 0, "no wake starts a blocked agent");
        answer(tx, "decision", Answer::OptionKey("go".into())).expect("last answer");
    })
    .await;
    run(&store, move |tx| {
        let both = [key, "request_answer:decision".to_owned()];
        assert_eq!(told_keys(tx, WORKER), both);
        assert_eq!(sends(tx), 1, "both arrive in one turn");
        assert_eq!(state(tx, WORKER), Some(AgentState::Running));
    })
    .await;
    store.shutdown();
}

#[test]
fn a_provider_permission_adds_no_notice_and_no_turn() {
    world(|tx| {
        put_permission(tx, Some("ask-1"), true);
        allow(tx);
        assert_eq!(state(tx, WORKER), Some(AgentState::Running));
        assert_eq!(told_keys(tx, WORKER), Vec::<String>::new());
        assert!(!woken(tx, WORKER));
    });
}

#[test]
fn a_provider_permission_beside_another_blocker_leaves_the_agent_blocked() {
    world(|tx| {
        put_permission(tx, Some("ask-1"), true);
        put_decision(tx);
        allow(tx);
        assert_eq!(state(tx, WORKER), Some(AgentState::NeedsYou));
        assert_eq!(told_keys(tx, WORKER), Vec::<String>::new());
    });
}

#[test]
fn a_provider_permission_answered_after_its_turn_leaves_the_agent_idle() {
    world(|tx| {
        put_permission(tx, Some("ask-1"), false);
        allow(tx);
        assert_eq!(state(tx, WORKER), Some(AgentState::Waiting));
        assert!(!woken(tx, WORKER));
    });
}

#[test]
fn an_approval_no_provider_waits_for_is_told_like_any_answer() {
    world(|tx| {
        put_permission(tx, None, false);
        allow(tx);
        assert_eq!(told_keys(tx, WORKER), ["request_answer:permission"]);
        assert!(woken(tx, WORKER));
    });
}

#[test]
fn an_answer_text_has_one_byte_to_32_kib() {
    let limit = 32 * 1024;
    let table = [
        (String::new(), false),
        (" \n".to_owned(), false),
        ("y".to_owned(), true),
        ("y".repeat(limit), true),
        ("y".repeat(limit + 1), false),
    ];
    for (words, taken) in table {
        world(|tx| {
            let id = ask(tx);
            let size = words.len();
            match answer(tx, &id, text(&words)) {
                Ok(_) => {
                    assert!(taken, "{size}");
                    let expected = format!("Your request {id} was answered: {words}");
                    assert!(told(tx, WORKER)[0].1 == expected, "{size}");
                }
                Err(refused) => {
                    assert!(!taken, "{size}");
                    assert_eq!(refused.code(), Some(IssueCode::InvalidArgument), "{size}");
                    assert!(request(tx, &id).resolution.is_none(), "{size}");
                }
            }
        });
    }
}

#[test]
fn an_answer_nobody_can_read_leaves_the_request_open() {
    for kind in ["staged_batch", "notes", ""] {
        world(|tx| {
            let question = ask(tx);
            put_permission(tx, Some("ask-1"), true);
            for id in [question.as_str(), "permission"] {
                let reference = Answer::CustomRef(v1::Ref {
                    kind: kind.into(),
                    id: "batch-1".into(),
                    ..Default::default()
                });
                let refused = answer(tx, id, reference).expect_err("no readable text");
                assert_eq!(refused.code(), Some(IssueCode::InvalidArgument), "{kind}");
                let provider = refused.issue().provider.as_ref().expect("a reason");
                assert!(provider.reason_code.contains("cannot read"), "{provider:?}");
                assert!(request(tx, id).resolution.is_none(), "{kind} {id}");
            }
            assert_eq!(told_keys(tx, WORKER), Vec::<String>::new(), "{kind}");
            assert_eq!(state(tx, WORKER), Some(AgentState::NeedsYou), "{kind}");
        });
    }
}

#[test]
fn a_bearer_in_an_answer_is_masked_everywhere() {
    world(|tx| {
        let id = ask(tx);
        answer(tx, &id, text(&format!("Use {BEARER} here"))).expect("answered");
        let told = &told(tx, WORKER)[0].1;
        assert!(told.ends_with("Use [redacted] here"), "{told}");
        let stored = request(tx, &id).resolution.expect("resolution");
        assert!(!format!("{stored:?}").contains("0198b1c0"));
    });
}
