// SPDX-License-Identifier: AGPL-3.0-only

use rusqlite::{Connection, params};
use serde_json::json;

use super::super::tests::logs::logged;
use super::*;
use crate::import::test_support::UMCODE_MAIN_SQL;

const SECRET: &str = "ghp_abcdefghijklmnop1234";

fn db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(UMCODE_MAIN_SQL).unwrap();
    conn
}

fn add_v2(conn: &Connection, id: &str, payload: &str) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
           default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
         VALUES (?1, 'p', 'Title', 'claude', 'full', 'default', '1', '1', ?2)",
        [id, payload],
    )
    .unwrap();
}

fn add_v1(
    conn: &Connection,
    id: &str,
    repository: &str,
    number: i64,
    source: &str,
    snapshot: &str,
) {
    conn.execute(
        "INSERT INTO projection_thread_pull_requests
           (thread_id, host, repository, number, url, source, linked_at, snapshot_json)
         VALUES (?1, 'github.com', ?2, ?3, 'https://github.com/O/R/pull/1', ?4, '1', ?5)",
        params![id, repository, number, source, snapshot],
    )
    .unwrap();
}

fn link(host: &str, repository: &str, number: u64) -> Value {
    json!({
        "host": host, "repository": repository, "number": number, "source": "agent",
        "url": format!("https://{host}/{repository}/pull/{number}"), "snapshot": null,
    })
}

fn with(mut link: Value, field: &str, value: Value) -> Value {
    link[field] = value;
    link
}

fn read(conn: &Connection, threads: &[(&str, AgentSlot)]) -> (PrLinks, String) {
    let schema = Schema::load(conn).unwrap();
    let threads: Vec<_> = threads
        .iter()
        .map(|(id, slot)| ((*id).to_owned(), *slot))
        .collect();
    let (links, log) = logged(|| read_prs(&Reader::new(conn), &schema, &threads));
    (links.unwrap(), log)
}

fn read_links(links: &[Value]) -> (PrLinks, String) {
    let conn = db();
    add_v2(&conn, "t", &json!({ "pullRequests": links }).to_string());
    read(&conn, &[("t", AgentSlot::Root)])
}

fn names(links: &PrLinks) -> Vec<String> {
    let name = |pr: &LoadedPr| format!("{} {}#{}", pr.forge_key, pr.repo_id, pr.number);
    links.prs.iter().map(name).collect()
}

#[test]
fn a_link_becomes_a_pr_with_branches_state_and_title() {
    let snapshot = |state: &str, draft: bool| {
        json!({"state": state, "title": "Fix login", "headBranch": "feat/login",
               "baseBranch": "main", "isDraft": draft})
    };
    let pr = |number, snapshot| with(link("github.com", "o/r", number), "snapshot", snapshot);
    let (links, log) = read_links(&[
        pr(1, snapshot("merged", false)),
        pr(2, snapshot("open", false)),
        pr(3, snapshot("open", true)),
        pr(4, snapshot("closed", true)),
        pr(5, Value::Null),
        pr(6, json!({"state": "odd", "title": "é".repeat(200)})),
    ]);
    let titles: Vec<_> = links.prs.iter().map(|pr| pr.lane_title.as_str()).collect();
    assert_eq!(
        titles[..5],
        [
            "#1 Fix login · merged",
            "#2 Fix login · open",
            "#3 Fix login · draft",
            "#4 Fix login · closed",
            "#5 · state unknown",
        ]
    );
    assert!(titles[5].ends_with(" · state unknown") && titles[5].len() <= MAX_TITLE_BYTES);
    let merged: Vec<_> = links.prs.iter().map(|pr| pr.merged).collect();
    assert_eq!(merged, [true, false, false, false, false, false]);
    assert_eq!(
        (links.prs[0].base.as_str(), links.prs[0].branch.as_str()),
        ("main", "feat/login")
    );
    assert_eq!(
        (links.prs[4].base.as_str(), links.prs[4].branch.as_str()),
        ("", "")
    );
    assert_eq!(log, "");
}

#[test]
fn github_ids_take_the_case_of_the_url_and_other_hosts_are_prefixed() {
    let mixed = with(
        link("GitHub.com", "owner/name", 1),
        "url",
        json!("https://github.com/Owner/Name/pull/1"),
    );
    let gitlab = link("git.example.com:8443", "group/sub/name", 2);
    let azure = link("dev.azure.com", "org/My Project/repo", 3);
    let (links, _) = read_links(&[mixed, gitlab, azure]);
    assert_eq!(
        names(&links),
        [
            "github Owner/Name#1",
            "git.example.com:8443 git.example.com:8443/group/sub/name#2",
            "dev.azure.com dev.azure.com/org/My Project/repo#3",
        ]
    );
}

