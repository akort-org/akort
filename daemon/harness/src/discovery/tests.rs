mod endpoints;
mod ledger;
mod rig;

use akort_providers::provider::DiscoveryError;
use v1::{HarnessConnection, ReceiptPhase};

use super::listing::LISTING_LIMIT;
use super::*;
use rig::{Call, LIMIT, Rig, listing, reason};

fn connection(rig: &Rig, key: &str) -> HarnessConnection {
    rig.harness(key).connection()
}

#[tokio::test]
async fn a_boot_registers_every_provider_before_any_listing_and_a_restart_writes_nothing() {
    let mut rig = Rig::open(false);
    rig.account("c", "claude", "/home/c", true).await;
    rig.start().await;
    // Its listing hangs, and the rows are right all the same.
    let call = rig.call().await;
    assert_eq!(connection(&rig, "claude"), HarnessConnection::Connected);
    assert_eq!(rig.harness("claude").account_count, 1);
    for key in ["codex", "opencode", "local-v1"] {
        assert_eq!(connection(&rig, key), HarnessConnection::Available, "{key}");
    }
    call.answer.send(Ok(listing(&["m1", "m2"]))).unwrap();
    rig.until_models("claude", &["m1", "m2"]).await;
    let rows = |rig: &Rig| {
        rig.daemon.read(|state| {
            let models = state.rows::<v1::Model>().clone();
            let cells = state.rows::<crate::state::CapabilityRow>().clone();
            (state.rows::<v1::Harness>().clone(), models, cells)
        })
    };
    let before = rows(&rig);
    rig.restart().await;
    rig.answer(Ok(listing(&["m1", "m2"]))).await;
    // A request made now is answered by a second run, so the first one was stored by then.
    let asked = rig.ask("claude").await;
    rig.answer(Ok(listing(&["m1", "m2"]))).await;
    rig.settled(&asked).await;
    assert_eq!(rows(&rig), before);
}

