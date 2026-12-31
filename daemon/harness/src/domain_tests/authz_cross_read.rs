use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use akort_proto::v1::transcript_read_bounds::Start;

use crate::authz::cross_read::TranscriptTarget;
use crate::authz::cross_read::test_support::{
    body_text, import_author, imported_item, redacted_window,
};
use crate::bound::transcripts::read_transcript_page;
use crate::daemon::{Actor, AkortDaemon};
use crate::pool::TurnAttempt;
use crate::state::DaemonState;
use crate::transcript::{Cursor as TranscriptCursor, Output, SEGMENT_BYTES, write_in_tx};

#[tokio::test]
async fn read_transcript_page_serves_imported_thread_rows() {
    let dir = std::env::temp_dir().join(format!(
        "akort-cross-read-import-{}",
        uuid::Uuid::now_v7().simple()
    ));
    let daemon = AkortDaemon::open(crate::DaemonConfig::new(&dir)).expect("open daemon");
    daemon
        .host(|tx| {
            for ordinal in 1..=3 {
                let id = format!("ti-i1-{ordinal}");
                let mut item = imported_item(
                    &id,
                    "import-i1",
                    ordinal,
                    import_author("i1", "dev-p", "mission-a", true),
                );
                item.r#ref = Some(tx.make_ref("transcript", &id, 1));
                tx.put(item);
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
    let page = |actor: Actor| {
        let daemon = daemon.clone();
        async move {
            read_transcript_page(
                &daemon,
                &actor,
                TranscriptTarget::Thread("import-i1".into()),
                v1::TranscriptReadBounds::default(),
            )
            .await
        }
    };
    for actor in [Actor::owner(), Actor::device("dev-p", "device-p")] {
        let got = page(actor).await.expect("imported page");
        assert_eq!(got.thread_id, "import-i1");
        assert_eq!(
            got.rows.iter().map(|row| row.ordinal).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(body_text(&got.rows[0]), "imported row 1");
    }
    assert_eq!(
        page(Actor::device("dev-q", "device-q"))
            .await
            .expect_err("stranger denied")
            .code(),
        tonic::Code::PermissionDenied
    );
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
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
                    call_id: "call-1".into(),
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
        let (full_texts, _) =
            redacted_window(tx.sql, "thread-w", &v1::TranscriptReadBounds::default())
                .expect("full");
        assert_eq!(full_texts[0], "export TOKEN=[redacted]");
        assert_eq!(full_texts[1], "status-check-ok");
        assert_eq!(full_texts[2], "[redacted] after-half");
        assert_eq!(full_texts[3], "tool-runs-clean");
        assert_eq!(full_texts[4], "post-tool-intact");

        // Single-row pages via SQL selector (uses O(1) PK attempt lookup).
        for (idx, expected) in full_texts.iter().enumerate() {
            let (got, attempt_lookups) = redacted_window(
                tx.sql,
                "thread-w",
                &v1::TranscriptReadBounds {
                    start: Some(Start::AfterOrdinal(idx as u64)),
                    max_items: Some(1),
                    max_tokens: None,
                },
            )
            .expect("single");
            assert_eq!(&got[0], expected, "single-row ordinal {}", idx + 1);
            assert!(
                attempt_lookups <= 2,
                "bounded PK lookups: {}",
                attempt_lookups
            );
        }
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
    let tool = |id: &str| Output::Tool {
        call_id: id.into(),
        key: "bash".into(),
        summary: String::new(),
    };
    let full = "x".repeat(SEGMENT_BYTES);
    let ticks = [
        vec![text("")],
        vec![text(""), tool("1"), text(""), tool("2")],
        vec![text("a"), text("")],
        vec![text(""), tool("3"), text("")],
        vec![text(&full), text("")],
        vec![text(&full), text(&full), tool("4"), text("")],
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
