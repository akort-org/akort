use super::super::events::{EventPage, LogBounds, log_bounds, read_events};
use super::*;
use prost::Message;

const ENV: &str = "env-a";
const EPOCH: &str = "epoch-a";

/// A log holding one event at each of `cursors`.
fn log(cursors: &[i64]) -> Connection {
    let mut sql = Connection::open_in_memory().expect("open");
    migrate_schema(&mut sql).expect("migrate");
    for cursor in cursors {
        append(&sql, EPOCH, *cursor);
    }
    sql
}

fn append(sql: &Connection, epoch: &str, cursor: i64) {
    sql.execute(
        "INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, body, scope, committed_at_ms)
         VALUES (?1, ?2, ?3, ?4, 'agents', 'a', ?5, x'', 0)",
        params![
            ENV,
            epoch,
            cursor,
            format!("{epoch}:{cursor}"),
            v1::Event::default().encode_to_vec()
        ],
    )
    .expect("append");
}

fn set_floor(sql: &Connection, epoch: &str, pruned_through: i64) {
    sql.execute(
        "INSERT INTO event_log_floor (environment_id, stream_epoch, pruned_through) VALUES (?1, ?2, ?3)",
        params![ENV, epoch, pruned_through],
    )
    .expect("floor");
}

/// The cursors a read past `after` answers, or the floor it was refused at.
fn read(sql: &Connection, after: u64, through: u64, limit: usize) -> Result<Vec<u64>, u64> {
    match read_events(sql, ENV, EPOCH, after, through, limit).expect("read") {
        EventPage::Pruned { pruned_through } => Err(pruned_through),
        EventPage::Events(events) => Ok(events.into_iter().map(|(cursor, ..)| cursor).collect()),
    }
}

#[test]
fn a_ranged_read_is_refused_only_below_the_watermark() {
    let sql = log(&[6, 7, 9]);
    assert_eq!(
        read(&sql, 0, 9, 10),
        Ok(vec![6, 7, 9]),
        "holes are no prune"
    );
    set_floor(&sql, "epoch-old", 8);
    assert_eq!(read(&sql, 0, 9, 10), Ok(vec![6, 7, 9]), "another stream's");
    set_floor(&sql, EPOCH, 5);
    assert_eq!(read(&sql, 4, 9, 10), Err(5));
    assert_eq!(read(&sql, 5, 9, 10), Ok(vec![6, 7, 9]));
    assert_eq!(read(&sql, 6, 9, 1), Ok(vec![7]));
    assert_eq!(read(&sql, 7, 9, 10), Ok(vec![9]));
    assert_eq!(read(&sql, 7, 8, 10), Ok(vec![]), "the range ends first");
}

#[test]
fn the_head_is_the_newest_event_or_the_watermark_past_it() {
    let sql = log(&[]);
    let bounds = |sql: &Connection| log_bounds(sql, ENV, EPOCH).expect("bounds");
    let of = |head, pruned_through| LogBounds {
        head,
        pruned_through,
    };
    assert_eq!(bounds(&sql), of(0, 0));
    append(&sql, "epoch-old", 40);
    assert_eq!(bounds(&sql), of(0, 0), "another stream's");
    set_floor(&sql, EPOCH, 12);
    assert_eq!(bounds(&sql), of(12, 12), "an empty log keeps its head");
    append(&sql, EPOCH, 13);
    assert_eq!(bounds(&sql), of(13, 12));
}

#[test]
fn an_event_without_a_scope_or_a_commit_time_is_refused() {
    let sql = log(&[1]);
    for column in ["scope", "committed_at_ms"] {
        let error = sql
            .execute(&format!("UPDATE event_log SET {column} = NULL"), [])
            .expect_err(column)
            .to_string();
        let named = format!("NOT NULL constraint failed: event_log.{column}");
        assert!(error.contains(&named), "{error}");
    }
}
