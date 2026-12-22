use akort_proto::v1;
use rusqlite::Connection;
use tonic::Status;

use super::{MAX_PADDED_ORDINAL, Page, WALK_STEP, list, markers, scan, seek};
use crate::authz::{ActorKind, Viewer};
use crate::daemon::Actor;
use crate::paging::ReadCut;
use crate::state::transcript_index::tests::{Rng, row};
use crate::state::{AgentMeta, DaemonState};
use crate::transcript::Transcripts;
use crate::transcript::test_support::seed;
use crate::transcript_work;

const THREAD: &str = "thread-sub";

fn cut(head: u64) -> ReadCut {
    ReadCut {
        env: "env".into(),
        epoch: "epoch".into(),
        head,
    }
}

fn window(thread: &str, direction: v1::Direction, size: u32, token: &str) -> v1::Window {
    v1::Window {
        target: Some(v1::Target {
            thread_id: Some(thread.into()),
            ..Default::default()
        }),
        direction: Some(direction as i32),
        page: Some(v1::PageRequest {
            page_size: size,
            page_token: token.into(),
        }),
        ..Default::default()
    }
}

fn sql() -> Connection {
    Connection::open_in_memory().expect("open")
}

/// Three interleaved threads, one per agent, with duplicate ordinals and ids unordered against them.
fn fixture() -> (DaemonState, Connection) {
    let (mut state, sql) = (DaemonState::default(), sql());
    for (id, parent) in [
        ("root", None),
        ("sub", Some("root")),
        ("sibling", Some("root")),
    ] {
        state.tables.agents.insert(
            id.into(),
            v1::Agent {
                parent_id: parent.map(str::to_owned),
                thread_id: format!("thread-{id}"),
                ..Default::default()
            },
        );
        state.internal.agents.insert(
            id.into(),
            AgentMeta {
                mission_id: "m1".into(),
                ..Default::default()
            },
        );
    }
    let mut rng = Rng(7);
    for n in 0..90 {
        let thread = ["thread-root", THREAD, "thread-sibling"][n % 3];
        let id = format!("t-{:04}-{n}", rng.below(10_000));
        seed(&mut state, &sql, row(&id, thread, 1 + rng.below(20)));
    }
    (state, sql)
}

fn sub_actor() -> Actor {
    Actor {
        kind: ActorKind::Agent {
            token_id: "t".into(),
            agent_id: "sub".into(),
            role_key: "sub_coordinator".into(),
            mission_id: "m1".into(),
            owner_epoch: 0,
            pin_generation: 0,
        },
        ..Actor::default()
    }
}

fn comparable(result: Result<Page, Status>) -> Result<Page, (tonic::Code, String)> {
    result.map_err(|status| (status.code(), status.message().to_owned()))
}

/// The seek's page, after proving the scan returns the same one, token included.
fn both(
    state: &DaemonState,
    sql: &Connection,
    actor: &Actor,
    head: u64,
    window: &v1::Window,
) -> Result<Page, (tonic::Code, String)> {
    let viewer = Viewer::canonical(actor).reading(Transcripts::new(state, sql));
    let fast = seek(state, &viewer, &cut(head), Some(window))
        .map(|page| page.expect("a single-thread window seeks"));
    let slow = scan(state, &viewer, &cut(head), Some(window));
    let (fast, slow) = (comparable(fast), comparable(slow));
    assert_eq!(fast, slow, "{window:?}");
    fast
}

