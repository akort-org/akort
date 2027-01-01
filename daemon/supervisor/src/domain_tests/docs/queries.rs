use super::*;
use crate::bound::doc_changes::doc_changes;
use crate::daemon::Actor;
use crate::fixture::ids::{ENV_LOCAL, MISSION_LIVE};

const LANE: &str = "lane-docs";

async fn add_lane(daemon: &AkortDaemon) {
    let lane = v1::PlanNode {
        id: LANE.into(),
        kind: Some(v1::PlanNodeKind::Lane as i32),
        ..Default::default()
    };
    daemon
        .plan_add_node(MISSION_LIVE, "atlas-app", lane)
        .await
        .expect("lane");
}

/// Starts a check of `LANE` at `head` and returns its attempt.
async fn verify_lane(daemon: &AkortDaemon, base: &str, head: &str) -> String {
    let request = v1::PlanVerifyLaneRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            target: Some(v1::Target {
                environment_id: ENV_LOCAL.into(),
                node_id: Some(LANE.into()),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: Actor::owner().device,
        }),
        baseline_ref: Some(v1::Ref {
            kind: "baselines".into(),
            id: base.into(),
            ..Default::default()
        }),
        head_sha: head.into(),
    };
    let receipt = daemon
        .submit(&Actor::owner(), request)
        .await
        .expect("submit");
    assert!(receipt.issue.is_none(), "{receipt:?}");
    receipt.result.expect("attestation ref").id
}

#[tokio::test]
async fn for_files_truncates_at_32_with_invariants_first() {
    let dir = TempDir::new("for-files");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    for i in 0..40 {
        let kind = if i == 39 { "invariant" } else { "domain" };
        put(
            &daemon,
            PROJECT_ATLAS,
            &format!("d{i:02}.md"),
            &doc_text(&format!("d{i:02}"), kind, "crates/core", "x"),
            0,
        )
        .await
        .expect("doc");
    }
    put(
        &daemon,
        PROJECT_ATLAS,
        "other.md",
        &doc_text("other", "domain", "crates/core-extra", "x"),
        0,
    )
    .await
    .expect("sibling prefix");
    let request = |paths: Vec<&str>| v1::DocsForFilesRequest {
        target: Some(target(PROJECT_ATLAS)),
        paths: paths.into_iter().map(str::to_owned).collect(),
    };
    let wide = request(vec!["crates/core/src/lib.rs"]);
    let hits = ledger(&daemon, move |sql| index::for_files(sql, &wide)).await;
    assert_eq!(hits.rows.len(), 32);
    assert!(hits.truncated);
    assert_eq!(hits.rows[0].id, "d39");
    assert!(
        hits.rows.iter().all(|m| m.id != "other"),
        "crates/core must not match crates/core-extra"
    );
    let narrow = request(vec!["crates/core-extra/a.rs", "README.md"]);
    let hits = ledger(&daemon, move |sql| index::for_files(sql, &narrow)).await;
    assert_eq!((hits.rows.len(), hits.truncated), (1, false));
}

#[tokio::test]
async fn search_sanitizes_and_orders_by_bm25() {
    let dir = TempDir::new("search");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let filler = "lorem ipsum dolor sit amet ".repeat(40);
    put(
        &daemon,
        PROJECT_ATLAS,
        "weak.md",
        &doc_text(
            "weak",
            "domain",
            "a",
            &format!("# Misc\n{filler} lease {filler}\n"),
        ),
        0,
    )
    .await
    .expect("weak");
    put(
        &daemon,
        PROJECT_ATLAS,
        "strong.md",
        &doc_text("strong", "domain", "b", "# Lease renewal\nlease lease\n"),
        0,
    )
    .await
    .expect("strong");
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "lease").await,
        ["strong#lease-renewal", "weak#misc"]
    );
    for nasty in [
        "\"",
        "lease\"",
        "lease OR",
        "NOT lease",
        "heading:lease",
        "lease*",
        ")(",
        "NEAR(lease",
        "^lease",
        "",
    ] {
        let _ = search_ids(&daemon, PROJECT_ATLAS, nasty).await;
    }
    assert_eq!(
        search_ids(&daemon, PROJECT_ATLAS, "renewal lease").await,
        ["strong#lease-renewal"]
    );
}

