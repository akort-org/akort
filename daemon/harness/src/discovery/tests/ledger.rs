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

/// A request asked while the service was stopped, its stored row then changed by `sql` (`?1` is the request id).
async fn asked_then(rig: &Rig, sql: &'static str) -> String {
    let asked = rig.ask("codex").await;
    let id = asked.clone();
    rig.write(move |tx| assert_eq!(tx.sql.execute(sql, [id]).expect("sql"), 1))
        .await;
    asked
}

#[tokio::test]
async fn a_corrupt_request_fails_and_the_healthy_one_behind_it_is_served() {
    for sql in [
        "UPDATE outbox SET payload = x'' WHERE instr(intent_key, ?1)",
        "UPDATE outbox SET target_id = x'ff' WHERE instr(intent_key, ?1)",
        "UPDATE outbox SET target_id = x'ff', payload = x'7b' WHERE instr(intent_key, ?1)",
    ] {
        let mut rig = Rig::started().await;
        rig.sync.take().expect("running").stop().await;
        let corrupt = asked_then(&rig, sql).await;
        let healthy = rig.ask("codex").await;
        rig.start().await;
        let refused = rig.settled(&corrupt).await;
        assert_eq!(refused.phase(), ReceiptPhase::Failed, "{sql}");
        assert_eq!(reason(&refused), UNREADABLE_LISTING, "{sql}");
        let served = rig.settled(&healthy).await;
        assert_eq!(reason(&served), "Fake has no usable account", "{sql}");
        let open = crate::internal::read_sql(&rig.daemon, pending_listings).await;
        assert_eq!(open.expect("ledger"), [], "{sql}");
    }
}

#[tokio::test]
async fn a_request_naming_a_missing_receipt_fails_its_own() {
    let mut rig = Rig::started().await;
    rig.sync.take().expect("running").stop().await;
    let corrupt = asked_then(
        &rig,
        "UPDATE outbox SET payload = CAST(json_set(CAST(payload AS TEXT), '$.client_request_id', 'missing') AS BLOB)
         WHERE instr(intent_key, ?1)",
    )
    .await;
    rig.start().await;
    let refused = rig.settled(&corrupt).await;
    assert_eq!(refused.phase(), ReceiptPhase::Failed);
    assert_eq!(reason(&refused), UNREADABLE_LISTING);
    let open = crate::internal::read_sql(&rig.daemon, pending_listings).await;
    assert_eq!(open.expect("ledger"), []);
}

#[tokio::test]
async fn a_request_naming_the_receipt_of_another_fails_its_own_and_leaves_that_one() {
    let mut rig = Rig::started().await;
    let other = rig.ask("codex").await;
    let before = rig.settled(&other).await;
    rig.sync.take().expect("running").stop().await;
    let corrupt = asked_then(
        &rig,
        "UPDATE outbox SET payload = (SELECT payload FROM outbox WHERE kind = 'discover_models' AND state = 'done')
         WHERE instr(intent_key, ?1)",
    )
    .await;
    rig.start().await;
    let refused = rig.settled(&corrupt).await;
    assert_eq!(refused.phase(), ReceiptPhase::Failed);
    assert_eq!(reason(&refused), UNREADABLE_LISTING);
    assert_eq!(rig.receipt(&other).await, before);
}

#[tokio::test]
async fn a_corrupt_request_with_two_possible_receipts_is_closed_and_settles_neither() {
    let mut rig = Rig::started().await;
    rig.sync.take().expect("running").stop().await;
    let corrupt = asked_then(
        &rig,
        "UPDATE outbox SET payload = x'' WHERE instr(intent_key, ?1)",
    )
    .await;
    let id = corrupt.clone();
    rig.write(move |tx| {
        let copied = tx.sql.execute(
            "INSERT INTO receipts (actor, device_id, environment_id, client_request_id, method, request,
               receipt, committed_cursor, owner_epoch, command_digest)
             SELECT actor, 'another-device', environment_id, client_request_id, method, request,
               receipt, committed_cursor, owner_epoch, command_digest
             FROM receipts WHERE client_request_id = ?1",
            [id],
        );
        assert_eq!(copied.expect("receipt"), 1);
    })
    .await;
    rig.start().await;
    rig.barrier().await;
    assert_eq!(rig.receipt(&corrupt).await.phase(), ReceiptPhase::Accepted);
    let open = crate::internal::read_sql(&rig.daemon, pending_listings).await;
    assert_eq!(open.expect("ledger"), []);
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
