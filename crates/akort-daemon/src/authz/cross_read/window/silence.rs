//! Runs of empty rows beside a page: crossed whole when they are the page's own speaker, never past anything else.

use std::io::Write;
use std::sync::{Arc, Mutex};

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use akort_proto::v1::transcript_read_bounds::Start;
use rusqlite::Connection;

use super::comparison::{assert_matches_full_scan, bounds};
use super::select_transcript_window_sql;
use crate::authz::cross_read::{MAX_AGENT_BEARER_LEN, redact_window_groups};
use crate::transcript::test_support::{ledger, row, seed};
use crate::transcript::window::WALK_CHUNK;
use crate::transcript_work;

const THREAD: &str = "thread-silent";
const LONG: usize = 5_000;

/// What sits in the middle of a run besides empty rows of the page's speaker.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Inside {
    Nothing,
    OtherSpeaker,
    OtherTurn,
    System,
    Tool,
    NoBody,
}

fn text(author_id: &str, text: &str) -> Option<Body> {
    Some(Body::Text(v1::TextSegment {
        author_id: author_id.into(),
        text: text.into(),
        ..Default::default()
    }))
}

/// A tool row, `head`, `run` empty rows around `inside`, then `tail`, at ordinals from 1 up; returns how many.
fn seed_run(sql: &Connection, thread: &str, run: usize, inside: Inside) -> u64 {
    let mut ordinal = 0;
    let mut put = |turn: &str, body| {
        ordinal += 1;
        let mut item = row(&format!("{thread}-{ordinal:06}"), thread, ordinal);
        (item.turn_id, item.body) = (turn.into(), body);
        seed(sql, item);
    };
    put("t", Some(Body::Tool(v1::ToolSummary::default())));
    put("t", text("a", "head akort-ag"));
    for n in 0..=run {
        if n == run / 2 {
            match inside {
                Inside::Nothing => {}
                Inside::OtherSpeaker => put("t", text("b", "")),
                Inside::OtherTurn => put("t-2", text("a", "")),
                Inside::System => {
                    let mut body = text("a", "");
                    if let Some(Body::Text(segment)) = &mut body {
                        segment.author_role =
                            Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32);
                    }
                    put("t", body);
                }
                Inside::Tool => put("t", Some(Body::Tool(v1::ToolSummary::default()))),
                Inside::NoBody => put("t", None),
            }
        }
        if n < run {
            put("t", text("a", ""));
        }
    }
    put("t", text("a", "ent:tok:0123 tail"));
    ordinal
}

#[test]
fn a_split_secret_is_joined_across_any_run_of_its_own_speaker_and_nothing_else() {
    for run in [0, 1, WALK_CHUNK - 1, WALK_CHUNK, WALK_CHUNK + 1, LONG] {
        for inside in [
            Inside::Nothing,
            Inside::OtherSpeaker,
            Inside::OtherTurn,
            Inside::System,
            Inside::Tool,
            Inside::NoBody,
        ] {
            let sql = ledger();
            let rows = seed_run(&sql, THREAD, run, inside);
            let joined = inside == Inside::Nothing;
            let (head, tail) = if joined {
                ("head [redacted]", "[redacted] tail")
            } else {
                ("head akort-ag", "ent:tok:0123 tail")
            };
            // Rows the walks read past the head, and before the tail; a page starting at the head also reads the tool row.
            let (ahead, behind) = if joined {
                (run + 1, run + 1)
            } else {
                (run / 2 + 1, run - run / 2 + 1)
            };
            let reads = [
                (None, Some(2), vec!["", head], ahead),
                (Some(Start::AfterOrdinal(1)), Some(1), vec![head], 1 + ahead),
                (
                    Some(Start::Tail(rows as u32 - 1)),
                    Some(1),
                    vec![head],
                    1 + ahead,
                ),
                (
                    Some(Start::AfterOrdinal(rows - 1)),
                    None,
                    vec![tail],
                    behind,
                ),
                (Some(Start::Tail(1)), None, vec![tail], behind),
            ];
            for (start, max_items, expected, around) in reads {
                let at = format!("{run} {inside:?} {start:?}");
                let bounds = bounds(start, max_items);
                let window = assert_matches_full_scan(&sql, THREAD, &bounds);
                let texts = redact_window_groups(&window.rows, &window.groups);
                assert_eq!(texts, expected, "{at}");
                transcript_work::reset();
                select_transcript_window_sql(&sql, THREAD, &bounds).expect("selection");
                let fetched = match start {
                    Some(Start::Tail(tail)) => tail as usize,
                    _ => expected.len(),
                };
                let visited = transcript_work::take().rows_visited;
                assert_eq!(visited, (1 + fetched + around) as u64, "{at}");
            }
        }
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("capture").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_read_warns_once_about_a_run_longer_than_a_bearer() {
    let sql = ledger();
    let long = MAX_AGENT_BEARER_LEN + 1;
    seed_run(
        &sql,
        "thread-at-limit",
        MAX_AGENT_BEARER_LEN,
        Inside::Nothing,
    );
    seed_run(&sql, "thread-past-limit", long, Inside::Nothing);
    // One middle row of a run this long has a long run on either side.
    let both = 2 * long + 2;
    seed_run(&sql, "thread-both-sides", both, Inside::Nothing);
    let middle = 2 + long as u64 + 1;
    let mut bearer = row("middle", "thread-both-sides", middle);
    (bearer.turn_id, bearer.body) = ("t".into(), text("a", "word"));
    sql.execute(
        "DELETE FROM transcript_items WHERE thread_id = 'thread-both-sides' AND ordinal = ?1",
        [middle as i64],
    )
    .expect("make room");
    seed(&sql, bearer);

    let after = |ordinal| bounds(Some(Start::AfterOrdinal(ordinal)), Some(1));
    for (thread, bounds, warned) in [
        ("thread-at-limit", after(1), None),
        ("thread-past-limit", after(1), Some(long)),
        (
            "thread-both-sides",
            after(middle - 1),
            Some(both - long - 1),
        ),
    ] {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            select_transcript_window_sql(&sql, thread, &bounds).expect("selection");
        });
        let logged = String::from_utf8(captured.0.lock().expect("capture").clone()).expect("utf8");
        assert_eq!(
            logged.lines().count(),
            usize::from(warned.is_some()),
            "{logged}"
        );
        if let Some(run) = warned {
            assert!(logged.contains(&format!("run_length={run}")), "{logged}");
            assert!(logged.contains(thread), "{logged}");
            assert!(
                !logged.contains("akort-ag") && !logged.contains("word"),
                "{logged}"
            );
        }
    }
}
