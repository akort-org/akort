use super::*;
use crate::storage::migrate_schema;

fn ledger() -> Connection {
    let mut sql = Connection::open_in_memory().expect("open");
    migrate_schema(&mut sql).expect("migrate");
    sql
}

fn meta(source: &str, thread: &str, session: Option<&str>) -> MigratedThreadMeta {
    MigratedThreadMeta {
        source_flavor: source.into(),
        source_thread_id: thread.into(),
        source_provider: Some("claude".into()),
        source_model: Some("opus".into()),
        native_session_id: session.map(str::to_owned),
        imported_through_ordinal: 7,
    }
}

fn write(sql: &Connection, agent: &str, meta: &MigratedThreadMeta) {
    write_migrated_thread_meta(sql, agent, meta).expect("write");
}

/// Writes a T3 thread that ran in `sessions`, the one in use first.
fn write_t3(sql: &Connection, agent: &str, sessions: &[(&str, &str)]) {
    let sessions: Vec<_> = sessions
        .iter()
        .map(|&(provider, session_id)| CopiedSession {
            provider: Some(provider),
            session_id,
        })
        .collect();
    let thread = CopiedThread {
        source: "t3_code",
        thread_id: agent,
        provider: Some("codex"),
        model: None,
        imported_through: 7,
        sessions: &sessions,
    };
    write_origin(sql, agent, &thread).expect("write");
}

