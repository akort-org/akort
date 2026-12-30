use akort_daemon_mission::mission::rotation::test_support::{
    CRITICAL_ENVELOPE_HEAD, next_ordinal, seed_text,
};

use super::*;
use crate::tokens::{MAX_DELTA_PREAMBLE_TOKENS, estimate_tokens};

#[tokio::test]
async fn seed_renders_ledger_and_overflow_points_to_scope_manage() {
    let (_dir, daemon) = setup("ship rotation").await;
    let intent = observe(&daemon, 200_000).await.recorded.unwrap();
    let record = seed_record_id(LEAD, intent.rotation_gen);
    assert_eq!(intent.seed_ref.as_deref(), Some(record.as_str()));
    let seed = daemon.read(|s| {
        String::from_utf8(
            s.get::<v1::Chunk>(&format!("{record}/0"))
                .unwrap()
                .data
                .clone(),
        )
        .unwrap()
    });
    assert!(seed.contains("Objective: ship rotation"));
    assert!(seed.contains("- keep the wire additive"));
    assert!(seed.contains("- c-open: rotation applies"));
    assert!(!seed.contains("c-done"));
    assert!(estimate_tokens(&seed) <= seed_budget_tokens());
    daemon.shutdown();

    let (_dir, daemon) = setup(&"x".repeat(3_000)).await;
    let intent = observe(&daemon, 200_000).await.recorded.unwrap();
    let record = intent.seed_ref.unwrap();
    let seed = daemon.read(|s| {
        String::from_utf8(
            s.get::<v1::Chunk>(&format!("{record}/0"))
                .unwrap()
                .data
                .clone(),
        )
        .unwrap()
    });
    assert!(seed.contains("scope_manage(action=\"get\")"));
    assert!(!seed.contains("xxxx"));
    daemon.shutdown();
}