#[tokio::test]
async fn read_returns_body_up_to_1200_tokens_then_toc() {
    let dir = TempDir::new("read");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let body_of = |len: usize| {
        let head = "# Top\n";
        format!(
            "{head}{}\n## Sub\nsmall\n",
            "x".repeat(len - head.len() - "\n## Sub\nsmall\n".len())
        )
    };
    put(
        &daemon,
        PROJECT_ATLAS,
        "at.md",
        &doc_text("at", "domain", "a", &body_of(4800)),
        0,
    )
    .await
    .expect("at");
    put(
        &daemon,
        PROJECT_ATLAS,
        "over.md",
        &doc_text("over", "domain", "a", &body_of(4804)),
        0,
    )
    .await
    .expect("over");
    let read = |id: &str, section: Option<&str>| {
        let request = v1::DocsReadRequest {
            target: Some(target(PROJECT_ATLAS)),
            doc_id: id.into(),
            toc_only: false,
            section: section.map(str::to_owned),
        };
        move |sql: &Connection| index::read(sql, &request)
    };
    let at_cap = ledger(&daemon, read("at", None)).await;
    assert_eq!(at_cap.meta.as_ref().map(|m| m.token_estimate), Some(1200));
    assert!(
        matches!(at_cap.content, Some(v1::docs_read_response::Content::Body(ref b)) if b.len() == 4800)
    );
    let over = ledger(&daemon, read("over", None)).await;
    let Some(v1::docs_read_response::Content::Toc(toc)) = over.content else {
        panic!("toc")
    };
    let outline: Vec<_> = toc
        .entries
        .iter()
        .map(|e| (e.heading.as_str(), e.level))
        .collect();
    assert_eq!(outline, [("Top", 1), ("Sub", 2)]);
    let sub = ledger(&daemon, read("over", Some("sub"))).await;
    assert!(
        matches!(sub.content, Some(v1::docs_read_response::Content::Body(ref b)) if b == "## Sub\nsmall\n")
    );
}

#[tokio::test]
async fn staleness_diffs_owned_paths_against_verified_commit() {
    let dir = TempDir::new("stale");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    std::fs::create_dir_all(root.join("src")).expect("src");
    std::fs::create_dir_all(root.join("lib")).expect("lib");
    std::fs::write(root.join("src/a.rs"), "1").expect("a");
    std::fs::write(root.join("lib/b.rs"), "1").expect("b");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "c1"]);
    let c1 = git(&root, &["rev-parse", "HEAD"]);
    std::fs::write(root.join("src/a.rs"), "2").expect("a2");
    git(&root, &["commit", "-qam", "c2"]);
    let c2 = git(&root, &["rev-parse", "HEAD"]);

    add_lane(&daemon).await;
    let project = daemon
        .read(|state| {
            let mission = &state.internal.nodes.get(NODE_MAP_VIEW)?.mission_id;
            state
                .get::<v1::Mission>(mission)
                .map(|m| m.project_id.clone())
        })
        .expect("lane project");
    bind(&daemon, &project, &root).await.expect("bind");
    let verified = |id: &str, owns: &str| {
        doc_text(id, "domain", owns, "# D\nx\n").replace(
            "last_verified_commit: ",
            &format!("last_verified_commit: {c1}"),
        )
    };
    put(&daemon, &project, "src.md", &verified("src-doc", "src"), 0)
        .await
        .expect("src doc");
    put(&daemon, &project, "lib.md", &verified("lib-doc", "lib"), 0)
        .await
        .expect("lib doc");

    let attempt = verify_lane(&daemon, &c1, &c2).await;
    daemon
        .record_verification(LANE, &attempt, true)
        .await
        .expect("advance");
    let list = |p: String| {
        move |sql: &Connection| {
            index::list_stale(
                sql,
                &v1::DocsListStaleRequest {
                    window: Some(v1::Window {
                        target: Some(target(&p)),
                        ..Default::default()
                    }),
                },
            )
        }
    };
    let stale_rows = ledger(&daemon, list(project.clone())).await.rows;
    assert_eq!(stale_rows.len(), 1);
    assert_eq!(
        (
            stale_rows[0].id.as_str(),
            stale_rows[0].stale_files.as_slice()
        ),
        ("src-doc", ["src/a.rs".to_owned()].as_slice())
    );

    let request = v1::DocsMarkVerifiedRequest {
        meta: meta(&project),
        doc_id: "src-doc".into(),
        commit: c2.clone(),
    };
    host(&daemon, move |tx| mark_verified(tx, &request))
        .await
        .expect("mark verified");
    assert!(ledger(&daemon, list(project.clone())).await.rows.is_empty());
    let attempt = verify_lane(&daemon, &c1, &c2).await;
    daemon
        .record_verification(LANE, &attempt, true)
        .await
        .expect("advance again");
    assert!(ledger(&daemon, list(project.clone())).await.rows.is_empty());
}

