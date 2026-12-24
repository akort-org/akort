//! Wave 3C project docs tools: index, search and read the caller's project docs; upsert composes the frontmatter.

use super::super::*;
use crate::server::read_docs_scoped;

fn parse_doc_kind(raw: &str) -> Result<v1::DocKind, McpError> {
    v1::DocKind::from_str_name(&format!("DOC_KIND_{}", raw.to_ascii_uppercase()))
        .ok_or_else(|| McpError::InvalidArgument(format!("unknown doc kind {raw:?}")))
}

fn opt_kind(args: &Map<String, Value>) -> Result<Option<i32>, McpError> {
    Ok(opt_str(args, "kind")?
        .map(parse_doc_kind)
        .transpose()?
        .map(|kind| kind as i32))
}

fn opt_strings(args: &Map<String, Value>, key: &str) -> Result<Vec<String>, McpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| McpError::InvalidArgument(format!("{key} must be an array of strings"))),
    }
}

fn page_window(args: &Map<String, Value>) -> Result<Option<v1::Window>, McpError> {
    Ok(Some(v1::Window {
        page: Some(v1::PageRequest {
            page_size: opt_u32(args, "limit")?.unwrap_or(0),
            page_token: String::new(),
        }),
        ..Default::default()
    }))
}

fn meta_json(meta: &v1::DocMeta) -> Value {
    json!({
        "id": meta.id,
        "kind": meta.kind.and_then(|k| v1::DocKind::try_from(k).ok()).map(crate::docs::kind_str),
        "title": meta.title,
        "summary": meta.summary,
        "rel_path": meta.rel_path,
        "owns_paths": meta.owns_paths,
        "tags": meta.tags,
        "last_verified_commit": meta.last_verified_commit,
        "stale": meta.stale,
        "stale_files": meta.stale_files,
        "token_estimate": meta.token_estimate,
        "revision": meta.revision,
    })
}

fn rows_json(rows: &[v1::DocMeta], page: Option<&v1::PageInfo>) -> Value {
    json!({
        "docs": rows.iter().map(meta_json).collect::<Vec<_>>(),
        "has_more": page.is_some_and(|p| p.has_more),
    })
}

/// A single-line frontmatter scalar; newlines would inject keys.
fn scalar<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, McpError> {
    let value = req_str(args, key)?;
    if value.contains(['\n', '\r']) {
        return Err(McpError::InvalidArgument(format!("{key} must be one line")));
    }
    Ok(value)
}

/// A `[a, b]` frontmatter list; items are single tokens because commas and brackets delimit the list.
fn frontmatter_list(args: &Map<String, Value>, key: &str) -> Result<String, McpError> {
    let items = opt_strings(args, key)?;
    if items
        .iter()
        .any(|item| item.trim().is_empty() || item.contains([',', '[', ']', '\n', '\r']))
    {
        return Err(McpError::InvalidArgument(format!(
            "{key} items must be non-empty and contain no commas, brackets or newlines"
        )));
    }
    Ok(format!("[{}]", items.join(", ")))
}

/// Upsert body = frontmatter from the typed fields + the Markdown body; returns `(rel_path, bytes)`.
fn compose_doc(args: &Map<String, Value>) -> Result<(String, Vec<u8>), McpError> {
    let id = scalar(args, "id")?;
    let kind = scalar(args, "kind")?;
    parse_doc_kind(kind)?;
    let title = scalar(args, "title")?;
    let summary = scalar(args, "summary")?;
    let commit = match opt_str(args, "head_sha")? {
        Some(sha) if sha.contains(['\n', '\r']) => {
            return Err(McpError::InvalidArgument(
                "head_sha must be one line".into(),
            ));
        }
        sha => sha.unwrap_or_default(),
    };
    let body = opt_str(args, "body")?.unwrap_or_default();
    if body.starts_with("---") {
        return Err(McpError::InvalidArgument(
            "body must not carry frontmatter; pass id, kind, title, summary, owns_paths, tags and head_sha".into(),
        ));
    }
    let rel_path = match opt_str(args, "rel_path")? {
        Some(path) if !path.is_empty() => path.to_owned(),
        // Default layout matches 07: `overview.md` at the root, every other kind under a plural folder.
        _ if kind == "overview" => format!("{id}.md"),
        _ => format!("{kind}s/{id}.md"),
    };
    let doc = format!(
        "---\nid: {id}\nkind: {kind}\ntitle: {title}\nsummary: {summary}\nowns_paths: {}\ntags: {}\nlast_verified_commit: {commit}\n---\n{body}",
        frontmatter_list(args, "owns_paths")?,
        frontmatter_list(args, "tags")?,
    );
    Ok((rel_path, doc.into_bytes()))
}