fn sessions(sql: &Connection, agent: &str) -> Vec<(i64, String, String)> {
    sql.prepare(
        "SELECT ordinal, provider, session_id FROM imported_sessions
         WHERE agent_id = ?1 ORDER BY ordinal",
    )
    .expect("prepare")
    .query_map([agent], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
    .expect("query")
    .collect::<Result<_, _>>()
    .expect("sessions")
}

fn rows(sql: &Connection, table: &str, agent: &str) -> i64 {
    let count = format!("SELECT COUNT(*) FROM {table} WHERE agent_id = ?1");
    sql.query_row(&count, [agent], |row| row.get(0))
        .expect("count")
}

#[test]
fn an_origin_reads_back_as_written_and_a_second_write_replaces_it() {
    let sql = ledger();
    assert_eq!(origin_of(&sql, "a1").expect("read"), None);
    let bare = MigratedThreadMeta {
        source_provider: None,
        source_model: None,
        ..meta("codex", "t2", None)
    };
    for written in [meta("t3_code", "t1", Some("s1")), bare] {
        write(&sql, "a1", &written);
        assert_eq!(read_migrated_thread_meta(&sql, "a1"), Some(written.clone()));
        let all = all_origins(&sql).expect("all");
        assert_eq!(all, [("a1".to_owned(), written)]);
    }
    assert_eq!(rows(&sql, "imported_sessions", "a1"), 0);
}

#[test]
fn a_copy_is_found_by_source_and_thread() {
    let sql = ledger();
    write(&sql, "a2", &meta("t3_code", "t1", None));
    write(&sql, "a1", &meta("t3_code", "t1", None));
    write(&sql, "a3", &meta("codex", "t1", None));
    for (source, thread, expected) in [
        ("t3_code", "t1", Some("a1")),
        ("codex", "t1", Some("a3")),
        ("claude_code", "t1", None),
        ("t3_code", "t2", None),
    ] {
        let found = copy_of(&sql, source, thread).expect("read");
        assert_eq!(found.as_deref(), expected, "{source} {thread}");
    }
}

#[test]
fn a_session_held_by_another_source_is_named() {
    let sql = ledger();
    write(&sql, "a1", &meta("claude_code", "s1", Some("s1")));
    write_t3(
        &sql,
        "a2",
        &[("codex", "c1"), ("claude", "s1"), ("claude", "s2")],
    );
    let in_use = origin_of(&sql, "a2").expect("read").expect("origin");
    assert_eq!(in_use.native_session_id.as_deref(), Some("c1"));
    for (source, provider, session, expected) in [
        ("codex", "codex", "c1", Some("a2")),
        ("claude_code", "claude", "s1", Some("a2")),
        ("claude_code", "claude", "s2", Some("a2")),
        ("t3_code", "claude", "s1", Some("a1")),
        ("t3_code", "claude", "s2", None),
        ("claude_code", "codex", "s1", None),
        ("claude_code", "claude", "s3", None),
    ] {
        let found = held_by_other_source(&sql, source, provider, session).expect("read");
        assert_eq!(found.as_deref(), expected, "{source} {provider} {session}");
    }
}

#[test]
fn a_provider_has_one_name_whoever_spells_it() {
    let sql = ledger();
    for (agent, spelling) in [("a1", "claudeAgent"), ("a2", "claudeCliproxy")] {
        let session = format!("s-{agent}");
        let origin = MigratedThreadMeta {
            source_provider: Some(spelling.into()),
            ..meta("t3_code", agent, Some(&session))
        };
        write(&sql, agent, &origin);
        let stored = origin_of(&sql, agent).expect("read").expect("origin");
        assert_eq!(stored.source_provider.as_deref(), Some("claude"));
        assert_eq!(
            sessions(&sql, agent),
            [(0, "claude".to_owned(), session.clone())]
        );
        for (provider, expected) in [
            ("claude", Some(agent)),
            ("claudeAgent", Some(agent)),
            ("claudeCliproxy", Some(agent)),
            ("claude-code", Some(agent)),
            ("codex", None),
            (" ", None),
        ] {
            let found =
                held_by_other_source(&sql, "claude_code", provider, &session).expect("read");
            assert_eq!(found.as_deref(), expected, "{spelling} {provider:?}");
        }
    }
}

#[test]
fn an_earlier_session_has_the_one_provider_name_too() {
    let sql = ledger();
    let spellings = [
        ("claudeAgent", "claudeCliproxy"),
        ("claudeCliproxy", "claudeAgent"),
    ];
    for (agent, (in_use, earlier)) in ["a1", "a2"].into_iter().zip(spellings) {
        let [now, before] = ["now", "before"].map(|session| format!("{agent}-{session}"));
        write_t3(&sql, agent, &[(in_use, &now), (earlier, &before)]);
        let stored = [
            (0, "claude".to_owned(), now),
            (1, "claude".to_owned(), before),
        ];
        assert_eq!(sessions(&sql, agent), stored);
        for (_, _, session) in &stored {
            for (provider, expected) in [
                ("claude", Some(agent)),
                ("claudeAgent", Some(agent)),
                ("claudeCliproxy", Some(agent)),
                ("codex", None),
            ] {
                let found =
                    held_by_other_source(&sql, "claude_code", provider, session).expect("read");
                assert_eq!(found.as_deref(), expected, "{provider} {session}");
            }
        }
    }
}

#[test]
fn a_second_holder_of_a_session_leaves_the_first_as_it_was() {
    let sql = ledger();
    write_t3(&sql, "a1", &[("codex", "c1"), ("claude", "s1")]);
    let first = (origin_of(&sql, "a1").expect("read"), sessions(&sql, "a1"));
    let copied_anyway = meta("claude_code", "s1", Some("s1"));
    for _ in 0..2 {
        write(&sql, "a2", &copied_anyway);
        let now = (origin_of(&sql, "a1").expect("read"), sessions(&sql, "a1"));
        assert_eq!(now, first);
        assert_eq!(
            sessions(&sql, "a2"),
            [(0, "claude".to_owned(), "s1".to_owned())]
        );
    }
    for (source, holder) in [("claude_code", "a1"), ("t3_code", "a2")] {
        let found = held_by_other_source(&sql, source, "claude", "s1").expect("read");
        assert_eq!(found.as_deref(), Some(holder), "{source}");
    }
    delete_migrated_thread_meta(&sql, "a2").expect("delete");
    assert_eq!(sessions(&sql, "a1"), first.1);
}

#[test]
fn a_thread_and_its_sessions_go_with_the_callers_transaction() {
    let mut sql = ledger();
    let tx = sql.transaction().expect("begin");
    write_t3(&tx, "a1", &[("codex", "c1"), ("claude", "s1")]);
    assert_eq!(sessions(&tx, "a1").len(), 2);
    tx.rollback().expect("rollback");
    assert_eq!(origin_of(&sql, "a1").expect("read"), None);
    assert!(sessions(&sql, "a1").is_empty());
}

#[test]
fn deleting_provenance_clears_both_tables() {
    let sql = ledger();
    for agent in ["a1", "a2"] {
        write_t3(&sql, agent, &[("codex", "c1"), ("claude", "s1")]);
    }
    delete_migrated_thread_meta(&sql, "a1").expect("delete");
    for (agent, threads, sessions) in [("a1", 0, 0), ("a2", 1, 2)] {
        assert_eq!(rows(&sql, "imported_threads", agent), threads, "{agent}");
        assert_eq!(rows(&sql, "imported_sessions", agent), sessions, "{agent}");
    }
}
