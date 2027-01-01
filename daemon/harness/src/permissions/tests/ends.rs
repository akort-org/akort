//! How a card ends without the owner, and when its reply stops being owed.

use super::*;

#[tokio::test]
async fn a_cancelled_ask_closes_its_card_and_withdraws() {
    let rig = Rig::asking("permit-cancel").await;
    let ticket = rig.waiting(bash("first")).await;
    rig.hub.cancel(&ask_key("first")).await;
    assert_eq!(verdict(ticket).await, Verdict::Withdrawn);
    assert_eq!(rig.open_cards(), 0);
    assert_eq!(rig.state(), Some(AgentState::Running));
    assert!(rig.outstanding().await.is_empty());
    // The provider may replay the ask before it replays the cancel.
    assert_eq!(rig.decided(bash("first")).await, Verdict::Withdrawn);
}

#[tokio::test]
async fn an_answered_card_is_owed_until_it_is_delivered_or_cancelled() {
    let rig = Rig::asking("permit-owed").await;
    drop(rig.waiting(bash("delivered")).await);
    let open = rig.outstanding().await;
    assert_eq!(open.len(), 1);
    assert_eq!((open[0].stream_seq, &open[0].decision), (Some(7), &None));
    rig.decide(ApprovalDecision::AllowOnce).await;
    let owed = rig.outstanding().await;
    assert_eq!(owed[0].key, ask_key("delivered"));
    assert_eq!(owed[0].decision, Some(Verdict::Allow));
    rig.hub.delivered(&ask_key("delivered")).await;
    assert!(rig.outstanding().await.is_empty());

    drop(rig.waiting(bash("cancelled")).await);
    rig.decide(ApprovalDecision::AllowOnce).await;
    assert_eq!(rig.outstanding().await.len(), 1);
    rig.hub.cancel(&ask_key("cancelled")).await;
    assert!(rig.outstanding().await.is_empty());
    assert_eq!(rig.decided(bash("cancelled")).await, Verdict::Withdrawn);
}

#[tokio::test]
async fn the_end_of_an_ask_without_a_card_writes_nothing() {
    let rig = Rig::new("permit-no-card", "implementer", None).await;
    assert_eq!(rig.decided(bash("allowed")).await, Verdict::Allow);
    let head = rig.daemon.head();
    rig.hub.delivered(&ask_key("allowed")).await;
    rig.hub.cancel(&ask_key("allowed")).await;
    assert_eq!(rig.daemon.head(), head);
}

#[tokio::test]
async fn settling_closes_every_card_of_its_attempt_only() {
    let rig = Rig::asking("permit-settle").await;
    drop(rig.waiting(bash("answered")).await);
    rig.decide(ApprovalDecision::AllowOnce).await;
    let ticket = rig.waiting(bash("open")).await;
    rig.tx(|tx| close_open_in_tx(tx, AGENT, &attempt(2))).await;
    assert_eq!(rig.outstanding().await.len(), 2, "another attempt's end");

    rig.tx(|tx| {
        close_open_in_tx(tx, AGENT, &attempt(1))?;
        let requests = tx.rows::<v1::OwnerRequest>();
        assert!(requests.values().all(|card| card.resolution.is_some()));
        Ok(())
    })
    .await;
    assert!(rig.outstanding().await.is_empty());
    assert_eq!(rig.state(), Some(AgentState::Running));
    assert_eq!(verdict(ticket).await, Verdict::Withdrawn);
}

#[tokio::test]
async fn recovery_keeps_the_cards_of_a_live_session_only() {
    for harness_state in [
        HandleState::Warm,
        HandleState::RecoveryHold,
        HandleState::Hibernated,
        HandleState::Closed,
    ] {
        let rig = Rig::asking("permit-recover").await;
        drop(rig.waiting(bash("answered")).await);
        rig.decide(ApprovalDecision::AllowOnce).await;
        drop(rig.waiting(bash("open")).await);
        ts::seed(&rig.daemon, ts::handle(&session(), harness_state)).await;

        PermissionHub::new(rig.daemon.clone())
            .recover()
            .await
            .expect("recover");
        let live = harness_state == HandleState::Warm;
        assert_eq!(rig.open_cards(), usize::from(live), "{harness_state:?}");
        let owed = rig.outstanding().await.len();
        assert_eq!(owed, if live { 2 } else { 0 }, "{harness_state:?}");
    }
}

