use super::*;

#[tokio::test]
async fn reconcile_collects_temp_files_older_than_an_hour() {
    let dir = TempDir::new("gc");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let docs = docs_dir(&root).join("sub");
    std::fs::create_dir_all(&docs).expect("docs");
    let age = |name: &str, minutes: i64| {
        let file = std::fs::File::create(docs.join(name)).expect("temp");
        file.set_modified(SystemTime::from(
            daemon.now() - chrono::Duration::minutes(minutes),
        ))
        .expect("mtime");
    };
    age(".old.md.tmp-1", 61);
    age(".fresh.md.tmp-2", 59);
    reconcile(&daemon).await.expect("reconcile");
    assert_eq!(temp_files(&docs), [".fresh.md.tmp-2"]);
}

#[tokio::test]
async fn external_architecture_docs_are_indexed_read_only() {
    let dir = TempDir::new("external");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let arch = root.join("docs/architecture");
    std::fs::create_dir_all(&arch).expect("arch dir");
    let text = format!(
        "# Storage Model\nHow state is kept.\n## Ledger\npelican {}\n## Projection\nmarmot\n### Undo\nquokka\n",
        "long ".repeat(2_000)
    );
    std::fs::write(arch.join("a.md"), &text).expect("a.md");
    let rebuild = v1::DocsRebuildIndexRequest {
        meta: meta(PROJECT_ATLAS),
    };
    host(&daemon, move |tx| rebuild_index(tx, &rebuild))
        .await
        .expect("rebuild");

    let rel = format!("{EXTERNAL_PREFIX}a.md");
    let row_id = row(&daemon, PROJECT_ATLAS, &rel)
        .await
        .expect("external row")
        .doc_id;
    assert_eq!(row_id, "proj-atlas:arch.a");
    let request = v1::DocsReadRequest {
        target: Some(target(PROJECT_ATLAS)),
        doc_id: "arch.a".into(),
        toc_only: true,
        section: None,
    };
    let read = ledger(&daemon, move |sql| index::read(sql, &request)).await;
    let meta_row = read.meta.expect("meta");
    assert_eq!(meta_row.kind, Some(v1::DocKind::External as i32));
    assert_eq!(
        (meta_row.title.as_str(), meta_row.summary.as_str()),
        ("Storage Model", "How state is kept.")
    );
    assert!(
        meta_row.token_estimate > LEAF_TOKEN_CAP,
        "no token cap on external docs"
    );
    let Some(v1::docs_read_response::Content::Toc(toc)) = read.content else {
        panic!("toc")
    };
    let outline: Vec<_> = toc
        .entries
        .iter()
        .map(|e| (e.heading.as_str(), e.level))
        .collect();
    assert_eq!(
        outline,
        [
            ("Storage Model", 1),
            ("Ledger", 2),
            ("Projection", 2),
            ("Undo", 3)
        ]
    );
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "quokka").await,
        ["arch.a#undo"]
    );
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "pelican").await,
        ["arch.a#ledger"]
    );

    let local = doc_text("arch.a", "domain", "src", "x");
    assert_eq!(
        code(put(&daemon, PROJECT_ATLAS, &rel, &local, 0).await),
        Some(IssueCode::InvalidArgument)
    );
    assert_eq!(
        code(
            put(
                &daemon,
                PROJECT_ATLAS,
                "../../docs/architecture/a.md",
                &local,
                0
            )
            .await
        ),
        Some(IssueCode::InvalidArgument)
    );
    assert_eq!(
        code(put(&daemon, PROJECT_ATLAS, "clash.md", &local, 0).await),
        Some(IssueCode::InvalidArgument),
        "id clash"
    );
    let verify = v1::DocsMarkVerifiedRequest {
        meta: meta(PROJECT_ATLAS),
        doc_id: "arch.a".into(),
        commit: "abcdef1".into(),
    };
    host(&daemon, move |tx| mark_verified(tx, &verify))
        .await
        .expect("verify external");
    assert_eq!(
        std::fs::read(arch.join("a.md")).expect("bytes"),
        text.as_bytes(),
        "external file untouched"
    );
    assert!(temp_files(&arch).is_empty());

    std::fs::write(arch.join("a.md"), text.replace("quokka", "wombat")).expect("edit");
    reconcile(&daemon).await.expect("reconcile edit");
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "wombat").await,
        ["arch.a#undo"]
    );
    let commit = ledger(&daemon, |sql| {
        Ok(sql.query_row(
            "SELECT last_verified_commit FROM project_docs WHERE doc_id = 'proj-atlas:arch.a'",
            [],
            |r| r.get::<_, Option<String>>(0),
        )?)
    })
    .await;
    assert_eq!(
        commit.as_deref(),
        Some("abcdef1"),
        "DB-only verification survives a reindex"
    );
    std::fs::remove_file(arch.join("a.md")).expect("rm");
    reconcile(&daemon).await.expect("reconcile removal");
    assert!(row(&daemon, PROJECT_ATLAS, &rel).await.is_none());
}