fn action_keys(action: &str) -> &'static [&'static str] {
    match action {
        "index" => &["kind", "limit"],
        "for_files" => &["paths"],
        "search" => &["query", "kind", "limit"],
        "read" => &["id", "section"],
        "list_stale" => &["limit"],
        "upsert" => &[
            "id",
            "kind",
            "title",
            "summary",
            "body",
            "owns_paths",
            "tags",
            "head_sha",
            "rel_path",
            "expected_revision",
        ],
        "mark_verified" => &["id", "head_sha"],
        _ => &[],
    }
}

/// `akort.docs`: reads are bound to the caller's mission project; `mark_verified` records the commit in the index only and never edits the file.
pub(in crate::mcp::tools) async fn dispatch_docs(
    daemon: &AkortDaemon,
    actor: &Actor,
    action: &str,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    let mut allowed = vec!["action", "client_request_id"];
    allowed.extend_from_slice(action_keys(action));
    reject_unknown_keys(args, &allowed)?;
    let target = default_target(daemon, actor, None, None, None, None, None);
    let payload = match action {
        "index" => {
            let request = v1::DocsIndexRequest {
                window: page_window(args)?,
                kind: opt_kind(args)?,
            };
            read_docs_scoped(daemon, actor, target, move |sql, target| {
                let mut request = request;
                request.window.get_or_insert_default().target = Some(target);
                crate::docs::index::index(sql, &request)
            })
            .await
            .map(|r| rows_json(&r.rows, r.page.as_ref()))?
        }
        "for_files" => {
            let paths = opt_strings(args, "paths")?;
            if paths.is_empty() {
                return Err(McpError::InvalidArgument("paths is required".into()));
            }
            read_docs_scoped(daemon, actor, target, move |sql, target| {
                crate::docs::index::for_files(
                    sql,
                    &v1::DocsForFilesRequest {
                        target: Some(target),
                        paths,
                    },
                )
            })
            .await
            .map(|r| {
                json!({
                    "docs": r.rows.iter().map(meta_json).collect::<Vec<_>>(),
                    "truncated": r.truncated,
                })
            })?
        }
        "search" => {
            let request = v1::DocsSearchRequest {
                window: page_window(args)?,
                query: req_str(args, "query")?.to_owned(),
                kind: opt_kind(args)?,
            };
            read_docs_scoped(daemon, actor, target, move |sql, target| {
                let mut request = request;
                request.window.get_or_insert_default().target = Some(target);
                crate::docs::index::search(sql, &request)
            })
            .await
            .map(|r| {
                let hits: Vec<Value> = r
                    .rows
                    .iter()
                    .map(|hit| {
                        json!({
                            "doc_id": hit.doc_id,
                            "rel_path": hit.rel_path,
                            "heading": hit.heading,
                            "section": hit.section_slug,
                            "snippet": hit.snippet,
                            "score": hit.score,
                            "token_estimate": hit.token_estimate,
                        })
                    })
                    .collect();
                json!({ "hits": hits })
            })?
        }
        "read" => {
            let doc_id = req_str(args, "id")?.to_owned();
            let section = opt_str(args, "section")?.map(str::to_owned);
            read_docs_scoped(daemon, actor, target, move |sql, target| {
                crate::docs::index::read(
                    sql,
                    &v1::DocsReadRequest {
                        target: Some(target),
                        doc_id,
                        toc_only: false,
                        section,
                    },
                )
            })
            .await
            .map(|r| {
                let mut out = json!({ "meta": r.meta.as_ref().map(meta_json) });
                match r.content {
                    Some(v1::docs_read_response::Content::Body(body)) => out["body"] = json!(body),
                    Some(v1::docs_read_response::Content::Toc(toc)) => {
                        out["toc"] = toc
                            .entries
                            .iter()
                            .map(|e| json!({ "heading": e.heading, "level": e.level, "token_estimate": e.token_estimate }))
                            .collect();
                    }
                    None => {}
                }
                out
            })?
        }
        "list_stale" => {
            let window = page_window(args)?;
            read_docs_scoped(daemon, actor, target, move |sql, target| {
                let mut window = window.unwrap_or_default();
                window.target = Some(target);
                crate::docs::index::list_stale(
                    sql,
                    &v1::DocsListStaleRequest {
                        window: Some(window),
                    },
                )
            })
            .await
            .map(|r| rows_json(&r.rows, r.page.as_ref()))?
        }
        "upsert" => {
            let expected_revision = req_u64(args, "expected_revision")?;
            let (rel_path, body) = compose_doc(args)?;
            let receipt = daemon
                .submit(
                    actor,
                    v1::DocsUpsertRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        rel_path,
                        body,
                        expected_revision,
                    },
                )
                .await?;
            return Ok(receipt_to_json(&receipt));
        }
        "mark_verified" => {
            let receipt = daemon
                .submit(
                    actor,
                    v1::DocsMarkVerifiedRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        doc_id: req_str(args, "id")?.to_owned(),
                        commit: req_str(args, "head_sha")?.to_owned(),
                    },
                )
                .await?;
            return Ok(receipt_to_json(&receipt));
        }
        "rebuild_index" => {
            let receipt = daemon
                .submit(
                    actor,
                    v1::DocsRebuildIndexRequest {
                        meta: build_meta(request_id, actor, target, 0),
                    },
                )
                .await?;
            return Ok(receipt_to_json(&receipt));
        }
        other => {
            return Err(McpError::InvalidArgument(format!(
                "unknown docs action {other:?}"
            )));
        }
    };
    Ok((payload, false))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::super::super::handlers::dispatch_tests::open_daemon;
    use super::super::super::*;
    use crate::fixture::ids;
    use crate::mcp::catalog::{Access, McpTool};
    use crate::server::read_docs_scoped;

    async fn lead(daemon: &AkortDaemon) -> Actor {
        super::super::super::test_support::live_agent(daemon, ids::AGENT_LOCATION_STREAM, "lead")
            .await
    }

    async fn bind_repo(daemon: &AkortDaemon, dir: &Path) -> PathBuf {
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".git")).expect("repo");
        let owner = Actor::owner();
        let target = default_target(daemon, &owner, None, None, None, None, None);
        let receipt = daemon
            .submit(
                &owner,
                v1::SetProjectRepoRequest {
                    meta: build_meta(&akort_proto::new_request_id(), &owner, target, 0),
                    project_id: ids::PROJECT_ATLAS.into(),
                    repo_root: repo.to_string_lossy().into_owned(),
                },
            )
            .await
            .expect("bind");
        assert_eq!(
            receipt.phase,
            Some(v1::ReceiptPhase::Completed as i32),
            "{receipt:?}"
        );
        repo
    }

    async fn docs(daemon: &AkortDaemon, actor: &Actor, args: Value) -> Result<Value, McpError> {
        dispatch_mcp_tool(daemon, actor, McpTool::Docs, Access::Full, &args).await
    }

    fn upsert_args(expected_revision: u64) -> Value {
        json!({
            "action": "upsert",
            "expected_revision": expected_revision,
            "id": "courier.stream",
            "kind": "domain",
            "title": "Courier stream",
            "summary": "Location stream batching rules",
            "owns_paths": ["crates/stream/"],
            "tags": ["stream", "courier"],
            "body": "# Courier stream\n\nPositions are batched before fan-out.\n",
        })
    }

    #[tokio::test]
    async fn docs_upsert_then_every_read_action_round_trips_through_mcp() {
        let (daemon, dir) = open_daemon("docs-round-trip");
        let repo = bind_repo(&daemon, &dir).await;
        let lead = lead(&daemon).await;
        let written = docs(&daemon, &lead, upsert_args(0)).await.expect("upsert");
        assert_eq!(written["phase"], "completed", "{written}");
        let file = repo.join(".akort/docs/domains/courier.stream.md");
        let on_disk = std::fs::read_to_string(&file).expect("doc written");
        assert!(
            on_disk.starts_with("---\nid: courier.stream\nkind: domain\n"),
            "{on_disk}"
        );
        let replay = docs(&daemon, &lead, upsert_args(0)).await.expect("cas");
        assert_eq!(
            replay["phase"], "rejected",
            "expected_revision is a real CAS: {replay}"
        );

        let index = docs(
            &daemon,
            &lead,
            json!({ "action": "index", "kind": "domain" }),
        )
        .await
        .expect("index");
        assert_eq!(index["docs"][0]["id"], "courier.stream", "{index}");
        assert_eq!(index["docs"][0]["kind"], "domain");
        let matched = docs(
            &daemon,
            &lead,
            json!({ "action": "for_files", "paths": ["crates/stream/src/lib.rs"] }),
        )
        .await
        .expect("for_files");
        assert_eq!(matched["docs"][0]["id"], "courier.stream", "{matched}");
        assert_eq!(matched["truncated"], false);
        let hits = docs(
            &daemon,
            &lead,
            json!({ "action": "search", "query": "batched" }),
        )
        .await
        .expect("search");
        assert!(!hits["hits"].as_array().expect("hits").is_empty(), "{hits}");
        let read = docs(
            &daemon,
            &lead,
            json!({ "action": "read", "id": "courier.stream" }),
        )
        .await
        .expect("read");
        assert!(
            read["body"].as_str().expect("body").contains("batched"),
            "{read}"
        );

        let verified = docs(
            &daemon,
            &lead,
            json!({ "action": "mark_verified", "id": "courier.stream", "head_sha": "abc1234" }),
        )
        .await
        .expect("mark_verified");
        assert_eq!(verified["phase"], "completed", "{verified}");
        assert_eq!(
            std::fs::read_to_string(&file).expect("doc"),
            on_disk,
            "mark_verified is DB-only"
        );
        let meta = docs(
            &daemon,
            &lead,
            json!({ "action": "read", "id": "courier.stream" }),
        )
        .await
        .expect("read");
        assert_eq!(meta["meta"]["last_verified_commit"], "abc1234");
        let stale = docs(&daemon, &lead, json!({ "action": "list_stale" }))
            .await
            .expect("list_stale");
        assert_eq!(stale["docs"], json!([]));
        let rebuilt = docs(&daemon, &lead, json!({ "action": "rebuild_index" }))
            .await
            .expect("rebuild");
        assert_eq!(rebuilt["phase"], "completed", "{rebuilt}");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn docs_upsert_rejects_frontmatter_bodies_and_injected_fields() {
        let (daemon, dir) = open_daemon("docs-inject");
        let lead = lead(&daemon).await;
        let with = |key: &str, value: Value| {
            let mut args = upsert_args(0);
            args[key] = value;
            args
        };
        for args in [
            with("body", json!("---\nid: other\n---\n")),
            with("title", json!("Title\nkind: invariant")),
            with("owns_paths", json!(["a/, b/"])),
            with("kind", json!("nonsense")),
            with("head_sha", json!("abc\nid: x")),
            json!({ "action": "upsert", "id": "x", "kind": "domain", "title": "t", "summary": "s" }),
        ] {
            let err = docs(&daemon, &lead, args.clone())
                .await
                .expect_err("invalid");
            assert_eq!(err.code(), "INVALID_ARGUMENT", "{args}");
        }
        let unknown = docs(
            &daemon,
            &lead,
            json!({ "action": "search", "query": "x", "body": "y" }),
        )
        .await
        .expect_err("unknown key");
        assert_eq!(unknown.code(), "INVALID_ARGUMENT");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn docs_reads_and_writes_are_bound_to_the_callers_project() {
        let (daemon, dir) = open_daemon("docs-project-bound");
        let lead = lead(&daemon).await;
        let index = |target: v1::Target| {
            read_docs_scoped(&daemon, &lead, target, |sql, target| {
                crate::docs::index::for_files(
                    sql,
                    &v1::DocsForFilesRequest {
                        target: Some(target),
                        paths: vec!["a.rs".into()],
                    },
                )
            })
        };
        let foreign_project = v1::Target {
            project_id: Some(ids::PROJECT_BEACON.into()),
            ..Default::default()
        };
        let denied = index(foreign_project.clone())
            .await
            .expect_err("cross-project");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        let foreign_mission = v1::Target {
            mission_id: Some(ids::MISSION_USAGE.into()),
            ..Default::default()
        };
        assert_eq!(
            index(foreign_mission)
                .await
                .expect_err("cross-mission")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert!(
            index(v1::Target::default()).await.is_ok(),
            "defaults to own project"
        );
        let owner = read_docs_scoped(
            &daemon,
            &Actor::owner(),
            foreign_project.clone(),
            |sql, target| {
                crate::docs::index::for_files(
                    sql,
                    &v1::DocsForFilesRequest {
                        target: Some(target),
                        paths: vec![],
                    },
                )
            },
        )
        .await;
        assert!(owner.is_ok(), "owner reads any project: {owner:?}");

        let mut target = default_target(&daemon, &lead, None, None, None, None, None);
        target.project_id = Some(ids::PROJECT_BEACON.into());
        let write = daemon
            .submit(
                &lead,
                v1::DocsUpsertRequest {
                    meta: build_meta(&akort_proto::new_request_id(), &lead, target, 0),
                    rel_path: "x.md".into(),
                    body: b"x".to_vec(),
                    expected_revision: 0,
                },
            )
            .await
            .expect_err("cross-project write");
        assert_eq!(write.code(), tonic::Code::PermissionDenied, "{write:?}");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
