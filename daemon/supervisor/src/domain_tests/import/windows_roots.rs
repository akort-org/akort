//! Project roots in Windows drive form, as the binding writer stores them and as a real folder binds and imports.

use akort_daemon_runtime::bound::projects::read_repo_root;
use akort_daemon_workspace::docs::set_project_repo;

use super::*;
use crate::storage::Decision;

const ROOTS: [&str; 3] = [r"C:\Users\dev\repo", "D:/work/app", "c:/w"];

async fn seed_project(daemon: &AkortDaemon, id: &'static str, kind: &'static str, root: &str) {
    let root = root.to_owned();
    let put = move |tx: &mut crate::storage::Tx| {
        tx.put(v1::Project {
            r#ref: Some(tx.make_ref(PROJECTS, id, 1)),
            name: id.into(),
            workspace_ref: Some(tx.make_ref(kind, &root, 0)),
            ..Default::default()
        });
        Ok(())
    };
    daemon.host(put).await.expect("host").expect("seed project");
}

async fn stored_root(daemon: &AkortDaemon, project_id: &str) -> Option<String> {
    let id = project_id.to_owned();
    let root = daemon.query_ledger(move |sql| Ok(bound_root(sql, &id)?));
    let root = root.await.expect("ledger")?;
    Some(root.to_str().expect("utf8 root").to_owned())
}

#[tokio::test]
async fn windows_drive_roots_bind_and_other_forms_are_invalid_not_unsupported() {
    let state = TempDir::new("windows-roots-state");
    let daemon = crate::domain_tests::open(DaemonConfig::new(&state.0)).expect("open");
    seed_project(&daemon, "p-win", REPO_BINDING_KIND, "/old").await;
    for root in ROOTS {
        let bound = daemon
            .host(move |tx| bind_repo(tx, "p-win", REPO_BINDING_KIND, root, None))
            .await;
        assert_eq!(bound.expect("host"), Ok(()), "{root}");
        assert_eq!(stored_root(&daemon, "p-win").await.as_deref(), Some(root));
        let mirrored = daemon.read(|s| {
            let project = s.get::<v1::Project>("p-win").expect("project");
            project
                .workspace_ref
                .as_ref()
                .expect("workspace")
                .id
                .clone()
        });
        assert_eq!(mirrored, root);
    }
    for root in [
        "",
        "relative/path",
        "C:relative",
        r"\\server\share",
        r"\\?\C:\repo",
        r"\\.\pipe\x",
        "//?/C:/repo",
        "C:\\a\0b",
    ] {
        let refused = daemon
            .host(move |tx| bind_repo(tx, "p-win", REPO_BINDING_KIND, root, None))
            .await;
        let code = refused.expect("host").expect_err(root).code();
        assert_eq!(code, Some(IssueCode::InvalidArgument), "{root:?}");
    }
    assert_eq!(stored_root(&daemon, "p-win").await.as_deref(), Some("c:/w"));
    daemon.shutdown();
}

/// `fs::canonicalize` answers `\\?\C:\...` on Windows, so both spellings of one folder must bind the plain root.
#[tokio::test]
async fn set_project_repo_stores_the_root_without_a_verbatim_prefix() {
    let state = TempDir::new("windows-bind-state");
    let work = TempDir::new("windows-bind-work");
    std::fs::create_dir_all(work.0.join("repo/.git")).expect("git dir");
    let daemon = crate::domain_tests::open(DaemonConfig::new(&state.0)).expect("open");
    seed_project(&daemon, "p-bind", "workspaces", "local").await;
    let raw = std::fs::canonicalize(work.0.join("repo")).expect("canonical");
    let plain = canonical(&raw);
    for requested in [raw.to_str().expect("utf8").to_owned(), plain.clone()] {
        let request = v1::SetProjectRepoRequest {
            meta: cmd_meta(&daemon, 0),
            project_id: "p-bind".into(),
            repo_root: requested.clone(),
        };
        let admitted = read_repo_root(&requested);
        let bound: Decision = daemon
            .host(move |tx| set_project_repo(tx, &request, admitted))
            .await
            .expect("host");
        assert!(bound.is_ok(), "{requested}: {:?}", bound.err());
        assert_eq!(stored_root(&daemon, "p-bind").await, Some(plain.clone()));
    }
    daemon.shutdown();
}

