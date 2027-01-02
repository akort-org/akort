use std::collections::HashMap;

use akort_daemon_workspace::docs::stale::DocChanges;
use akort_daemon_workspace::docs::test_support::doc_text;
use akort_daemon_workspace::docs::{mark_verified, upsert};

use super::*;

const PROJECT: &str = "project-verify";

fn doc_meta() -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(v1::Target {
            project_id: Some(PROJECT.into()),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// A doc that owns `a.txt`, which the head of `rename_repo` removed, last verified at `commit`.
pub(super) async fn add_doc(daemon: &AkortDaemon, id: &str, commit: &str) {
    let body = doc_text(id, "domain", "a.txt", "# D\nx\n").replace(
        "last_verified_commit: ",
        &format!("last_verified_commit: {commit}"),
    );
    let request = v1::DocsUpsertRequest {
        meta: doc_meta(),
        rel_path: format!("{id}.md"),
        body: body.into_bytes(),
        expected_revision: 0,
    };
    let added = daemon.host(move |tx| upsert(tx, &request).map(drop)).await;
    added.expect("host").expect("doc");
}

async fn mark(daemon: &AkortDaemon, id: &str, commit: &str) {
    let request = v1::DocsMarkVerifiedRequest {
        meta: doc_meta(),
        doc_id: id.into(),
        commit: commit.into(),
    };
    let marked = daemon
        .host(move |tx| mark_verified(tx, &request).map(drop))
        .await;
    marked.expect("host").expect("mark verified");
}

/// `(last_verified_commit, stale, stale files)` of one doc.
pub(super) async fn doc_row(daemon: &AkortDaemon, id: &str) -> (String, bool, Vec<String>) {
    let doc_id = format!("{PROJECT}:{id}");
    let (commit, stale, files) = daemon
        .query_ledger(move |sql| {
            Ok(sql.query_row(
                "SELECT last_verified_commit, stale, stale_files_json FROM project_docs WHERE doc_id = ?1",
                params![doc_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?, row.get::<_, String>(2)?)),
            )?)
        })
        .await
        .expect("doc row");
    (commit, stale, serde_json::from_str(&files).expect("files"))
}

pub(super) fn stale_since(commit: &str) -> (String, bool, Vec<String>) {
    (commit.to_owned(), true, vec!["a.txt".to_owned()])
}

fn fresh_at(commit: &str) -> (String, bool, Vec<String>) {
    (commit.to_owned(), false, Vec::new())
}

async fn read_changes(daemon: &AkortDaemon, attempt: &str) -> Option<DocChanges> {
    doc_changes(daemon, LANE, attempt).await.expect("read")
}

async fn settle_with(
    daemon: &AkortDaemon,
    attempt: &str,
    docs: Option<DocChanges>,
) -> Result<(), Rejection> {
    let attempt = attempt.to_owned();
    daemon
        .host(move |tx| settle(tx, LANE, &attempt, true, docs.as_ref(), None))
        .await
        .expect("host")
}

#[tokio::test]
async fn record_verification_refreshes_docs() {
    let root = TempDir::new("docs-host");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    add_doc(&daemon, "owned", &base).await;
    let attempt = verify(&daemon, &base, &head).await;
    daemon
        .record_verification(LANE, &attempt, true)
        .await
        .expect("record");
    assert_eq!(doc_row(&daemon, "owned").await, stale_since(&base));
    daemon.shutdown();
}

#[tokio::test]
async fn a_short_verified_commit_is_still_diffed() {
    let root = TempDir::new("docs-short");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let short = &base[..12];
    add_doc(&daemon, "owned", short).await;
    let attempt = verify(&daemon, &base, &head).await;
    daemon
        .record_verification(LANE, &attempt, true)
        .await
        .expect("record");
    assert_eq!(doc_row(&daemon, "owned").await, stale_since(short));
    daemon.shutdown();
}

/// The writing end of `fifo`, once some process has opened it for reading.
#[cfg(unix)]
pub(super) async fn writer_once_read(fifo: &Path) -> fs::File {
    let (opened, opening) = tokio::sync::oneshot::channel();
    let path = fifo.to_owned();
    let opener = std::thread::spawn(move || {
        let _ = opened.send(fs::OpenOptions::new().write(true).open(path));
    });
    let writer = tokio::time::timeout(Duration::from_secs(5), opening).await;
    if writer.is_err() {
        // Opening both ends never blocks, and it gives the opener the reader it waits for.
        let both_ends = fs::OpenOptions::new().read(true).write(true).open(fifo);
        both_ends.as_ref().expect("release the opener");
        opener.join().expect("opener");
        panic!("git never opened the config");
    }
    opener.join().expect("opener");
    writer
        .expect("in time")
        .expect("opener")
        .expect("open fifo")
}

/// Returns once no process reads the FIFO any more, although `writer` stays open: only then does a write fail.
#[cfg(unix)]
pub(super) async fn let_go(mut writer: &fs::File) {
    use std::io::{ErrorKind, Write as _};
    let closed = async {
        loop {
            match writer.write(b"\n") {
                Ok(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(error) if error.kind() == ErrorKind::BrokenPipe => return,
                Err(error) => panic!("write to the fifo: {error}"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), closed)
        .await
        .expect("git outlived its limit");
}

/// Puts a FIFO in place of `.git/config`: git hangs on it for as long as a test holds the writing end open.
#[cfg(unix)]
pub(super) fn hang_git(repo: &Path) -> PathBuf {
    let config = repo.join(".git/config");
    fs::remove_file(&config).expect("remove config");
    let made = Command::new("mkfifo").arg(&config).status();
    assert!(made.expect("mkfifo").success());
    config
}

#[cfg(unix)]
#[tokio::test]
async fn a_hanging_git_blocks_no_save_and_the_doc_becomes_stale() {
    let root = TempDir::new("docs-hang");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    add_doc(&daemon, "owned", &base).await;
    let attempt = verify(&daemon, &base, &head).await;
    let config = hang_git(&repo);

    let settling = daemon.record_verification(LANE, &attempt, true);
    let saving = async {
        let writer = writer_once_read(&config).await;
        let saved = daemon.host(|tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", "mission-other", 1)),
                ..Default::default()
            });
            Ok(())
        });
        tokio::time::timeout(Duration::from_secs(5), saved)
            .await
            .expect("a hanging git blocks no save")
            .expect("host")
            .expect("save");
        assert_eq!(
            attestation(&daemon).passed,
            None,
            "the save committed while git was hanging"
        );
        writer
    };
    let both = async { tokio::join!(settling, saving) };
    let (settled, writer) = tokio::time::timeout(Duration::from_secs(30), both)
        .await
        .expect("git is ended after its limit");
    settled.expect("record");
    let_go(&writer).await;
    assert_eq!(attestation(&daemon).passed, Some(true));
    assert_eq!(
        doc_row(&daemon, "owned").await,
        (base, true, Vec::new()),
        "a commit git could not diff makes its docs stale"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn marking_the_same_commit_during_a_check_gives_the_same_row_as_before_it() {
    let root = TempDir::new("docs-same");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    for id in ["before", "during"] {
        add_doc(&daemon, id, &base).await;
    }
    mark(&daemon, "before", &base).await;
    let attempt = verify(&daemon, &base, &head).await;
    let docs = read_changes(&daemon, &attempt).await;
    mark(&daemon, "during", &base).await;
    assert_eq!(doc_row(&daemon, "during").await, fresh_at(&base));
    settle_with(&daemon, &attempt, docs).await.expect("settles");
    assert_eq!(doc_row(&daemon, "before").await, stale_since(&base));
    assert_eq!(doc_row(&daemon, "during").await, stale_since(&base));
    daemon.shutdown();
}

#[tokio::test]
async fn a_commit_verified_during_the_check_keeps_its_row() {
    let root = TempDir::new("docs-during");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    add_doc(&daemon, "owned", &head).await;
    let attempt = verify(&daemon, &base, &head).await;
    let docs = read_changes(&daemon, &attempt).await;
    mark(&daemon, "owned", &base).await;
    settle_with(&daemon, &attempt, docs).await.expect("settles");
    assert_eq!(doc_row(&daemon, "owned").await, fresh_at(&base));

    let next = verify(&daemon, &base, &head).await;
    daemon
        .record_verification(LANE, &next, true)
        .await
        .expect("record");
    assert_eq!(
        doc_row(&daemon, "owned").await,
        stale_since(&base),
        "the next check covers it"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn a_rebound_root_settles_nothing() {
    let root = TempDir::new("docs-rebound");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    add_doc(&daemon, "owned", &base).await;
    let attempt = verify(&daemon, &base, &head).await;
    let docs = read_changes(&daemon, &attempt).await;
    assert!(docs.is_some());
    daemon
        .host(|tx| {
            tx.sql
                .execute(
                    "UPDATE project_repo_bindings SET repo_root = '/elsewhere'",
                    [],
                )
                .map_err(sql_error)
                .map(drop)
        })
        .await
        .expect("host")
        .expect("rebind");
    let refused = settle_with(&daemon, &attempt, docs).await;
    assert_eq!(
        refused.expect_err("rebound").code(),
        Some(v1::IssueCode::StaleTurn)
    );
    assert_eq!(attestation(&daemon).passed, None);
    assert_eq!(doc_row(&daemon, "owned").await, fresh_at(&base));
    daemon.shutdown();
}

const OTHER_LANE: &str = "lane-other";

/// A lane of a second project on the same repo, with a check at `head` that is claimed and journaled but not settled.
async fn strand_other_claim(
    daemon: &AkortDaemon,
    config: &VerifyConfig,
    repo: &Path,
    (base, head): (&str, &str),
) -> String {
    let repo = repo.display().to_string();
    daemon
        .host(move |tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", "mission-other", 1)),
                project_id: "project-other".into(),
                owner_epoch: 1,
                ..Default::default()
            });
            let meta = crate::state::MissionMeta {
                owner_epoch: 1,
                ..Default::default()
            };
            tx.internal().missions.insert("mission-other".into(), meta);
            tx.sql
                .execute(
                    "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES ('project-other', ?1, 'now')",
                    params![repo],
                )
                .map_err(sql_error)?;
            let lane = v1::PlanNode {
                id: OTHER_LANE.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                ..Default::default()
            };
            crate::plan_engine::add_node(tx, "mission-other", "repo-other", lane).map(drop)
        })
        .await
        .expect("host")
        .expect("seed other lane");
    let mut request = verify_request(daemon, base, head);
    let target = request.meta.as_mut().and_then(|meta| meta.target.as_mut());
    target.expect("target").node_id = Some(OTHER_LANE.into());
    let receipt = daemon.submit(&Actor::owner(), request).await;
    let attempt = receipt.expect("submit").result.expect("attestation ref").id;
    let outcome = run_one(daemon, config, StopAt::ManifestDurable).await;
    assert_eq!(outcome.expect("run").expect("claimed").attempt_id, attempt);
    attempt
}

/// Stores `commit` as it is; a BLOB makes every read of the project's verified commits fail.
async fn store_commit(daemon: &AkortDaemon, commit: rusqlite::types::Value) {
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "UPDATE project_docs SET last_verified_commit = ?1 WHERE project_id = ?2",
                    params![commit, PROJECT],
                )
                .map_err(sql_error)
        })
        .await
        .expect("host")
        .expect("store commit");
}

