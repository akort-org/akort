use super::*;
use crate::harness::session_store::test_support::TempDir;

#[test]
fn resolves_known_ids_to_canonical_dirs() {
    let dir = TempDir::new("workspace-resolve");
    std::fs::create_dir(dir.0.join("ws")).unwrap();
    let dotted = dir.0.join("ws").join("..").join("ws");
    let resolver = WorkspaceResolver::new([("ws-1".to_owned(), dotted)]).unwrap();
    let resolved = resolver.resolve("ws-1").unwrap();
    assert_eq!(resolved, std::fs::canonicalize(dir.0.join("ws")).unwrap());
    assert!(resolved.is_absolute());
}

#[test]
fn unknown_id_fails_closed() {
    let resolver = WorkspaceResolver::new([]).unwrap();
    assert_eq!(
        resolver.resolve("ws-x"),
        Err(WorkspaceError::Unknown("ws-x".into()))
    );
}

#[test]
fn construction_rejects_missing_paths_files_and_blank_ids() {
    let dir = TempDir::new("workspace-invalid");
    let file = dir.0.join("file");
    std::fs::write(&file, b"x").unwrap();
    for (id, path) in [
        ("missing", dir.0.join("nope")),
        ("file", file),
        (" ", dir.0.clone()),
    ] {
        assert!(
            matches!(
                WorkspaceResolver::new([(id.to_owned(), path)]),
                Err(WorkspaceError::Invalid { .. })
            ),
            "{id:?}"
        );
    }
}

#[test]
fn construction_rejects_duplicate_ids() {
    let dir = TempDir::new("workspace-dup");
    let entries = [
        ("ws".to_owned(), dir.0.clone()),
        ("ws".to_owned(), dir.0.clone()),
    ];
    assert!(matches!(
        WorkspaceResolver::new(entries),
        Err(WorkspaceError::Invalid { reason, .. }) if reason == "duplicate workspace id"
    ));
}

#[test]
fn resolve_fails_closed_when_the_dir_drifts() {
    let dir = TempDir::new("workspace-drift");
    let ws = dir.0.join("ws");
    std::fs::create_dir(&ws).unwrap();
    let resolver = WorkspaceResolver::new([("ws".to_owned(), ws.clone())]).unwrap();
    std::fs::remove_dir(&ws).unwrap();
    std::fs::write(&ws, b"now a file").unwrap();
    assert!(matches!(
        resolver.resolve("ws"),
        Err(WorkspaceError::Invalid { .. })
    ));
    std::fs::remove_file(&ws).unwrap();
    assert!(matches!(
        resolver.resolve("ws"),
        Err(WorkspaceError::Invalid { .. })
    ));
}
