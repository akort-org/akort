use super::*;

#[tokio::test]
async fn unbound_project_is_gate_blocked_and_bind_validates_root() {
    let dir = TempDir::new("bind");
    let daemon = open(&dir);
    let err = put(
        &daemon,
        PROJECT_ATLAS,
        "a.md",
        &doc_text("a", "domain", "src", "x"),
        0,
    )
    .await
    .expect_err("unbound");
    assert_eq!(err.code(), Some(IssueCode::GateBlocked));
    assert_eq!(
        err.issue().blockers.as_ref().map(|r| r.id.as_str()),
        Some("owner must bind repo")
    );

    let plain = dir.0.join("plain");
    std::fs::create_dir_all(&plain).expect("plain");
    assert_eq!(
        code(bind(&daemon, PROJECT_ATLAS, &plain).await),
        Some(IssueCode::InvalidArgument)
    );
    let root = repo(&dir, "repo");
    assert_eq!(
        code(bind(&daemon, PROJECT_ATLAS, Path::new("relative/repo")).await),
        Some(IssueCode::InvalidArgument)
    );
    assert_eq!(
        code(bind(&daemon, "proj-missing", &root).await),
        Some(IssueCode::NotFound)
    );
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
}

#[tokio::test]
async fn path_escapes_are_rejected() {
    let dir = TempDir::new("escape");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let body = doc_text("a", "domain", "src", "x");
    for rel in [
        "../a.md",
        "/abs.md",
        "a/../b.md",
        "./a.md",
        "a.txt",
        ".hidden.md",
        "a//b.md",
        "",
    ] {
        assert_eq!(
            code(put(&daemon, PROJECT_ATLAS, rel, &body, 0).await),
            Some(IssueCode::InvalidArgument),
            "{rel:?}"
        );
    }
    #[cfg(unix)]
    {
        let outside = dir.0.join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::create_dir_all(docs_dir(&root)).expect("docs dir");
        symlink(&outside, &docs_dir(&root).join("linkdir"));
        symlink(&outside.join("t.md"), &docs_dir(&root).join("file.md"));
        assert_eq!(
            code(put(&daemon, PROJECT_ATLAS, "linkdir/a.md", &body, 0).await),
            Some(IssueCode::InvalidArgument)
        );
        assert_eq!(
            code(put(&daemon, PROJECT_ATLAS, "file.md", &body, 0).await),
            Some(IssueCode::InvalidArgument)
        );
        assert_eq!(
            std::fs::read_dir(&outside).expect("outside").count(),
            0,
            "nothing written outside"
        );

        let root2 = repo(&dir, "repo2");
        symlink(&outside, &root2.join(".akort"));
        bind(&daemon, PROJECT_BEACON, &root2)
            .await
            .expect("bind beacon");
        assert_eq!(
            code(put(&daemon, PROJECT_BEACON, "a.md", &body, 0).await),
            Some(IssueCode::InvalidArgument)
        );
        assert_eq!(std::fs::read_dir(&outside).expect("outside").count(), 0);
        assert!(row(&daemon, PROJECT_ATLAS, "file.md").await.is_none());
    }
}

#[tokio::test]
async fn upsert_writes_atomically_indexes_and_cas() {
    let dir = TempDir::new("upsert");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let v1_body = doc_text(
        "arch",
        "domain",
        "src/",
        "# Arch\nthe flux capacitor\n## Ports\nzebra ports\n",
    );
    let receipt = put(&daemon, PROJECT_ATLAS, "sub/arch.md", &v1_body, 0)
        .await
        .expect("create");
    assert_eq!(receipt.revision, 1);
    assert_eq!(receipt.result.as_ref().map(|r| r.id.as_str()), Some("arch"));
    let file = docs_dir(&root).join("sub/arch.md");
    assert_eq!(std::fs::read_to_string(&file).expect("file"), v1_body);
    assert!(temp_files(&docs_dir(&root).join("sub")).is_empty());
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "zebra").await,
        ["arch#ports"]
    );

    assert_eq!(
        code(put(&daemon, PROJECT_ATLAS, "sub/arch.md", &v1_body, 0).await),
        Some(IssueCode::RevisionConflict)
    );
    let v2_body = v1_body.replace("zebra", "okapi");
    assert_eq!(
        put(&daemon, PROJECT_ATLAS, "sub/arch.md", &v2_body, 1)
            .await
            .expect("update")
            .revision,
        2
    );
    assert!(search_ids(&daemon, PROJECT_ATLAS, "zebra").await.is_empty());
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "okapi").await,
        ["arch#ports"]
    );
    let dup = doc_text("arch", "domain", "src", "x");
    assert_eq!(
        code(put(&daemon, PROJECT_ATLAS, "other.md", &dup, 0).await),
        Some(IssueCode::InvalidArgument)
    );

    std::fs::write(&file, v1_body.replace("zebra", "hand edit")).expect("disk edit");
    assert_eq!(
        code(put(&daemon, PROJECT_ATLAS, "sub/arch.md", &v1_body, 2).await),
        Some(IssueCode::RevisionConflict),
        "an unreconciled disk edit is never clobbered"
    );

    let mut holds = Vec::new();
    for i in 0..20u64 {
        let fill = if i % 2 == 0 { "y" } else { "z" };
        let body = doc_text(
            "hold",
            "overview",
            "src",
            &format!("# H\n{}\n", fill.repeat(60_000)),
        );
        let request = v1::DocsUpsertRequest {
            meta: meta(PROJECT_ATLAS),
            rel_path: "hold.md".into(),
            body: body.into_bytes(),
            expected_revision: i,
        };
        let held = host(&daemon, move |tx| {
            let start = Instant::now();
            upsert(tx, &request).map(|_| start.elapsed())
        })
        .await
        .expect("hold upsert");
        holds.push(held);
    }
    holds.sort();
    eprintln!(
        "upsert writer hold (60 KiB + fsync): p50 {:?} max {:?}",
        holds[10], holds[19]
    );
}