#[tokio::test]
async fn an_unreadable_ledger_settles_nothing_and_recovery_finishes() {
    let root = TempDir::new("docs-unreadable");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    add_doc(&daemon, "owned", &base).await;
    let attempt = verify(&daemon, &base, &head).await;
    store_commit(&daemon, vec![0xff_u8].into()).await;
    run_one(&daemon, &config, StopAt::Settled)
        .await
        .expect_err("the read fails");
    daemon
        .record_verification(LANE, &attempt, true)
        .await
        .expect_err("the read fails here too");
    let other = strand_other_claim(&daemon, &config, &repo, (&base, &head)).await;
    let journal = journal_path(&config, &attempt).expect("journal");

    sweep_orphans(&daemon, &config, daemon.now())
        .await
        .expect("one unreadable project does not end recovery");
    assert_eq!(attestation(&daemon).passed, None);
    assert_eq!(outbox_state(&daemon, &attempt).await, "claimed");
    assert!(journal.exists(), "the kept claim keeps its journal");
    assert_eq!(
        outbox_state(&daemon, &other).await,
        "done",
        "recovery goes on with the claims after it"
    );
    let other_settled = daemon.read(|state| {
        let attestation = state.internal.nodes[OTHER_LANE].attestation.as_ref();
        attestation.is_some_and(|a| a.attempt_id == other && a.passed.is_some())
    });
    assert!(other_settled, "the other claim got its verdict");

    store_commit(&daemon, base.clone().into()).await;
    sweep_orphans(&daemon, &config, daemon.now())
        .await
        .expect("recovery");
    let settled = attestation(&daemon);
    assert_eq!(
        (settled.passed, settled.claim_generation),
        (Some(true), 1),
        "recovery settles the original claim without a rerun"
    );
    assert_eq!(outbox_state(&daemon, &attempt).await, "done");
    assert!(!journal.exists());
    assert_eq!(doc_row(&daemon, "owned").await, stale_since(&base));
    daemon.shutdown();
}

#[tokio::test]
async fn the_head_itself_needs_no_git_and_an_unbound_project_has_no_changes() {
    let root = TempDir::new("docs-no-git");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    add_doc(&daemon, "owned", &head).await;
    let attempt = verify(&daemon, &base, &head).await;
    fs::remove_dir_all(repo.join(".git")).expect("remove .git");
    let docs = read_changes(&daemon, &attempt).await.expect("bound");
    assert_eq!(
        docs.by_commit,
        HashMap::from([(head.clone(), Ok(Vec::new()))])
    );

    daemon
        .host(|tx| {
            tx.sql
                .execute("DELETE FROM project_repo_bindings", [])
                .map_err(sql_error)
                .map(drop)
        })
        .await
        .expect("host")
        .expect("unbind");
    let unbound = verify(&daemon, &base, &head).await;
    assert_eq!(read_changes(&daemon, &unbound).await, None);
    daemon
        .record_verification(LANE, &unbound, true)
        .await
        .expect("an unbound project still settles");
    daemon.shutdown();
}