#[tokio::test]
async fn mark_verified_reindexes_disk_edits_first() {
    let dir = TempDir::new("verify");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let body = doc_text("a", "domain", "src", "# A\nwalrus\n");
    put(&daemon, PROJECT_ATLAS, "a.md", &body, 0)
        .await
        .expect("put");
    std::fs::write(
        docs_dir(&root).join("a.md"),
        body.replace("walrus", "narwhal"),
    )
    .expect("edit");
    let request = v1::DocsMarkVerifiedRequest {
        meta: meta(PROJECT_ATLAS),
        doc_id: "a".into(),
        commit: "abcdef1".into(),
    };
    let receipt = host(&daemon, move |tx| mark_verified(tx, &request))
        .await
        .expect("verify");
    assert_eq!(receipt.revision, 2);
    assert_eq!(search_ids(&daemon, PROJECT_ATLAS, "narwhal").await, ["a#a"]);
}

#[tokio::test]
async fn for_files_rejects_over_limit_input() {
    let dir = TempDir::new("limits");
    let daemon = open(&dir);
    let request = v1::DocsForFilesRequest {
        target: Some(target(PROJECT_ATLAS)),
        paths: vec!["a/".repeat(40)],
    };
    let err = daemon
        .query_ledger(move |sql| index::for_files(sql, &request))
        .await
        .expect_err("deep path");
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    assert!(err.message().contains("INVALID_ARGUMENT"), "{err:?}");
}

#[tokio::test]
async fn staleness_counts_renamed_owned_paths() {
    let dir = TempDir::new("rename");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    std::fs::create_dir_all(root.join("src")).expect("src");
    std::fs::write(
        root.join("src/a.rs"),
        "fn main() { println!(\"long enough to be a rename\"); }\n",
    )
    .expect("a");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "c1"]);
    let c1 = git(&root, &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(root.join("moved")).expect("moved");
    git(&root, &["mv", "src/a.rs", "moved/a.rs"]);
    git(&root, &["commit", "-qm", "c2"]);
    let c2 = git(&root, &["rev-parse", "HEAD"]);
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    let body = doc_text("src-doc", "domain", "src", "# D\nx\n").replace(
        "last_verified_commit: ",
        &format!("last_verified_commit: {c1}"),
    );
    put(&daemon, PROJECT_ATLAS, "src.md", &body, 0)
        .await
        .expect("doc");
    add_lane(&daemon).await;
    let attempt = verify_lane(&daemon, &c1, &c2).await;
    let changes = doc_changes(&daemon, LANE, &attempt)
        .await
        .expect("read")
        .expect("bound");
    let stale = host(&daemon, move |tx| {
        refresh_stale(tx.sql, &changes).map_err(sql_failed)
    })
    .await
    .expect("refresh");
    assert_eq!(stale, 1, "a rename out of an owned path marks it stale");
}

