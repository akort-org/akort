use std::sync::mpsc::channel;
use std::time::Duration;

use akort_proto::v1;
use rusqlite::Connection;
use tonic::{Code, Status};

use super::{Page, Query, WALK_STEP, label};
use crate::authz::{ActorKind, ReadScope, UnknownBridge, Viewer};
use crate::clock::fnv64;
use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
use crate::paging::{self, ReadCut};
use crate::state::{AgentMeta, DaemonState, ref_id};
use crate::transcript::test_support::{Rng, broken_ledger, ledger, row, seed};
use crate::transcript::{Listed, Transcripts};
use crate::transcript_work;

const THREAD: &str = "thread-sub";
const FORWARD: v1::Direction = v1::Direction::Forward;
const BACKWARD: v1::Direction = v1::Direction::Backward;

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

fn marked(mut item: v1::TranscriptItem) -> v1::TranscriptItem {
    item.body = Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
        marker_id: format!("m-{}", ref_id(&item.r#ref)),
        label: "checkpoint".into(),
    }));
    item
}

/// Three interleaved threads, one per agent, with duplicate ordinals and ids unordered against them; every other row is a marker.
fn fixture() -> (DaemonState, Connection) {
    let (mut state, sql) = (DaemonState::default(), ledger());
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
        let item = row(&id, thread, 1 + rng.below(20));
        seed(&sql, if n % 2 == 0 { marked(item) } else { item });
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

fn query(
    (state, sql): &(DaemonState, Connection),
    actor: &Actor,
    listed: Listed,
    head: u64,
    window: &v1::Window,
) -> Result<Query, Status> {
    let viewer = Viewer::canonical(actor).reading(Transcripts::new(sql));
    Query::resolve(state, &viewer, listed, cut(head), Some(window.clone()))
}

fn rows(
    fixture: &(DaemonState, Connection),
    actor: &Actor,
    head: u64,
    window: &v1::Window,
) -> Result<Page<v1::TranscriptItem>, Status> {
    query(fixture, actor, Listed::Rows, head, window)?.rows(Transcripts::new(&fixture.1))
}

fn markers(
    fixture: &(DaemonState, Connection),
    window: &v1::Window,
) -> Result<Page<v1::Marker>, Status> {
    query(fixture, &Actor::owner(), Listed::Markers, 5, window)?
        .markers(Transcripts::new(&fixture.1))
}

fn thread_rows(sql: &Connection, thread: &str) -> Vec<v1::TranscriptItem> {
    let transcripts = Transcripts::new(sql);
    transcripts
        .thread_range(thread, 0..=u64::MAX)
        .expect("rows")
}

#[test]
fn single_thread_pages_hold_every_row_once_in_both_directions_without_a_total() {
    let fixture = fixture();
    let mut expected = thread_rows(&fixture.1, THREAD);
    assert_eq!(expected.len(), 30);
    for direction in [FORWARD, BACKWARD] {
        for actor in [Actor::owner(), sub_actor()] {
            for size in [0, 1, 7, 30, 31] {
                let (mut token, mut seen) = (String::new(), Vec::new());
                loop {
                    let window = window(THREAD, direction, size, &token);
                    let (page, info) = rows(&fixture, &actor, 5, &window).expect("page");
                    assert_eq!(info.total_count_hint, None);
                    assert_eq!(info.has_more, !info.next_page_token.is_empty());
                    seen.extend(page);
                    token = info.next_page_token;
                    if token.is_empty() {
                        break;
                    }
                }
                assert_eq!(seen, expected);
            }
        }
        expected.reverse();
    }
}

#[test]
fn paging_survives_rows_appended_between_pages() {
    const PADDED_OUT: u64 = 999_999_999_999;
    for (named, filter) in [(THREAD, ""), ("", ""), (THREAD, "/"), ("", "/")] {
        for direction in [FORWARD, BACKWARD] {
            let fixture = fixture();
            let sql = &fixture.1;
            for (id, ordinal) in [("w-b", 0), ("w-a", 0), ("w-c", 1), ("w-0", 1), ("w-d", 9)] {
                seed(sql, row(id, THREAD, PADDED_OUT + ordinal));
            }
            let every = ["thread-root", "thread-sibling", THREAD];
            let read = if named.is_empty() {
                &every[..]
            } else {
                &every[2..]
            };
            let whole = || -> Vec<_> { read.iter().flat_map(|id| thread_rows(sql, id)).collect() };
            let original = whole();
            let (mut token, mut seen, mut head) = (String::new(), Vec::new(), 5);
            for n in 0.. {
                assert!(n < 100, "paging ends");
                let mut request = window(named, direction, 4, &token);
                request.filter = filter.into();
                let (page, info) = rows(&fixture, &Actor::owner(), head, &request).expect("page");
                seen.extend(page);
                token = info.next_page_token;
                if token.is_empty() {
                    break;
                }
                if n < 20 {
                    let newest = Transcripts::new(sql).max_ordinal(THREAD).expect("newest");
                    for twin in ["b", "a"] {
                        seed(sql, row(&format!("new-{n}-{twin}"), THREAD, newest + 1));
                    }
                    head += 1;
                }
            }
            if direction == BACKWARD {
                seen.reverse();
                assert_eq!(seen, original, "backward pages never see later appends");
            } else {
                assert_eq!(seen, whole(), "forward pages reach the appended rows");
            }
        }
    }
}

#[test]
fn hidden_and_disagreeing_threads_look_like_missing_ones() {
    let mut fixture = fixture();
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
    let page = |fixture: &_, actor: &Actor, thread: &str, project: Option<&str>| {
        let mut window = window(thread, FORWARD, 50, "");
        window.target.as_mut().unwrap().project_id = project.map(str::to_owned);
        rows(fixture, actor, 5, &window).expect("page")
    };
    let owner = Actor::owner();
    let missing = page(&fixture, &owner, "missing", None);
    assert_eq!(missing, Default::default(), "no row and no total");
    assert_eq!(
        page(&fixture, &sub_actor(), "thread-sibling", None),
        missing
    );
    assert_eq!(page(&fixture, &owner, THREAD, Some("other")), missing);
    let (shown, info) = page(&fixture, &owner, "thread-sibling", None);
    assert_eq!((shown.len(), info), (30, missing.1.clone()));

    seed(&fixture.1, imported("i-1", 1, author("a")));
    let (creator, stranger) = (Actor::device("a", "dev-a"), Actor::device("b", "dev-b"));
    assert_eq!(page(&fixture, &creator, "import-imp", None).0.len(), 1);
    assert_eq!(page(&fixture, &stranger, "import-imp", None), missing);
    let total = |fixture: &_, actor: &Actor| page(fixture, actor, "", None).1.total_count_hint;
    assert_eq!(total(&fixture, &owner), Some(91));
    assert_eq!(total(&fixture, &stranger), Some(90));
    assert_eq!(
        total(&fixture, &sub_actor()),
        Some(31),
        "its thread and its mission's import"
    );
    seed(&fixture.1, imported("i-2", 2, author("b")));
    for actor in [&creator, &stranger, &owner] {
        assert_eq!(page(&fixture, actor, "import-imp", None), missing);
        assert_eq!(total(&fixture, actor), Some(90));
    }
    assert_eq!(total(&fixture, &sub_actor()), Some(30));
    fixture.0.tables.agents = Default::default();
    assert_eq!(total(&fixture, &sub_actor()), Some(0));
}

#[test]
fn tokens_of_another_query_or_an_earlier_release_are_refused() {
    let fixture = fixture();
    let owner = Actor::owner();
    let first = window(THREAD, FORWARD, 4, "");
    let page = rows(&fixture, &owner, 5, &first).expect("page");
    let token = page.1.next_page_token;
    let refused = |window: &v1::Window, message: &str| {
        let status = rows(&fixture, &owner, 5, window).expect_err("refused");
        assert_eq!(status.code(), Code::InvalidArgument, "{window:?}");
        assert_eq!(status.message(), message, "{window:?}");
    };
    let (foreign, malformed) = (
        "page_token belongs to another query",
        "malformed page_token",
    );
    refused(&window(THREAD, BACKWARD, 4, &token), foreign);
    refused(&window("thread-root", FORWARD, 4, &token), foreign);
    refused(&window(THREAD, FORWARD, 4, "junk"), malformed);
    refused(&window(THREAD, FORWARD, 4, &format!("{token}0")), malformed);
    let (query_hash, _) = token.split_once('.').expect("token");
    let with_key = |hash: &str, key: &str| {
        let hex: String = key.bytes().map(|byte| format!("{byte:02x}")).collect();
        window(THREAD, FORWARD, 4, &format!("{hash}.5.{hex}"))
    };
    let last = label(THREAD, 4, "t-1");
    for key in [
        &last,
        "11/thread-root/4/t-1",
        "10/thread-sub/-1/t",
        "99/x/1/y",
        "",
    ] {
        refused(&with_key(query_hash, key), malformed);
    }
    for (scope, listed) in [("transcript", Listed::Rows), ("markers", Listed::Markers)] {
        let scope = format!("{scope}:{THREAD}");
        let hash = fnv64(&[b"env", scope.as_bytes(), b"", b"", &[0]]);
        let earlier = with_key(&format!("{hash:016x}"), &last);
        let status = query(&fixture, &owner, listed, 5, &earlier).err();
        assert_eq!(status.expect("refused").message(), foreign);
    }
    let resumed = window(THREAD, FORWARD, 4, &token);
    let status = rows(&fixture, &owner, 4, &resumed).expect_err("refused");
    assert_eq!(status.message(), "page_token is from the future");
    let mut elsewhere = first.clone();
    elsewhere.target.as_mut().unwrap().environment_id = "elsewhere".into();
    for bad in [window(THREAD, v1::Direction::Around, 4, ""), elsewhere] {
        assert!(rows(&fixture, &owner, 5, &bad).is_err(), "{bad:?}");
    }
}

#[test]
fn the_byte_budget_cuts_a_page_and_refuses_an_oversized_row() {
    let fixture = (DaemonState::default(), ledger());
    let sized = |id: &str, ordinal, bytes: usize| {
        let mut item = row(id, THREAD, ordinal);
        item.turn_id = "x".repeat(bytes);
        item
    };
    for n in 1..=5 {
        seed(&fixture.1, sized(&format!("t-{n}"), n, 400 << 10));
    }
    seed(&fixture.1, sized("huge", 6, 2 << 20));
    let owner = Actor::owner();
    let mut token = String::new();
    for expected in [2, 2, 1] {
        let window = window(THREAD, FORWARD, 50, &token);
        let (page, info) = rows(&fixture, &owner, 5, &window).expect("page");
        assert_eq!((page.len(), info.has_more), (expected, true));
        token = info.next_page_token;
    }
    let window = window(THREAD, FORWARD, 50, &token);
    let refused = rows(&fixture, &owner, 5, &window).unwrap_err();
    assert_eq!(refused.code(), Code::ResourceExhausted);
}

#[test]
fn a_page_decodes_no_row_past_its_byte_budget() {
    const ROWS: u64 = 12;
    let fixture = (DaemonState::default(), ledger());
    let sized = |id: &str, thread: &str, ordinal, bytes: usize| {
        let mut item = row(id, thread, ordinal);
        item.turn_id = "x".repeat(bytes);
        item
    };
    for n in 1..=ROWS {
        seed(&fixture.1, sized(&format!("t-{n}"), THREAD, n, 900 << 10));
    }
    let read = |window: &v1::Window| {
        transcript_work::reset();
        let page = rows(&fixture, &Actor::owner(), 5, window);
        (page, transcript_work::take().rows_decoded)
    };
    for thread in [THREAD, ""] {
        for direction in [FORWARD, BACKWARD] {
            let (mut token, mut seen, mut decoded) = (String::new(), Vec::new(), Vec::new());
            loop {
                let (page, work) = read(&window(thread, direction, 500, &token));
                let (page, info) = page.expect("page");
                assert_eq!(page.len(), 1);
                seen.extend(page);
                decoded.push(work);
                token = info.next_page_token;
                if token.is_empty() {
                    break;
                }
            }
            println!("{thread:?} {direction:?}: {decoded:?} rows decoded per page");
            if direction == BACKWARD {
                seen.reverse();
            }
            assert!(seen == thread_rows(&fixture.1, THREAD), "a row changed");
            let mut expected = vec![2; ROWS as usize];
            expected[ROWS as usize - 1] = 1;
            assert_eq!(decoded, expected);
        }
    }

    for n in 1..=ROWS {
        seed(&fixture.1, sized(&format!("h-{n}"), "huge", n, 3 << 20));
    }
    let (refused, decoded) = read(&window("huge", FORWARD, 500, ""));
    assert_eq!(refused.unwrap_err().code(), Code::ResourceExhausted);
    assert_eq!(decoded, 1);
}

/// Follows `page` to its end: every page's rows, `has_more` and total.
fn follow<T>(
    mut window: v1::Window,
    page: impl Fn(&v1::Window) -> Result<Page<T>, Status>,
) -> Vec<(Vec<T>, bool, Option<u64>)> {
    let mut pages = Vec::new();
    loop {
        let (rows, info) = page(&window).expect("page");
        pages.push((rows, info.has_more, info.total_count_hint));
        if info.next_page_token.is_empty() {
            return pages;
        }
        window.page.as_mut().unwrap().page_token = info.next_page_token;
    }
}

#[test]
fn every_window_shape_pages_like_a_sorted_list_of_all_rows() {
    let fixture = fixture();
    let mut all = Vec::new();
    for thread in ["thread-root", "thread-sibling", THREAD] {
        all.extend(thread_rows(&fixture.1, thread));
    }
    for thread in ["", THREAD, "missing"] {
        let shown = all
            .iter()
            .filter(|r| thread.is_empty() || r.thread_id == thread);
        let shown: Vec<_> = shown
            .map(|r| (label(&r.thread_id, r.ordinal, &ref_id(&r.r#ref)), r))
            .collect();
        let every = window(thread, FORWARD, 500, "");
        let found = markers(&fixture, &every).expect("markers").0;
        let noted: Vec<_> = found
            .iter()
            .map(|m| (label(&m.thread_id, m.ordinal, &ref_id(&m.r#ref)), m))
            .collect();
        let notices = shown.iter().filter(|(_, row)| row.body.is_some());
        assert_eq!(noted.len(), notices.count());
        for direction in [FORWARD, BACKWARD] {
            for (filter, anchor) in [
                ("", ""),
                ("t-1", ""),
                ("", "thread-sub/000000000004"),
                ("7", "thread-sibling/000000000011/"),
                ("nothing", ""),
                ("", "z"),
            ] {
                let mut window = window(thread, direction, 7, "");
                window.filter = filter.into();
                window.anchor_id = Some(anchor.into());
                let mut expected = follow(window.clone(), |window| {
                    paging::page(&cut(5), Some(window), "oracle", shown.clone())
                });
                if !thread.is_empty() {
                    expected.iter_mut().for_each(|page| page.2 = None);
                }
                let paged = follow(window.clone(), |window| {
                    rows(&fixture, &Actor::owner(), 5, window)
                });
                assert_eq!(paged, expected, "{window:?}");
                let expected = follow(window.clone(), |window| {
                    paging::page(&cut(5), Some(window), "oracle", noted.clone())
                });
                let paged = follow(window.clone(), |window| markers(&fixture, window));
                assert_eq!(paged, expected, "{window:?}");
            }
        }
    }
}

#[test]
fn a_page_reads_only_its_own_rows_however_long_the_thread_is() {
    let owner = Actor::owner();
    for total in [100, 5_000] {
        let fixture = (DaemonState::default(), ledger());
        for n in 1..=total {
            seed(&fixture.1, marked(row(&format!("t-{n}"), THREAD, n)));
            seed(&fixture.1, row(&format!("u-{n}"), "other", n));
        }
        for direction in [FORWARD, BACKWARD] {
            let work = |thread, listed, counted| {
                let mut token = String::new();
                for _ in 0..3 {
                    let window = window(thread, direction, 10, &token);
                    transcript_work::reset();
                    let info = match listed {
                        Listed::Rows => rows(&fixture, &owner, 5, &window).expect("page").1,
                        Listed::Markers => markers(&fixture, &window).expect("page").1,
                    };
                    let work = transcript_work::take();
                    assert_eq!((work.rows_visited, work.rows_decoded), (11, 11));
                    assert_eq!(work.rows_counted, counted);
                    token = info.next_page_token;
                }
            };
            work(THREAD, Listed::Rows, 0);
            work(THREAD, Listed::Markers, total);
            work("", Listed::Rows, 2 * total);
            work("", Listed::Markers, total);
        }
    }
}

#[test]
fn an_unreadable_transcript_fails_the_page_instead_of_shortening_it() {
    let broken = (fixture().0, broken_ledger());
    for thread in [THREAD, ""] {
        let window = window(thread, FORWARD, 4, "");
        let failed = rows(&broken, &Actor::owner(), 5, &window).expect_err("page");
        assert_eq!(failed.code(), Code::Internal);
        let failed = markers(&broken, &window).expect_err("markers");
        assert_eq!(failed.code(), Code::Internal);
    }
}

#[test]
fn an_unreadable_row_that_only_proves_another_page_fails_this_one() {
    let fixture = (DaemonState::default(), ledger());
    for n in 1..=5 {
        seed(&fixture.1, row(&format!("t-{n}"), THREAD, n));
    }
    let corrupt = "UPDATE transcript_items SET body = x'ff' WHERE id = 't-5'";
    assert_eq!(fixture.1.execute(corrupt, []).expect("corrupt"), 1);
    for thread in [THREAD, ""] {
        let read = |size| {
            let window = window(thread, FORWARD, size, "");
            rows(&fixture, &Actor::owner(), 5, &window)
        };
        assert_eq!(read(3).expect("page").0.len(), 3);
        assert_eq!(read(4).expect_err("page").code(), Code::Internal);
    }
}

#[test]
fn a_filter_passes_over_more_rows_than_one_step() {
    let fixture = (DaemonState::default(), ledger());
    let total = 2 * WALK_STEP as u64 + 3;
    for n in 1..=total {
        let id = if n % WALK_STEP as u64 == 1 {
            "hit"
        } else {
            "miss"
        };
        seed(&fixture.1, marked(row(&format!("{id}-{n}"), "t", n)));
    }
    for direction in [FORWARD, BACKWARD] {
        for (filter, count) in [("hit", 3), ("miss", total - 3), ("t/", total)] {
            let mut window = window("", direction, 500, "");
            window.filter = filter.into();
            let pages = follow(window.clone(), |window| {
                rows(&fixture, &Actor::owner(), 5, window)
            });
            let found: u64 = pages.iter().map(|page| page.0.len() as u64).sum();
            assert_eq!((found, pages[0].2), (count, Some(count)));
            let pages = follow(window, |window| markers(&fixture, window));
            let found: u64 = pages.iter().map(|page| page.0.len() as u64).sum();
            assert_eq!((found, pages[0].2), (count, Some(count)));
        }
    }
}

#[tokio::test]
async fn a_commit_lands_while_a_page_is_being_read_and_stays_out_of_it() {
    const LIMIT: Duration = Duration::from_secs(20);
    let dir = std::env::temp_dir().join(format!("akort-page-{}", uuid::Uuid::now_v7()));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
    let append = |ordinal: u64| {
        let write = daemon.host(move |tx| {
            tx.put(row(&format!("r-{ordinal}"), THREAD, ordinal));
            Ok(())
        });
        tokio::time::timeout(LIMIT, write)
    };
    append(1)
        .await
        .expect("in time")
        .expect("host")
        .expect("put");

    let (reading, started) = tokio::sync::oneshot::channel();
    let (release, released) = channel::<()>();
    let (page, cut) = (daemon.clone(), daemon.cut());
    let page = tokio::spawn(async move {
        let window = Some(window(THREAD, FORWARD, 10, ""));
        page.read_pinned(
            &Actor::owner(),
            ReadScope::OwnerOnly,
            UnknownBridge::Unauthenticated,
            move |state, viewer, _| Query::resolve(state, viewer, Listed::Rows, cut, window),
            move |query, sql| {
                reading.send(()).expect("report the read");
                released.recv_timeout(LIMIT).expect("released");
                query.rows(Transcripts::new(sql))
            },
        )
        .await
    });
    tokio::time::timeout(LIMIT, started)
        .await
        .expect("in time")
        .expect("reading");
    append(2)
        .await
        .expect("the commit does not wait for the page")
        .expect("host")
        .expect("put");
    assert!(!page.is_finished());
    release.send(()).expect("release");
    let (page, _) = page.await.expect("join").expect("page");
    assert_eq!(page.iter().map(|row| row.ordinal).collect::<Vec<_>>(), [1]);
    assert_eq!(daemon.transcript_rows(THREAD).expect("rows").len(), 2);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
