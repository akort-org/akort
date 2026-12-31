use akort_daemon_harness::settle::{POISON_AFTER, Settled, TICK_BYTES, TICK_TOOLS};
use akort_daemon_harness::transcript::{SEGMENT_BYTES, TOOL_SUMMARY_BYTES};
use akort_daemon_kernel::usage::UsageSample;

use super::*;

#[tokio::test]
async fn early_settle_held_until_started_then_flushed() {
    let rig = rig("tr-early");
    let attempt = rig.deliver("intent-early").await;
    rig.text.on_text(AGENT, &attempt, "hello ").await;
    rig.text.on_text(AGENT, &attempt, "world").await;
    let mut ticket = rig.finish(&attempt).await;

    let idle = rig.ledger.tick().await;
    assert_eq!(
        idle.transactions, 0,
        "nothing is written before the dispatch commits"
    );
    assert!(rig.rows(&attempt).is_empty());

    rig.ledger.started("intent-early").await;
    let tick = rig.ledger.tick().await;

    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(tick.transactions, 1);
    assert_eq!(tick.writes.segments, 1);
    assert_eq!(rig.text(&attempt), "hello world");
    assert_eq!(rig.state(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn callbacks_enqueue_without_waiting_for_a_tick() {
    let rig = rig("tr-nonblocking");
    let attempt = rig.started("intent-nb").await;
    rig.text.on_text(AGENT, &attempt, "streamed").await;
    rig.settle
        .on_turn_settled(AGENT, &attempt, TurnOutcome::Completed)
        .await;
    rig.ledger.started("intent-nb").await;
    assert_eq!(
        rig.state(),
        (Some(v1::AgentState::Running), false),
        "returned before any tick ran"
    );

    let mut ticket = rig.ledger.ticket("intent-nb").expect("ticket");
    rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(rig.state(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn forgotten_attempt_writes_nothing() {
    let rig = rig("tr-forget");
    let attempt = rig.deliver("intent-forget").await;
    let frames = rig.transcript_frames();
    rig.text.on_text(AGENT, &attempt, "never persisted").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.ledger.forget("intent-forget");
    rig.ledger.started("intent-forget").await;

    assert_eq!(rig.ledger.tick().await.transactions, 0);
    assert_eq!(ticket.try_settled(), None);
    assert!(rig.rows(&attempt).is_empty());
    assert_eq!(rig.transcript_frames(), frames);
    assert_eq!(rig.state(), (Some(v1::AgentState::Running), false));
}

#[tokio::test]
async fn rejected_attempts_write_and_settle_nothing() {
    let rig = rig("tr-rejected");
    let attempt = rig.started("intent-real").await;
    let stranger = TurnAttempt {
        intent_key: "intent-unknown".into(),
        ..attempt.clone()
    };
    let superseded = TurnAttempt {
        turn_generation: 7,
        ..attempt.clone()
    };
    for other in [&stranger, &superseded] {
        rig.text.on_text(AGENT, other, "foreign").await;
        rig.text
            .on_tool_call(AGENT, other, tool("bash", "{}"))
            .await;
        rig.settle
            .on_turn_settled(AGENT, other, TurnOutcome::Completed)
            .await;
    }
    rig.text.on_text(AGENT, &attempt, "own").await;
    let tick = rig.ledger.tick().await;
    assert_eq!(tick.writes.segments, 1);
    assert_eq!(tick.writes.tools, 0);
    assert!(tick.terminals.is_empty());
    assert_eq!(rig.text(&attempt), "own");
    assert_eq!(rig.state(), (Some(v1::AgentState::Running), false));
}

#[tokio::test]
async fn stale_or_uncertain_settle_drops_terminal_commits_output_never_holds() {
    let rig = rig("tr-stale");
    let attempt = rig.started("intent-stale").await;
    rig.daemon
        .host(|tx| {
            let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
            agent.overlay = Some(Default::default());
            tx.put(agent);
            Ok(())
        })
        .await
        .expect("host")
        .expect("overlay");
    rig.text.on_text(AGENT, &attempt, "kept").await;
    let mut ticket = rig.finish(&attempt).await;

    let tick = rig.ledger.tick().await;

    assert!(!tick.failed);
    assert_eq!(ticket.try_settled(), Some(Settled::Dropped));
    assert_eq!(rig.text(&attempt), "kept");
    assert_eq!(rig.state(), (Some(v1::AgentState::Running), false));
    assert!(rig.hold().is_none());
    for _ in 0..3 {
        assert_eq!(rig.ledger.tick().await.transactions, 0);
    }
}

#[tokio::test]
async fn utf8_boundary_split() {
    let rig = rig("tr-utf8");
    let attempt = rig.started("intent-utf8").await;
    // 3 bytes then 4-byte chars, so neither 8 KiB nor 64 KiB lands on a char boundary.
    let text = format!("abc{}", "😀".repeat(20_000));
    rig.text.on_text(AGENT, &attempt, &text).await;
    let mut ticket = rig.finish(&attempt).await;

    let ticks = ticks_to_settle(&rig).await;

    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    let rows = rig.rows(&attempt);
    assert!(texts(&rows).iter().all(|len| *len <= SEGMENT_BYTES));
    assert!(
        texts(&rows)
            .iter()
            .any(|len| *len < SEGMENT_BYTES && *len > SEGMENT_BYTES - 4)
    );
    assert_eq!(rig.text(&attempt), text);
    assert_eq!(
        ticks, 2,
        "65,535 bytes on tick 1 (char boundary), the rest and the settle on tick 2"
    );
}

#[tokio::test]
async fn backlog_200k_settles_after_full_drain_tick4() {
    let rig = rig("tr-backlog");
    let attempt = rig.started("intent-backlog").await;
    let chunk = "x".repeat(1024);
    for _ in 0..200 {
        rig.text.on_text(AGENT, &attempt, &chunk).await;
    }
    let mut ticket = rig.finish(&attempt).await;

    for tick in 1..=3 {
        let report = rig.ledger.tick().await;
        assert!(report.terminals.is_empty(), "tick {tick} still has backlog");
        assert_eq!(report.writes.segments, TICK_BYTES / SEGMENT_BYTES);
        assert_eq!(rig.state(), (Some(v1::AgentState::Running), false));
    }
    let report = rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(report.writes.segments, 1);
    assert_eq!(rig.text(&attempt).len(), 200 * 1024);
    assert_eq!(rig.state(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn burst_multiple_segments_one_tick() {
    let rig = rig("tr-burst");
    let attempt = rig.started("intent-burst").await;
    let frames = rig.transcript_frames();
    rig.text
        .on_text(AGENT, &attempt, &"a".repeat(20 * 1024))
        .await;
    rig.text
        .on_tool_call(
            AGENT,
            &attempt,
            tool(
                "read_file",
                &format!("{{\"path\":\"{}\"}}", "p".repeat(2_000)),
            ),
        )
        .await;
    for _ in 0..100 {
        rig.text.on_text(AGENT, &attempt, "b").await;
    }

    let first = rig.ledger.tick().await;
    assert_eq!(
        (
            first.transactions,
            first.writes.segments,
            first.writes.tools
        ),
        (1, 4, 1)
    );
    assert_eq!(
        rig.transcript_frames() - frames,
        5,
        "one frame per segment and tool row"
    );

    rig.text.on_text(AGENT, &attempt, "c").await;
    let second = rig.ledger.tick().await;
    assert_eq!(
        (second.writes.segments, second.writes.tools),
        (1, 0),
        "the open segment is rewritten in place"
    );

    let rows = rig.rows(&attempt);
    assert_eq!(texts(&rows), vec![8192, 8192, 4096, 0, 101]);
    let Some(v1::transcript_item::Body::Tool(summary)) = &rows[3].body else {
        panic!("tool row");
    };
    assert_eq!(summary.tool_key, "read_file");
    assert_eq!(summary.summary.len(), TOOL_SUMMARY_BYTES);
    assert_eq!(rows[4].r#ref.as_ref().map(|r| r.revision), Some(2));
    let ordinals: Vec<u64> = rows.iter().map(|r| r.ordinal).collect();
    assert!(
        ordinals.windows(2).all(|w| w[1] == w[0] + 1),
        "{ordinals:?}"
    );
}

#[tokio::test]
async fn tool_rows_capped_per_tick() {
    let rig = rig("tr-tool-cap");
    let attempt = rig.started("intent-tools").await;
    for _ in 0..100 {
        rig.text.on_tool_call(AGENT, &attempt, tool("t", "")).await;
    }
    let mut ticket = rig.finish(&attempt).await;

    let mut tools = Vec::new();
    loop {
        let report = rig.ledger.tick().await;
        tools.push(report.writes.tools);
        if !report.terminals.is_empty() {
            break;
        }
    }
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(tools, vec![TICK_TOOLS, 16, 16, 16, 16, 16, 4]);
}

#[tokio::test]
async fn intervening_row_closes_the_open_segment() {
    let rig = rig("tr-intervene");
    let attempt = rig.started("intent-intervene").await;
    rig.text.on_text(AGENT, &attempt, "before ").await;
    rig.ledger.tick().await;
    let thread = rig.rows(&attempt)[0].thread_id.clone();
    rig.daemon
        .host(move |tx| {
            let max = tx.transcripts().max_ordinal(&thread).expect("newest");
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "owner-note", 1)),
                thread_id: thread,
                turn_id: "turn-owner".into(),
                ordinal: max + 1,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "owner".into(),
                    text: "steer".into(),
                    ..Default::default()
                })),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("owner row");

    rig.text.on_text(AGENT, &attempt, "after").await;
    let report = rig.ledger.tick().await;

    assert_eq!(report.writes.segments, 1);
    let rows = rig.rows(&attempt);
    assert_eq!(
        texts(&rows),
        vec![7, 5],
        "a new segment follows the owner row"
    );
    assert_eq!(rows[0].r#ref.as_ref().map(|r| r.revision), Some(1));
    let owner = transcript_item(&rig.daemon, "owner-note").map(|item| item.ordinal);
    assert!(rows[0].ordinal < owner.unwrap() && owner.unwrap() < rows[1].ordinal);
}

#[tokio::test]
async fn wal_reopen_and_sync_events_frames() {
    let rig = rig("tr-wal");
    let attempt = rig.started("intent-wal").await;
    let frames = rig.transcript_frames();
    rig.text.on_text(AGENT, &attempt, "durable ").await;
    rig.ledger.tick().await;
    rig.text.on_text(AGENT, &attempt, "text").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(
        rig.transcript_frames() - frames,
        2,
        "two ticks, one frame each for the one segment"
    );

    let Rig { dir, daemon, .. } = rig;
    shutdown(daemon);
    let daemon = open_seeded(&dir, clock());
    let reopened = with_daemon(dir, daemon);
    assert_eq!(reopened.text(&attempt), "durable text");
    assert_eq!(reopened.state(), (Some(v1::AgentState::Waiting), true));
    let cursors: Vec<i64> = {
        let conn = rusqlite::Connection::open_with_flags(
            reopened.daemon.database_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open");
        let mut stmt = conn
            .prepare("SELECT cursor FROM event_log WHERE aggregate_kind = 'transcript' ORDER BY cursor DESC LIMIT 2")
            .expect("prepare");
        stmt.query_map([], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    assert_eq!(cursors.len(), 2);
    assert!(
        cursors[0] > cursors[1],
        "each tick's frame has its own cursor"
    );
}

#[tokio::test]
async fn failed_tick_rolls_back_and_replays_buffers() {
    let rig = rig("tr-rollback");
    let attempt = rig.started("intent-rollback").await;
    let frames = rig.transcript_frames();
    rig.text.on_text(AGENT, &attempt, "replayed").await;
    let mut ticket = rig.finish(&attempt).await;

    // A deferred foreign key fails COMMIT after every savepoint succeeds.
    rig.exec(
        "CREATE TRIGGER fail_commit AFTER INSERT ON event_log BEGIN \
         INSERT OR IGNORE INTO effect_observations (effect_key, observation_id, outcome, archived, conflicting, observed_cursor) \
         VALUES ('__fail_commit__', 'obs', 'fail', 0, 0, 0); END",
    );
    for _ in 0..2 * POISON_AFTER + 1 {
        let failed = rig.ledger.tick().await;
        assert_eq!((failed.transactions, failed.failed), (1, true));
        assert!(
            failed.faults.is_empty(),
            "an unattributable failure blames no attempt"
        );
    }
    assert!(
        rig.rows(&attempt).is_empty(),
        "the tick's rows rolled back with it"
    );
    assert_eq!(rig.transcript_frames(), frames);
    assert_eq!(rig.state(), (Some(v1::AgentState::Running), false));

    rig.exec("DROP TRIGGER fail_commit");
    let replay = rig.ledger.tick().await;
    assert_eq!(
        ticket.try_settled(),
        Some(Settled::Settled),
        "never struck, so never held"
    );
    assert_eq!(replay.writes.segments, 1);
    assert_eq!(rig.text(&attempt), "replayed");
    assert_eq!(rig.state(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn thread_watermark_commits_with_the_settle_and_rolls_back_with_it() {
    const ACCOUNT: &str = ids::ACCOUNT_NORTH;
    let rig = rig("tr-watermark");
    let attempt = rig.started("intent-watermark").await;
    let usage = UsageSample {
        context_tokens: 7,
        ..UsageSample::default()
    };
    rig.settle.on_attempt_usage(AGENT, &attempt, usage).await;
    rig.settle
        .on_thread_watermark(AGENT, &attempt, ACCOUNT, "thread-1", 500)
        .await;
    let mut ticket = rig.finish(&attempt).await;

    rig.fail_settles(true);
    assert_eq!(rig.ledger.tick().await.faults, ["intent-watermark"]);
    assert_eq!(
        rig.settle.thread_watermark(ACCOUNT, "thread-1").await,
        0,
        "the rolled-back tick moved nothing; the attempt's usage and watermark stay buffered whole"
    );
    rig.fail_settles(false);
    rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(rig.settle.thread_watermark(ACCOUNT, "thread-1").await, 500);
    assert_eq!(rig.settle.thread_watermark(ACCOUNT, "other").await, 0);

    let later = rig.started("intent-later").await;
    rig.settle
        .on_thread_watermark(AGENT, &later, ACCOUNT, "thread-1", 300)
        .await;
    let mut ticket = rig.finish(&later).await;
    rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(
        rig.settle.thread_watermark(ACCOUNT, "thread-1").await,
        500,
        "a total never lowers"
    );
}