#[test]
fn seek_and_scan_return_identical_pages_and_tokens_in_both_directions() {
    let (state, sql) = fixture();
    for actor in [Actor::owner(), sub_actor()] {
        for direction in [v1::Direction::Forward, v1::Direction::Backward] {
            for size in [0, 1, 7, 30, 31] {
                let (mut token, mut seen) = (String::new(), Vec::new());
                loop {
                    let window = window(THREAD, direction, size, &token);
                    let (rows, info) = both(&state, &sql, &actor, 5, &window).expect("page");
                    assert_eq!(info.total_count_hint, Some(30));
                    seen.extend(
                        rows.iter()
                            .map(|r| (r.ordinal, crate::state::ref_id(&r.r#ref))),
                    );
                    token = info.next_page_token;
                    if !info.has_more {
                        break;
                    }
                }
                assert!(token.is_empty());
                assert_eq!(seen.len(), 30);
                if direction == v1::Direction::Backward {
                    seen.reverse();
                }
                assert!(seen.is_sorted_by(|a, b| a < b), "every row exactly once");
            }
        }
    }
}

#[test]
fn paging_survives_rows_appended_between_pages() {
    for direction in [v1::Direction::Forward, v1::Direction::Backward] {
        let (mut state, sql) = fixture();
        let whole_thread = |state: &DaemonState| {
            let transcripts = Transcripts::new(state, &sql);
            transcripts
                .thread_range(THREAD, 0..=u64::MAX)
                .expect("rows")
        };
        let original = whole_thread(&state);
        let (mut token, mut seen, mut head) = (String::new(), Vec::new(), 5);
        for n in 0..30 {
            let window = window(THREAD, direction, 4, &token);
            let (rows, info) = both(&state, &sql, &Actor::owner(), head, &window).expect("page");
            seen.extend(rows);
            token = info.next_page_token;
            if !info.has_more {
                break;
            }
            for thread in [THREAD, "thread-root"].into_iter().take(1 + n % 2) {
                let transcripts = Transcripts::new(&state, &sql);
                let ordinal = transcripts.max_ordinal(thread).expect("newest") + 1;
                seed(
                    &mut state,
                    &sql,
                    row(&format!("new-{thread}-{n}"), thread, ordinal),
                );
            }
            head += 1;
        }
        assert!(token.is_empty(), "paging ends");
        if direction == v1::Direction::Backward {
            seen.reverse();
            assert_eq!(seen, original, "backward pages never see later appends");
        } else {
            assert_eq!(
                seen,
                whole_thread(&state),
                "forward pages reach the appended rows"
            );
        }
    }
}

#[test]
fn hidden_and_disagreeing_threads_stay_hidden() {
    let (mut state, sql) = fixture();
    let author = |creator: &str| {
        crate::import::encode_imported_author(&crate::import::ImportedThreadScope {
            import_id: "imp".into(),
            creator: creator.into(),
            mission_id: Some("m1".into()),
            scrubbed: true,
        })
    };
    let imported = |id: &str, ordinal, author: String| {
        let mut item = row(id, "import-imp", ordinal);
        item.body = Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: author,
            ..Default::default()
        }));
        item
    };
    let total = |state: &DaemonState, actor: &Actor, thread: &str, project: Option<&str>| {
        let mut window = window(thread, v1::Direction::Forward, 10, "");
        window.target.as_mut().unwrap().project_id = project.map(str::to_owned);
        let (rows, info) = both(state, &sql, actor, 5, &window).expect("page");
        assert_eq!(rows.is_empty(), info.total_count_hint == Some(0));
        info.total_count_hint.unwrap()
    };
    assert_eq!(total(&state, &sub_actor(), "thread-sibling", None), 0);
    assert_eq!(total(&state, &Actor::owner(), "thread-sibling", None), 30);
    assert_eq!(total(&state, &Actor::owner(), THREAD, Some("other")), 0);
    assert_eq!(total(&state, &Actor::owner(), "missing", None), 0);

    seed(&mut state, &sql, imported("i-1", 1, author("a")));
    let creator = Actor::device("a", "dev-a");
    let stranger = Actor::device("b", "dev-b");
    assert_eq!(total(&state, &creator, "import-imp", None), 1);
    assert_eq!(total(&state, &stranger, "import-imp", None), 0);
    seed(&mut state, &sql, imported("i-2", 2, author("b")));
    for actor in [&creator, &stranger, &Actor::owner()] {
        assert_eq!(total(&state, actor, "import-imp", None), 0);
    }
}

#[test]
fn invalid_windows_fail_the_same_way() {
    let (state, sql) = fixture();
    let owner = Actor::owner();
    let first = window(THREAD, v1::Direction::Forward, 4, "");
    let token = both(&state, &sql, &owner, 5, &first)
        .expect("page")
        .1
        .next_page_token;
    let mut foreign = first.clone();
    foreign.target.as_mut().unwrap().environment_id = "elsewhere".into();
    for bad in [
        window(THREAD, v1::Direction::Backward, 4, &token),
        window("thread-root", v1::Direction::Forward, 4, &token),
        window(THREAD, v1::Direction::Forward, 4, "junk"),
        window(THREAD, v1::Direction::Forward, 4, &format!("{token}0")),
        window(THREAD, v1::Direction::Around, 4, ""),
        foreign,
    ] {
        assert!(both(&state, &sql, &owner, 5, &bad).is_err(), "{bad:?}");
    }
    let resumed = window(THREAD, v1::Direction::Forward, 4, &token);
    assert!(
        both(&state, &sql, &owner, 4, &resumed).is_err(),
        "token from the future"
    );
}

