// SPDX-License-Identifier: AGPL-3.0-only

use rusqlite::Connection;

use super::super::fork_db::ForkShape;
use super::super::plan::read_plan;
use super::super::reader::{MAX_ID_BYTES, ReadError, Reader};
use super::super::tests::logs::logged;
use super::*;
use crate::import::test_support::UMCODE_FORK_SQL;
use crate::import::umcode::LoadedTree;

const LATEST: ForkShape = ForkShape {
    member_links: true,
    roles: true,
    todos: true,
    plans: true,
    node_last_thread_id: true,
    node_attested_sha: true,
    node_compacted_into: true,
};
const SECRET: &str = "sk-abcdefghijklmnop";

/// The real fork tables with one active plan `plan_a` of thread `root`, open to damaged rows.
fn db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(UMCODE_FORK_SQL).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF; PRAGMA ignore_check_constraints = ON;
         INSERT INTO fork_orch_plans (plan_id, root_thread_id, title, state, revision, created_by, created_at, updated_at)
           VALUES ('plan_a', 'root', 'Ship it', 'active', 1, 'a', '1', '1');
         INSERT INTO fork_orch_plans (plan_id, root_thread_id, title, state, archive_reason, archived_at, revision, created_by, created_at, updated_at)
           VALUES ('plan_old', 'root', 'Old', 'archived', 'agent_replace', '1', 1, 'a', '1', '1');",
    )
    .unwrap();
    conn
}

fn add_node(conn: &Connection, id: &str, kind: &str, status: &str) {
    conn.execute(
        "INSERT INTO fork_orch_plan_nodes (plan_id, node_id, title, kind, status, sort_key, revision, created_at, updated_at)
         VALUES ('plan_a', ?1, 'T ' || ?1, ?2, ?3, (SELECT count(*) FROM fork_orch_plan_nodes), 1, '1', '1')",
        [id, kind, status],
    )
    .unwrap();
}

/// `lanes` lists nodes as `id:status`.
fn add_lanes(conn: &Connection, lanes: &str) {
    for lane in lanes.split(' ') {
        let (id, status) = lane.split_once(':').unwrap();
        add_node(conn, id, "lane", status);
    }
}

/// `edges` lists `dependent<prerequisite`.
fn add_edges(conn: &Connection, edges: &str) {
    for edge in edges.split(' ') {
        let (node, prerequisite) = edge.split_once('<').unwrap();
        conn.execute(
            "INSERT INTO fork_orch_plan_edges VALUES ('plan_a', ?1, ?2)",
            [node, prerequisite],
        )
        .unwrap();
    }
}

fn add_finding(conn: &Connection, n: i32, severity: &str, node: Option<&str>, status: &str) {
    conn.execute(
        "INSERT INTO fork_orch_plan_findings (plan_id, finding_id, source, severity, summary, node_id, status,
           deferred_by, note, created_by, revision, created_at, updated_at)
         VALUES ('plan_a', 'F' || ?1, 's', ?2, 'S' || ?1, ?3, ?4,
           CASE WHEN ?4 = 'owner_deferred' THEN 'D3' END, CASE WHEN ?1 % 2 = 1 THEN 'why' END, 'a', 1, '1', '1')",
        rusqlite::params![n, severity, node, status],
    )
    .unwrap();
}

fn add_decision(conn: &Connection, n: i32, node: &str, question: &str, answer: Option<&str>) {
    conn.execute(
        "INSERT INTO fork_orch_plan_decisions (plan_id, decision_id, node_id, question, status, answer, created_by, revision, created_at, updated_at)
         VALUES ('plan_a', 'D' || ?1, ?2, ?3, CASE WHEN ?4 IS NULL THEN 'pending' ELSE 'resolved' END, ?4, 'a', 1, '1', '1')",
        rusqlite::params![n, node, question, answer],
    )
    .unwrap();
}

fn raw(conn: &Connection) -> RawPlan {
    let read = read_plan(&Reader::new(conn), &LATEST, "root");
    read.unwrap().expect("active plan")
}

fn done_agent(id: &str) -> Option<AgentSlot> {
    (id == "child").then_some(AgentSlot::Child(0))
}