#[tokio::test]
async fn the_connection_and_the_listing_follow_the_accounts() {
    let mut rig = Rig::started().await;
    rig.no_call().await;
    rig.account("c", "claude", "/home/c", true).await;
    rig.answer(Ok(listing(&["m1"]))).await;
    rig.until_models("claude", &["m1"]).await;
    assert_eq!(connection(&rig, "claude"), HarnessConnection::Connected);

    // The same account again, as a quota or health refresh writes it.
    let revision = rig.harness("claude").r#ref;
    rig.account("c", "claude", "/home/c", true).await;
    rig.no_call().await;
    assert_eq!(rig.harness("claude").r#ref, revision);

    rig.account("c", "claude", "/home/c", false).await;
    rig.no_call().await;
    assert_eq!(connection(&rig, "claude"), HarnessConnection::Available);
    assert_eq!(rig.harness("claude").account_count, 0);
    assert_eq!(rig.models("claude"), ["m1"]);

    rig.account("c", "claude", "/home/c", true).await;
    rig.answer(Ok(listing(&["m2"]))).await;
    rig.until_models("claude", &["m2"]).await;

    rig.write(|tx| {
        tx.remove::<v1::Account>("c");
    })
    .await;
    rig.no_call().await;
    assert_eq!(connection(&rig, "claude"), HarnessConnection::Available);
}

#[tokio::test]
async fn a_moved_endpoint_drops_the_running_listing_and_lists_the_new_address() {
    let mut rig = Rig::started().await;
    rig.account("gpu", "local_v1", "http://127.0.0.1:1", true)
        .await;
    let old = rig.call().await;
    let address = |call: &Call| call.accounts[0].endpoint.clone().map(|at| at.url);
    assert_eq!(address(&old).as_deref(), Some("http://127.0.0.1:1"));
    rig.account("gpu", "local_v1", "http://127.0.0.1:2", true)
        .await;
    // One at a time: the change waits for the running listing.
    rig.no_call().await;
    old.answer.send(Ok(listing(&["stale"]))).unwrap();
    let new = rig.call().await;
    assert_eq!(address(&new).as_deref(), Some("http://127.0.0.1:2"));
    assert_eq!(rig.models("local-v1"), Vec::<String>::new());
    assert!(!rig.harness("local-v1").handshake_verified);
    new.answer.send(Ok(listing(&["fresh"]))).unwrap();
    rig.until_models("local-v1", &["fresh"]).await;
    assert!(rig.harness("local-v1").handshake_verified);
    rig.no_call().await;
}

#[tokio::test]
async fn the_provider_is_given_the_home_of_each_account() {
    let mut rig = Rig::started().await;
    rig.write(|tx| {
        tx.sql
            .execute(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                   priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
                 VALUES ('c', 'claude', 'own-c', 'local', 0, 'local_harness', '/home/c', 1, 1)",
                [],
            )
            .expect("row");
    })
    .await;
    rig.account("c", "claude", "/home/c", true).await;
    let call = rig.call().await;
    assert_eq!(call.accounts[0].home, Some("/home/c".into()));
}

#[tokio::test]
async fn a_held_provider_never_lists_and_answers_with_its_reason() {
    let mut rig = Rig::started().await;
    rig.account("o", "opencode", "/home/o", true).await;
    rig.no_call().await;
    assert_eq!(connection(&rig, "opencode"), HarnessConnection::Available);
    let asked = rig.ask("opencode").await;
    let receipt = rig.settled(&asked).await;
    assert_eq!(receipt.phase(), ReceiptPhase::Failed);
    assert_eq!(reason(&receipt), "held here");
    rig.no_call().await;
}

#[tokio::test]
async fn a_degraded_listing_adds_models_and_a_complete_one_replaces_them() {
    let mut rig = Rig::started().await;
    rig.account("c", "claude", "/home/c", true).await;
    rig.answer(Ok(listing(&["m1"]))).await;
    rig.until_models("claude", &["m1"]).await;
    let degraded = ModelListing {
        degraded: vec!["one account did not answer".into()],
        ..listing(&["m2"])
    };
    let first = rig.ask("claude").await;
    rig.answer(Ok(degraded)).await;
    assert_eq!(rig.settled(&first).await.phase(), ReceiptPhase::Completed);
    assert_eq!(rig.models("claude"), ["m1", "m2"]);
    let second = rig.ask("claude").await;
    rig.answer(Ok(listing(&["m2"]))).await;
    rig.settled(&second).await;
    assert_eq!(rig.models("claude"), ["m2"]);
}

#[tokio::test]
async fn a_failed_listing_keeps_the_models_and_is_retried_ever_later() {
    let mut rig = Rig::started().await;
    rig.account("c", "claude", "/home/c", true).await;
    rig.answer(Ok(listing(&["m1"]))).await;
    rig.until_models("claude", &["m1"]).await;
    rig.account("d", "claude", "/home/d", true).await;
    let first = rig.call().await;
    rig.barrier().await;
    tokio::time::pause();
    let mut last = first.at;
    let fail = |call: Call| {
        let failed = Err(DiscoveryError("unreachable".into()));
        call.answer.send(failed).expect("still asked");
    };
    fail(first);
    let failed_at = Instant::now();
    let mut waits = Vec::new();
    for _ in 0..7 {
        let call = rig.calls.recv().await.expect("a retry");
        waits.push(call.at.duration_since(last.max(failed_at)).as_secs());
        last = call.at;
        assert_eq!(rig.models("claude"), ["m1"]);
        fail(call);
    }
    assert_eq!(waits, [30, 60, 120, 240, 480, 600, 600]);
    let call = rig.calls.recv().await.expect("a retry");
    tokio::time::resume();
    call.answer.send(Ok(listing(&["m2"]))).unwrap();
    rig.until_models("claude", &["m2"]).await;
}

#[tokio::test]
async fn a_failure_is_not_retried_once_no_account_is_left() {
    let mut rig = Rig::started().await;
    rig.account("c", "claude", "/home/c", true).await;
    rig.answer(Err(DiscoveryError("unreachable".into()))).await;
    let asked = rig.ask("claude").await;
    let call = rig.call().await;
    rig.account("c", "claude", "/home/c", false).await;
    rig.barrier().await;
    call.answer.send(Ok(listing(&["stale"]))).unwrap();
    let receipt = rig.settled(&asked).await;
    assert_eq!(receipt.phase(), ReceiptPhase::Failed);
    assert_eq!(reason(&receipt), "Fake has no usable account");
    assert_eq!(rig.models("claude"), Vec::<String>::new());
    rig.barrier().await;
    tokio::time::pause();
    tokio::time::sleep(RETRY_CAP * 2).await;
    assert!(rig.calls.try_recv().is_err(), "no retry without an account");
}

#[tokio::test]
async fn a_failure_is_forgotten_once_its_accounts_are_listed_already() {
    let mut rig = Rig::started().await;
    rig.account("c", "claude", "/home/c", true).await;
    rig.answer(Ok(listing(&["m1"]))).await;
    rig.until_models("claude", &["m1"]).await;
    rig.account("d", "claude", "/home/d", true).await;
    let asked = rig.ask("claude").await;
    rig.answer(Err(DiscoveryError("unreachable".into()))).await;
    rig.answer(Err(DiscoveryError("unreachable".into()))).await;
    rig.settled(&asked).await;
    rig.account("d", "claude", "/home/d", false).await;
    rig.barrier().await;
    tokio::time::pause();
    tokio::time::sleep(RETRY_CAP * 2).await;
    assert!(rig.calls.try_recv().is_err(), "no retry for another set");
}

#[tokio::test]
async fn a_listing_that_never_ends_is_cut_off() {
    let mut rig = Rig::started().await;
    rig.account("c", "claude", "/home/c", true).await;
    let hung = rig.call().await;
    rig.barrier().await;
    tokio::time::pause();
    let next = rig.calls.recv().await.expect("a retry");
    let waited = next.at.duration_since(hung.at);
    assert!(waited >= LISTING_LIMIT + RETRY_FIRST, "{waited:?}");
}

#[tokio::test]
async fn requests_are_answered_with_the_result_of_a_listing_that_began_after_them() {
    let mut rig = Rig::started().await;
    rig.account("c", "claude", "/home/c", true).await;
    let running = rig.call().await;
    let (first, second) = (rig.ask("claude").await, rig.ask("claude").await);
    rig.no_call().await;
    running.answer.send(Ok(listing(&["m1"]))).unwrap();
    // One run answers both.
    rig.answer(Ok(listing(&["m1", "m2"]))).await;
    for asked in [&first, &second] {
        let receipt = rig.settled(asked).await;
        assert_eq!(receipt.phase(), ReceiptPhase::Completed);
        assert_eq!(receipt.result, rig.harness("claude").r#ref);
    }
    let third = rig.ask("claude").await;
    rig.answer(Err(DiscoveryError("unreachable".into()))).await;
    let receipt = rig.settled(&third).await;
    assert_eq!(receipt.phase(), ReceiptPhase::Failed);
    assert_eq!(reason(&receipt), "unreachable");
    rig.no_call().await;
}

#[tokio::test]
async fn a_request_without_a_usable_account_fails_with_that_reason() {
    let rig = Rig::started().await;
    let asked = rig.ask("codex").await;
    let receipt = rig.settled(&asked).await;
    assert_eq!(receipt.phase(), ReceiptPhase::Failed);
    assert_eq!(reason(&receipt), "Fake has no usable account");
}

#[tokio::test]
async fn requests_of_an_earlier_boot_are_answered() {
    let mut rig = Rig::started().await;
    rig.sync.take().expect("running").stop().await;
    let asked = rig.ask("codex").await;
    rig.start().await;
    assert_eq!(rig.settled(&asked).await.phase(), ReceiptPhase::Failed);
    let open = crate::internal::read_sql(&rig.daemon, pending_listings).await;
    assert_eq!(open.expect("ledger"), []);
}

#[tokio::test]
async fn a_request_that_does_not_name_its_asker_is_closed_without_an_answer() {
    let mut rig = Rig::started().await;
    rig.sync.take().expect("running").stop().await;
    let nameless = rig.ask("codex").await;
    let id = nameless.clone();
    rig.write(move |tx| {
        let changed = tx.sql.execute(
            "UPDATE outbox SET payload = x''
             WHERE kind = 'discover_models' AND instr(intent_key, ?1)",
            [id],
        );
        assert_eq!(changed.expect("outbox"), 1);
    })
    .await;
    rig.start().await;
    rig.barrier().await;
    assert_eq!(rig.receipt(&nameless).await.phase(), ReceiptPhase::Accepted);
    let open = crate::internal::read_sql(&rig.daemon, pending_listings).await;
    assert_eq!(open.expect("ledger"), []);
}

#[tokio::test]
async fn demo_data_keeps_its_catalogue_and_answers_requests() {
    let mut rig = Rig::open(true);
    let before = rig.harness("claude");
    rig.start().await;
    let asked = rig.ask("claude").await;
    let receipt = rig.settled(&asked).await;
    assert_eq!(receipt.phase(), ReceiptPhase::Failed);
    assert!(reason(&receipt).contains("demo data"), "{receipt:?}");
    assert!(rig.calls.try_recv().is_err(), "no listing may start");
    assert_eq!(rig.harness("claude"), before);
}

#[tokio::test]
async fn stopping_ends_a_hung_listing() {
    let mut rig = Rig::started().await;
    rig.account("c", "claude", "/home/c", true).await;
    let hung = rig.call().await;
    let stop = rig.sync.take().expect("running").stop();
    assert!(tokio::time::timeout(LIMIT, stop).await.is_ok());
    assert!(hung.answer.is_closed(), "the listing was dropped");
}
