use super::*;

const BIND: &str =
    "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, 't')";

fn rows(conn: &Connection) -> Vec<(String, String, String)> {
    conn.prepare(
        "SELECT project_id, repo_root, updated_at FROM project_repo_bindings ORDER BY project_id",
    )
    .expect("prepare")
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
    .expect("query")
    .collect::<Result<_, _>>()
    .expect("rows")
}

#[test]
fn migration_0021_keeps_posix_bindings_and_admits_windows_drive_roots() {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate_through(&mut conn, 20).expect("schema 20");
    for (id, root) in [
        ("p1", "/srv/repo"),
        ("p2", "/home/dev/çalışma alanı"),
        ("p3", "/"),
    ] {
        conn.execute(BIND, params![id, root]).expect("0008 row");
    }
    assert!(conn.execute(BIND, params!["w0", r"C:\repo"]).is_err());
    let before = rows(&conn);
    assert_eq!(before.len(), 3);

    migrate_through(&mut conn, 21).expect("0021");
    assert_eq!(rows(&conn), before);
    let leftover: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'project_repo_bindings_%'",
            [],
            |row| row.get(0),
        )
        .expect("schema");
    assert_eq!(leftover, 0);
    assert!(
        conn.execute(BIND, params!["p1", "/other"]).is_err(),
        "project_id stays the primary key"
    );
}

#[test]
fn the_repo_root_check_agrees_with_the_shared_path_rule() {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate(&mut conn).expect("migrate");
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