/// Shapes the plan and checks what holds for every result.
fn shape(conn: &Connection, limit: usize) -> ShapedPlan {
    let limits = PlanLimits {
        nodes: limit,
        ..PlanLimits::FULL
    };
    let plan = shape_plan(&raw(conn), &done_agent, limits);
    plan.report(&Report::default());
    assert!(plan.nodes.len() <= limit);
    for node in &plan.nodes {
        assert!(node.done || node.owner.is_none());
        assert!(node.title.len() <= MAX_TITLE_BYTES);
    }
    assert!(plan.edges.iter().all(|&(from, to)| from < to));
    assert!(plan.edges.iter().all(|&(_, to)| to < plan.nodes.len()));
    assert!(plan.findings.iter().all(|f| f.node < plan.nodes.len()));
    let synthetic = usize::from(plan_wide(&plan).is_some());
    assert_eq!(plan.node_tally.kept as usize + synthetic, plan.nodes.len());
    plan
}

fn plan_wide(plan: &ShapedPlan) -> Option<usize> {
    let last = plan.nodes.len().checked_sub(1)?;
    (plan.nodes[last].title == "Plan-wide findings").then_some(last)
}

fn titles(plan: &ShapedPlan) -> Vec<&str> {
    plan.nodes.iter().map(|node| node.title.as_str()).collect()
}

#[test]
fn only_the_active_plan_is_read_and_older_versions_lack_columns_or_tables() {
    let conn = db();
    add_node(&conn, "a", "lane", "done");
    let sha = "a".repeat(40);
    conn.execute_batch(&format!(
        "UPDATE fork_orch_plan_nodes SET last_thread_id = 'child', attested_sha = '{sha}'"
    ))
    .unwrap();
    add_node(&conn, "b", "lane", "pending");
    add_edges(&conn, "b<a");
    add_finding(&conn, 1, "P1", Some("a"), "open");
    let plan = shape(&conn, 161);
    assert_eq!(plan.title, "Ship it");
    assert_eq!(plan.nodes[0].owner, Some(AgentSlot::Child(0)));
    assert!(plan.record.unwrap().text.contains(&sha));

    conn.execute_batch(
        "DROP INDEX fork_orch_plan_nodes_live;
         ALTER TABLE fork_orch_plan_nodes RENAME COLUMN last_thread_id TO x1;",
    )
    .unwrap();
    let oldest = ForkShape {
        node_compacted_into: false,
        node_last_thread_id: false,
        node_attested_sha: false,
        ..LATEST
    };
    let reader = Reader::new(&conn);
    let old = read_plan(&reader, &oldest, "root").unwrap().unwrap();
    let old = shape_plan(&old, &done_agent, PlanLimits::FULL);
    assert_eq!(titles(&old), ["T a · done", "T b"]);
    assert_eq!((old.edges, old.findings[0].node), (vec![(0, 1)], 0));
    assert!(read_plan(&reader, &LATEST, "other").unwrap().is_none());
    assert_eq!(
        read_plan(&reader, &LATEST, "root").err(),
        Some(ReadError::Sql)
    );
    let absent = ForkShape {
        plans: false,
        ..LATEST
    };
    assert!(read_plan(&reader, &absent, "root").unwrap().is_none());
}

#[test]
fn status_and_kind_map_and_only_a_finished_node_has_an_owner() {
    let conn = db();
    for (id, kind, status) in [
        ("n0", "seam", "done"),
        ("n1", "build", "running"),
        ("n2", "review", "blocked"),
        ("n3", "lane", "failed"),
        ("n4", "hotfix", "pending"),
        ("n5", "hotfix", "done"),
        ("n6", "decision", "pending"),
        ("n7", "decision", "done"),
        ("n8", "novel", "pending"),
        ("n9", "milestone", "done"),
    ] {
        add_node(&conn, id, kind, status);
    }
    conn.execute_batch(
        "UPDATE fork_orch_plan_nodes SET thread_id = 'child' WHERE kind IN ('seam', 'build', 'lane');
         UPDATE fork_orch_plan_nodes SET thread_id = 'unknown' WHERE node_id = 'n5'",
    )
    .unwrap();
    add_decision(&conn, 1, "n7", "Which?", Some("This"));
    let (plan, log) = logged(|| shape(&conn, 161));
    let got: Vec<_> = plan
        .nodes
        .iter()
        .map(|node| (node.title.as_str(), node.kind, node.owner.is_some()))
        .collect();
    assert_eq!(
        got,
        [
            ("T n0", PlanNodeKind::Seam, true),
            ("T n1 · was running", PlanNodeKind::Build, false),
            ("T n2 · was blocked", PlanNodeKind::Review, false),
            ("T n3 · failed", PlanNodeKind::Lane, false),
            ("T n4", PlanNodeKind::Hotfix, false),
            ("Hotfix: T n5 · done", PlanNodeKind::Lane, false),
            ("T n6", PlanNodeKind::Decision, false),
            (
                "Decision: Which? -> This · done",
                PlanNodeKind::Build,
                false
            ),
            ("T n8", PlanNodeKind::Lane, false),
            ("Compacted work · done", PlanNodeKind::Build, false),
        ]
    );
    assert!(log.contains("umcode_plan_value_unknown"), "{log}");
    assert!(!plan.damaged && plan_wide(&plan).is_none());
}

