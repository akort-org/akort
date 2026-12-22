use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use akort_proto::v1::transcript_read_bounds::Start;

use super::super::redact_window_groups;
use super::select_transcript_window_sql_with_stats;
use crate::harness::pool::TurnAttempt;
use crate::harness::transcript::{Cursor as TranscriptCursor, Output, SEGMENT_BYTES, write_in_tx};
use crate::state::DaemonState;

fn insert_row(sql: &rusqlite::Connection, item: &v1::TranscriptItem) {
    crate::transcript::test_support::seed(sql, item.clone());
}

#[test]
fn writer_backed_resumed_attempt_masks_split_bearer_across_intervening_events() {
    let mut state = DaemonState::default();
    state.tables.agents.insert(
        "agent-w".into(),
        v1::Agent {
            r#ref: Some(v1::Ref {
                kind: "agents".into(),
                id: "agent-w".into(),
                revision: 1,
                environment_id: "env".into(),
            }),
            thread_id: "thread-w".into(),
            title: "worker".into(),
            ..Default::default()
        },
    );
    let attempt = TurnAttempt {
        turn_id: "turn-w1".into(),
        intent_key: "att-resume-1".into(),
        turn_generation: 1,
    };
    crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let (cursor, _) = write_in_tx(
            tx,
            "agent-w",
            &attempt,
            TranscriptCursor::default(),
            &[Output::Text(
                "export TOKEN=akort-agent:tok-split:012345".into(),
            )],
        )
        .expect("tick 1");
        // Intervening system wake notice between ticks closes the open segment.
        let sys_ordinal = tx.transcripts().max_ordinal("thread-w").expect("newest") + 1;
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", "transcript-sys-wake-1", 1)),
            thread_id: "thread-w".into(),
            turn_id: String::new(),
            ordinal: sys_ordinal,
            body: Some(Body::Text(v1::TextSegment {
                author_id: "system".into(),
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32),
                text: "status-check-ok".into(),
                ..Default::default()
            })),
            ..Default::default()
        });
        // Tick 2 resumes the same output attempt
        // so `open.ordinal != latest` closes tick 1's segment and writes a new segment for the
        // bearer tail, then emits an Output::Tool and independent post-tool text.
        let (_cursor2, _) = write_in_tx(
            tx,
            "agent-w",
            &attempt,
            cursor,
            &[
                Output::Text("6789abcdef after-half".into()),
                Output::Tool {
                    key: "bash".into(),
                    summary: "tool-runs-clean".into(),
                },
                Output::Text("post-tool-intact".into()),
            ],
        )
        .expect("tick 2");
        let written = tx
            .transcripts()
            .thread_range("thread-w", 0..=u64::MAX)
            .expect("rows");
        assert_eq!(
            written.len(),
            5,
            "tick1, sys, tick2-text, tick2-tool, tick2-post"
        );
        // Full page via SQL selector.
        let (full_win, _) = select_transcript_window_sql_with_stats(
            tx.sql,
            "thread-w",
            &v1::TranscriptReadBounds::default(),
        )
        .expect("full");
        let full_texts = redact_window_groups(&full_win.rows, &full_win.groups);
        assert_eq!(full_texts[0], "export TOKEN=[redacted]");
        assert_eq!(full_texts[1], "status-check-ok");
        assert_eq!(full_texts[2], "[redacted] after-half");
        assert_eq!(full_texts[3], "tool-runs-clean");
        assert_eq!(full_texts[4], "post-tool-intact");

        // Single-row pages via SQL selector (uses O(1) PK attempt lookup).
        for (idx, expected) in full_texts.iter().enumerate() {
            let (win, stats) = select_transcript_window_sql_with_stats(
                tx.sql,
                "thread-w",
                &v1::TranscriptReadBounds {
                    start: Some(Start::AfterOrdinal(idx as u64)),
                    max_items: Some(1),
                    max_tokens: None,
                },
            )
            .expect("single");
            let got = redact_window_groups(&win.rows, &win.groups);
            assert_eq!(&got[0], expected, "single-row ordinal {}", idx + 1);
            assert!(
                stats.attempt_lookups <= 2,
                "bounded PK lookups: {}",
                stats.attempt_lookups
            );
        }
        Ok(())
    })
    .expect("detached")
    .expect("ok");
}

