// SPDX-License-Identifier: AGPL-3.0-only

use rusqlite::Connection;

use super::super::assemble::Fork;
use super::super::family::Family;
use super::super::fork_db::ForkShape;
use super::super::reader::Reader;
use super::super::tests::logs::logged;
use super::super::tests::{add_sub, add_threads, lineage, umcode_db};
use super::*;
use crate::import::test_support::UMCODE_FORK_SQL;

const DROP_ROOT_INDEX: &str = "DROP INDEX orchestration_v2_projection_threads_root_thread_idx;";
const DROP_SUB_INDEXES: &str = "DROP INDEX orchestration_v2_projection_subagents_thread_idx;
    DROP INDEX orchestration_v2_projection_subagents_settled_idx;
    DROP INDEX orchestration_v2_projection_subagents_routable_idx;";
/// A copy of a table has no index, so lookups in it are refused.
const UNINDEX_MESSAGES: &str = "ALTER TABLE orchestration_v2_projection_messages RENAME TO moved;
    CREATE TABLE orchestration_v2_projection_messages AS SELECT * FROM moved;";

/// `r` has child `a` with child `b`; fork `f` of `r` has child `c`; `side` hangs on `r`.
fn family() -> Connection {
    let conn = umcode_db(&[
        ("r", "1", &lineage("r", None, "", "")),
        ("a", "2", &lineage("r", Some("r"), "subagent", "")),
        ("b", "3", &lineage("r", Some("a"), "subagent", "")),
        ("f", "4", &lineage("r", Some("r"), "fork", "")),
        ("c", "5", &lineage("r", Some("f"), "subagent", "")),
        (
            "side",
            "6",
            &lineage("r", Some("r"), "fork", ",\"sideChat\":true"),
        ),
    ]);
    add_sub(&conn, "s1", "r", Some("a"));
    add_sub(&conn, "s2", "a", Some("b"));
    add_sub(&conn, "s3", "f", Some("c"));
    add_sub(&conn, "s4", "b", None);
    conn
}

/// The payload of an agent of `r` with more top-level fields.
fn child(extra: &str) -> String {
    let lineage = lineage("r", Some("r"), "subagent", "");
    format!("{},{extra}}}", lineage.strip_suffix('}').unwrap())
}