#[test]
fn compacted_nodes_fold_into_their_milestone() {
    let conn = db();
    add_node(&conn, "m", "milestone", "done");
    add_lanes(
        &conn,
        "x:done y:done z:done broken:pending a:pending b:pending",
    );
    conn.execute_batch(
        "UPDATE fork_orch_plan_nodes SET compacted_into = 'm' WHERE node_id IN ('x', 'y', 'broken')",
    )
    .unwrap();
    add_edges(&conn, "y<x z<y z<x a<y a<z m<x b<broken");
    add_finding(&conn, 1, "P0", Some("x"), "verified_closed");
    let plan = shape(&conn, 161);
    assert_eq!(
        titles(&plan),
        ["Compacted work · done", "T z · done", "T a"]
    );
    assert_eq!(plan.edges, [(0, 1), (0, 2), (1, 2)]);
    assert_eq!((plan.findings[0].node, plan_wide(&plan)), (0, None));
    assert!(plan.damaged, "b waits for a compacted but unfinished node");
}

#[test]
fn nodes_on_or_after_a_cycle_or_an_unknown_prerequisite_are_skipped() {
    let conn = db();
    let long = "x".repeat(MAX_ID_BYTES + 1);
    add_lanes(
        &conn,
        "c1:pending c2:done after:pending later:done self:pending",
    );
    add_lanes(
        &conn,
        "lost:pending lost2:pending ok2:pending ok1:done unread:pending",
    );
    add_node(&conn, &long, "lane", "pending");
    add_edges(
        &conn,
        "c1<c2 c2<c1 after<c2 later<after self<self lost<gone lost2<lost",
    );
    add_edges(&conn, &format!("ok2<ok1 unread<{long}"));
    add_finding(&conn, 1, "P2", Some("lost"), "open");
    let (plan, log) = logged(|| shape(&conn, 161));
    assert_eq!(
        titles(&plan),
        ["T ok1 · done", "T ok2", "Plan-wide findings"]
    );
    assert_eq!(plan.edges, [(0, 1)]);
    assert!(plan.damaged);
    assert_eq!(plan.node_tally, Tally { found: 11, kept: 2 });
    assert_eq!(plan.findings[0].node, 2);
    for reason in ["umcode_plan_damaged", "umcode_id_too_long"] {
        assert!(log.contains(reason), "{reason}: {log}");
    }
}