#[test]
fn select_transcript_window_sql_bounds_decodes_and_attempt_lookups() {
    let mut state = DaemonState::default();
    crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        // Seed 500 rows on thread-other (must skip without full decode!)
        for ordinal in 1..=500_u64 {
            insert_row(
                tx.sql,
                &v1::TranscriptItem {
                    r#ref: Some(v1::Ref {
                        kind: "transcript".into(),
                        id: format!("other-{ordinal:04}"),
                        revision: 1,
                        environment_id: "env".into(),
                    }),
                    thread_id: "thread-other".into(),
                    ordinal,
                    body: Some(Body::Text(v1::TextSegment {
                        text: "x".repeat(512),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            );
        }
        // Seed an attempt segment 1, then 500 intervening Evidence rows, then segment 2.
        insert_row(
            tx.sql,
            &v1::TranscriptItem {
                r#ref: Some(v1::Ref {
                    kind: "transcript".into(),
                    id: "transcript-att-big-1".into(),
                    revision: 1,
                    environment_id: "env".into(),
                }),
                thread_id: "thread-big".into(),
                turn_id: "turn-1".into(),
                ordinal: 1,
                body: Some(Body::Text(v1::TextSegment {
                    author_id: "agent-1".into(),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                    text: "secret akort-agent:tok-far:012345".into(),
                    ..Default::default()
                })),
                ..Default::default()
            },
        );
        for ordinal in 2..=501_u64 {
            insert_row(
                tx.sql,
                &v1::TranscriptItem {
                    r#ref: Some(v1::Ref {
                        kind: "transcript".into(),
                        id: format!("ev-{ordinal:04}"),
                        revision: 1,
                        environment_id: "env".into(),
                    }),
                    thread_id: "thread-big".into(),
                    turn_id: "turn-1".into(),
                    ordinal,
                    body: Some(Body::Evidence(v1::Ref {
                        id: format!("ref-{ordinal}"),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            );
        }
        insert_row(
            tx.sql,
            &v1::TranscriptItem {
                r#ref: Some(v1::Ref {
                    kind: "transcript".into(),
                    id: "transcript-att-big-2".into(),
                    revision: 1,
                    environment_id: "env".into(),
                }),
                thread_id: "thread-big".into(),
                turn_id: "turn-1".into(),
                ordinal: 502,
                body: Some(Body::Text(v1::TextSegment {
                    author_id: "agent-1".into(),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                    text: "6789abcdef end".into(),
                    ..Default::default()
                })),
                ..Default::default()
            },
        );

        // Read 1-row page at ordinal 502 (after 500 intervening Evidence rows):
        let (win, stats) = select_transcript_window_sql_with_stats(
            tx.sql,
            "thread-big",
            &v1::TranscriptReadBounds {
                start: Some(Start::AfterOrdinal(501)),
                max_items: Some(1),
                max_tokens: None,
            },
        )
        .expect("select");
        assert_eq!(win.rows.len(), 1);
        assert_eq!(win.rows[0].ordinal, 502);
        // Zero rows of thread-other AND zero intervening Evidence rows decoded!
        assert_eq!(
            stats.rows_decoded, 1,
            "only the 1 page row should be decoded: {stats:?}"
        );
        assert!(
            stats.attempt_lookups <= 2,
            "attempt lookaround should be O(1) PK lookups: {stats:?}"
        );
        let redacted = redact_window_groups(&win.rows, &win.groups);
        assert_eq!(redacted, ["[redacted] end"]);
        Ok(())
    })
    .expect("detached")
    .expect("ok");
}