#[test]
fn the_single_link_counts_only_when_the_list_is_absent() {
    let linked = json!({"projectId": "p", "repository": "o/r", "number": 7,
                        "url": "https://github.com/o/r/pull/7"});
    let prs = |payload: Value| {
        let conn = db();
        add_v2(&conn, "t", &payload.to_string());
        let (links, log) = read(&conn, &[("t", AgentSlot::Root)]);
        (names(&links), log)
    };
    assert_eq!(
        prs(json!({"linkedPullRequest": linked})).0,
        ["github o/r#7"]
    );
    let (none, log) = prs(json!({"linkedPullRequest": linked, "pullRequests": []}));
    assert!(none.is_empty());
    assert_eq!(log, "");
    let (none, log) = prs(json!({"linkedPullRequest": linked, "pullRequests": null}));
    assert!(none.is_empty());
    assert!(log.contains("umcode_json_unreadable"), "{log}");
    assert!(prs(json!({"linkedPullRequest": null})).0.is_empty());
}

#[test]
fn a_legacy_self_hosted_link_keeps_its_port_and_no_default_one() {
    for (url, host) in [
        (
            "https://git.example.com:3000/o/r/pulls/7",
            "git.example.com:3000",
        ),
        ("https://Git.example.com:443/o/r/pulls/7", "git.example.com"),
        ("http://git.example.com:80/o/r/pulls/7", "git.example.com"),
        (
            "https://gitlab.example.com:8443/o/r/-/merge_requests/7",
            "gitlab.example.com",
        ),
        (
            "https://azure.example.com:8443/c/_git/r/pullrequest/7",
            "azure.example.com:8443",
        ),
    ] {
        let conn = db();
        let linked = json!({"repository": "o/r", "number": 7, "url": url});
        add_v2(
            &conn,
            "t",
            &json!({ "linkedPullRequest": linked }).to_string(),
        );
        let (links, _) = read(&conn, &[("t", AgentSlot::Root)]);
        assert_eq!(names(&links), [format!("{host} {host}/o/r#7")]);
    }
}

#[test]
fn a_database_without_the_v1_link_table_reads_no_links_and_logs_no_error() {
    let conn = db();
    conn.execute_batch("DROP TABLE projection_thread_pull_requests")
        .unwrap();
    let (links, log) = read(
        &conn,
        &[("old", AgentSlot::Root), ("older", AgentSlot::Root)],
    );
    assert!(links.prs.is_empty());
    assert_eq!(log, "");
}

#[test]
fn duplicates_ignore_case_and_the_first_agent_wins_over_the_root() {
    let conn = db();
    let list = |links: &[Value]| json!({ "pullRequests": links }).to_string();
    add_v2(
        &conn,
        "root",
        &list(&[link("github.com", "o/r", 1), link("github.com", "o/r", 2)]),
    );
    add_v2(&conn, "a", &list(&[link("GitHub.com", "O/R", 1)]));
    add_v2(
        &conn,
        "b",
        &list(&[link("github.com", "o/r", 1), link("gitlab.com", "o/r", 1)]),
    );
    let threads = [
        ("root", AgentSlot::Root),
        ("a", AgentSlot::Child(0)),
        ("b", AgentSlot::Child(1)),
    ];
    let (links, _) = read(&conn, &threads);
    let owners: Vec<_> = links.prs.iter().map(|pr| pr.owner).collect();
    assert_eq!(
        names(&links),
        [
            "github O/R#1",
            "gitlab.com gitlab.com/o/r#1",
            "github o/r#2"
        ]
    );
    assert_eq!(
        owners,
        [AgentSlot::Child(0), AgentSlot::Child(1), AgentSlot::Root]
    );
}

#[test]
fn a_dismissed_link_is_skipped_without_a_warning() {
    let dismissed = with(
        link("github.com", "o/r", 1),
        "source",
        json!("stack-dismissed"),
    );
    let (links, log) = read_links(&[dismissed, link("github.com", "o/r", 2)]);
    assert_eq!(names(&links), ["github o/r#2"]);
    assert_eq!(log, "");
}

#[test]
fn unusable_links_are_dropped_and_counted() {
    let good = || link("github.com", "o/r", 1);
    let bad = [
        json!(7),
        with(good(), "number", json!(0)),
        with(good(), "number", json!(-1)),
        with(good(), "number", json!("1")),
        with(good(), "host", json!("")),
        with(good(), "host", json!("user:pw@github.com")),
        with(good(), "host", Value::Null),
        with(good(), "repository", json!("o")),
        with(good(), "repository", json!("o/r/x")),
        with(good(), "repository", json!("../r")),
        with(good(), "repository", json!(format!("o/{SECRET}"))),
        with(good(), "url", json!("javascript:alert(1)")),
        with(good(), "url", json!("ftp://github.com/o/r")),
        with(good(), "url", json!("https:///o/r")),
        with(good(), "url", Value::Null),
    ];
    let count = bad.len();
    let mut all = bad.to_vec();
    all.push(link("github.com", "o/r", 9));
    let (links, log) = read_links(&all);
    assert_eq!(names(&links), ["github o/r#9"]);
    assert_eq!(links.invalid, count);
    assert!(
        log.contains("umcode_pr_invalid") && log.contains(&format!("count={count}")),
        "{log}"
    );
    assert!(
        !log.contains("ghp_") && !log.contains("github.com"),
        "{log}"
    );
}