/// Deterministic work budget (no wall clock) for `ForFiles`: N=257 prefix probes over 300 docs at <=64 VM steps/item = 35,648 max (actual ~10k); an O(docs*prefixes) scan exceeds it.
#[tokio::test]
async fn budgets_at_target_scale() {
    let dir = TempDir::new("scale");
    let daemon = open(&dir);
    let root = repo(&dir, "repo");
    bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    host(&daemon, |tx| {
        for d in 0..300 {
            let mut body = String::new();
            for s in 0..8 {
                body.push_str(&format!("## Section {s} of {d}\nword{d} topic{s} shared text about leases and locks {}\n", "filler ".repeat(60)));
            }
            let text = doc_text(&format!("d{d}"), "domain", &format!("crates/c{}/src", d % 50), &body);
            let doc = validate_doc(text.as_bytes()).expect("valid");
            write_index(tx.sql, PROJECT_ATLAS, &format!("d{d}.md"), &doc, 1).map_err(sql_failed)?;
        }
        Ok(())
    })
    .await
    .expect("seed");
    let sections = ledger(&daemon, |sql| {
        Ok(
            sql.query_row("SELECT COUNT(*) FROM project_docs_fts", [], |r| {
                r.get::<_, i64>(0)
            })?,
        )
    })
    .await;
    assert_eq!(sections, 2400);
    let mut search_times = Vec::new();
    for i in 0..40 {
        let request = v1::DocsSearchRequest {
            window: Some(v1::Window {
                target: Some(target(PROJECT_ATLAS)),
                ..Default::default()
            }),
            query: format!("leases topic{} word{}", i % 8, i * 7 % 300),
            kind: None,
        };
        search_times.push(
            ledger(&daemon, move |sql| {
                let start = Instant::now();
                index::search(sql, &request)?;
                Ok(start.elapsed())
            })
            .await,
        );
    }
    search_times.sort();
    let paths: Vec<String> = (0..64)
        .map(|i| format!("crates/c{i}/src/deep/mod{i}.rs"))
        .collect();
    let request = v1::DocsForFilesRequest {
        target: Some(target(PROJECT_ATLAS)),
        paths: paths.clone(),
    };
    let for_files_time = ledger(&daemon, move |sql| {
        let start = Instant::now();
        index::for_files(sql, &request)?;
        Ok(start.elapsed())
    })
    .await;
    const PREFIXES: usize = 64 * 4 + 1;
    const MAX_VM_STEPS_PER_ITEM: i64 = 64;
    const DOCS: i64 = 300;
    let work = ledger(&daemon, move |sql| {
        let (_, _, work) = docs_for_paths_counted(sql, PROJECT_ATLAS, &paths, FOR_FILES_CAP)?;
        Ok(work)
    })
    .await;
    let total_budget = (PREFIXES as i64 + DOCS) * MAX_VM_STEPS_PER_ITEM;
    eprintln!(
        "for_files work: N={} prefixes, item_cap={} vm steps, budget={} vm steps, actual={} vm steps",
        work.prefixes, MAX_VM_STEPS_PER_ITEM, total_budget, work.vm_steps
    );
    assert_eq!(work.prefixes, PREFIXES);
    assert!(work.vm_steps > 0, "VM step counter must be live: {work:?}");
    assert!(
        work.vm_steps <= total_budget,
        "for_files work {} vm steps exceeds budget {} (N={} prefixes, {} docs, cap {} steps/item): {work:?}",
        work.vm_steps,
        total_budget,
        work.prefixes,
        DOCS,
        MAX_VM_STEPS_PER_ITEM
    );
    let body = doc_text("leaf", "domain", "src", &"z".repeat(5_000));
    let request = v1::DocsUpsertRequest {
        meta: meta(PROJECT_ATLAS),
        rel_path: "leaf.md".into(),
        body: body.into_bytes(),
        expected_revision: 0,
    };
    let hold = host(&daemon, move |tx| {
        let start = Instant::now();
        upsert(tx, &request).map(|_| start.elapsed())
    })
    .await
    .expect("upsert at scale");
    let reindex = host(&daemon, |tx| {
        let text = doc_text("d7", "domain", "crates/c7/src", "# R\nreplaced\n");
        let doc = validate_doc(text.as_bytes()).expect("valid");
        let start = Instant::now();
        write_index(tx.sql, PROJECT_ATLAS, "d7.md", &doc, 2).map_err(sql_failed)?;
        Ok(start.elapsed())
    })
    .await
    .expect("reindex");
    eprintln!(
        "docs @2400 sections: search p95 {:?}, for_files(64) {:?}, upsert hold {:?}, index-only replace {:?}",
        search_times[37], for_files_time, hold, reindex
    );
    assert!(search_times[37] < Duration::from_millis(200));
}
