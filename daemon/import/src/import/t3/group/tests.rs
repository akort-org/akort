// SPDX-License-Identifier: AGPL-3.0-only

use rusqlite::Connection;

use super::super::tests::logs::logged;
use super::super::tests::{add_sub, lineage, umcode_db};
use super::*;

const DROP_ROOT_INDEX: &str = "DROP INDEX orchestration_v2_projection_threads_root_thread_idx;";
const DROP_SUB_INDEXES: &str = "DROP INDEX orchestration_v2_projection_subagents_thread_idx;
    DROP INDEX orchestration_v2_projection_subagents_settled_idx;
    DROP INDEX orchestration_v2_projection_subagents_routable_idx;";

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

fn read(conn: &Connection, root: &str, top: &str) -> RawGroup {
    let schema = Schema::load(conn).unwrap();
    let reader = Reader::new(conn);
    let group = Groups::new(&reader, &schema).read(root, top);
    RawGroup::clone(&group)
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

#[test]
fn an_indexed_group_holds_every_thread_and_is_read_once_for_all_forks() {
    let conn = family();
    let schema = Schema::load(&conn).unwrap();
    let reader = Reader::new(&conn);
    let mut groups = Groups::new(&reader, &schema);
    let ((group, forked), log) = logged(|| (groups.read("r", "r"), groups.read("r", "f")));
    assert!(Rc::ptr_eq(&group, &forked));
    assert_eq!(
        relations(&group),
        [
            ("a", Relation::Subagent, Some("r")),
            ("b", Relation::Subagent, Some("a")),
            ("c", Relation::Subagent, Some("f")),
            ("f", Relation::Fork, Some("r")),
            ("r", Relation::Top, None),
            ("side", Relation::SideChat, Some("r")),
        ]
    );
    assert_eq!(sub_ids(&group), ["s1", "s2", "s3", "s4"]);
    assert!(!group.unread);
    assert!(!log.contains("umcode_"), "{log}");
}

#[test]
fn without_the_root_index_subagent_rows_lead_to_the_same_tree() {
    let conn = family();
    conn.execute_batch(DROP_ROOT_INDEX).unwrap();
    let schema = Schema::load(&conn).unwrap();
    let reader = Reader::new(&conn);
    let mut groups = Groups::new(&reader, &schema);
    let ((root, fork), log) = logged(|| (groups.read("r", "r"), groups.read("r", "f")));
    assert_eq!(
        relations(&root),
        [
            ("a", Relation::Subagent, Some("r")),
            ("b", Relation::Subagent, Some("a")),
            ("r", Relation::Top, None),
        ]
    );
    assert_eq!(sub_ids(&root), ["s1", "s2", "s4"]);
    assert_eq!(
        relations(&fork),
        [
            ("c", Relation::Subagent, Some("f")),
            ("f", Relation::Fork, Some("r")),
        ]
    );
    assert!(!root.unread && !fork.unread);
    assert_eq!(log.matches("umcode_root_index_missing").count(), 1, "{log}");
}

#[test]
fn a_missing_subagent_index_or_a_spent_budget_marks_the_group_unread() {
    let conn = family();
    conn.execute_batch(DROP_SUB_INDEXES).unwrap();
    let (group, log) = logged(|| read(&conn, "r", "r"));
    assert!(group.unread && group.subs.is_empty());
    assert!(log.contains("umcode_query_refused"), "{log}");
    conn.execute_batch(DROP_ROOT_INDEX).unwrap();
    assert!(read(&conn, "r", "r").unread);

    let conn = family();
    let schema = Schema::load(&conn).unwrap();
    let reader = Reader::new(&conn);
    let mut groups = Groups::new(&reader, &schema);
    let whole = groups.read("r", "r");
    let huge = Query {
        name: "huge",
        sql: "SELECT zeroblob(64 * 1024 * 1024 + 1)",
    };
    assert_eq!(reader.one(huge, &[], |_| Ok(())), Err(ReadError::Budget));
    assert!(Rc::ptr_eq(&whole, &groups.read("r", "f")));
    let late = groups.read("x", "x");
    assert!(late.unread && late.threads.is_empty());
    assert!(matches!(groups.find("r"), Err(ReadError::Budget)));
}

#[test]
fn a_named_thread_outside_the_group_is_read_with_the_relation_its_lineage_gives() {
    for drop in ["", DROP_ROOT_INDEX] {
        let conn = umcode_db(&[
            ("r", "1", &lineage("r", None, "", "")),
            ("own", "1", &lineage("own", None, "", "")),
            ("bare", "1", "{}"),
            ("broken", "1", "not json"),
        ]);
        for (id, child) in [("1", "own"), ("2", "bare"), ("3", "broken"), ("4", "gone")] {
            add_sub(&conn, id, "r", Some(child));
        }
        add_sub(&conn, "5", "bare", Some("r"));
        conn.execute_batch(drop).unwrap();
        let group = read(&conn, "r", "r");
        assert_eq!(
            relations(&group),
            [
                ("bare", Relation::Subagent, Some("r")),
                ("broken", Relation::Subagent, Some("r")),
                ("own", Relation::Top, None),
                ("r", Relation::Top, None),
            ]
        );
        assert_eq!(sub_ids(&group), ["1", "2", "3", "4", "5"]);
    }
}

#[test]
fn a_root_without_lineage_joins_the_group_that_names_it() {
    let conn = umcode_db(&[
        ("r", "1", "{}"),
        ("a", "1", &lineage("r", Some("r"), "subagent", "")),
    ]);
    assert_eq!(
        relations(&read(&conn, "r", "r")),
        [
            ("a", Relation::Subagent, Some("r")),
            ("r", Relation::Top, None)
        ]
    );
}

#[test]
fn thread_and_subagent_columns_are_mapped() {
    let conn = umcode_db(&[
        (
            "t",
            "7",
            r#"{"worktreePath":"/w","modelSelection":{"model":"opus","instanceId":"claude-2"},"pullRequests":[{}]}"#,
        ),
        ("linked", "1", r#"{"linkedPullRequest":{}}"#),
        (
            "empty",
            "1",
            r#"{"pullRequests":[],"linkedPullRequest":{}}"#,
        ),
        ("broken", "1", "not json"),
    ]);
    conn.execute_batch(
        "UPDATE orchestration_v2_projection_threads
           SET deleted_at = '8', active_provider_thread_id = 'pt', title = printf('%.*c', 600, 'x') WHERE thread_id = 't';
         UPDATE orchestration_v2_projection_threads SET deleted_at = ' ' WHERE thread_id = 'linked';",
    )
    .unwrap();
    let schema = Schema::load(&conn).unwrap();
    let reader = Reader::new(&conn);
    let groups = Groups::new(&reader, &schema);
    let find = |id: &str| groups.find(id).unwrap().unwrap();
    let (thread, root) = find("t");
    assert_eq!(root, "t");
    assert_eq!(
        thread,
        RawThread {
            id: "t".into(),
            title: String::new(),
            parent: None,
            relation: Relation::Top,
            deleted: true,
            updated_at: "7".into(),
            provider_thread: Some("pt".into()),
            worktree: Some("/w".into()),
            model: Some("opus".into()),
            instance: Some("claude-2".into()),
            has_pr_links: true,
        }
    );
    let (linked, _) = find("linked");
    assert!(linked.has_pr_links && !linked.deleted);
    assert!(!find("empty").0.has_pr_links && !find("broken").0.has_pr_links);
    assert_eq!(groups.find("gone"), Ok(None));

    let family = family();
    let sub = read(&family, "r", "r").subs.remove(0);
    assert_eq!((sub.id.as_str(), sub.parent_thread.as_str()), ("s1", "r"));
    assert_eq!(sub.status, SourceStatus::Running);
    assert_eq!(
        (sub.started_at.as_deref(), sub.updated_at.as_str()),
        (Some("s1"), "9")
    );
    assert_eq!(source_status(Some("new state")), SourceStatus::Unknown);
}

#[test]
fn a_path_or_title_cut_inside_a_word_never_shows_the_start_of_a_token() {
    let token = format!("eyJhbGciOiJIUzI1NiJ9.{}", "eyJzdWIi".repeat(200));
    let payload = |path: &str| {
        format!(
            r#"{{"worktreePath":"{path}","modelSelection":{{"model":"{}"}}}}"#,
            "m".repeat(600)
        )
    };
    let conn = umcode_db(&[
        ("t", "1", &payload(&format!("/w/{token}"))),
        ("s", "1", &payload(&format!("/w/my dir/{token}"))),
    ]);
    conn.execute(
        "UPDATE orchestration_v2_projection_threads SET title = 'Use ' || ?1",
        [&token],
    )
    .unwrap();
    let schema = Schema::load(&conn).unwrap();
    let reader = Reader::new(&conn);
    let (found, log) =
        logged(|| ["t", "s"].map(|id| Groups::new(&reader, &schema).find(id).unwrap().unwrap().0));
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
fn an_over_long_id_skips_its_row_and_is_counted() {
    let long = "x".repeat(513);
    let conn = umcode_db(&[
        ("r", "1", &lineage("r", None, "", "")),
        (&long, "1", &lineage("r", Some("r"), "subagent", "")),
        ("a", "1", &lineage("r", Some(&long), "subagent", "")),
    ]);
    add_sub(&conn, "s", "r", Some(&long));
    add_sub(&conn, "ok", "r", None);
    let (group, log) = logged(|| read(&conn, "r", "r"));
    assert_eq!(relations(&group), [("r", Relation::Top, None)]);
    assert_eq!(sub_ids(&group), ["ok"]);
    for skipped in [
        "query=\"group_threads\" count=2",
        "query=\"thread_subagents\" count=1",
    ] {
        assert!(log.contains(skipped), "{skipped}: {log}");
    }
}

#[test]
fn row_caps_warn_with_counts_and_keep_the_top_thread() {
    let conn = umcode_db(&[]);
    conn.execute_batch(
        r#"WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5001)
             INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
               default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
             SELECT 't' || i, 'p', 'T', 'claude', 'full', 'default', '1', '1',
               '{"lineage":{"rootThreadId":"r","parentThreadId":"r","relationshipToParent":"subagent"}}' FROM n;
           WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2001)
             INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
               provider, origin, status, started_at, updated_at, payload_json)
             SELECT 's' || i, 'r', 'n', 'claude', 'app', 'completed', '1', '1', '{}' FROM n;"#,
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
           default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
         VALUES ('r', 'p', 'R', 'claude', 'full', 'default', '1', '1', ?1)",
        [lineage("r", None, "", "")],
    )
    .unwrap();
    let (group, log) = logged(|| read(&conn, "r", "r"));
    assert_eq!(group.threads.len(), MAX_GROUP_THREADS + 1);
    assert_eq!(group.threads.last().unwrap().id, "r");
    assert_eq!(group.subs.len(), MAX_THREAD_SUBS);
    assert!(!group.unread);
    for cut in [
        "query=\"group_threads\" found_at_least=5002 kept=5001",
        "query=\"thread_subagents\" found_at_least=2001 kept=2000",
    ] {
        assert!(log.contains(cut), "{cut}: {log}");
    }
}

#[test]
fn a_database_without_v2_threads_has_no_groups() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY);")
        .unwrap();
    assert_eq!(read(&conn, "t", "t"), RawGroup::default());
}