#[tokio::test]
async fn crash_after_rename_reconciles_disk_wins() {
    let dir = TempDir::new("crash");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let old = doc_text("a", "domain", "src", "# A\nwalrus\n");
    put(&daemon, PROJECT_ATLAS, "a.md", &old, 0)
        .await
        .expect("v1");
    put(
        &daemon,
        PROJECT_ATLAS,
        "b.md",
        &doc_text("b", "domain", "lib", "# B\nheron\n"),
        0,
    )
    .await
    .expect("b");

    // Window 1: the rename landed, then the commit failed (decide rolled back after the file write).
    let new = old.replace("walrus", "narwhal");
    let request = v1::DocsUpsertRequest {
        meta: meta(PROJECT_ATLAS),
        rel_path: "a.md".into(),
        body: new.clone().into_bytes(),
        expected_revision: 1,
    };
    let rolled = host(&daemon, move |tx| {
        upsert(tx, &request)?;
        Err::<(), _>(issue(IssueCode::Unsupported))
    })
    .await;
    assert!(rolled.is_err());
    assert_eq!(
        std::fs::read_to_string(docs_dir(&root).join("a.md")).expect("a"),
        new
    );
    assert_eq!(
        row(&daemon, PROJECT_ATLAS, "a.md")
            .await
            .expect("row")
            .revision,
        1
    );
    assert_eq!(search_ids(&daemon, PROJECT_ATLAS, "walrus").await, ["a#a"]);

    // Window 2: a crash between rename and commit, plus files added, broken and deleted behind the index.
    std::fs::write(docs_dir(&root).join("b.md"), "no frontmatter").expect("break b");
    std::fs::write(
        docs_dir(&root).join("c.md"),
        doc_text("c", "runbook", "ops", "# C\nibis\n"),
    )
    .expect("c");

    reconcile(&daemon).await.expect("reconcile");
    let a = row(&daemon, PROJECT_ATLAS, "a.md").await.expect("a row");
    assert_eq!(
        (a.revision, a.sha256.as_str()),
        (2, sha256_hex(new.as_bytes()).as_str())
    );
    assert!(
        search_ids(&daemon, PROJECT_ATLAS, "walrus")
            .await
            .is_empty()
    );
    assert_eq!(search_ids(&daemon, PROJECT_ATLAS, "narwhal").await, ["a#a"]);
    assert!(
        row(&daemon, PROJECT_ATLAS, "b.md").await.is_none(),
        "invalid disk doc is dropped"
    );
    assert!(search_ids(&daemon, PROJECT_ATLAS, "heron").await.is_empty());
    let invalid = ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?)).await;
    assert!(invalid["b.md"].1.contains("frontmatter"), "{invalid:?}");
    assert_eq!(
        row(&daemon, PROJECT_ATLAS, "c.md")
            .await
            .expect("c")
            .revision,
        1
    );

    reconcile(&daemon).await.expect("idempotent");
    assert_eq!(
        row(&daemon, PROJECT_ATLAS, "a.md")
            .await
            .expect("a")
            .revision,
        2
    );

    std::fs::remove_file(docs_dir(&root).join("c.md")).expect("rm c");
    std::fs::remove_file(docs_dir(&root).join("b.md")).expect("rm b");
    reconcile(&daemon).await.expect("removal");
    assert!(row(&daemon, PROJECT_ATLAS, "c.md").await.is_none());
    assert!(
        ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn retried_upsert_after_commit_failure_completes() {
    let dir = TempDir::new("retry");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let old = doc_text("a", "domain", "src", "# A\nwalrus\n");
    put(&daemon, PROJECT_ATLAS, "a.md", &old, 0)
        .await
        .expect("v1");
    let new = old.replace("walrus", "narwhal");
    let request = v1::DocsUpsertRequest {
        meta: meta(PROJECT_ATLAS),
        rel_path: "a.md".into(),
        body: new.clone().into_bytes(),
        expected_revision: 1,
    };
    let _ = host(&daemon, move |tx| {
        upsert(tx, &request)?;
        Err::<(), _>(issue(IssueCode::Unsupported))
    })
    .await;
    assert_eq!(
        put(&daemon, PROJECT_ATLAS, "a.md", &new, 1)
            .await
            .expect("retry")
            .revision,
        2
    );
    assert_eq!(search_ids(&daemon, PROJECT_ATLAS, "narwhal").await, ["a#a"]);
}

#[tokio::test]
async fn doc_ids_are_project_qualified() {
    let dir = TempDir::new("qualify");
    let daemon = open(&dir);
    let (atlas, beacon) = (repo(&dir, "atlas"), repo(&dir, "beacon"));
    bind(&daemon, PROJECT_ATLAS, &atlas)
        .await
        .expect("bind atlas");
    bind(&daemon, PROJECT_BEACON, &beacon)
        .await
        .expect("bind beacon");
    put(
        &daemon,
        PROJECT_ATLAS,
        "arch.md",
        &doc_text("arch", "domain", "src", "# Arch\nalpaca\n"),
        0,
    )
    .await
    .expect("atlas");
    put(
        &daemon,
        PROJECT_BEACON,
        "arch.md",
        &doc_text("arch", "domain", "src", "# Arch\nbison\n"),
        0,
    )
    .await
    .expect("beacon");
    let ids = ledger(&daemon, |sql| {
        let mut stmt = sql.prepare("SELECT doc_id FROM project_docs ORDER BY doc_id")?;
        Ok(stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?)
    })
    .await;
    assert_eq!(ids, ["proj-atlas:arch", "proj-beacon:arch"]);
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "bison").await,
        Vec::<String>::new()
    );
    assert_eq!(
        search_ids(&daemon, PROJECT_BEACON, "bison").await,
        ["arch#arch"]
    );
    let read = |project: &'static str| {
        let request = v1::DocsReadRequest {
            target: Some(target(project)),
            doc_id: "arch".into(),
            ..Default::default()
        };
        move |sql: &Connection| index::read(sql, &request)
    };
    let atlas_doc = ledger(&daemon, read(PROJECT_ATLAS)).await;
    assert_eq!(atlas_doc.meta.as_ref().map(|m| m.id.as_str()), Some("arch"));
    assert!(
        matches!(atlas_doc.content, Some(v1::docs_read_response::Content::Body(b)) if b.contains("alpaca"))
    );
    let index_rows = ledger(&daemon, |sql| {
        index::index(
            sql,
            &v1::DocsIndexRequest {
                window: Some(v1::Window {
                    target: Some(target(PROJECT_BEACON)),
                    ..Default::default()
                }),
                kind: None,
            },
        )
    })
    .await
    .rows;
    assert_eq!(index_rows.len(), 1);
    assert_eq!(index_rows[0].owns_paths, ["src"]);
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_parent_binds_canonical_root_and_later_ancestor_swap_is_refused() {
    let dir = TempDir::new("ancestor");
    let daemon = open(&dir);
    let real = dir.0.join("anc-real");
    std::fs::create_dir_all(&real).expect("anc");
    let link = dir.0.join("anc");
    symlink(&real, &link);
    let repo_in_real = real.join("repo");
    std::fs::create_dir_all(repo_in_real.join(".git")).expect("repo");
    let canonical = std::fs::canonicalize(&repo_in_real).expect("canonical");
    for requested in [link.join("repo"), link.join("repo/../repo/")] {
        bind(&daemon, PROJECT_ATLAS, &requested)
            .await
            .expect("a root under a symlinked parent binds");
        let stored = daemon
            .query_ledger(|sql| Ok(bound_root(sql, PROJECT_ATLAS)?))
            .await
            .expect("binding");
        assert_eq!(stored.as_deref(), Some(canonical.as_path()));
    }
    let plain = real.join("plain");
    std::fs::create_dir_all(&plain).expect("plain");
    assert_eq!(
        code(bind(&daemon, PROJECT_ATLAS, &link.join("plain")).await),
        Some(IssueCode::InvalidArgument),
        "the canonical target still needs .git"
    );

    let anc = dir.0.join("anc2");
    let root = anc.join("repo");
    std::fs::create_dir_all(root.join(".git")).expect("bound repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let evil_docs = dir.0.join("evil/repo/.akort/docs");
    std::fs::create_dir_all(&evil_docs).expect("evil docs");
    std::fs::create_dir_all(dir.0.join("evil/repo/.git")).expect("evil git");
    let victim = evil_docs.join(".victim.md.tmp-1");
    std::fs::File::create(&victim)
        .and_then(|f| f.set_modified(SystemTime::from(daemon.now() - chrono::Duration::hours(3))))
        .expect("victim");
    std::fs::rename(&anc, dir.0.join("anc2-real")).expect("move ancestor");
    symlink(&dir.0.join("evil"), &anc);
    reconcile(&daemon).await.expect("reconcile");
    assert!(
        victim.exists(),
        "GC never unlinks through a swapped ancestor"
    );
    let body = doc_text("a", "domain", "src", "x");
    assert_eq!(
        code(put(&daemon, PROJECT_ATLAS, "a.md", &body, 0).await),
        Some(IssueCode::InvalidArgument)
    );
    assert!(!evil_docs.join("a.md").exists());
}