async fn import(daemon: &AkortDaemon, kind: &str, source: &str) {
    let preview = v1::PreviewImportRequest {
        meta: cmd_meta(daemon, 0),
        source_ref: ref_of(kind, source),
    };
    let previewed = daemon.submit(&owner(), preview).await.expect("preview");
    assert_completed(&previewed);
    let manifest_ref = ref_of(MANIFESTS, &previewed.result.expect("manifest").id);
    let stage = v1::StageImportRequest {
        meta: cmd_meta(daemon, 1),
        manifest_ref: manifest_ref.clone(),
        duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
        selected_item_ids: Vec::new(),
    };
    assert_completed(&daemon.submit(&owner(), stage).await.expect("stage"));
    let commit = v1::CommitImportRequest {
        meta: cmd_meta(daemon, 2),
        manifest_ref,
    };
    assert_completed(&daemon.submit(&owner(), commit).await.expect("commit"));
}

fn project_bound_at(daemon: &AkortDaemon, root: &str) -> Option<String> {
    daemon.read(|s| {
        let mut projects = s.rows::<v1::Project>().iter();
        let found = projects.find(|(_, p)| p.workspace_ref.as_ref().is_some_and(|w| w.id == root));
        found.map(|(id, _)| id.clone())
    })
}

#[tokio::test]
async fn folders_and_claude_history_import_onto_the_plain_root() {
    for verbatim in [true, false] {
        let state = TempDir::new("windows-import-state");
        let work = TempDir::new("windows-import-work");
        for dir in ["repo/.git", "plain", "history/.git", ".claude/projects/p"] {
            std::fs::create_dir_all(work.0.join(dir)).expect("work dir");
        }
        let spelled = |rel: &str| {
            let raw = std::fs::canonicalize(work.0.join(rel)).expect("canonical");
            let plain = canonical(&raw);
            let raw = raw.to_str().expect("utf8").to_owned();
            (if verbatim { raw } else { plain.clone() }, plain)
        };
        let (repo, dir, claude) = (spelled("repo"), spelled("plain"), spelled(".claude"));
        let history = canonical(&work.0.join("history"));
        let turn = |role: &str| {
            serde_json::json!({
                "type": role, "sessionId": "s-1", "cwd": history, "uuid": role,
                "timestamp": "2026-01-01T00:00:00Z",
                "message": { "role": role, "content": "hello" }
            })
        };
        let transcript = format!("{}\n{}\n", turn("user"), turn("assistant"));
        let session = work.0.join(".claude/projects/p/s-1.jsonl");
        std::fs::write(session, transcript).expect("session");

        let daemon = crate::domain_tests::open(DaemonConfig::new(&state.0)).expect("open");
        import(&daemon, "repo", &repo.0).await;
        import(&daemon, "dir", &dir.0).await;
        import(&daemon, "claude_code", &claude.0).await;
        for root in [&repo.1, &dir.1, &history] {
            let id = project_bound_at(&daemon, root).unwrap_or_else(|| panic!("no {root}"));
            assert_eq!(stored_root(&daemon, &id).await.as_ref(), Some(root));
        }
        daemon.shutdown();
    }
}

#[test]
fn a_root_the_ledger_cannot_store_classifies_as_imported() {
    let state = TempDir::new("windows-classify-state");
    for root in [r"\\wsl$\Ubuntu\home\dev\repo", r"\\.\pipe\x", "relative"] {
        assert_eq!(
            classify_workspace(root, &state.0),
            WorkspaceClassification::Imported,
            "{root}"
        );
    }
}