#[test]
fn no_credential_reaches_a_field_or_the_log() {
    let url = format!("https://user:hunter2@github.com/O/R/pull/1?token={SECRET}#{SECRET}");
    let snapshot = json!({"state": "open", "title": format!("Use {SECRET}"),
        "headBranch": format!("feat/{SECRET}"), "baseBranch": "https://user:hunter2@x/y"});
    let first = with(
        with(link("github.com", "o/r", 1), "url", json!(url)),
        "snapshot",
        snapshot,
    );
    let (links, log) = read_links(&[first]);
    let conn = db();
    let linked = json!({"repository": "o/r", "number": 1, "url": url});
    add_v2(
        &conn,
        "t",
        &json!({ "linkedPullRequest": linked }).to_string(),
    );
    let (single, _) = read(&conn, &[("t", AgentSlot::Root)]);
    assert_eq!(names(&links), ["github O/R#1"]);
    assert_eq!(names(&single), ["github O/R#1"]);
    let all = format!("{links:?}{single:?}{log}");
    assert!(!all.contains("ghp_") && !all.contains("hunter2"), "{all}");
    assert_eq!(
        (links.prs[0].base.as_str(), links.prs[0].branch.as_str()),
        ("", "")
    );
    assert!(
        log.contains("umcode_text_redacted") && log.contains("count=2"),
        "{log}"
    );
}

#[test]
fn v1_rows_are_read_only_for_threads_without_a_v2_row() {
    let conn = db();
    let snapshot =
        "{\"state\":\"merged\",\"title\":\"T\",\"headBranch\":\"h\",\"baseBranch\":\"b\"}";
    add_v1(&conn, "old", "o/r", 1, "manual", snapshot);
    add_v1(&conn, "old", "o/r", 2, "stack-dismissed", snapshot);
    add_v1(&conn, "old", "o/r", 3, "manual", "{");
    add_v1(&conn, "new", "o/r", 4, "manual", snapshot);
    add_v2(&conn, "new", "{\"pullRequests\":[]}");
    let threads = [("new", AgentSlot::Root), ("old", AgentSlot::Root)];
    let (links, log) = read(&conn, &threads);
    assert_eq!(names(&links), ["github O/R#1", "github O/R#3"]);
    assert!(links.prs[0].merged && links.prs[0].branch == "h" && links.prs[1].branch.is_empty());
    assert!(
        log.contains("umcode_json_unreadable") && log.contains("count=1"),
        "{log}"
    );

    conn.execute_batch("DROP TABLE orchestration_v2_projection_threads")
        .unwrap();
    let (links, log) = read(&conn, &[("new", AgentSlot::Root)]);
    assert_eq!(names(&links), ["github O/R#4"]);
    assert!(!log.contains("umcode_query_failed"), "{log}");
}

#[test]
fn a_failed_v2_read_is_an_error_and_never_falls_back_to_v1_rows() {
    let conn = db();
    add_v1(&conn, "t", "o/r", 1, "manual", "null");
    conn.execute_batch(
        "DROP TABLE orchestration_v2_projection_threads;
         CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY);",
    )
    .unwrap();
    let schema = Schema::load(&conn).unwrap();
    let threads = [("t".to_owned(), AgentSlot::Root)];
    let (read, log) = logged(|| read_prs(&Reader::new(&conn), &schema, &threads));
    assert_eq!(read.unwrap_err(), ReadError::Sql);
    assert!(log.contains("umcode_query_failed"), "{log}");
}

#[test]
fn malformed_or_oversized_payloads_are_warned_about_and_do_not_stop_the_read() {
    let conn = db();
    add_v2(&conn, "broken", "{");
    add_v2(&conn, "object", "{\"pullRequests\":{}}");
    let huge =
        json!({"pullRequests": [link("github.com", "o/r", 1)], "x": "x".repeat(MAX_PAYLOAD_BYTES)});
    add_v2(&conn, "huge", &huge.to_string());
    let odd = with(link("github.com", "o/r", 2), "snapshot", json!([1]));
    add_v2(&conn, "good", &json!({ "pullRequests": [odd] }).to_string());
    let threads = ["broken", "object", "huge", "good"].map(|id| (id, AgentSlot::Root));
    let (links, log) = read(&conn, &threads);
    assert_eq!(names(&links), ["github o/r#2"]);
    assert!(
        log.contains("umcode_json_unreadable") && log.contains("count=4"),
        "{log}"
    );
}

#[test]
fn more_v1_links_than_the_limit_are_cut_with_both_counts() {
    let conn = db();
    for number in 1..=70 {
        add_v1(&conn, "t", "o/r", number, "manual", "null");
    }
    let (links, log) = read(&conn, &[("t", AgentSlot::Root)]);
    assert_eq!(links.prs.len(), MAX_V1_LINKS);
    assert!(
        log.contains("umcode_prs_capped") && log.contains("70") && log.contains("kept=64"),
        "{log}"
    );
}
