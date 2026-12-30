use akort_daemon_plan_engine::pr_sync::test_support::sha256_prefixed;

use super::*;

fn changed(path: &str, bodies: &[&str]) -> ForgeChangedFile {
    ForgeChangedFile {
        path: path.to_owned(),
        old_path: None,
        change_kind: v1::FileChangeKind::Modified,
        additions: 1,
        deletions: 0,
        hunks: bodies
            .iter()
            .map(|body| ForgeHunk {
                old_start: 1,
                old_lines: 1,
                new_start: 1,
                new_lines: 2,
                body: (*body).to_owned(),
            })
            .collect(),
    }
}

async fn projection(daemon: &AkortDaemon) -> (i64, i64, Vec<String>) {
    daemon
        .query_ledger(|sql| {
            let files: i64 =
                sql.query_row("SELECT COUNT(*) FROM pr_changes WHERE pr_id = ?1", [PR], |r| r.get(0))?;
            let hunks: i64 =
                sql.query_row("SELECT COUNT(*) FROM pr_hunks WHERE pr_id = ?1", [PR], |r| r.get(0))?;
            let mut stmt = sql.prepare(
                "SELECT body_ref_id FROM pr_hunks WHERE pr_id = ?1 AND body_ref_id != '' ORDER BY hunk_id",
            )?;
            let refs = stmt
                .query_map([PR], |r| r.get(0))?
                .collect::<Result<Vec<String>, _>>()?;
            Ok((files, hunks, refs))
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn pr_files_project_once_and_clear_with_their_bodies() {
    let (_s, daemon, _vault) = seeded("pr-files").await;
    edit(&daemon, |tx| {
        let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
        pr.watched = true;
        tx.put(pr);
    })
    .await;
    let files = vec![
        changed("src/b.rs", &["@@ -1 +1,2 @@\n x\n+y\n", ""]),
        changed("src/a.rs", &[]),
    ];
    let observed = ForgePr {
        state: ForgePrState::Open,
        head_sha: HEAD.to_owned(),
        checks: Ok(Vec::new()),
    };
    observe_with_files(&daemon, PR, &observed, Some(&files))
        .await
        .unwrap();
    let (count, hunks, refs) = projection(&daemon).await;
    assert_eq!((count, hunks, refs.len()), (2, 2, 1));
    let artifact = refs[0].clone();
    let revision = |daemon: &AkortDaemon, id: String| {
        daemon.read(move |s| {
            s.get::<v1::Artifact>(&id)
                .and_then(|a| a.r#ref.clone())
                .map(|r| r.revision)
        })
    };
    assert_eq!(revision(&daemon, artifact.clone()), Some(1));

    observe_with_files(&daemon, PR, &observed, Some(&files))
        .await
        .unwrap();
    assert_eq!(
        revision(&daemon, artifact.clone()),
        Some(1),
        "an unchanged listing writes nothing"
    );

    let edited = vec![changed("src/b.rs", &["@@ -1 +1,2 @@\n x\n+z\n"])];
    observe_with_files(&daemon, PR, &observed, Some(&edited))
        .await
        .unwrap();
    assert_eq!(projection(&daemon).await, (1, 1, vec![artifact.clone()]));
    assert_eq!(
        revision(&daemon, artifact.clone()),
        Some(2),
        "a changed body is rewritten"
    );

    edit(&daemon, |tx| clear_pr_files(tx, PR).unwrap()).await;
    assert_eq!(projection(&daemon).await, (0, 0, Vec::new()));
    assert_eq!(revision(&daemon, artifact.clone()), None);
    let chunk = format!("{artifact}/0");
    assert!(daemon.read(move |s| s.get::<v1::Chunk>(&chunk).is_none()));
}

#[tokio::test]
async fn clearing_pr_files_keeps_referenced_and_foreign_artifacts() {
    let (_s, daemon, _vault) = seeded("pr-files-shared").await;
    edit(&daemon, |tx| {
        let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
        pr.watched = true;
        tx.put(pr);
    })
    .await;
    let files = vec![changed("src/b.rs", &["@@ -1 +1,2 @@\n x\n+y\n"])];
    let observed = ForgePr {
        state: ForgePrState::Open,
        head_sha: HEAD.to_owned(),
        checks: Ok(Vec::new()),
    };
    observe_with_files(&daemon, PR, &observed, Some(&files))
        .await
        .unwrap();
    let artifact = projection(&daemon).await.2[0].clone();
    let attached = artifact.clone();
    edit(&daemon, move |tx| {
        tx.sql
            .execute(
                "INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes, sha256, created_at_ms)
                     VALUES ('item-1', 0, ?1, 'text/x-diff', 1, ?2, 0)",
                params![attached, "0".repeat(64)],
            )
            .unwrap();
        clear_pr_files(tx, PR).unwrap();
    })
    .await;
    let kept = artifact.clone();
    assert!(
        daemon.read(move |s| s.get::<v1::Artifact>(&kept).is_some()),
        "a transcript-attached hunk body survives the clear"
    );
    observe_with_files(&daemon, PR, &observed, Some(&files))
        .await
        .unwrap();
    let rev = artifact.clone();
    assert_eq!(
        daemon.read(move |s| s
            .get::<v1::Artifact>(&rev)
            .and_then(|a| a.r#ref.clone())
            .map(|r| r.revision)),
        Some(2),
        "re-projecting a kept body advances its revision"
    );

    let foreign = "foreign-diff".to_owned();
    let minted = foreign.clone();
    edit(&daemon, move |tx| {
        tx.put(v1::Artifact {
            r#ref: Some(tx.make_ref("artifacts", &minted, 1)),
            source_revision: String::new(),
            digest: sha256_prefixed(b"x"),
            media_type: "text/x-diff".to_owned(),
            size_bytes: 1,
            author_id: "host".to_owned(),
        });
    })
    .await;
    let pointed = foreign.clone();
    edit(&daemon, move |tx| {
        tx.sql
            .execute(
                "UPDATE pr_hunks SET body_ref_id = ?2 WHERE pr_id = ?1",
                params![PR, pointed],
            )
            .unwrap();
        clear_pr_files(tx, PR).unwrap();
    })
    .await;
    assert!(
        daemon.read(move |s| s.get::<v1::Artifact>(&foreign).is_some()),
        "an artifact pr_sync did not mint is never deleted"
    );
}
