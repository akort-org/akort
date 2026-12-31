// SPDX-License-Identifier: AGPL-3.0-only
//! The budget that the family index and the ownership reads of both databases share.

use super::super::super::assemble::Fork;
use super::super::super::fork_db::ForkShape;
use super::super::budget::Share;
use super::*;

const ROWS: &str =
    "SELECT subagent_id FROM orchestration_v2_projection_subagents WHERE subagent_id > ?1 LIMIT ?2";

fn share(rows: u64) -> Share {
    Share {
        rows,
        bytes: 1 << 20,
        steps: 1 << 20,
    }
}

fn limits(family: Share, ownership: Share) -> Limits {
    Limits {
        family,
        ownership,
        ..Limits::DEFAULT
    }
}

/// Threads `r`, `a` and `b`; `r` names the other two.
fn named() -> Connection {
    let conn = db(UMCODE_MAIN_SQL);
    for id in ["r", "a", "b"] {
        add_v2_thread(&conn, id);
    }
    conn.execute_batch(
        "INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
           provider, child_thread_id, origin, status, updated_at, payload_json)
         VALUES ('1', 'r', 'n', 'p', 'a', 'o', 's', '1', '{}'), ('2', 'r', 'n', 'p', 'b', 'o', 's', '1', '{}');",
    )
    .unwrap();
    conn
}

fn read(reader: &Reader<'_>, rows: i64) -> Result<usize, ReadError> {
    let found = reader.family_rows(query(ROWS), &[&"", &rows], text)?;
    Ok(found.len())
}

#[test]
fn both_readers_spend_one_budget_and_the_reserve_opens_after_the_family() {
    let conn = named();
    let other = named();
    let main = Reader::with_limits(&conn, limits(share(3), share(2)));
    let fork = Reader::beside(&other, &main);
    let ((), log) = logged(|| {
        assert_eq!(read(&main, 2), Ok(2));
        assert_eq!(read(&fork, 1), Ok(1));
        assert_eq!(read(&fork, 1), Err(ReadError::Budget));
        assert_eq!(read(&main, 1), Err(ReadError::Budget));
        main.release_ownership_reserve();
        assert_eq!(read(&fork, 2), Ok(2));
        assert_eq!(read(&main, 1), Err(ReadError::Budget));
    });
    assert_eq!(log.matches("umcode_family_budget").count(), 2, "{log}");
    assert!(main.failed_any() && fork.failed_any());
    assert_eq!(
        main.rows(query(ROWS), &[&"", &2], text).map(|r| r.len()),
        Ok(2),
        "the outline has its own budget"
    );
}

#[test]
fn a_row_over_the_byte_limit_takes_nothing_from_the_reserve() {
    let conn = named();
    let one = Share {
        bytes: 1,
        ..share(9)
    };
    let reader = Reader::with_limits(&conn, limits(one, one));
    assert_eq!(read(&reader, 2), Err(ReadError::Budget));
    reader.release_ownership_reserve();
    assert_eq!(read(&reader, 1), Ok(1));
}

#[test]
fn a_thread_scan_is_charged_to_the_family_and_only_it_may_scan() {
    let conn = named();
    let list = "SELECT thread_id FROM orchestration_v2_projection_threads";
    let reader = Reader::with_limits(&conn, limits(share(2), share(0)));
    assert_eq!(
        reader.family_rows(query(list), &[], text),
        Err(ReadError::NoIndex("probe"))
    );
    let mut seen = 0;
    let read = reader.family_threads_until(query(list), &[], |_| {
        seen += 1;
        Ok(true)
    });
    assert_eq!((read, seen), (Err(ReadError::Budget), 2));
    assert_eq!(list_ids(&reader, list).unwrap().len(), 3);
    let first = reader.list_threads_until(query(list), &[], |_| {
        seen += 1;
        Ok(false)
    });
    assert_eq!((first, seen), (Ok(()), 3));
}

#[test]
fn family_steps_are_summed_and_leave_the_reserve_alone() {
    let mut conn = db(&analyzed_sql());
    meter(&mut conn).unwrap();
    let count = "SELECT CAST(COUNT(*) AS TEXT) FROM orchestration_v2_projection_subagents WHERE thread_id = ?1";
    let few = Share {
        steps: 5_000,
        ..share(100)
    };
    let reader = Reader::with_limits(&conn, limits(few, few));
    let read = || reader.family_rows(query(count), &[&"common"], text);
    let fits = (0..20).take_while(|_| read().is_ok()).count();
    assert!((1..20).contains(&fits), "{fits}");
    assert_eq!(read(), Err(ReadError::Budget));
    reader.release_ownership_reserve();
    assert_eq!(read(), Ok(vec!["500".into()]));
}

#[test]
fn a_family_that_runs_out_makes_threads_ambiguous_and_keeps_the_reserve() {
    let conn = named();
    let schema = Schema::load(&conn).unwrap();
    // Three threads and one link; the second link and every lookup after it do not fit.
    let reader = Reader::with_limits(&conn, limits(share(4), share(2)));
    let (family, log) = logged(|| Family::read(&reader, &schema, None));
    assert!(!family.is_complete());
    assert!(family.is_child("a") && family.owner_of("a").is_none());
    for id in ["r", "a", "b"] {
        assert!(family.is_ambiguous(id), "{id}");
    }
    assert!(log.contains("umcode_family_incomplete"), "{log}");
    assert_eq!(read(&reader, 2), Ok(2), "ownership still has its rows");
}

/// A family read of `named` and two member rows within `rows`, and whether each reader has failed.
fn stopped(rows: u64) -> [bool; 2] {
    let conn = named();
    let schema = Schema::load(&conn).unwrap();
    let members = db(UMCODE_FORK_SQL);
    members
        .execute_batch(
            "INSERT INTO fork_orch_members (thread_id, root_thread_id, parent_thread_id, depth, kind, source, created_at)
             VALUES ('a', 'r', 'r', 1, 'subagent', 'delegate', '1'), ('b', 'r', 'r', 1, 'subagent', 'delegate', '1');",
        )
        .unwrap();
    let main = Reader::with_limits(&conn, limits(share(rows), share(0)));
    let beside = Reader::beside(&members, &main);
    let fork = Fork {
        reader: &beside,
        shape: ForkShape {
            member_links: true,
            ..ForkShape::default()
        },
    };
    let family = Family::read(&main, &schema, Some(&fork));
    assert_eq!(family.is_complete(), rows == 7, "{rows}");
    [main.failed_any(), beside.failed_any()]
}

#[test]
fn a_budget_stop_fails_only_the_reader_it_stopped() {
    // The rows are three threads, two members and two subagents, in this order.
    assert_eq!(stopped(7), [false, false]);
    assert_eq!(stopped(6), [true, false], "all members were read before");
    assert!(stopped(4)[1], "the second member was not read");
}