fn with_source<T>(
    conn: &Connection,
    fork: Option<&Connection>,
    run: impl FnOnce(&Source<'_>) -> T,
) -> T {
    let schema = Schema::load(conn).unwrap();
    let main = Reader::new(conn);
    let fork = fork.map(|fork| Reader::beside(fork, &main));
    let fork = fork.as_ref().map(|reader| Fork {
        reader,
        shape: ForkShape {
            member_links: true,
            ..ForkShape::default()
        },
    });
    let family = Family::read(&main, &schema, fork.as_ref());
    run(&Source {
        main: &main,
        schema: &schema,
        fork,
        family: &family,
    })
}

fn read(conn: &Connection, top: &str) -> RawGroup {
    with_source(conn, None, |cx| Groups::new(cx).read(top))
}

fn relations(group: &RawGroup) -> Vec<(&str, Relation, Option<&str>)> {
    let mut rows: Vec<_> = group
        .threads
        .iter()
        .map(|t| (t.id.as_str(), t.relation, t.parent.as_deref()))
        .collect();
    rows.sort_by_key(|row| row.0);
    rows
}

fn sub_ids(group: &RawGroup) -> Vec<&str> {
    let mut ids: Vec<_> = group.subs.iter().map(|s| s.id.as_str()).collect();
    ids.sort_unstable();
    ids
}

fn find(group: RawGroup, id: &str) -> RawThread {
    let mut threads = group.threads.into_iter();
    threads.find(|thread| thread.id == id).expect(id)
}

#[test]
fn each_top_level_thread_gets_its_own_rows_with_and_without_the_root_index() {
    for drop in ["", DROP_ROOT_INDEX] {
        let conn = family();
        conn.execute_batch(drop).unwrap();
        let ((root, fork), log) = logged(|| (read(&conn, "r"), read(&conn, "f")));
        assert_eq!(
            relations(&root),
            [
                ("a", Relation::Subagent, Some("r")),
                ("b", Relation::Subagent, Some("a")),
                ("side", Relation::SideChat, Some("r")),
            ]
        );
        assert_eq!(sub_ids(&root), ["s1", "s2", "s4"]);
        assert_eq!(relations(&fork), [("c", Relation::Subagent, Some("f"))]);
        assert_eq!(sub_ids(&fork), ["s3"]);
        assert!(!root.unread && !fork.unread);
        assert!(!log.contains("umcode_"), "{log}");
    }
}

#[test]
fn a_missing_subagent_index_or_a_spent_budget_marks_the_group_unread() {
    let conn = family();
    conn.execute_batch(DROP_SUB_INDEXES).unwrap();
    let (group, log) = logged(|| read(&conn, "r"));
    assert!(group.unread && group.subs.is_empty());
    assert!(log.contains("umcode_query_refused"), "{log}");

    let conn = family();
    with_source(&conn, None, |cx| {
        let groups = Groups::new(cx);
        assert!(!groups.read("r").unread);
        let huge = Query {
            name: "huge",
            sql: "SELECT zeroblob(64 * 1024 * 1024 + 1)",
        };
        assert_eq!(cx.main.one(huge, &[], |_| Ok(())), Err(ReadError::Budget));
        let late = groups.read("f");
        assert!(late.unread && late.threads.is_empty());
    });
}

#[test]
fn a_named_thread_is_an_agent_only_where_the_family_index_puts_it() {
    const LOST: &str = "thread:delegated-task:lost";
    let conn = umcode_db(&[
        ("r", "1", &lineage("r", None, "", "")),
        ("other", "1", &lineage("other", None, "", "")),
        ("bare", "1", "{}"),
        ("broken", "1", "not json"),
        ("fork", "1", &lineage("r", Some("r"), "fork", "")),
        (
            "taken",
            "1",
            &lineage("other", Some("other"), "subagent", ""),
        ),
        (LOST, "1", "{}"),
        ("unplaced", "1", &lineage(LOST, Some(LOST), "subagent", "")),
    ]);
    for named in ["bare", "broken", "fork", "taken", "unplaced", "gone"] {
        add_sub(&conn, &format!("s-{named}"), "r", Some(named));
    }
    add_sub(&conn, "unnamed", "r", None);
    let (group, log) = logged(|| read(&conn, "r"));
    assert_eq!(
        relations(&group),
        [
            ("bare", Relation::Subagent, Some("r")),
            ("broken", Relation::Subagent, Some("r")),
        ]
    );
    assert_eq!(sub_ids(&group), ["s-bare", "s-broken", "s-gone", "unnamed"]);
    for told in [
        "reason=\"umcode_child_not_subagent\" count=1",
        "reason=\"umcode_child_placed_elsewhere\" count=1",
    ] {
        assert!(log.contains(told), "{told}: {log}");
    }
    assert_eq!(
        relations(&read(&conn, "other")),
        [("taken", Relation::Subagent, Some("other"))]
    );
}

#[test]
fn a_named_thread_whose_lookup_is_refused_makes_no_leaf() {
    let conn = umcode_db(&[("r", "1", &lineage("r", None, "", ""))]);
    add_sub(&conn, "s", "r", Some("gone"));
    let without_family = |conn: &Connection| {
        let schema = Schema::load(conn).unwrap();
        let main = Reader::new(conn);
        Groups::new(&Source {
            main: &main,
            schema: &schema,
            fork: None,
            family: &Family::default(),
        })
        .read("r")
    };
    let (groups, log) = logged(|| [read(&conn, "r"), without_family(&conn)]);
    for group in groups {
        assert_eq!(sub_ids(&group), ["s"], "it is nowhere in the source");
    }
    assert!(!log.contains("umcode_child_unresolved"), "{log}");

    conn.execute_batch(UNINDEX_MESSAGES).unwrap();
    // The first is refused in the family index, the second in the lookup of the group.
    let refused: [&dyn Fn() -> RawGroup; 2] = [&|| read(&conn, "r"), &|| without_family(&conn)];
    for read in refused {
        let (group, log) = logged(read);
        assert!(group.subs.is_empty() && !group.unread);
        let told = "reason=\"umcode_child_unresolved\" count=1";
        assert!(log.contains(told), "{log}");
    }
}

#[test]
fn thread_and_subagent_columns_are_mapped() {
    let conn = umcode_db(&[
        ("r", "1", &lineage("r", None, "", "")),
        (
            "t",
            "7",
            &child(
                r#""worktreePath":"/w","modelSelection":{"model":"opus","instanceId":"claude-2"},"pullRequests":[{}]"#,
            ),
        ),
        ("linked", "1", &child(r#""linkedPullRequest":{}"#)),
        (
            "empty",
            "1",
            &child(r#""pullRequests":[],"linkedPullRequest":{}"#),
        ),
        ("broken", "1", "not json"),
    ]);
    add_sub(&conn, "s-t", "r", Some("t"));
    add_sub(&conn, "s-linked", "r", Some("linked"));
    add_sub(&conn, "s-empty", "r", Some("empty"));
    add_sub(&conn, "s", "r", Some("broken"));
    conn.execute_batch(
        "UPDATE orchestration_v2_projection_threads
           SET deleted_at = '8', active_provider_thread_id = 'pt', title = printf('%.*c', 600, 'x') WHERE thread_id = 't';
         UPDATE orchestration_v2_projection_threads SET deleted_at = ' ' WHERE thread_id = 'linked';",
    )
    .unwrap();
    let thread = |id: &str| find(read(&conn, "r"), id);
    assert_eq!(
        thread("t"),
        RawThread {
            id: "t".into(),
            title: String::new(),
            parent: Some("r".into()),
            relation: Relation::Subagent,
            deleted: true,
            updated_at: "7".into(),
            provider_thread: Some("pt".into()),
            worktree: Some("/w".into()),
            model: Some("opus".into()),
            instance: Some("claude-2".into()),
            has_pr_links: true,
        }
    );
    let linked = thread("linked");
    assert!(linked.has_pr_links && !linked.deleted);
    assert!(!thread("empty").has_pr_links);
    assert!(thread("broken").has_pr_links, "the PR reader reports it");
    assert_eq!(read(&conn, "gone"), RawGroup::default());

    let sub = read(&family(), "r").subs.remove(0);
    assert_eq!((sub.id.as_str(), sub.parent_thread.as_str()), ("s1", "r"));
    assert_eq!(sub.status, SourceStatus::Running);
    assert_eq!(
        (sub.started_at.as_deref(), sub.updated_at.as_str()),
        (Some("s1"), "9")
    );
    assert_eq!(source_status(Some("new state")), SourceStatus::Unknown);
}

#[test]
fn v1_rows_and_threads_with_only_messages_are_read_under_a_v1_root() {
    let conn = umcode_db(&[]);
    conn.execute_batch(
        r#"INSERT INTO projection_threads
             (thread_id, project_id, title, worktree_path, created_at, updated_at, model_selection_json)
           VALUES ('r', 'p', 'Root', NULL, '1', '1', NULL),
             ('json', 'p', 'Json', '/w', '1', '7', '{"provider":"codex","model":"gpt"}'),
             ('old', 'p', 'Old', NULL, '1', '2', 'opus');
           INSERT INTO projection_thread_messages
             (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
           VALUES ('m', 'said', 'user', 'hi', 0, '1', '1');"#,
    )
    .unwrap();
    let fork = Connection::open_in_memory().unwrap();
    fork.execute_batch(UMCODE_FORK_SQL).unwrap();
    fork.execute_batch(
        "INSERT INTO fork_orch_members (thread_id, root_thread_id, parent_thread_id, depth, kind, source, created_at)
         VALUES ('json', 'r', 'r', 1, 'subagent', 'delegate', '1'),
           ('old', 'r', 'json', 2, 'subagent', 'delegate', '1'),
           ('said', 'r', 'old', 3, 'subagent', 'delegate', '1');",
    )
    .unwrap();
    add_sub(&conn, "s-json", "r", Some("json"));
    add_sub(&conn, "s-old", "json", Some("old"));
    add_sub(&conn, "s-said", "old", Some("said"));
    let group = with_source(&conn, Some(&fork), |cx| Groups::new(cx).read("r"));
    assert!(!group.unread);
    assert_eq!(
        relations(&group),
        [
            ("json", Relation::Subagent, Some("r")),
            ("old", Relation::Subagent, Some("json")),
            ("said", Relation::Subagent, Some("old")),
        ]
    );
    let json = find(group.clone(), "json");
    assert_eq!(
        (json.title.as_str(), json.updated_at.as_str()),
        ("Json", "7")
    );
    assert_eq!(json.worktree.as_deref(), Some("/w"));
    assert_eq!(
        (json.instance.as_deref(), json.model.as_deref()),
        (Some("codex"), Some("gpt"))
    );
    assert_eq!(find(group.clone(), "old").model.as_deref(), Some("opus"));
    let said = find(group, "said");
    assert_eq!((said.title.as_str(), said.model), ("", None));
}

#[test]
fn a_path_or_title_cut_inside_a_word_never_shows_the_start_of_a_token() {
    let token = format!("eyJhbGciOiJIUzI1NiJ9.{}", "eyJzdWIi".repeat(200));
    let payload = |path: &str| {
        child(&format!(
            r#""worktreePath":"{path}","modelSelection":{{"model":"{}"}}"#,
            "m".repeat(600)
        ))
    };
    let conn = umcode_db(&[
        ("r", "1", &lineage("r", None, "", "")),
        ("t", "1", &payload(&format!("/w/{token}"))),
        ("s", "1", &payload(&format!("/w/my dir/{token}"))),
    ]);
    add_sub(&conn, "s-t", "r", Some("t"));
    add_sub(&conn, "s-s", "r", Some("s"));
    conn.execute(
        "UPDATE orchestration_v2_projection_threads SET title = 'Use ' || ?1",
        [&token],
    )
    .unwrap();
    let (found, log) = logged(|| ["t", "s"].map(|id| find(read(&conn, "r"), id)));
    assert_eq!(found[0].worktree.as_deref(), Some("[redacted]"));
    assert_eq!(found[1].worktree.as_deref(), Some("/w/my"));
    for thread in found {
        assert_eq!((thread.title.as_str(), thread.model), ("Use", None));
    }
    assert!(
        log.contains("umcode_text_redacted") && log.contains("umcode_id_too_long"),
        "{log}"
    );
}

#[test]
fn an_over_long_id_costs_a_subagent_row_but_never_a_placed_agent() {
    let long = "x".repeat(513);
    let instance = child(&format!(r#""modelSelection":{{"instanceId":"{long}"}}"#));
    let conn = umcode_db(&[
        ("r", "1", &lineage("r", None, "", "")),
        (&long, "1", &lineage("r", Some("r"), "subagent", "")),
        ("a", "1", &lineage("r", Some(&long), "subagent", "")),
        ("b", "1", &instance),
    ]);
    add_sub(&conn, "s", "r", Some(&long));
    add_sub(&conn, "s-b", "r", Some("b"));
    add_sub(&conn, "ok", "r", None);
    let (group, log) = logged(|| read(&conn, "r"));
    assert_eq!(
        relations(&group),
        [
            ("a", Relation::Subagent, Some("r")),
            ("b", Relation::Subagent, Some("r")),
        ]
    );
    assert_eq!(sub_ids(&group), ["ok", "s-b"]);
    assert_eq!(find(group, "b").instance, None);
    for told in [
        "query=\"group_threads\" count=1",
        "query=\"thread_subagents\" count=1",
    ] {
        assert!(log.contains(told), "{told}: {log}");
    }
}

#[test]
fn row_caps_warn_with_counts_and_a_cut_agent_makes_no_leaf() {
    let conn = umcode_db(&[]);
    conn.execute_batch(
        r#"WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5001)
             INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
               default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
             SELECT printf('t%04d', i), 'p', 'T', 'claude', 'full', 'default', '1', '1',
               '{"lineage":{"rootThreadId":"r","parentThreadId":"r","relationshipToParent":"subagent"}}' FROM n;
           WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2001)
             INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
               provider, origin, status, started_at, updated_at, payload_json)
             SELECT 's' || i, 'r', 'n', 'claude', 'app', 'completed', '1', '1', '{}' FROM n;"#,
    )
    .unwrap();
    add_threads(&conn, &[("r", "1", &lineage("r", None, "", ""))]);
    add_sub(&conn, "of-cut", "t0001", Some("t5001"));
    let (group, log) = logged(|| read(&conn, "r"));
    assert_eq!(group.threads.len(), MAX_GROUP_THREADS);
    assert!(group.threads.iter().all(|thread| thread.id != "t5001"));
    assert_eq!(group.subs.len(), MAX_THREAD_SUBS);
    assert!(!group.unread);
    for cut in [
        "query=\"group_threads\" found_at_least=5001 kept=5000",
        "query=\"thread_subagents\" found_at_least=2001 kept=2000",
    ] {
        assert!(log.contains(cut), "{cut}: {log}");
    }
}

#[test]
fn a_database_without_v2_threads_has_empty_groups() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY);")
        .unwrap();
    assert_eq!(read(&conn, "t"), RawGroup::default());
}

#[test]
fn settled_kin_does_not_query_thread_row() {
    let token = format!("eyJhbGciOiJIUzI1NiJ9.{}", "eyJzdWIi".repeat(200));
    let long = "x".repeat(513);
    let settled_payload = child(&format!(
        r#""worktreePath":"/w/{token}","modelSelection":{{"instanceId":"{long}"}}"#
    ));
    let live_payload = child(r#""worktreePath":"/live","modelSelection":{"model":"opus"}"#);
    let conn = umcode_db(&[
        ("r", "1", &lineage("r", None, "", "")),
        ("settled", "7", &settled_payload),
        ("superseded", "7", &settled_payload),
        ("live", "9", &live_payload),
    ]);
    conn.execute_batch(
        "INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
           provider, child_thread_id, origin, status, started_at, updated_at, payload_json)
         VALUES
           ('s-done', 'r', 'n', 'claude', 'settled', 'app', 'completed', '2026-01-01', '2026-01-02', '{}'),
           ('s-old-run', 'r', 'n', 'claude', 'superseded', 'app', 'running', '2026-01-01', '2026-09-09', '{}'),
           ('s-new-done', 'r', 'n', 'claude', 'superseded', 'app', 'completed', '2026-02-01', '2026-02-01', '{}'),
           ('s-live', 'settled', 'n', 'claude', 'live', 'app', 'running', '2026-01-01', '2026-01-02', '{}');",
    )
    .unwrap();
    let (group, log) = logged(|| read(&conn, "r"));
    for id in ["settled", "superseded"] {
        let row = find(group.clone(), id);
        assert_eq!(
            (
                row.title.as_str(),
                row.updated_at.as_str(),
                row.worktree,
                row.instance
            ),
            ("", "", None, None),
            "{id} should use bare thread without querying SQLite"
        );
    }
    let live = find(group, "live");
    assert_eq!(live.updated_at, "9");
    assert_eq!(live.worktree.as_deref(), Some("/live"));
    assert_eq!(live.model.as_deref(), Some("opus"));
    assert!(
        !log.contains("umcode_text_redacted") && !log.contains("umcode_id_too_long"),
        "settled thread rows should not have been queried: {log}"
    );
}

#[test]
fn settled_kin_skips_read_subs_while_superseded_runs_still_resolve_latest() {
    let long_sub = "s".repeat(513);
    let settled_payload = child(r#""worktreePath":"/settled","modelSelection":{"model":"haiku"}"#);
    let live_payload = child(r#""worktreePath":"/live","modelSelection":{"model":"opus"}"#);
    let conn = umcode_db(&[
        ("r", "1", &lineage("r", None, "", "")),
        ("k-done", "2", &lineage("r", Some("r"), "subagent", "")),
        ("k-super", "2", &lineage("r", Some("r"), "subagent", "")),
        ("k-live", "2", &lineage("r", Some("r"), "subagent", "")),
        (
            "leaf-done",
            "7",
            &lineage("r", Some("k-super"), "subagent", ""),
        ),
        ("leaf-live", "9", &live_payload),
        ("leaf-super", "7", &settled_payload),
    ]);
    conn.execute(
        "INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
           provider, child_thread_id, origin, status, started_at, updated_at, payload_json)
         VALUES (?1, 'k-done', 'n', 'claude', NULL, 'app', 'completed', '2026-01-01', '2026-01-02', '{}')",
        [&long_sub],
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
           provider, child_thread_id, origin, status, started_at, updated_at, payload_json)
         VALUES
           ('s-kdone', 'r', 'n', 'claude', 'k-done', 'app', 'completed', '2026-01-01', '2026-01-02', '{}'),
           ('s-ksuper', 'r', 'n', 'claude', 'k-super', 'app', 'completed', '2026-01-01', '2026-01-02', '{}'),
           ('s-klive', 'r', 'n', 'claude', 'k-live', 'app', 'completed', '2026-01-01', '2026-01-02', '{}'),
           ('s-old-run', 'k-super', 'n', 'claude', 'leaf-done', 'app', 'running', '2026-01-01', '2026-09-09', '{}'),
           ('s-new-done', 'k-super', 'n', 'claude', 'leaf-done', 'app', 'completed', '2026-02-01', '2026-02-01', '{}'),
           ('s-live-run', 'k-live', 'n', 'claude', 'leaf-live', 'app', 'running', '2026-01-01', '2026-01-02', '{}'),
           ('s-ls-old', 'k-live', 'n', 'claude', 'leaf-super', 'app', 'running', '2026-01-01', '2026-09-09', '{}'),
           ('s-ls-new', 'k-live', 'n', 'claude', 'leaf-super', 'app', 'completed', '2026-02-01', '2026-02-01', '{}');",
    )
    .unwrap();
    let (group, log) = logged(|| read(&conn, "r"));
    assert!(
        !log.contains("umcode_id_too_long"),
        "k-done has no live subagents, so read_subs should have been skipped: {log}"
    );
    for id in ["leaf-done", "leaf-super"] {
        let row = find(group.clone(), id);
        assert_eq!(
            (row.updated_at.as_str(), row.worktree),
            ("", None),
            "{id} should resolve to completed (newer row) and stay bare"
        );
    }
    let live = find(group, "leaf-live");
    assert_eq!(live.updated_at, "9");
    assert_eq!(live.worktree.as_deref(), Some("/live"));
}

#[test]
fn missing_subagent_status_column_falls_back_with_warning() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, payload_json TEXT);
         CREATE TABLE orchestration_v2_projection_subagents (subagent_id TEXT PRIMARY KEY, thread_id TEXT, child_thread_id TEXT);
         CREATE INDEX sub_by_thread ON orchestration_v2_projection_subagents(thread_id);
         INSERT INTO orchestration_v2_projection_threads VALUES ('r', '{}');
         INSERT INTO orchestration_v2_projection_subagents VALUES ('s1', 'r', NULL);",
    )
    .unwrap();
    let (group, log) = logged(|| read(&conn, "r"));
    assert!(!group.unread);
    assert_eq!(sub_ids(&group), ["s1"]);
    assert!(
        log.contains("reason=\"umcode_live_subagent_parents_fallback\" cause=\"missing_column\""),
        "{log}"
    );
}