#[tokio::test]
async fn reconcile_isolates_a_failing_doc_and_indexes_colliding_slugs() {
    let dir = TempDir::new("isolate");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let docs = docs_dir(&root);
    std::fs::create_dir_all(&docs).expect("docs");
    std::fs::write(
        docs.join("bad.md"),
        doc_text("bad", "domain", "a", "# B\nx\n"),
    )
    .expect("bad");
    std::fs::write(
        docs.join("slugs.md"),
        doc_text(
            "slugs",
            "domain",
            "b",
            "# Foo\na\n# Foo\nb\n# Foo-2\nhyrax\n",
        ),
    )
    .expect("slugs");
    host(&daemon, |tx| {
        tx.sql
            .execute_batch(
                "CREATE TEMP TRIGGER docs_boom BEFORE INSERT ON project_doc_bodies
                     WHEN NEW.doc_id = 'proj-atlas:bad' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .map_err(sql_failed)
    })
    .await
    .expect("trigger");
    reconcile(&daemon)
        .await
        .expect("reconcile never aborts on one doc");
    assert!(row(&daemon, PROJECT_ATLAS, "bad.md").await.is_none());
    let invalid = ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?)).await;
    assert!(invalid["bad.md"].1.contains("boom"), "{invalid:?}");
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "hyrax").await,
        ["slugs#foo-2-2"]
    );

    host(&daemon, |tx| {
        tx.sql
            .execute_batch("DROP TRIGGER temp.docs_boom")
            .map_err(sql_failed)
    })
    .await
    .expect("drop trigger");
    reconcile(&daemon).await.expect("retry");
    assert!(
        row(&daemon, PROJECT_ATLAS, "bad.md").await.is_some(),
        "a SQL failure is retried next pass"
    );
}

#[tokio::test]
async fn reconcile_resolves_moves_with_their_revision() {
    let dir = TempDir::new("move");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let body = doc_text("moved", "domain", "src", "# M\nbeaver\n");
    put(&daemon, PROJECT_ATLAS, "z.md", &body, 0)
        .await
        .expect("z");
    put(
        &daemon,
        PROJECT_ATLAS,
        "z.md",
        &body.replace("beaver", "otter"),
        1,
    )
    .await
    .expect("z2");
    std::fs::rename(docs_dir(&root).join("z.md"), docs_dir(&root).join("a.md")).expect("move");
    reconcile(&daemon).await.expect("reconcile");
    assert!(row(&daemon, PROJECT_ATLAS, "z.md").await.is_none());
    let moved = row(&daemon, PROJECT_ATLAS, "a.md")
        .await
        .expect("destination indexed");
    assert_eq!(
        (moved.doc_id.as_str(), moved.revision),
        ("proj-atlas:moved", 3)
    );
    assert!(
        ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?))
            .await
            .is_empty()
    );
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "otter").await,
        ["moved#m"]
    );
}

#[tokio::test]
async fn deletion_fences_stale_writes_with_and_without_reconcile() {
    let dir = TempDir::new("tombstone");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");

    for (rel, reconcile_first) in [("t.md", true), ("u.md", false)] {
        let body = doc_text(rel.trim_end_matches(".md"), "domain", "src", "# T\none\n");
        let fresh = body.replace("one", "three");
        put(&daemon, PROJECT_ATLAS, rel, &body, 0)
            .await
            .expect("v1");
        put(&daemon, PROJECT_ATLAS, rel, &body.replace("one", "two"), 1)
            .await
            .expect("v2");
        std::fs::remove_file(docs_dir(&root).join(rel)).expect("delete");
        if reconcile_first {
            reconcile(&daemon).await.expect("reconcile");
            assert!(row(&daemon, PROJECT_ATLAS, rel).await.is_none());
        }
        for stale in [0, 1, 2] {
            let err = put(&daemon, PROJECT_ATLAS, rel, &fresh, stale)
                .await
                .expect_err("stale write after delete");
            assert_eq!(
                (err.code(), err.issue().current_revision),
                (Some(IssueCode::RevisionConflict), Some(3)),
                "{rel} @{stale}"
            );
            assert_eq!(
                err.issue().blockers.as_ref().map(|r| r.kind.as_str()),
                Some("next_step")
            );
        }
        assert!(
            !docs_dir(&root).join(rel).exists(),
            "a rejected write never recreates the file"
        );
        assert_eq!(
            put(&daemon, PROJECT_ATLAS, rel, &fresh, 3)
                .await
                .expect("deliberate recreate")
                .revision,
            4
        );
        reconcile(&daemon).await.expect("settled");
        assert_eq!(
            row(&daemon, PROJECT_ATLAS, rel)
                .await
                .expect("row")
                .revision,
            4
        );
    }
}

