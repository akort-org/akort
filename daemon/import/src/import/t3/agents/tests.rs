// SPDX-License-Identifier: AGPL-3.0-only

use rusqlite::Connection;
use serde_json::{Value, json};

use super::*;
use crate::import::snapshots::MAX_RECORD_BYTES;
use crate::import::t3::raw::Relation;
use crate::import::t3::roles::RoleSource;
use crate::import::t3::tests::logs::logged;
use crate::import::t3::turns::message_sources;
use crate::import::test_support::{UMCODE_FORK_SQL, UMCODE_MAIN_SQL};
use crate::import::umcode::{AgentSlot, LoadedTree, SYSTEM_ROLE};

const ROOMY: TurnShare = TurnShare {
    turns: 40,
    bytes: 96 * 1024,
};
const UUID: &str = "0b6f7a52-93a4-4f0e-8a3c-2d6f4f2f9a11";

fn db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(UMCODE_MAIN_SQL).unwrap();
    conn
}

fn thread(id: &str) -> RawThread {
    RawThread {
        id: id.into(),
        title: "Thread title".into(),
        parent: Some("root".into()),
        relation: Relation::Subagent,
        deleted: false,
        updated_at: "9".into(),
        provider_thread: None,
        worktree: None,
        model: None,
        instance: None,
        has_pr_links: false,
    }
}

fn sub(id: &str, child: Option<&str>, status: SourceStatus) -> RawSub {
    RawSub {
        id: id.into(),
        parent_thread: "root".into(),
        child_thread: child.map(str::to_owned),
        status,
        started_at: Some("1".into()),
        updated_at: "8".into(),
    }
}

fn add_sub(conn: &Connection, id: &str, payload: &Value) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_subagents
           (subagent_id, thread_id, parent_node_id, provider, origin, status, updated_at, payload_json)
         VALUES (?1, 'root', 'n', 'codex', 'app', 'completed', '1', ?2)",
        (id, payload.to_string()),
    )
    .unwrap();
}

fn add_message(conn: &Connection, id: &str, at: &str, role: &str, streaming: bool, text: &str) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
         VALUES (?1, 'child', ?2, ?3, ?4, ?4, ?5)",
        (id, role, streaming, at, json!({ "text": text }).to_string()),
    )
    .unwrap();
}

fn load_with(
    conn: &Connection,
    roles: &Roles<'_>,
    thread: Option<RawThread>,
    sub: Option<RawSub>,
    share: TurnShare,
) -> LoadedAgent {
    let source = if thread.is_some() {
        AgentSource::Thread {
            thread: 0,
            sub: sub.as_ref().map(|_| 0),
        }
    } else {
        AgentSource::SubOnly { sub: 0 }
    };
    let group = RawGroup {
        threads: thread.into_iter().collect(),
        subs: sub.into_iter().collect(),
        unread: false,
    };
    let kept = [KeptAgent {
        source,
        parent: AgentSlot::Root,
    }];
    let schema = Schema::load(conn).unwrap();
    let reader = Reader::new(conn);
    let mut totals = AgentTotals::default();
    let agents = load_agents(&reader, &schema, roles, &group, &kept, &share, &mut totals);
    totals.warn();
    let agents = agents.unwrap();
    let tree = LoadedTree {
        agents,
        ..Default::default()
    };
    tree.check().unwrap();
    tree.agents.into_iter().next().unwrap()
}

fn load(
    conn: &Connection,
    thread: Option<RawThread>,
    sub: Option<RawSub>,
    share: TurnShare,
) -> LoadedAgent {
    load_with(conn, &Roles::new(None), thread, sub, share)
}

fn lines(agent: &LoadedAgent) -> Vec<(&str, &str)> {
    agent
        .turns
        .iter()
        .map(|turn| (turn.role.as_str(), turn.text.as_str()))
        .collect()
}

fn note_of(agent: &LoadedAgent) -> &str {
    let last = agent.turns.last().unwrap();
    assert_eq!(last.role, SYSTEM_ROLE);
    assert!(last.fully_scrubbed);
    &last.text
}