#[test]
fn a_cut_keeps_unfinished_nodes_with_their_prerequisites_then_the_newest_done() {
    let conn = db();
    add_lanes(
        &conn,
        "d1:done u3:pending u2:pending u1:running d2:done d3:done",
    );
    add_edges(&conn, "u3<u2 u2<u1 u1<d1");
    let expected: [&[&str]; 7] = [
        &[],
        &["T u1 · was running"],
        &["T u1 · was running", "T u2"],
        &["T u1 · was running", "T u2", "T u3"],
        &["T u1 · was running", "T u2", "T u3", "T d3 · done"],
        &[
            "T u1 · was running",
            "T u2",
            "T u3",
            "T d2 · done",
            "T d3 · done",
        ],
        &[
            "T d1 · done",
            "T u1 · was running",
            "T u2",
            "T u3",
            "T d2 · done",
            "T d3 · done",
        ],
    ];
    for (limit, expected) in expected.into_iter().enumerate() {
        let (plan, log) = logged(|| shape(&conn, limit));
        assert_eq!(titles(&plan), expected);
        assert_eq!(log.contains("umcode_plan_nodes_capped"), limit < 6);
        assert!(!plan.damaged);
    }

    // The finding of a cut node needs the plan-wide node, which takes one place of the same budget.
    add_finding(&conn, 1, "P1", Some("d1"), "open");
    assert_eq!(shape(&conn, 6).nodes.len(), 6);
    assert_eq!(shape(&conn, 6).node_tally.kept, 6);
    let plan = shape(&conn, 5);
    assert_eq!(plan.findings[0].node, 4);
    assert_eq!(titles(&plan)[3..], ["T d3 · done", "Plan-wide findings"]);
    assert_eq!(plan.node_tally, Tally { found: 6, kept: 4 });
    assert_eq!(titles(&shape(&conn, 1)), ["Plan-wide findings"]);
    let (none, log) = logged(|| shape(&conn, 0));
    assert_eq!(none.finding_tally, Tally { found: 1, kept: 0 });
    assert!(log.contains("umcode_findings_capped"), "{log}");
}

#[test]
fn an_edge_cut_drops_history_and_never_a_blocking_edge() {
    let conn = db();
    let ids = |prefix: &str, n: usize| (0..n).map(|i| format!("{prefix}{i}")).collect::<Vec<_>>();
    let (old, first, second) = (ids("d", 10), ids("p", 40), ids("q", 30));
    for (group, status) in [(&old, "done"), (&first, "pending"), (&second, "pending")] {
        for id in group {
            add_node(&conn, id, "lane", status);
        }
    }
    for to in &second {
        for from in old.iter().chain(&first) {
            add_edges(&conn, &format!("{to}<{from}"));
        }
    }
    let (plan, log) = logged(|| shape(&conn, 161));
    assert_eq!(plan.edges.len(), 25 * 40 + 24);
    assert!(log.contains("umcode_plan_edges_capped"), "{log}");
    let mut blocked = 0;
    for (at, node) in plan.nodes.iter().enumerate() {
        if node.title.starts_with("T q") {
            blocked += 1;
            let blocking = plan
                .edges
                .iter()
                .filter(|&&(from, to)| to == at && !plan.nodes[from].done);
            assert_eq!(blocking.count(), 40);
        }
    }
    assert_eq!(blocked, 25);
}

