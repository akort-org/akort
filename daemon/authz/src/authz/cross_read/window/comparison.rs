//! Seeded random threads on which the selection must match the full scan, row for row and byte for byte.

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use akort_proto::v1::transcript_read_bounds::Start;
use rusqlite::Connection;

use super::reference::select_by_full_scan;
use super::{TranscriptWindow, select_transcript_window_sql_with_stats};
use crate::authz::cross_read::{
    MAX_AGENT_BEARER_LEN, MIN_TRANSCRIPT_READ_TOKENS, render_transcript_page,
};
use crate::authz::{AGENT_TOKEN_PREFIX, BRIDGE_TOKEN_PREFIX};
use crate::paging::ReadCut;
use crate::transcript::test_support::{Rng, ledger, row, seed};

const THREADS: u64 = 2_500;
const READS_PER_THREAD: u64 = 8;
/// The random threads are split over this many tests, which run in parallel.
const PARTS: u64 = 8;

const AGENT: Option<i32> = Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32);
const COORDINATOR: Option<i32> =
    Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32);
const OWNER: Option<i32> = Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32);
const SYSTEM: Option<i32> = Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32);

/// Asserts both selections and every page rendered from them are equal; returns the new one.
pub(super) fn assert_matches_full_scan(
    sql: &Connection,
    thread_id: &str,
    bounds: &v1::TranscriptReadBounds,
) -> TranscriptWindow {
    let (want, _) = select_by_full_scan(sql, thread_id, bounds).expect("full scan");
    let (got, _) =
        select_transcript_window_sql_with_stats(sql, thread_id, bounds).expect("selection");
    let at = format!("{thread_id} {bounds:?}");
    assert_eq!(got.thread_id, want.thread_id, "{at}");
    assert_eq!(got.rows, want.rows, "{at}");
    assert_eq!(got.newest, want.newest, "{at}");
    assert_eq!(got.groups, want.groups, "{at}");
    for max_tokens in [None, Some(MIN_TRANSCRIPT_READ_TOKENS), Some(700)] {
        let bounds = v1::TranscriptReadBounds {
            max_tokens,
            ..*bounds
        };
        let page = |window: &TranscriptWindow| {
            let cut = ReadCut {
                env: "env".into(),
                epoch: "epoch".into(),
                head: 1,
            };
            render_transcript_page(window, &bounds, cut)
                .map(|page| (page.rows, page.mcp_payload, page.next_after_ordinal))
                .map_err(|status| status.to_string())
        };
        assert_eq!(page(&got), page(&want), "{at} {max_tokens:?}");
    }
    got
}

pub(super) fn bounds(start: Option<Start>, max_items: Option<u32>) -> v1::TranscriptReadBounds {
    v1::TranscriptReadBounds {
        start,
        max_items,
        max_tokens: None,
    }
}

#[derive(Clone)]
struct Speaker {
    turn_id: String,
    author_id: String,
    author_role: Option<i32>,
}

/// Builds one thread row by row, over ordinals that repeat and skip.
struct Script<'r> {
    rng: &'r mut Rng,
    thread_id: String,
    ordinal: u64,
    /// The attempt streaming now and its last sequence number.
    attempt: (String, u64),
    rows: Vec<v1::TranscriptItem>,
}