#[test]
fn empty_row_from_different_speaker_separates_text_across_pages() {
    let mut state = DaemonState::default();
    crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let legacy_text = |ordinal: u64, author: &str, text: &str| v1::TranscriptItem {
            r#ref: Some(v1::Ref {
                kind: "transcript".into(),
                id: format!("ti-{ordinal:04}"),
                revision: 1,
                environment_id: "env".into(),
            }),
            thread_id: "thread-empty-sep".into(),
            turn_id: "turn-1".into(),
            ordinal,
            body: Some(Body::Text(v1::TextSegment {
                author_id: author.into(),
                text: text.into(),
                ..Default::default()
            })),
            ..Default::default()
        };
        // Ordinal 1 (agent-a) ends with bearer; ordinal 2 (agent-b) is EMPTY (different
        // speaker!); ordinal 3 (agent-a) is independent text; ordinal 4 (agent-a) is EMPTY
        // (same speaker); ordinal 5 (agent-a) carries a split bearer tail from ordinal 3's
        // sibling test below.
        insert_row(
            tx.sql,
            &legacy_text(1, "agent-a", "leak akort-agent:tok-sep:0123"),
        );
        insert_row(tx.sql, &legacy_text(2, "agent-b", ""));
        insert_row(tx.sql, &legacy_text(3, "agent-a", "independent-word"));
        insert_row(
            tx.sql,
            &legacy_text(4, "agent-a", "split akort-agent:tok-same:0123"),
        );
        insert_row(tx.sql, &legacy_text(5, "agent-a", ""));
        insert_row(tx.sql, &legacy_text(6, "agent-a", "4567 tail"));

        let (full_win, _) = select_transcript_window_sql_with_stats(
            tx.sql,
            "thread-empty-sep",
            &v1::TranscriptReadBounds::default(),
        )
        .expect("full page");
        let full = redact_window_groups(&full_win.rows, &full_win.groups);
        assert_eq!(full[0], "leak [redacted]");
        assert_eq!(full[1], "");
        assert_eq!(
            full[2], "independent-word",
            "empty row from different speaker must separate row 1 and row 3"
        );
        assert_eq!(full[3], "split [redacted]");
        assert_eq!(full[4], "");
        assert_eq!(
            full[5], "[redacted] tail",
            "empty row from same speaker still links split bearer"
        );

        // Every 1-row page (AfterOrdinal, None, and Tail) must match full-page output exactly.
        for (idx, expected) in full.iter().enumerate() {
            let bounds = if idx == 0 {
                v1::TranscriptReadBounds {
                    start: None,
                    max_items: Some(1),
                    max_tokens: None,
                }
            } else {
                v1::TranscriptReadBounds {
                    start: Some(Start::AfterOrdinal(idx as u64)),
                    max_items: Some(1),
                    max_tokens: None,
                }
            };
            let (win, _) =
                select_transcript_window_sql_with_stats(tx.sql, "thread-empty-sep", &bounds)
                    .expect("1-row page");
            let got = redact_window_groups(&win.rows, &win.groups);
            assert_eq!(
                &got[0],
                expected,
                "1-row page at ordinal {} diverged from full page",
                idx + 1
            );
        }

        // Also verify Start::Tail(4) starting right at ordinal 3 (after agent-b's empty row).
        let (tail_win, _) = select_transcript_window_sql_with_stats(
            tx.sql,
            "thread-empty-sep",
            &v1::TranscriptReadBounds {
                start: Some(Start::Tail(4)),
                max_items: Some(1),
                max_tokens: None,
            },
        )
        .expect("tail page at ordinal 3");
        let tail_got = redact_window_groups(&tail_win.rows, &tail_win.groups);
        assert_eq!(tail_got, ["independent-word"]);
        Ok(())
    })
    .expect("detached")
    .expect("ok");
}

#[test]
fn the_output_writer_never_stores_an_empty_segment() {
    let mut state = DaemonState::default();
    let agent = v1::Agent {
        r#ref: Some(v1::Ref {
            id: "agent-w".into(),
            ..Default::default()
        }),
        thread_id: "thread-w".into(),
        ..Default::default()
    };
    state.tables.agents.insert("agent-w".into(), agent);
    let attempt = TurnAttempt {
        turn_id: "turn-w1".into(),
        intent_key: "att-1".into(),
        turn_generation: 1,
    };
    let text = |text: &str| Output::Text(text.into());
    let tool = || Output::Tool {
        key: "bash".into(),
        summary: String::new(),
    };
    let full = "x".repeat(SEGMENT_BYTES);
    let ticks = [
        vec![text("")],
        vec![text(""), tool(), text(""), tool()],
        vec![text("a"), text("")],
        vec![text(""), tool(), text("")],
        vec![text(&full), text("")],
        vec![text(&full), text(&full), tool(), text("")],
        vec![text(""), text("end")],
    ];
    crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let mut cursor = TranscriptCursor::default();
        for tick in &ticks {
            (cursor, _) = write_in_tx(tx, "agent-w", &attempt, cursor, tick).expect("tick");
        }
        let rows = tx.transcripts().thread_range("thread-w", 0..=u64::MAX);
        let lengths: Vec<Option<usize>> = (rows.expect("rows").iter())
            .map(|row| match &row.body {
                Some(Body::Text(segment)) => Some(segment.text.len()),
                _ => None,
            })
            .collect();
        assert!(!lengths.contains(&Some(0)), "{lengths:?}");
        let texts = lengths.iter().flatten().count();
        assert_eq!((lengths.len() - texts, texts), (4, 5), "{lengths:?}");
        Ok(())
    })
    .expect("detached")
    .expect("ok");
}