#[test]
fn a_cut_transcript_is_prompt_then_newest_messages_then_note() {
    let conn = db();
    add_sub(&conn, "s", &json!({"prompt": "Do it", "result": "Done it"}));
    for n in 1..=5 {
        let role = if n % 2 == 1 { "user" } else { "assistant" };
        add_message(
            &conn,
            &format!("m{n}"),
            &n.to_string(),
            role,
            false,
            &format!("text {n}"),
        );
    }
    add_message(&conn, "m0", "5", "assistant", false, "same time, lower id");
    add_message(&conn, "live", "7", "assistant", true, "still streaming");
    add_message(&conn, "sys", "7", "system", false, "system row");
    let row = || Some(sub("s", Some("child"), SourceStatus::Completed));

    let share = TurnShare { turns: 3, ..ROOMY };
    let (cut, log) = logged(|| load(&conn, Some(thread("child")), row(), share));
    assert_eq!(
        lines(&cut)[..4],
        [
            ("user", "Do it"),
            ("assistant", "text 4"),
            ("assistant", "same time, lower id"),
            ("user", "text 5"),
        ]
    );
    assert_eq!(cut.turns.len(), 5);
    assert_eq!(
        note_of(&cut),
        "Imported from Umcode; not resumed. Status there: completed. 3 earlier messages not imported."
    );
    assert!(log.contains("umcode_child_turns_capped"), "{log}");
    assert!(log.contains("found=6 kept=3"), "{log}");
    assert_eq!(cut.source_id, "child");

    let (whole, log) = logged(|| load(&conn, Some(thread("child")), row(), ROOMY));
    assert_eq!(whole.turns.len(), 7);
    assert_eq!(lines(&whole)[0], ("user", "text 1"));
    assert!(!log.contains("umcode_child_turns_capped"), "{log}");

    let root = crate::import::t3::turns::load_one_thread(
        &Reader::new(&conn),
        &Schema::load(&conn).unwrap(),
        "child",
        &ROOMY,
    )
    .unwrap();
    assert_eq!(whole.turns[..6], root.turns[..]);
}

#[test]
fn message_reads_use_the_thread_index_without_a_sort_and_stay_off_the_budget() {
    let conn = db();
    add_message(&conn, "m", "1", "user", false, "hi");
    let sources = message_sources(&Schema::load(&conn).unwrap(), 9);
    let indexes = ["messages_thread_created_idx", "messages_thread_created_id"];
    assert_eq!(sources.len(), indexes.len());
    for (source, index) in sources.iter().zip(indexes) {
        let counted = format!("SELECT 1 {}", source.from);
        let newest = source.newest.as_ref().expect("an index gives the order");
        for (sql, covering) in [(&counted, true), (newest, false)] {
            let mut plan = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let args = [&"child" as &dyn rusqlite::ToSql, &3];
            let details: Vec<String> = plan
                .query_map(&args[..plan.parameter_count()], |row| row.get("detail"))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(details.len(), 1, "{details:?}");
            assert!(details[0].starts_with("SEARCH"), "{details:?}");
            // Any index on the thread id can count; only this one gives the order.
            assert!(covering || details[0].contains(index), "{details:?}");
            assert_eq!(details[0].contains("COVERING INDEX"), covering);
        }
    }

    let (agent, log) = logged(|| load(&conn, Some(thread("child")), None, ROOMY));
    assert_eq!(lines(&agent)[0], ("user", "hi"));
    assert!(!log.contains("umcode_query"), "{log}");

    conn.execute_batch(
        "DROP INDEX orchestration_v2_projection_messages_thread_created_idx;
         DROP INDEX orchestration_v2_projection_messages_latest_user_idx;",
    )
    .unwrap();
    let group = RawGroup {
        threads: vec![thread("child")],
        ..Default::default()
    };
    let kept = [KeptAgent {
        source: AgentSource::Thread {
            thread: 0,
            sub: None,
        },
        parent: AgentSlot::Root,
    }];
    let schema = Schema::load(&conn).unwrap();
    let refused = load_agents(
        &Reader::new(&conn),
        &schema,
        &Roles::new(None),
        &group,
        &kept,
        &ROOMY,
        &mut AgentTotals::default(),
    );
    assert!(refused.is_err());
}