#[test]
fn the_byte_budget_cuts_both_paths_at_the_same_row() {
    let (mut state, sql) = (DaemonState::default(), sql());
    let sized = |id: &str, ordinal, bytes: usize| {
        let mut item = row(id, THREAD, ordinal);
        item.turn_id = "x".repeat(bytes);
        item
    };
    for n in 1..=5 {
        seed(&mut state, &sql, sized(&format!("t-{n}"), n, 400 << 10));
    }
    seed(&mut state, &sql, sized("huge", 6, 2 << 20));
    let owner = Actor::owner();
    let mut token = String::new();
    for expected in [2, 2, 1] {
        let window = window(THREAD, v1::Direction::Forward, 50, &token);
        let (rows, info) = both(&state, &sql, &owner, 5, &window).expect("page");
        assert_eq!((rows.len(), info.has_more), (expected, true));
        token = info.next_page_token;
    }
    let window = window(THREAD, v1::Direction::Forward, 50, &token);
    let refused = both(&state, &sql, &owner, 5, &window).unwrap_err();
    assert_eq!(refused.0, tonic::Code::ResourceExhausted);
}

#[test]
fn other_window_shapes_keep_the_scan() {
    let (mut state, sql) = fixture();
    let owner = Actor::owner();
    let forward = window(THREAD, v1::Direction::Forward, 4, "");
    let mut filtered = forward.clone();
    filtered.filter = "t-".into();
    let mut anchored = forward.clone();
    anchored.anchor_id = Some(format!("{THREAD}/000000000004"));
    let every_thread = window("", v1::Direction::Forward, 4, "");
    let check = |state: &DaemonState, window: Option<&v1::Window>| {
        let viewer = Viewer::canonical(&owner).reading(Transcripts::new(state, &sql));
        let sought = seek(state, &viewer, &cut(5), window).expect("seek");
        assert!(sought.is_none(), "{window:?}");
        assert_eq!(
            comparable(list(state, &viewer, &cut(5), window)),
            comparable(scan(state, &viewer, &cut(5), window))
        );
    };
    for window in [&filtered, &anchored, &every_thread] {
        check(&state, Some(window));
    }
    check(&state, None);
    seed(
        &mut state,
        &sql,
        row("wide", THREAD, MAX_PADDED_ORDINAL + 1),
    );
    check(&state, Some(&forward));
}

#[test]
fn a_page_reads_only_its_own_rows_however_long_the_thread_is() {
    let owner = Actor::owner();
    for rows in [100, 5_000] {
        let (mut state, sql) = (DaemonState::default(), sql());
        for n in 1..=rows {
            seed(&mut state, &sql, row(&format!("t-{n}"), THREAD, n));
        }
        for direction in [v1::Direction::Forward, v1::Direction::Backward] {
            let mut token = String::new();
            for _ in 0..3 {
                let window = window(THREAD, direction, 10, &token);
                let viewer = Viewer::canonical(&owner).reading(Transcripts::new(&state, &sql));
                transcript_work::reset();
                let page = seek(&state, &viewer, &cut(5), Some(&window)).expect("seek");
                let read = transcript_work::take().rows_visited;
                let (page, info) = page.expect("sought");
                assert_eq!((page.len(), read), (10, 11), "page plus the has_more probe");
                assert_eq!(info.total_count_hint, Some(rows));
                token = info.next_page_token;
            }
        }
    }
}

#[test]
fn an_unreadable_transcript_fails_the_page_instead_of_shortening_it() {
    let (state, sql) = fixture();
    let owner = Actor::owner();
    let viewer = Viewer::canonical(&owner).reading(Transcripts::failing(&state, &sql));
    let single = window(THREAD, v1::Direction::Forward, 4, "");
    let every = window("", v1::Direction::Forward, 4, "");
    for window in [&single, &every] {
        let failed = list(&state, &viewer, &cut(5), Some(window)).expect_err("page");
        assert_eq!(failed.code(), tonic::Code::Internal);
        let failed = markers(&state, &viewer, Some(window), "env").expect_err("markers");
        assert_eq!(failed.code(), tonic::Code::Internal);
    }
}

#[test]
fn a_walk_longer_than_one_step_returns_every_row_and_marker() {
    let (mut state, sql) = (DaemonState::default(), sql());
    let rows = 2 * WALK_STEP as u64 + 3;
    for n in 1..=rows {
        let mut item = row(&format!("t-{n}"), ["a", "b"][n as usize % 2], n);
        item.body = Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
            marker_id: format!("m-{n}"),
            label: "checkpoint".into(),
        }));
        seed(&mut state, &sql, item);
    }
    let owner = Actor::owner();
    let viewer = Viewer::canonical(&owner).reading(Transcripts::new(&state, &sql));
    let every = window("", v1::Direction::Forward, 4, "");
    let (_, info) = scan(&state, &viewer, &cut(5), Some(&every)).expect("page");
    assert_eq!(info.total_count_hint, Some(rows));
    let found = markers(&state, &viewer, Some(&every), "env").expect("markers");
    assert_eq!(found.len() as u64, rows);
    assert!(
        found.is_sorted_by(|a, b| a.0 < b.0),
        "every marker exactly once"
    );
}