#[tokio::test]
async fn apply_restarts_compact_writes_pointer_marker_and_is_idempotent() {
    let (_dir, daemon) = setup("ship").await;
    observe(&daemon, 170_000).await;
    observe(&daemon, 191_000).await.recorded.unwrap();
    let before = daemon.read(|s| {
        (
            s.get::<v1::Agent>(LEAD).cloned().unwrap(),
            s.get::<v1::Agent>(CHILD).cloned().unwrap(),
            s.get::<v1::FileLock>(LOCK).cloned().unwrap(),
        )
    });
    edit_meta(&daemon, |m| m.turn_settled = true).await;
    daemon.apply_rotation(LEAD, 1).await.unwrap();
    let after_first = markers(&daemon);
    assert_eq!(apply(&daemon, 1).await, Ok(false), "replay is a no-op");
    daemon.apply_rotation(LEAD, 1).await.unwrap();
    assert_eq!(
        markers(&daemon),
        after_first,
        "replay writes no second marker"
    );

    let tail: Vec<_> = after_first.iter().rev().take(2).rev().collect();
    assert_eq!(
        tail.iter().map(|i| label(i)).collect::<Vec<_>>(),
        ["restarted:compact", "rotation_seed:1"]
    );
    let new_turn = meta(&daemon).turn_id;
    assert!(
        tail.iter()
            .all(|i| i.turn_id == new_turn && i.wave_id == WAVE)
    );
    let seed = daemon.read(|s| (seed_line(s, tail[0]), seed_line(s, tail[1])));
    assert_eq!(seed.0, None);
    let seed = seed.1.unwrap();
    assert!(seed.starts_with("Rotation seed (gen 1)") && seed.contains("Objective: ship"));
    assert!(estimate_tokens(&seed) <= seed_budget_tokens());

    let m = meta(&daemon);
    assert_eq!(m.rotation.as_ref().unwrap().state, RotationState::Applied);
    assert_eq!(m.turn_generation, 2);
    let after = daemon.read(|s| {
        (
            s.get::<v1::Agent>(LEAD).cloned().unwrap(),
            s.get::<v1::Agent>(CHILD).cloned().unwrap(),
            s.get::<v1::FileLock>(LOCK).cloned().unwrap(),
        )
    });
    assert_eq!(
        (
            crate::state::ref_id(&after.0.r#ref),
            &after.0.parent_id,
            &after.0.wave_id,
            after.0.child_count
        ),
        (
            crate::state::ref_id(&before.0.r#ref),
            &before.0.parent_id,
            &before.0.wave_id,
            before.0.child_count
        )
    );
    assert_eq!(after.1, before.1, "children untouched");
    assert_eq!(after.2, before.2, "file locks untouched");
    daemon.shutdown();
}

#[tokio::test]
async fn oversized_seed_fits_the_real_critical_meter_and_does_not_stall_later_deltas() {
    use crate::mcp::preamble::{
        DeltaPreambleBuilder, PreambleResult, commit_delivered_cursors, initialize_cursors_at_head,
    };
    let objective = "a".repeat(1_200);
    let (_dir, daemon) = setup(&objective).await;
    initialize_cursors_at_head(&daemon, LEAD).await.unwrap();
    observe(&daemon, 195_000).await.recorded.unwrap();
    edit_meta(&daemon, |m| m.turn_settled = true).await;
    daemon.apply_rotation(LEAD, 1).await.unwrap();

    let seed = seed_of(&daemon, 1).unwrap();
    assert!(
        estimate_tokens(&format!("{CRITICAL_ENVELOPE_HEAD}{seed}")) <= MAX_DELTA_PREAMBLE_TOKENS
    );
    let builder = DeltaPreambleBuilder::new();
    let first = builder.build(&daemon, LEAD, None).await.unwrap();
    let PreambleResult::Delta {
        text,
        deferred_critical_count,
        ..
    } = &first
    else {
        panic!("expected a delta, got {first:?}");
    };
    assert!(text.contains(&seed), "seed rendered whole: {text}");
    assert_eq!(*deferred_critical_count, 0);
    assert!(first.estimated_tokens() <= MAX_DELTA_PREAMBLE_TOKENS);
    commit_delivered_cursors(&daemon, LEAD, first.pending_cursors())
        .await
        .unwrap();

    set_live_session(&daemon, 3).await;
    let next = observe_agent(&daemon, LEAD, 170_000, Some(3)).await;
    assert_eq!(next.advised_gen, Some(2));
    let later = builder.build(&daemon, LEAD, None).await.unwrap();
    assert!(
        later.as_str().contains("context pressure"),
        "later delta delivered: {}",
        later.as_str()
    );
    assert!(!later.as_str().contains(&seed), "the seed is not replayed");
    daemon.shutdown();
}

#[tokio::test]
async fn seed_resolves_after_reopening_the_store() {
    let (dir, daemon) = setup("survive restart").await;
    observe(&daemon, 195_000).await.recorded.unwrap();
    edit_meta(&daemon, |m| m.turn_settled = true).await;
    daemon.apply_rotation(LEAD, 1).await.unwrap();
    daemon.shutdown();
    drop(daemon);

    let reopened = crate::domain_tests::open(
        DaemonConfig::new(&dir.0).with_clock(Arc::new(ManualClock::new(at(11, 0)))),
    )
    .unwrap();
    let seed = seed_of(&reopened, 1);
    assert!(seed.unwrap().contains("Objective: survive restart"));
    assert_eq!(
        meta(&reopened).rotation.unwrap().state,
        RotationState::Applied
    );
    assert_eq!(
        apply(&reopened, 1).await,
        Ok(false),
        "replay after reopen stays a no-op"
    );
    reopened.shutdown();
}

#[tokio::test]
async fn near_budget_seed_inlines_one_step_over_points_and_matches_the_real_envelope() {
    use crate::mcp::preamble::{DeltaPreambleBuilder, PreambleResult, initialize_cursors_at_head};
    let budget = seed_budget_tokens();
    let objective = |n: usize| "a".repeat(n);
    let n = (0..4 * MAX_DELTA_PREAMBLE_TOKENS)
        .rev()
        .find(|n| seed_text(1, Some(&ledger(objective(*n)))).contains("Objective: a"))
        .unwrap();
    let inline = seed_text(1, Some(&ledger(objective(n))));
    assert!(
        estimate_tokens(&inline) >= budget - 1,
        "within a token of the budget"
    );
    assert!(inline.contains("Objective: a"));
    let over = seed_text(1, Some(&ledger(objective(n + 2))));
    assert!(over.contains("scope_manage(action=\"get\")") && !over.contains("Objective:"));

    let (_dir, daemon) = setup(&objective(n)).await;
    initialize_cursors_at_head(&daemon, LEAD).await.unwrap();
    observe(&daemon, 195_000).await.recorded.unwrap();
    edit_meta(&daemon, |m| m.turn_settled = true).await;
    daemon.apply_rotation(LEAD, 1).await.unwrap();
    daemon
        .host(|tx| {
            for i in 0..6u64 {
                let id = format!("handoff-after-seed-{i}");
                let ordinal = next_ordinal(tx, THREAD)?;
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", &id, 1)),
                    thread_id: THREAD.into(),
                    ordinal,
                    body: Some(v1::transcript_item::Body::Handoff(v1::HandoffNotice {
                        pin_generation: 100 + i,
                        from_account_key: "account-before-the-handoff".into(),
                        to_account_key: "account-after-the-handoff".into(),
                        ..Default::default()
                    })),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let built = DeltaPreambleBuilder::new()
        .build(&daemon, LEAD, None)
        .await
        .unwrap();
    let PreambleResult::Delta {
        text,
        deferred_critical_count,
        ..
    } = &built
    else {
        panic!("expected a delta, got {built:?}");
    };
    assert!(
        text.starts_with(CRITICAL_ENVELOPE_HEAD),
        "the duplicated envelope literal matches the preamble: {text}"
    );
    assert!(
        text.contains(&inline),
        "near-budget seed rendered whole: {text}"
    );
    assert!(
        *deferred_critical_count > 0 && text.contains("[OVERFLOW]"),
        "a real overflow pointer is rendered after the seed: {text}"
    );
    assert!(built.estimated_tokens() <= MAX_DELTA_PREAMBLE_TOKENS);
    daemon.shutdown();
}