#[test]
fn findings_map_by_status_and_go_to_the_plan_wide_node_without_their_own() {
    let conn = db();
    add_lanes(&conn, "a:done");
    add_finding(&conn, 1, "P2", Some("a"), "verified_closed");
    add_finding(&conn, 2, "info", None, "owner_deferred");
    add_finding(&conn, 3, "P1", Some("a"), "assigned");
    add_finding(&conn, 5, "P0", Some("a"), "open");
    add_finding(&conn, 4, "P2", None, "open");
    let plan = shape(&conn, 161);
    assert_eq!(plan_wide(&plan), Some(1));
    assert!(plan.nodes[1].done && plan.nodes[1].kind == PlanNodeKind::Review);
    let got: Vec<String> = plan.findings.iter().map(|f| format!("{f:?}")).collect();
    let expected = [
        ("S5", 0, "Some(P0)", "Open", "None", r#"Some("why")"#, "None"),
        ("S4", 1, "Some(P2)", "Open", "None", "None", "None"),
        ("S3", 0, "Some(P1)", "Assigned", "Some(FixNow)", r#"Some("Assigned in Umcode: why")"#, "None"),
        ("S2", 1, "None", "Deferred", "Some(Deferred)", r#"Some("Deferred in Umcode (D3)")"#, r#"Some("Not recorded in Umcode")"#),
        ("S1", 0, "Some(P2)", "Resolved", "Some(FixNow)", r#"Some("Closed in Umcode: why")"#, "None"),
    ]
    .map(|(summary, node, severity, state, disposition, reason, revisit)| {
        format!(
            "LoadedFinding {{ node: {node}, summary: {summary:?}, severity: {severity}, state: {state}, \
             disposition: {disposition}, reason: {reason}, revisit_when: {revisit} }}"
        )
    });
    assert_eq!(got, expected);

    for n in 10..210 {
        add_finding(&conn, n, "P2", Some("a"), "verified_closed");
    }
    let (plan, log) = logged(|| shape(&conn, 161));
    assert_eq!(
        plan.finding_tally,
        Tally {
            found: 205,
            kept: 120
        }
    );
    assert_eq!(plan.findings[0].summary, "S5");
    assert!(log.contains("umcode_findings_capped"), "{log}");
}

#[test]
fn a_plan_over_the_read_limit_is_not_read_but_counted() {
    for edges in [false, true] {
        let conn = db();
        let sql = if edges {
            "WITH RECURSIVE i(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM i WHERE n < 99)
             INSERT INTO fork_orch_plan_edges SELECT 'plan_a', 'n' || a.n, 'n' || b.n FROM i a, i b WHERE a.n > b.n"
        } else {
            "SELECT 1"
        };
        let count = if edges { 100 } else { 1_005 };
        for n in 0..count {
            add_node(&conn, &format!("n{n}"), "lane", "pending");
        }
        conn.execute_batch(sql).unwrap();
        let (plan, log) = logged(|| shape(&conn, 161));
        assert!(plan.damaged && plan.nodes.is_empty() && plan.record.is_none());
        assert_eq!(
            plan.node_tally,
            Tally {
                found: count,
                kept: 0
            }
        );
        assert!(log.contains("umcode_plan_damaged"), "{log}");
    }
}

#[test]
fn the_record_lists_decisions_then_finished_nodes_and_every_text_is_scrubbed() {
    let conn = db();
    add_lanes(&conn, "a:done b:pending");
    add_node(&conn, "d", "decision", "done");
    let sha = "0123456789".repeat(4);
    conn.execute(
        "UPDATE fork_orch_plan_nodes SET verified_head_sha = ?1 WHERE node_id = 'a'",
        [&sha],
    )
    .unwrap();
    add_decision(&conn, 2, "gone", "Pick\none?", Some("Two"));
    add_decision(&conn, 10, "d", &format!("Use {SECRET}?"), Some("No"));
    add_decision(&conn, 11, "b", "Still open?", None);
    let record = |conn: &Connection| shape(conn, 161).record.expect("record");
    let turn = record(&conn);
    assert!(turn.role == SYSTEM_ROLE && turn.fully_scrubbed);
    assert_eq!(
        turn.text,
        format!(
            "Umcode plan record: Ship it\nD2 Pick one? -> Two\nD10 Use [redacted]? -> No\nT a · done · {sha}"
        )
    );

    let broken = format!("-----BEGIN RSA PRIVATE KEY-----\n{SECRET}");
    add_finding(&conn, 1, "P0", Some("a"), "open");
    for sql in [
        "UPDATE fork_orch_plans SET title = ?1",
        "UPDATE fork_orch_plan_nodes SET title = ?1",
        "UPDATE fork_orch_plan_decisions SET question = ?1, answer = ?1 WHERE status = 'resolved'",
        "UPDATE fork_orch_plan_findings SET summary = ?1, note = ?1, deferred_by = ?1, status = 'owner_deferred'",
    ] {
        conn.execute(sql, [&broken]).unwrap();
    }
    let (plan, log) = logged(|| shape(&conn, 161));
    let tree = LoadedTree {
        plan_title: Some(plan.title),
        plan_nodes: plan.nodes,
        findings: plan.findings,
        root_system: plan.record.into_iter().collect(),
        ..Default::default()
    };
    assert!(!format!("{tree:?}").contains(SECRET));
    assert!(
        log.contains("umcode_text_redacted") && !log.contains(SECRET),
        "{log}"
    );

    let long = "é".repeat(1_900);
    for n in 20..60 {
        add_decision(&conn, n, &format!("x{n}"), "Long?", Some(&long));
    }
    let (turn, log) = logged(|| record(&conn));
    assert!(turn.text.len() <= MAX_RECORD_BYTES);
    assert!(turn.text.contains("D59 ") && !turn.text.contains("D20 "));
    assert!(turn.text.contains("older lines not imported."));
    assert!(log.contains("umcode_plan_record_capped"), "{log}");
}