#[test]
fn an_uncounted_rest_is_never_given_as_an_exact_number() {
    let conn = db();
    conn.execute_batch("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10050)
        INSERT INTO projection_thread_messages (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
        SELECT i, 'child', 'user', 'q', 0, '1', '1' FROM n").unwrap();
    let agent = load(&conn, Some(thread("child")), None, ROOMY);
    assert!(note_of(&agent).ends_with("More than 9960 earlier messages not imported."));
}

#[test]
fn a_child_with_only_hidden_messages_past_the_window_says_that_some_were_left_out() {
    for (count, note) in [
        (1_000, None),
        (1_001, Some("1 earlier message not imported.")),
    ] {
        let conn = db();
        for n in 0..count {
            add_message(&conn, &format!("m{n:04}"), "1", "system", false, "x");
        }
        let agent = load(&conn, Some(thread("child")), None, ROOMY);
        assert_eq!(agent.turns.len(), 1);
        let text = note_of(&agent);
        match note {
            Some(note) => assert!(text.ends_with(note), "{text}"),
            None => assert!(!text.contains("earlier"), "{text}"),
        }
    }
}

#[test]
fn the_byte_share_holds_for_prompt_and_messages_together() {
    let conn = db();
    let long = "word ".repeat(20_000);
    add_sub(&conn, "s", &json!({ "prompt": long }));
    for n in 1..=7 {
        add_message(
            &conn,
            &format!("m{n}"),
            &n.to_string(),
            "user",
            false,
            &long,
        );
    }
    for bytes in [96 * 1024, 41 * 1024, 2_000] {
        let share = TurnShare { turns: 40, bytes };
        let row = sub("s", Some("child"), SourceStatus::Completed);
        let agent = load(&conn, Some(thread("child")), Some(row), share);
        let texts = &agent.turns[..agent.turns.len() - 1];
        let size: usize = texts.iter().map(|turn| turn.text.len()).sum();
        assert!(size <= bytes, "{size} > {bytes}");
        assert!(texts.len() >= 2 && texts.iter().all(|t| t.fully_scrubbed));
        assert!(texts.iter().all(|t| t.text.len() <= 16 * 1024));
        let earlier = 7 - (texts.len() - 1);
        let note = note_of(&agent);
        assert!(
            note.contains(&format!("{earlier} earlier message")),
            "{note}"
        );
        assert!(
            note.contains(&format!("{} long texts shortened.", texts.len())),
            "{note}"
        );
    }
}

#[test]
fn a_leaf_is_built_from_prompt_and_result_and_says_where_it_ran() {
    let conn = db();
    let text =
        json!({"prompt": "Find it", "result": "Found it", "title": "Finder", "model": "gpt-5"});
    let mut remote = text.clone();
    remote["remoteChild"] = json!({"environmentId": "e"});
    add_sub(&conn, "local", &text);
    add_sub(&conn, "remote", &remote);
    for (id, child, place) in [
        ("local", None, "It ran inside its parent."),
        ("remote", None, "It ran in a linked environment."),
        ("local", Some("gone"), "Its own thread was not found."),
    ] {
        let agent = load(
            &conn,
            None,
            Some(sub(id, child, SourceStatus::Completed)),
            ROOMY,
        );
        assert_eq!(agent.source_id, format!("subagent:{id}"));
        assert_eq!(agent.title, "Finder");
        assert_eq!(agent.model.as_deref(), Some("gpt-5"));
        assert_eq!((&agent.provider, &agent.native_session_id), (&None, &None));
        assert_eq!(
            lines(&agent)[..2],
            [("user", "Find it"), ("assistant", "Found it")]
        );
        assert_eq!(agent.turns.len(), 3);
        assert!(note_of(&agent).ends_with(place), "{}", note_of(&agent));
    }

    let gone = Some(sub("none", None, SourceStatus::Failed));
    let (missing, log) = logged(|| load(&conn, None, gone, ROOMY));
    assert!(log.contains("umcode_subagent_text_unread"), "{log}");
    assert_eq!(missing.turns.len(), 1);
    assert!(note_of(&missing).contains("prompt and result could not be read"));
}

#[test]
fn every_status_has_its_state_suffix_and_note_and_the_suffix_survives_a_long_title() {
    use SourceStatus::*;
    let conn = db();
    add_sub(
        &conn,
        "s",
        &json!({ "title": "é".repeat(200) + " " + &"x".repeat(200) }),
    );
    for (status, suffix, word) in [
        (Idle, "", "idle"),
        (Pending, " · was pending", "pending"),
        (Running, " · was running", "running"),
        (Waiting, " · was waiting", "waiting"),
        (Completed, "", "completed"),
        (Failed, "", "failed"),
        (Cancelled, " · cancelled", "cancelled"),
        (Interrupted, " · interrupted", "interrupted"),
        (Unknown, "", "unknown"),
    ] {
        let agent = load(&conn, None, Some(sub("s", None, status)), ROOMY);
        assert_eq!(agent.failed, status == Failed, "{word}");
        assert!(agent.title.starts_with('é') && agent.title.ends_with(suffix));
        assert!(agent.title.len() <= 120, "{}", agent.title.len());
        assert!(suffix.is_empty() == !agent.title.contains('·'));
        assert!(note_of(&agent).contains(&format!("Status there: {word}.")));
    }

    let bare = load(&conn, Some(thread("child")), None, ROOMY);
    assert_eq!((bare.failed, bare.title.as_str()), (false, "Thread title"));
    assert_eq!(bare.turns.len(), 1);
    assert!(note_of(&bare).contains("no subagent record was found"));
}

#[test]
fn an_id_uuid_or_blank_title_is_replaced_and_a_secret_one_is_scrubbed() {
    let conn = db();
    let titled = |id: &str, title: &str, thread_title: &str| {
        add_sub(&conn, id, &json!({ "title": title }));
        let mut thread = thread("child");
        thread.title = thread_title.into();
        load(
            &conn,
            Some(thread),
            Some(sub(id, Some("child"), SourceStatus::Running)),
            ROOMY,
        )
        .title
    };
    assert_eq!(titled("a", UUID, "child"), "Subagent · was running");
    assert_eq!(titled("b", "  ", UUID), "Subagent · was running");
    assert_eq!(titled("c", "c", "Good one"), "Good one · was running");
    assert_eq!(titled("d", "a\n b", "x"), "a b · was running");
    let secret = titled("e", "use password=hunter2hunter2 now", "x");
    assert!(!secret.contains("hunter2"), "{secret}");
    let split = "a".repeat(600);
    assert_eq!(titled("f", &split, &split), "Subagent · was running");
    assert_eq!(
        titled(
            "g",
            "<external_umcode_orchestration>m</external_umcode_orchestration><user_request>Fix bug</user_request>",
            "x",
        ),
        "Fix bug · was running"
    );
}

#[test]
fn text_cut_inside_a_word_never_shows_half_a_secret() {
    let conn = db();
    let limit = MAX_CHILD_TURN_BYTES;
    let secret = "https://user:hunter2hunter2@host/";
    let before = "a ".repeat((limit - 20) / 2);
    add_sub(
        &conn,
        "s",
        &json!({"prompt": format!("{before}{secret}"), "result": "k".repeat(limit + 5)}),
    );
    let agent = load(
        &conn,
        None,
        Some(sub("s", None, SourceStatus::Completed)),
        ROOMY,
    );
    assert!(agent.turns.iter().all(|turn| !turn.text.contains("hunter")));
    assert!(agent.turns[0].fully_scrubbed);
    assert!(!agent.turns[1].fully_scrubbed);
    assert!(note_of(&agent).contains("2 long texts shortened."));

    let pem = "-----BEGIN RSA PRIVATE KEY-----\nabc";
    add_message(&conn, "m", "1", "user", false, pem);
    let open = load(&conn, Some(thread("child")), None, ROOMY);
    assert!(!open.turns[0].fully_scrubbed);
    assert!(!open.turns[0].text.contains("abc"));
}

#[test]
fn unreadable_messages_are_counted_in_the_note() {
    let conn = db();
    add_message(&conn, "m1", "1", "user", false, "ok");
    add_message(
        &conn,
        "m2",
        "2",
        "user",
        false,
        &"x".repeat(MAX_RECORD_BYTES + 1),
    );
    add_message(&conn, "m3", "3", "user", false, "   ");
    conn.execute(
        "UPDATE orchestration_v2_projection_messages SET payload_json = '{broken' WHERE message_id = 'm3'",
        [],
    )
    .unwrap();
    let agent = load(&conn, Some(thread("child")), None, ROOMY);
    assert_eq!(lines(&agent)[0], ("user", "ok"));
    assert!(note_of(&agent).ends_with("2 messages could not be read."));
}

#[test]
fn provider_model_and_session_come_from_the_provider_tables_then_the_selection_then_the_row() {
    let conn = db();
    add_sub(&conn, "s", &json!({"model": "row-model"}));
    let row = || Some(sub("s", Some("child"), SourceStatus::Completed));
    let agent = load(&conn, Some(thread("child")), row(), ROOMY);
    assert_eq!(agent.model.as_deref(), Some("row-model"));

    let mut selected = thread("child");
    selected.model = Some("picked".into());
    selected.instance = Some("codex-2".into());
    let agent = load(&conn, Some(selected.clone()), row(), ROOMY);
    assert_eq!(agent.model.as_deref(), Some("picked"));
    assert_eq!(agent.provider.as_deref(), Some("codex-2"));
    assert_eq!(agent.native_session_id, None);

    conn.execute_batch(
        "INSERT INTO orchestration_v2_projection_provider_threads
           (provider_thread_id, thread_id, provider, driver, status, updated_at, payload_json)
         VALUES ('pt', 'child', 'claude', 'claude-code', 'idle', '1',
                 '{\"model\":\"real\",\"nativeThreadRef\":{\"nativeId\":\"native-1\"}}');",
    )
    .unwrap();
    selected.provider_thread = Some("pt".into());
    let agent = load(&conn, Some(selected), row(), ROOMY);
    assert_eq!(agent.model.as_deref(), Some("real"));
    assert_eq!(agent.provider.as_deref(), Some("claude-code"));
    assert_eq!(agent.native_session_id.as_deref(), Some("native-1"));
}

#[test]
fn the_note_keeps_the_original_role_and_worktree_and_unknown_roles_are_logged() {
    let conn = db();
    let fork = Connection::open_in_memory().unwrap();
    fork.execute_batch(UMCODE_FORK_SQL).unwrap();
    fork.execute_batch(
        "INSERT INTO fork_orch_members (thread_id, root_thread_id, parent_thread_id, depth, kind,
           role_slug, role_source, source, created_at)
         VALUES ('child', 'r', 'r', 1, 'subagent', 'root', 'orch_delegate', 'delegate', '1');",
    )
    .unwrap();
    let reader = Reader::new(&fork);
    let roles = Roles::new(Some(RoleSource {
        reader: &reader,
        inheritance: true,
    }));
    let mut child = thread("child");
    child.worktree = Some("/x/y\nz".into());
    let (agent, log) = logged(|| load_with(&conn, &roles, Some(child.clone()), None, ROOMY));
    assert_eq!(agent.role_key, "researcher");
    assert!(note_of(&agent).contains("Role: root. Worktree: /x/y z."));
    assert!(log.contains("umcode_role_unknown"), "{log}");
    assert!(log.contains("count=1 without_role=0"), "{log}");

    child.worktree = Some("/x/-----BEGIN PRIVATE KEY-----".into());
    let agent = load_with(&conn, &roles, Some(child), None, ROOMY);
    assert!(note_of(&agent).contains("Worktree: [redacted]."));
}