#[tokio::test]
async fn rebuild_counts_each_doc_once_across_bases() {
    let dir = TempDir::new("rebuild-count");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    put(
        &daemon,
        PROJECT_ATLAS,
        "z.md",
        &doc_text("z", "domain", "src", "# Z\nx\n"),
        0,
    )
    .await
    .expect("local");
    std::fs::create_dir_all(root.join("docs/architecture")).expect("arch");
    std::fs::write(root.join("docs/architecture/a.md"), "# A\n## One\nx\n").expect("external");
    for _ in 0..2 {
        let rebuild = v1::DocsRebuildIndexRequest {
            meta: meta(PROJECT_ATLAS),
        };
        let receipt = host(&daemon, move |tx| rebuild_index(tx, &rebuild))
            .await
            .expect("rebuild");
        assert_eq!(receipt.revision, 2);
    }
}

#[tokio::test]
async fn sql_failure_retry_keeps_external_verified_commit() {
    let dir = TempDir::new("retry-commit");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let arch = root.join("docs/architecture");
    std::fs::create_dir_all(&arch).expect("arch");
    std::fs::write(arch.join("a.md"), "# A\n## One\nlynx\n").expect("a");
    reconcile(&daemon).await.expect("index");
    let verify = v1::DocsMarkVerifiedRequest {
        meta: meta(PROJECT_ATLAS),
        doc_id: "arch.a".into(),
        commit: "abcdef1".into(),
    };
    host(&daemon, move |tx| mark_verified(tx, &verify))
        .await
        .expect("verify");
    std::fs::write(arch.join("a.md"), "# A\n## One\nmink\n").expect("edit");
    host(&daemon, |tx| {
        tx.sql
            .execute_batch(
                "CREATE TEMP TRIGGER docs_boom BEFORE INSERT ON project_doc_bodies
                     WHEN NEW.doc_id = 'proj-atlas:arch.a' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .map_err(sql_failed)
    })
    .await
    .expect("trigger");
    reconcile(&daemon).await.expect("failing pass");
    host(&daemon, |tx| {
        tx.sql
            .execute_batch("DROP TRIGGER temp.docs_boom")
            .map_err(sql_failed)
    })
    .await
    .expect("drop trigger");
    reconcile(&daemon).await.expect("retry");
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "mink").await,
        ["arch.a#one"]
    );
    let commit = ledger(&daemon, |sql| {
        Ok(sql.query_row(
            "SELECT last_verified_commit FROM project_docs WHERE doc_id = 'proj-atlas:arch.a'",
            [],
            |r| r.get::<_, Option<String>>(0),
        )?)
    })
    .await;
    assert_eq!(commit.as_deref(), Some("abcdef1"));
}

#[tokio::test]
async fn reverting_to_indexed_bytes_clears_a_stale_invalid_marker() {
    let dir = TempDir::new("revert-invalid");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let arch = root.join("docs/architecture");
    std::fs::create_dir_all(&arch).expect("arch");
    std::fs::write(arch.join("a.md"), "# A\n## One\nlynx\n").expect("a");
    reconcile(&daemon).await.expect("index");
    std::fs::write(arch.join("a.md"), "# A\n## One\nmink\n").expect("edit");
    host(&daemon, |tx| {
        tx.sql
            .execute_batch(
                "CREATE TEMP TRIGGER docs_boom BEFORE INSERT ON project_doc_bodies
                     WHEN NEW.doc_id = 'proj-atlas:arch.a' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .map_err(sql_failed)
    })
    .await
    .expect("trigger");
    reconcile(&daemon).await.expect("failing pass");
    let marked = ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?)).await;
    assert_eq!(marked.len(), 1, "failed reindex leaves a marker");
    host(&daemon, |tx| {
        tx.sql
            .execute_batch("DROP TRIGGER temp.docs_boom")
            .map_err(sql_failed)
    })
    .await
    .expect("drop trigger");
    std::fs::write(arch.join("a.md"), "# A\n## One\nlynx\n").expect("revert");
    reconcile(&daemon).await.expect("retry");
    let marked = ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?)).await;
    assert!(marked.is_empty(), "{marked:?}");
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "lynx").await,
        ["arch.a#one"]
    );
}
