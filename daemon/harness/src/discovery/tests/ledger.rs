//! What the service does when the ledger refuses it, or moves without telling.

use std::collections::BTreeMap;

use akort_daemon_kernel::provider_catalog::AccountModels;

use super::*;
use crate::storage::Tx;

async fn run_sql(rig: &Rig, sql: &'static str) {
    rig.write(move |tx| tx.sql.execute_batch(sql).expect("sql"))
        .await;
}

fn some(models: &[&str], failed: &str) -> ModelListing {
    let keys = models.iter().map(|key| (*key).to_owned()).collect();
    let accounts = BTreeMap::from([
        ("c".to_owned(), AccountModels::Exactly(keys)),
        (failed.to_owned(), AccountModels::Failed),
    ]);
    ModelListing {
        degraded: vec![format!("account {failed}: no answer")],
        accounts: Some(accounts),
        ..listing(models)
    }
}

#[tokio::test]
async fn a_request_the_ledger_could_not_name_is_found_later() {
    let rig = Rig::started().await;
    // A row no scan can read.
    run_sql(
        &rig,
        "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
         VALUES ('broken', 'discover_models', 'harnesses', x'ff', x'', 'pending', 0)",
    )
    .await;
    let asked = rig.ask("codex").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.receipt(&asked).await.phase(), ReceiptPhase::Accepted);
    run_sql(&rig, "DELETE FROM outbox WHERE intent_key = 'broken'").await;
    tokio::time::pause();
    tokio::time::sleep(RETRY_FIRST).await;
    tokio::time::resume();
    assert_eq!(rig.settled(&asked).await.phase(), ReceiptPhase::Failed);
}

#[tokio::test]
async fn an_answer_the_ledger_refused_is_given_later() {
    let mut rig = Rig::started().await;
    rig.account("c", "claude", "/home/c", true).await;
    rig.answer(Ok(listing(&["m1"]))).await;
    rig.until_models("claude", &["m1"]).await;
    run_sql(
        &rig,
        "CREATE TRIGGER refuse BEFORE UPDATE ON outbox BEGIN SELECT RAISE(ABORT, 'full'); END",
    )
    .await;
    let (listed, bare) = (rig.ask("claude").await, rig.ask("codex").await);
    rig.answer(Ok(listing(&["m1", "m2"]))).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    for asked in [&listed, &bare] {
        assert_eq!(rig.receipt(asked).await.phase(), ReceiptPhase::Accepted);
    }
    assert_eq!(rig.models("claude"), ["m1"], "all of it or nothing");
    run_sql(&rig, "DROP TRIGGER refuse").await;
    tokio::time::pause();
    tokio::time::sleep(RETRY_FIRST).await;
    tokio::time::resume();
    let receipt = rig.settled(&listed).await;
    assert_eq!(receipt.phase(), ReceiptPhase::Failed);
    assert_eq!(reason(&receipt), "the model list could not be stored");
    assert_eq!(rig.settled(&bare).await.phase(), ReceiptPhase::Failed);
    rig.answer(Ok(listing(&["m1", "m2"]))).await;
    rig.until_models("claude", &["m1", "m2"]).await;
}

#[tokio::test]
async fn an_epoch_that_moves_without_an_account_event_starts_a_listing_and_voids_a_failure() {
    let mut rig = Rig::started().await;
    rig.account("c", "claude", "/home/c", true).await;
    rig.answer(Ok(listing(&["m1"]))).await;
    rig.until_models("claude", &["m1"]).await;
    // What an outage hold commits: the epoch, and an event of something else.
    let hold = |tx: &mut Tx| {
        tx.internal().accounts.get_mut("c").unwrap().probe_epoch += 1;
        tx.put(v1::Pool {
            pool_key: "unrelated".into(),
            ..Default::default()
        });
    };
    rig.write(hold).await;
    let call = rig.call().await;
    rig.write(hold).await;
    let failed = Err(DiscoveryError("unreachable".into()));
    call.answer.send(failed).expect("still asked");
    // The failure was of the old epoch, so the next listing does not wait.
    rig.answer(Ok(listing(&["m2"]))).await;
    rig.until_models("claude", &["m2"]).await;
}

#[tokio::test]
async fn a_failing_account_is_asked_again_but_refuses_nobody() {
    let mut rig = Rig::started().await;
    rig.account("c", "claude", "/home/c", true).await;
    rig.answer(Ok(listing(&["m1"]))).await;
    rig.until_models("claude", &["m1"]).await;
    rig.account("d", "claude", "/home/d", true).await;
    let first = rig.call().await;
    let asked = rig.ask("claude").await;
    first.answer.send(Ok(some(&["m1"], "d"))).unwrap();
    let second = rig.call().await;
    let start = second.at;
    second.answer.send(Ok(some(&["m1"], "d"))).unwrap();
    assert_eq!(rig.settled(&asked).await.phase(), ReceiptPhase::Completed);
    rig.barrier().await;
    tokio::time::pause();
    // The second failure in a row, so the second step of the backoff.
    let third = rig.calls.recv().await.expect("a retry");
    let waited = third.at.duration_since(start);
    assert!(waited >= RETRY_FIRST * 2, "{waited:?}");
    third.answer.send(Ok(listing(&["m1", "m2"]))).unwrap();
    tokio::time::resume();
    rig.until_models("claude", &["m1", "m2"]).await;
    rig.no_call().await;
}
