// SPDX-License-Identifier: AGPL-3.0-only

use rusqlite::Connection;

use super::super::reader::MAX_ID_BYTES;
use super::super::tests::logs::logged;
use super::*;
use crate::import::test_support::UMCODE_FORK_SQL;

const SHAPE: ForkShape = ForkShape {
    member_links: true,
    roles: true,
    todos: true,
    plans: true,
    node_last_thread_id: true,
    node_attested_sha: true,
    node_compacted_into: true,
};

fn db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(UMCODE_FORK_SQL).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF; PRAGMA ignore_check_constraints = ON;
         INSERT INTO fork_orch_plans (plan_id, root_thread_id, title, state, revision, created_by, created_at, updated_at)
           VALUES ('p', 'root', 'Plan', 'active', 1, 'a', '1', '1');",
    )
    .unwrap();
    conn
}

fn read(conn: &Connection) -> (RawPlan, String) {
    let (plan, log) = logged(|| read_plan(&Reader::new(conn), &SHAPE, "root"));
    (plan.unwrap().unwrap(), log)
}

#[test]
fn rows_with_an_over_long_id_are_skipped_and_cut_answers_are_redacted() {
    let conn = db();
    let long = "d".repeat(MAX_ID_BYTES + 1);
    let token = format!("eyJhbGciOiJIUzI1NiJ9.{}", "eyJzdWIi".repeat(1_200));
    for id in ["D1", &long] {
        conn.execute(
            "INSERT INTO fork_orch_plan_decisions (plan_id, decision_id, node_id, question, status, answer, created_by, revision, created_at, updated_at)
             VALUES ('p', ?1, 'n' || ?1, 'Q', 'resolved', ?2, 'a', 1, '1', '1')",
            [id, &token],
        )
        .unwrap();
    }
    for id in ["F1", &long] {
        conn.execute(
            "INSERT INTO fork_orch_plan_findings (plan_id, finding_id, source, severity, summary, status, note, created_by, revision, created_at, updated_at)
             VALUES ('p', ?1, 's', 'P1', ?2, 'open', ?2, 'a', 1, '1', '1')",
            [id, &token],
        )
        .unwrap();
    }
    let (plan, log) = read(&conn);
    assert_eq!((plan.decisions.len(), plan.findings.len()), (1, 1));
    assert_eq!(plan.decisions[0].answer, "[redacted]");
    assert_eq!(plan.findings[0].summary, "[redacted]");
    assert_eq!(plan.findings[0].note, "[redacted]");
    assert_eq!(plan.found_findings, 2);
    for query in ["plan_decisions", "plan_findings"] {
        for reason in ["umcode_id_too_long", "umcode_text_redacted"] {
            let warned = format!("reason=\"{reason}\" query=\"{query}\"");
            assert!(log.contains(&warned), "{warned}: {log}");
        }
    }
}

#[test]
fn open_findings_survive_the_read_limit_and_keep_their_order() {
    let conn = db();
    conn.execute_batch(
        "WITH RECURSIVE i(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM i WHERE n < 10100)
         INSERT INTO fork_orch_plan_findings (plan_id, finding_id, source, severity, summary, status, created_by, revision, created_at, updated_at)
           SELECT 'p', 'F' || n, 's', CASE WHEN n % 2 THEN 'P2' ELSE 'P0' END, 'S' || n,
             CASE WHEN n > 10096 THEN 'open' ELSE 'verified_closed' END, 'a', 1, '1', '1' FROM i;",
    )
    .unwrap();
    let (plan, log) = read(&conn);
    assert_eq!(plan.findings.len(), MAX_READ_FINDINGS);
    let first: Vec<_> = plan.findings[..4]
        .iter()
        .map(|f| f.summary.as_str())
        .collect();
    assert_eq!(first, ["S10098", "S10100", "S10097", "S10099"]);
    assert!(
        log.contains("umcode_plan_not_counted") && log.contains("more_than=10000"),
        "{log}"
    );
}