/// An adapter closes such a card only when its session is reattached, which a held one never is.
#[tokio::test]
async fn recovery_closes_the_card_of_a_held_antigravity_session() {
    let rig = Rig::asking("permit-recover-acp").await;
    let held = ts::key(AGENT, "antigravity", "acct-2");
    let mut running = active(1, SESSION_GEN);
    running.key = AttemptKey {
        harness_key: held.harness_key.clone(),
        provider_key: held.provider_key.clone(),
        account_key: held.account_key.clone(),
    };
    ts::seed(&rig.daemon, ts::handle(&held, HandleState::Warm)).await;
    rig.set_active(Some(running)).await;
    drop(rig.waiting(bash("open")).await);
    ts::seed(&rig.daemon, ts::handle(&held, HandleState::RecoveryHold)).await;
    // The agent's other, warm session does not keep the card alive.
    rig.hub.recover().await.expect("recover");
    assert_eq!(rig.open_cards(), 0);
}

#[tokio::test]
async fn recovery_returns_err_when_transaction_fails() {
    let rig = Rig::asking("permit-recover-fence-err").await;
    drop(rig.waiting(bash("open")).await);
    rig.tx(|tx| {
        tx.sql
            .execute_batch("DROP TABLE session_handles")
            .expect("drop session_handles");
        Ok(())
    })
    .await;
    assert!(
        rig.hub.recover().await.is_err(),
        "unreadable fence must fail recovery"
    );
    assert_eq!(rig.open_cards(), 1);

    let rig = Rig::asking("permit-recover-savepoint-err").await;
    drop(rig.waiting(bash("open")).await);
    ts::seed(&rig.daemon, ts::handle(&session(), HandleState::Closed)).await;
    let bad_id = crate::state::ref_id(&rig.cards()[0].r#ref);
    rig.tx(move |tx| {
        tx.sql
            .execute_batch(&format!(
                "CREATE TRIGGER rollback_card BEFORE UPDATE ON entities \
                 WHEN NEW.kind = 'requests' AND NEW.id = '{bad_id}' \
                 BEGIN SELECT RAISE(ROLLBACK, 'gone'); END;"
            ))
            .expect("install rollback trigger");
        Ok(())
    })
    .await;
    assert!(
        rig.hub.recover().await.is_err(),
        "broken savepoint must fail recovery"
    );
    assert_eq!(rig.open_cards(), 1);

    let rig = Rig::asking("permit-recover-host-err").await;
    drop(rig.waiting(bash("open")).await);
    rig.daemon.shutdown();
    assert!(
        rig.hub.recover().await.is_err(),
        "stopped host must fail recovery"
    );
}

#[tokio::test]
async fn recovery_returns_ok_and_closes_other_cards_when_one_card_cannot_close() {
    let rig = Rig::asking("permit-recover-one-bad-card").await;
    drop(rig.waiting(bash("first")).await);
    drop(rig.waiting(bash("second")).await);
    ts::seed(&rig.daemon, ts::handle(&session(), HandleState::Closed)).await;
    let mut ids: Vec<String> = rig
        .cards()
        .iter()
        .map(|card| crate::state::ref_id(&card.r#ref))
        .collect();
    ids.sort();
    assert_eq!(ids.len(), 2);
    let (bad_id, good_id) = (ids[0].clone(), ids[1].clone());
    let trigger_id = bad_id.clone();
    rig.tx(move |tx| {
        tx.sql
            .execute_batch(&format!(
                "CREATE TRIGGER refuse_one_card BEFORE UPDATE ON entities \
                 WHEN NEW.kind = 'requests' AND NEW.id = '{trigger_id}' \
                 BEGIN SELECT RAISE(ABORT, 'card close fault'); END;"
            ))
            .expect("install abort trigger");
        Ok(())
    })
    .await;

    rig.hub
        .recover()
        .await
        .expect("one card that cannot close must not fail recovery");
    assert_eq!(rig.open_cards(), 1);
    let cards = rig.cards();
    let bad = cards
        .iter()
        .find(|card| crate::state::ref_id(&card.r#ref) == bad_id)
        .expect("bad card");
    let good = cards
        .iter()
        .find(|card| crate::state::ref_id(&card.r#ref) == good_id)
        .expect("good card");
    assert!(bad.resolution.is_none(), "faulted card stays open");
    assert!(good.resolution.is_some(), "healthy card is closed");
}
