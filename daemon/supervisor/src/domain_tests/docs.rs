use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use akort_daemon_runtime::bound::projects::read_repo_root;
use akort_daemon_workspace::docs::test_support::{
    IndexedRow, LEAF_TOKEN_CAP, doc_text, docs_for_paths_counted, is_temp_name, refresh_stale,
    row_by_path, sha256_hex, sql_failed, validate_doc, write_index,
};
use akort_daemon_workspace::docs::*;
use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::Connection;

use crate::clock::ManualClock;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::docs_watch::reconcile;
use crate::error::{Rejection, issue};
use crate::fixture::at;
use crate::fixture::ids::{NODE_MAP_VIEW, PROJECT_ATLAS, PROJECT_BEACON};
use crate::storage::{Decision, Tx};

mod queries;
mod reconcile;
mod writes;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("akort-docs-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn open(dir: &TempDir) -> Arc<AkortDaemon> {
    crate::domain_tests::open(
        DaemonConfig::new(dir.0.join("state"))
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open daemon")
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn repo(dir: &TempDir, name: &str) -> PathBuf {
    let root = dir.0.join(name);
    std::fs::create_dir_all(&root).expect("repo dir");
    git(&root, &["init", "-q"]);
    root
}

fn meta(project: &str) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(target(project)),
        ..Default::default()
    })
}

fn target(project: &str) -> v1::Target {
    v1::Target {
        project_id: Some(project.into()),
        ..Default::default()
    }
}

async fn host<R: Send + 'static>(
    daemon: &AkortDaemon,
    f: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
) -> Result<R, Rejection> {
    daemon.host(f).await.expect("host")
}

async fn bind(daemon: &AkortDaemon, project: &str, root: &Path) -> Decision {
    let request = v1::SetProjectRepoRequest {
        meta: meta(project),
        project_id: project.into(),
        repo_root: root.to_string_lossy().into_owned(),
    };
    let admitted = read_repo_root(&request.repo_root);
    host(daemon, move |tx| set_project_repo(tx, &request, admitted)).await
}

async fn put(
    daemon: &AkortDaemon,
    project: &str,
    rel: &str,
    body: &str,
    expected: u64,
) -> Decision {
    let request = v1::DocsUpsertRequest {
        meta: meta(project),
        rel_path: rel.into(),
        body: body.as_bytes().to_vec(),
        expected_revision: expected,
    };
    host(daemon, move |tx| upsert(tx, &request)).await
}

async fn ledger<R: Send + 'static>(
    daemon: &AkortDaemon,
    f: impl FnOnce(&Connection) -> Result<R, crate::error::DaemonError> + Send + 'static,
) -> R {
    daemon.query_ledger(f).await.expect("ledger")
}

async fn row(daemon: &AkortDaemon, project: &str, rel: &str) -> Option<IndexedRow> {
    let (project, rel) = (project.to_owned(), rel.to_owned());
    ledger(daemon, move |sql| Ok(row_by_path(sql, &project, &rel)?)).await
}

async fn search_ids(daemon: &AkortDaemon, project: &str, query: &str) -> Vec<String> {
    let request = v1::DocsSearchRequest {
        window: Some(v1::Window {
            target: Some(target(project)),
            ..Default::default()
        }),
        query: query.into(),
        kind: None,
    };
    ledger(daemon, move |sql| index::search(sql, &request))
        .await
        .rows
        .into_iter()
        .map(|hit| format!("{}#{}", hit.doc_id, hit.section_slug))
        .collect()
}

fn code(result: Decision) -> Option<IssueCode> {
    result.err().and_then(|r| r.code())
}

fn docs_dir(root: &Path) -> PathBuf {
    root.join(".akort/docs")
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("symlink");
}

fn temp_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| is_temp_name(n))
                .collect()
        })
        .unwrap_or_default()
}
