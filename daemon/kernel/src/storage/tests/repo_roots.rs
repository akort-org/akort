use super::*;

const BIND: &str =
    "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, 't')";

#[test]
fn a_project_binds_one_repo_root() {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate_schema(&mut conn).expect("migrate");
    conn.execute(BIND, params!["p1", "/srv/repo"])
        .expect("bind");
    assert!(conn.execute(BIND, params!["p1", "/other"]).is_err());
}

#[test]
fn a_binding_may_lack_a_folder_key_but_not_hold_an_empty_one() {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate_schema(&mut conn).expect("migrate");
    conn.execute(BIND, params!["p1", "/srv/repo"])
        .expect("bind");
    let set = "UPDATE project_repo_bindings SET folder_key = ?1";
    let stored = || {
        let key = "SELECT folder_key FROM project_repo_bindings";
        conn.query_row(key, [], |row| row.get::<_, Option<String>>(0))
            .expect("read")
    };
    assert_eq!(stored(), None);
    conn.execute(set, ["unix:1:2"]).expect("key");
    assert!(conn.execute(set, [""]).is_err());
    assert_eq!(stored().as_deref(), Some("unix:1:2"));
}

#[test]
fn the_repo_root_check_agrees_with_the_shared_path_rule() {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate_schema(&mut conn).expect("migrate");
    let longest = format!("/{}", "é".repeat(2047) + "a");
    let too_long = format!("{longest}a");
    let cases = [
        (r"C:\Users\dev\repo", true),
        ("D:/work/app", true),
        (r"c:\", true),
        ("/srv/repo", true),
        ("//srv/repo", true),
        (longest.as_str(), true),
        (too_long.as_str(), false),
        ("", false),
        ("relative/path", false),
        ("C:relative", false),
        ("C:", false),
        ("1:/repo", false),
        ("é:/repo", false),
        (r"\repo", false),
        (r"\\server\share", false),
        (r"\\?\C:\repo", false),
        (r"\\.\pipe\x", false),
        ("//?/C:/repo", false),
        ("//./pipe/x", false),
        ("/srv\0/repo", false),
        ("C:\\repo\0", false),
        ("\0", false),
    ];
    for (n, (root, admitted)) in cases.into_iter().enumerate() {
        let stored = conn.execute(BIND, params![format!("p{n}"), root]);
        assert_eq!(stored.is_ok(), admitted, "sql {root:?}: {stored:?}");
        assert_eq!(akort_proto::is_repo_root_path(root), admitted, "{root:?}");
        if let Err(error) = stored {
            assert_eq!(
                error.sqlite_error().map(|e| i32::from(e.extended_code)),
                Some(rusqlite::ffi::SQLITE_CONSTRAINT_CHECK),
                "{root:?}"
            );
        }
    }
}
