// SPDX-License-Identifier: AGPL-3.0-only

use rusqlite::Connection;

use super::*;

const SESSIONS: &str = "orchestration_v2_projection_provider_sessions";

/// Sessions of one thread in a table that forbids neither equal nor missing times.
fn sessions(index: &str, times: &[&str]) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "CREATE TABLE {SESSIONS} (provider_session_id TEXT PRIMARY KEY, thread_id TEXT, provider TEXT,
           model TEXT, updated_at, payload_json TEXT);
         CREATE INDEX by_thread ON {SESSIONS}({index});"
    ))
    .unwrap();
    for (at, time) in times.iter().enumerate() {
        conn.execute_batch(&format!(
            "INSERT INTO {SESSIONS} VALUES ('s{at}', 't', 'p{at}', 'm{at}', {time}, '{{\"nativeSessionId\":\"n{at}\"}}');"
        ))
        .unwrap();
    }
    conn
}

#[test]
fn the_newest_provider_session_is_the_one_a_sort_would_put_first() {
    let mut seen = Vec::new();
    for index in [
        "thread_id",
        "thread_id, updated_at",
        "thread_id, updated_at DESC",
        "thread_id, provider",
    ] {
        for times in [
            &["NULL", "NULL", "NULL"][..],
            &["NULL", "'2'", "'2'", "'1'"],
            &["'1'", "'3'", "NULL", "'3'"],
            &["''", "NULL", "5", "2.5"],
            &["NULL"],
        ] {
            let conn = sessions(index, times);
            let sorted: String = conn
                .query_row(
                    &format!("SELECT provider FROM {SESSIONS} WHERE thread_id = 't' ORDER BY updated_at DESC LIMIT 1"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let schema = Schema::load(&conn).unwrap();
            let reader = Reader::new(&conn);
            let found = resolve_provider_info(&reader, &schema, "t", None).unwrap();
            assert!(!reader.failed_any());
            assert_eq!(found.provider, Some(sorted.clone()), "{index}: {times:?}");
            assert_eq!(found.model, Some(sorted.replace('p', "m")));
            assert_eq!(found.native_session_id, Some(sorted.replace('p', "n")));
            seen.push(sorted);
            let none = resolve_provider_info(&reader, &schema, "other", None).unwrap();
            assert_eq!(none.provider, None);
        }
    }
    assert!(seen.iter().any(|first| first != "p0"));
}