impl Script<'_> {
    fn chance(&mut self, percent: u64) -> bool {
        self.rng.below(100) < percent
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.rng.below(from.len() as u64) as usize].clone()
    }

    fn speaker(&mut self) -> Speaker {
        Speaker {
            turn_id: self.pick(&["t1", "t1", "t2"]).into(),
            author_id: self.pick(&["a1", "a1", "a2"]).into(),
            author_role: self.pick(&[None, AGENT, AGENT, AGENT, COORDINATOR, OWNER, SYSTEM]),
        }
    }

    fn put(&mut self, id: String, turn_id: &str, body: Option<Body>) {
        self.ordinal += self.pick(&[0, 1, 1, 1, 1, 3]);
        let mut item = row(&id, &self.thread_id, self.ordinal);
        item.turn_id = turn_id.into();
        item.body = body;
        self.rows.push(item);
    }

    /// An id that sorts at random among rows of the same ordinal.
    fn plain_id(&mut self) -> String {
        let (sort, unique) = (self.rng.below(1_000), self.rows.len());
        format!("i-{sort:03}-{}-{unique}", self.thread_id)
    }

    fn text(&mut self, speaker: &Speaker, streamed: bool, text: &str) {
        let id = if streamed {
            self.attempt.1 += if self.chance(4) { 2 } else { 1 };
            format!("transcript-{}-{}", self.attempt.0, self.attempt.1)
        } else {
            self.plain_id()
        };
        let body = Body::Text(v1::TextSegment {
            author_id: speaker.author_id.clone(),
            author_role: speaker.author_role,
            text: text.into(),
            ..Default::default()
        });
        self.put(id, &speaker.turn_id, Some(body));
    }

    fn event(&mut self) {
        let label = self
            .pick(&["", "intact", "0123", "akort-agent:tok:01"])
            .to_owned();
        let body = match self.rng.below(7) {
            0 => None,
            1 => Some(Body::Tool(v1::ToolSummary {
                summary: label,
                ..Default::default()
            })),
            2 => Some(Body::Spawn(v1::SpawnNotice {
                title: label,
                ..Default::default()
            })),
            3 => Some(Body::Approval(v1::ApprovalNotice {
                summary: label,
                ..Default::default()
            })),
            4 => Some(Body::Marker(v1::MarkerNotice {
                marker_id: "m".into(),
                label,
            })),
            5 => Some(Body::Evidence(v1::Ref::default())),
            _ => Some(Body::Handoff(v1::HandoffNotice::default())),
        };
        let id = self.plain_id();
        self.put(id, "t1", body);
    }

    /// Whatever may separate two pieces of one text: nothing, silence, another speaker or an event.
    fn gap(&mut self, speaker: &Speaker, streamed: bool) {
        match self.rng.below(100) {
            0..70 => {}
            70..90 => self.text(speaker, streamed, ""),
            90..93 => {
                let run = self.pick(&[2, 5, 31, 32, 33, 65, 130]);
                for _ in 0..run {
                    self.text(speaker, streamed, "");
                }
            }
            93..97 => {
                let (other, text) = (self.speaker(), self.pick(&["", "", "other", "cd"]));
                self.text(&other, false, text);
            }
            _ => self.event(),
        }
    }

    /// A minted secret inside text that may leave no delimiter around it, cut into pieces.
    fn secret(&mut self) {
        let prefix = self.pick(&[AGENT_TOKEN_PREFIX, BRIDGE_TOKEN_PREFIX]);
        let digits = "0123456789abcdef".repeat(4);
        let whole = format!(
            "{}{prefix}0198b1c0-0000-7000-8000-000000000000:{digits}{}",
            self.pick(&["", "", "a", "say ", "é", "zz-"]),
            self.pick(&["", "", "b", " done", "é", ":q"]),
        );
        let (speaker, streamed) = (self.speaker(), self.chance(40));
        let longest = self.pick(&[1, 4, 40, 90]);
        let mut rest = whole.as_str();
        while !rest.is_empty() {
            let mut take = (1 + self.rng.below(longest) as usize).min(rest.len());
            while !rest.is_char_boundary(take) {
                take += 1;
            }
            self.text(&speaker, streamed, &rest[..take]);
            rest = &rest[take..];
            if !rest.is_empty() {
                self.gap(&speaker, streamed);
            }
        }
    }

    /// Bearer characters without a delimiter for about as long as the lookaround reaches.
    fn unbroken(&mut self) {
        let (speaker, streamed) = (self.speaker(), self.chance(30));
        for _ in 0..1 + self.rng.below(4) {
            let len = self.pick(&[1, 57, MAX_AGENT_BEARER_LEN - 1, MAX_AGENT_BEARER_LEN, 300]);
            let mark = self.pick(&["", "", "é", "😀"]);
            let text = if self.chance(50) {
                format!("{mark}{}", "a".repeat(len))
            } else {
                format!("{}{mark}", "a".repeat(len))
            };
            self.text(&speaker, streamed, &text);
            self.gap(&speaker, streamed);
        }
    }

    fn run(&mut self) {
        for _ in 0..1 + self.rng.below(6) {
            if self.chance(30) {
                let attempt = self.pick(&["shared", "own-a", "own-b"]);
                let owner = if attempt == "shared" {
                    ""
                } else {
                    &self.thread_id
                };
                self.attempt = (format!("{attempt}{owner}"), self.rng.below(3));
            }
            match self.rng.below(10) {
                0..4 => self.secret(),
                4..6 => self.unbroken(),
                6..8 => {
                    let (speaker, streamed) = (self.speaker(), self.chance(30));
                    let text = self.pick(&["", "words here", "word", " lead", "trail "]);
                    self.text(&speaker, streamed, text);
                }
                _ => self.event(),
            }
        }
    }
}

