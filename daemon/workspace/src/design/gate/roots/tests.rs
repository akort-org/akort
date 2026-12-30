// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::test_support::TempDir;

const ID: &str = "ws";

fn ledger() -> Connection {
    let sql = Connection::open_in_memory().expect("open");
    sql.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        .expect("meta table");
    sql
}

fn resolver(dir: &TempDir) -> WorkspaceResolver {
    WorkspaceResolver::new([(ID.to_owned(), dir.0.clone())]).expect("resolver")
}

fn root(sql: &Connection) -> Option<PathBuf> {
    configured_root(sql, ID).expect("query")
}

#[test]
fn each_start_replaces_every_folder_of_the_last_one() {
    let (old, new) = (TempDir::new("roots-old"), TempDir::new("roots-new"));
    let sql = ledger();
    for dir in [&old, &new, &old] {
        let resolver = resolver(dir);
        record_workspace_roots(&sql, Some(&resolver)).expect("record");
        assert_eq!(root(&sql), Some(resolver.resolve(ID).expect("resolve")));
    }
    let empty = WorkspaceResolver::new([]).expect("resolver");
    record_workspace_roots(&sql, Some(&empty)).expect("record");
    assert_eq!(root(&sql), None, "removed from the configuration");

    record_workspace_roots(&sql, Some(&resolver(&old))).expect("record");
    record_workspace_roots(&sql, None).expect("record");
    assert_eq!(root(&sql), None, "no configuration at all");
}

#[test]
fn a_missing_or_unreadable_row_names_no_folder() {
    let dir = TempDir::new("roots-unreadable");
    let sql = ledger();
    assert_eq!(root(&sql), None);
    record_workspace_roots(&sql, Some(&resolver(&dir))).expect("record");
    sql.execute("UPDATE meta SET value = '[1'", [])
        .expect("break");
    assert_eq!(root(&sql), None);
}

#[test]
fn a_folder_that_is_gone_at_start_is_left_out() {
    let dir = TempDir::new("roots-gone");
    let kept = TempDir::new("roots-kept");
    let resolver = WorkspaceResolver::new([
        (ID.to_owned(), dir.0.clone()),
        ("kept".to_owned(), kept.0.clone()),
    ])
    .expect("resolver");
    std::fs::remove_dir_all(&dir.0).expect("remove");
    let sql = ledger();
    record_workspace_roots(&sql, Some(&resolver)).expect("record");
    assert_eq!(root(&sql), None);
    assert!(configured_root(&sql, "kept").expect("query").is_some());
}