fn random_bounds(rng: &mut Rng, rows: &[v1::TranscriptItem]) -> v1::TranscriptReadBounds {
    let len = rows.len() as u64;
    let near = rows[rng.below(len) as usize].ordinal;
    let start = match rng.below(10) {
        0 => None,
        1..5 => Some(Start::Tail(1 + rng.below(len + 2) as u32)),
        5 => Some(Start::AfterOrdinal(
            [0, u64::MAX, i64::MAX as u64][rng.below(3) as usize],
        )),
        _ => Some(Start::AfterOrdinal(near)),
    };
    let max_items = [None, Some(1), Some(1), Some(2), Some(3), Some(9), Some(64)];
    bounds(start, max_items[rng.below(7) as usize])
}

/// Replays the whole seeded sequence and checks the reads of one of `PARTS` equal parts of the threads.
/// Earlier threads stay in the ledger, so each read sees the same rows as in one long test.
fn check_part(part: u64) {
    let checked = part * THREADS / PARTS..(part + 1) * THREADS / PARTS;
    let mut sql = ledger();
    let tx = sql.transaction().expect("begin");
    let mut rng = Rng(0x00d3_b0d3_b0d3_b00d);
    let (mut rows, mut behind, mut ahead) = (0, 0, 0);
    let mut starts = [0; 3];
    for n in 0..checked.end {
        let mut script = Script {
            rng: &mut rng,
            thread_id: format!("thread-{n}"),
            ordinal: 0,
            attempt: (format!("first-{n}"), 0),
            rows: Vec::new(),
        };
        script.run();
        let (thread_id, thread) = (script.thread_id, script.rows);
        rows += thread.len();
        for item in &thread {
            seed(&tx, item.clone());
        }
        for _ in 0..READS_PER_THREAD {
            let bounds = random_bounds(&mut rng, &thread);
            if !checked.contains(&n) {
                continue;
            }
            let window = assert_matches_full_scan(&tx, &thread_id, &bounds);
            behind += usize::from(window.groups.iter().any(|group| !group.before.is_empty()));
            ahead += usize::from(window.groups.iter().any(|group| !group.after.is_empty()));
            starts[match bounds.start {
                None => 0,
                Some(Start::Tail(_)) => 1,
                Some(Start::AfterOrdinal(_)) => 2,
            }] += 1;
        }
    }
    println!("{rows} rows, {behind} pages with text behind, {ahead} ahead, starts {starts:?}");
    assert!(
        behind > 3_000 / PARTS as usize && ahead > 3_000 / PARTS as usize,
        "{behind} behind, {ahead} ahead"
    );
    assert!(
        starts.iter().all(|reads| *reads > 1_000 / PARTS as usize),
        "{starts:?}"
    );
}

macro_rules! parts {
    ($($name:ident: $part:literal,)*) => {
        mod random_threads_match_the_full_scan_at_every_start_and_bound {
            $(#[test]
            fn $name() {
                super::check_part($part);
            })*

            #[test]
            fn every_part_has_a_test() {
                assert!([$($part),*].into_iter().eq(0..super::PARTS));
            }
        }
    };
}

parts! {
    part_0: 0,
    part_1: 1,
    part_2: 2,
    part_3: 3,
    part_4: 4,
    part_5: 5,
    part_6: 6,
    part_7: 7,
}

#[test]
fn an_empty_thread_and_an_empty_page_match_the_full_scan() {
    let sql = ledger();
    seed(&sql, row("only", "thread", 7));
    for start in [
        None,
        Some(Start::Tail(3)),
        Some(Start::AfterOrdinal(6)),
        Some(Start::AfterOrdinal(7)),
        Some(Start::AfterOrdinal(u64::MAX)),
    ] {
        for thread_id in ["thread", "missing"] {
            assert_matches_full_scan(&sql, thread_id, &bounds(start, None));
        }
    }
}
