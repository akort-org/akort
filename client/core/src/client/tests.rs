use super::*;

#[test]
fn grpc_paths_name_the_generated_services() {
    for service in [
        akort_rpc::v1::mission_service_server::SERVICE_NAME,
        akort_rpc::v1::tree_service_server::SERVICE_NAME,
        akort_rpc::v1::plan_service_server::SERVICE_NAME,
        akort_rpc::v1::pr_service_server::SERVICE_NAME,
        akort_rpc::v1::routing_service_server::SERVICE_NAME,
        akort_rpc::v1::environment_service_server::SERVICE_NAME,
        akort_rpc::v1::search_service_server::SERVICE_NAME,
        akort_rpc::v1::browser_service_server::SERVICE_NAME,
        akort_rpc::v1::update_service_server::SERVICE_NAME,
        akort_rpc::v1::project_service_server::SERVICE_NAME,
    ] {
        let rpcs_in_service = {
            let mut n = 0;
            macro_rules! count {
                ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
                    $($( if grpc_path(stringify!($method)).unwrap().starts_with(&format!("/{service}/")) { n += 1; } )*)*
                };
            }
            macro_rules! count_extended {
                ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
                    $($( if grpc_path(stringify!($method)).unwrap().starts_with(&format!("/{service}/")) { n += 1; } )*)*
                };
            }
            for_each_unary_rpc!(count);
            for_each_extended_unary_rpc!(count_extended);
            n
        };
        assert!(rpcs_in_service > 0, "no RPC maps onto {service}");
    }
    assert_eq!(
        grpc_path("answer_request").as_deref(),
        Some("/akort.v1.MissionService/AnswerRequest")
    );
    assert_eq!(
        grpc_path("apply_update").as_deref(),
        Some("/akort.v1.UpdateService/ApplyUpdate")
    );
    assert_eq!(
        grpc_path("mint_bridge_token").as_deref(),
        Some("/akort.v1.BrowserService/MintBridgeToken")
    );
    assert_eq!(grpc_path("AnswerRequest"), None);
}

#[test]
fn a_pasted_code_is_checked_and_is_never_a_ledger_command() {
    let request = |id: &str, code: Option<&str>| {
        let code = code.map(|code| Zeroizing::new(code.to_owned()));
        continue_account_login_request(v1::Target::default(), id, code)
    };
    let id = akort_proto::new_request_id();
    assert!(request(&id, None).is_ok());
    assert!(request(&id, Some("4/0Ab-code")).is_ok());
    assert!(request("", None).is_err());
    let refused = request(&id, Some("sekret\nline")).unwrap_err();
    assert!(!format!("{refused:?} {refused}").contains("sekret"));
    assert!(crate::Command::decode("continue_account_login", &[]).is_none());
}

#[test]
fn extended_grpc_paths_name_their_services() {
    for (rpc, path) in [
        ("docs_index", "/akort.v1.DocsService/Index"),
        ("docs_for_files", "/akort.v1.DocsService/ForFiles"),
        ("docs_search", "/akort.v1.DocsService/Search"),
        ("docs_read", "/akort.v1.DocsService/Read"),
        ("docs_list_stale", "/akort.v1.DocsService/ListStale"),
        ("docs_upsert", "/akort.v1.DocsService/Upsert"),
        ("docs_mark_verified", "/akort.v1.DocsService/MarkVerified"),
        ("docs_rebuild_index", "/akort.v1.DocsService/RebuildIndex"),
        ("set_project_repo", "/akort.v1.DocsService/SetProjectRepo"),
        (
            "upload_artifact",
            "/akort.v1.ArtifactService/UploadArtifact",
        ),
        (
            "render_design_preview",
            "/akort.v1.ArtifactService/RenderDesignPreview",
        ),
        ("rename_mission", "/akort.v1.MissionService/RenameMission"),
        (
            "regenerate_mission_title",
            "/akort.v1.MissionService/RegenerateMissionTitle",
        ),
        ("clear_context", "/akort.v1.MissionService/ClearContext"),
        (
            "register_push_token",
            "/akort.v1.EnvironmentService/RegisterPushToken",
        ),
        (
            "launch_local_account_login",
            "/akort.v1.EnvironmentService/LaunchLocalAccountLogin",
        ),
        (
            "continue_account_login",
            "/akort.v1.EnvironmentService/ContinueAccountLogin",
        ),
        (
            "get_resource_usage",
            "/akort.v1.EnvironmentService/GetResourceUsage",
        ),
        (
            "list_node_pipelining",
            "/akort.v1.PlanService/ListNodePipelining",
        ),
        ("list_design_gates", "/akort.v1.PlanService/ListDesignGates"),
        (
            "reconcile_upstream",
            "/akort.v1.PlanService/ReconcileUpstream",
        ),
        ("get_project", "/akort.v1.ProjectService/GetProject"),
        (
            "list_project_records",
            "/akort.v1.ProjectService/ListProjects",
        ),
        ("upsert_project", "/akort.v1.ProjectService/UpsertProject"),
        ("update_project", "/akort.v1.ProjectService/UpdateProject"),
        ("open_folder", "/akort.v1.ProjectService/OpenFolder"),
        (
            "get_project_favicon",
            "/akort.v1.ProjectService/GetProjectFavicon",
        ),
    ] {
        assert_eq!(grpc_path(rpc).as_deref(), Some(path), "{rpc}");
    }
    assert_eq!(
        grpc_path("search").as_deref(),
        Some("/akort.v1.SearchService/Search")
    );
    assert_eq!(grpc_path("DocsIndex"), None);
    assert!(grpc_path("docs_index").unwrap().starts_with(&format!(
        "/{}/",
        akort_rpc::v1::docs_service_server::SERVICE_NAME
    )));
    assert!(grpc_path("upload_artifact").unwrap().starts_with(&format!(
        "/{}/",
        akort_rpc::v1::artifact_service_server::SERVICE_NAME
    )));
}

#[test]
fn extended_request_builders_validate_their_inputs() {
    let window = v1::Window::default();
    assert_eq!(
        docs_index_request(window.clone(), Some(v1::DocKind::Runbook)).kind,
        Some(v1::DocKind::Runbook as i32)
    );
    assert_eq!(docs_index_request(window.clone(), None).kind, None);
    assert!(docs_for_files_request(target(), vec!["src/a.rs".into()]).is_ok());
    assert!(
        docs_for_files_request(target(), vec![]).is_ok(),
        "an empty path list is the project's invariant-docs query"
    );
    assert!(docs_for_files_request(target(), vec![" ".into()]).is_err());
    assert!(docs_for_files_request(target(), vec!["a".into(), " ".into()]).is_err());
    assert!(docs_search_request(window.clone(), "needle", None).is_ok());
    assert!(docs_search_request(window.clone(), " ", None).is_err());
    assert!(docs_read_request(target(), "doc-1", false, Some("Intro".into())).is_ok());
    assert!(docs_read_request(target(), "doc-1", true, None).is_ok());
    assert!(docs_read_request(target(), "", false, None).is_err());
    assert!(docs_read_request(target(), "doc-1", false, Some(" ".into())).is_err());
    assert!(docs_read_request(target(), "doc-1", true, Some("Intro".into())).is_err());
    assert_eq!(
        docs_list_stale_request(window.clone()).window,
        Some(window.clone())
    );
    assert_eq!(
        list_markers_request(window.clone()).window,
        Some(window.clone())
    );
    assert!(list_pr_checks_request(window.clone(), "pr-1").is_ok());
    assert!(list_pr_checks_request(window.clone(), "").is_err());
    assert!(list_threads_request(window.clone(), "pr-1").is_ok());
    assert!(list_threads_request(window.clone(), " ").is_err());
    assert!(list_changes_request(window.clone(), "pr-1").is_ok());
    assert!(list_changes_request(window.clone(), "").is_err());
    assert!(list_hunks_request(window.clone(), "file-1").is_ok());
    assert!(list_hunks_request(window, "").is_err());

    assert!(mint_bridge_token_request(None, "a:b", None).is_err());
    assert!(mint_bridge_token_request(None, "a\0b", None).is_err());

    let project_target = v1::Target {
        project_id: Some("proj-1".into()),
        ..target()
    };
    assert!(get_project_request(project_target.clone()).is_ok());
    assert!(get_project_request(target()).is_err());
    assert!(get_project_favicon_request(project_target).is_ok());
    assert!(get_project_favicon_request(target()).is_err());
    assert_eq!(
        list_project_records_request(
            v1::Window::default(),
            Some(v1::ProjectArchiveFilter::ActiveOnly),
        )
        .archive_filter,
        Some(v1::ProjectArchiveFilter::ActiveOnly as i32)
    );
}

#[test]
fn upload_artifact_request_mirrors_the_daemon_rules() {
    let upload = |media: &str, name: &str, data: Vec<u8>| {
        upload_artifact_request(target(), media, name, data, None, None)
    };
    let ok = upload("image/png", "shot.png", vec![1, 2, 3]).unwrap();
    assert_eq!(ok.data, vec![1, 2, 3]);
    assert_eq!(ok.filename, "shot.png");
    assert!(upload("image/png", "a.png", vec![0; MAX_UPLOAD_ARTIFACT_BYTES]).is_ok());
    assert!(upload("image/png", "a.png", vec![0; MAX_UPLOAD_ARTIFACT_BYTES + 1]).is_err());

    for bad in [
        "",
        "image",
        "/png",
        "image/",
        "image/png/x",
        "image /png",
        "image/p\tng",
    ] {
        assert!(upload(bad, "a.png", vec![]).is_err(), "media {bad:?}");
    }
    let long = format!("a/{}", "b".repeat(255));
    assert!(upload(&long, "a.png", vec![]).is_err());
    assert!(upload(&long[..256], "a.png", vec![]).is_ok());

    for bad in ["a/b", "a\\b", "..", "../x", "a..b", "a\nb"] {
        assert!(upload("text/plain", bad, vec![]).is_err(), "name {bad:?}");
    }
    assert_eq!(
        upload("text/plain", "", vec![1]).unwrap().filename,
        "",
        "an anonymous upload carries no filename"
    );
    assert!(upload("text/plain", &"n".repeat(512), vec![]).is_ok());
    assert!(upload("text/plain", &"n".repeat(513), vec![]).is_err());
}

#[test]
fn upload_artifact_request_checks_scope_ids() {
    let scoped = v1::Target {
        thread_id: Some("thread-1".into()),
        mission_id: Some("mission-1".into()),
        ..target()
    };
    let upload = |thread: Option<&str>, mission: Option<&str>| {
        upload_artifact_request(
            scoped.clone(),
            "text/plain",
            "a.txt",
            vec![],
            thread.map(Into::into),
            mission.map(Into::into),
        )
    };
    assert!(upload(None, None).is_ok());
    assert!(upload(Some("thread-1"), Some("mission-1")).is_ok());
    assert!(upload(Some("thread-2"), None).is_err());
    assert!(upload(None, Some("mission-2")).is_err());
    assert!(upload(Some(""), Some("")).is_ok());
    assert!(upload(Some("t\u{7}"), None).is_err());
    let unscoped = |thread: String| {
        upload_artifact_request(target(), "text/plain", "a.txt", vec![], Some(thread), None)
    };
    assert!(unscoped("t".repeat(256)).is_ok());
    assert!(unscoped("t".repeat(257)).is_err());
}

fn digest() -> String {
    "a".repeat(64)
}

fn target() -> v1::Target {
    v1::Target {
        environment_id: "env-1".into(),
        ..Default::default()
    }
}

fn import_ref() -> v1::Ref {
    v1::Ref {
        kind: "imports".into(),
        id: "import-1".into(),
        ..Default::default()
    }
}

#[test]
fn wave4_request_builders_validate_their_inputs() {
    let fetch = fetch_artifact_request(target(), "artifact-1", digest(), 0).unwrap();
    assert_eq!(fetch.artifact_id, "artifact-1");
    assert_eq!(fetch.expected_sha256, digest());
    assert_eq!(fetch.offset, 0);
    assert!(matches!(
        fetch_artifact_request(target(), "artifact-1", digest(), 7),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        fetch_artifact_request(target(), "", digest(), 0),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        fetch_artifact_request(target(), "artifact-1", "bad", 0),
        Err(ClientError::InvalidArgument(_))
    ));

    let window = v1::Window::default();
    let thread_window = v1::Window {
        target: Some(v1::Target {
            thread_id: Some("thread-1".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let entity_window = v1::Window {
        target: Some(v1::Target {
            entity_id: Some("agent-1".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let both_window = v1::Window {
        target: Some(v1::Target {
            thread_id: Some("thread-1".into()),
            entity_id: Some("agent-1".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let empty_thread_window = v1::Window {
        target: Some(v1::Target {
            thread_id: Some("  ".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let valid_bounds = || v1::TranscriptReadBounds {
        start: Some(v1::transcript_read_bounds::Start::Tail(2)),
        max_tokens: Some(100),
        max_items: Some(10),
    };
    let bounded = list_transcript_bounded_request(thread_window, valid_bounds()).unwrap();
    assert_eq!(bounded.bounds.unwrap().max_items, Some(10));
    assert!(list_transcript_bounded_request(entity_window, valid_bounds()).is_ok());
    assert!(list_transcript_bounded_request(window.clone(), valid_bounds()).is_err());
    assert!(list_transcript_bounded_request(both_window, valid_bounds()).is_err());
    assert!(list_transcript_bounded_request(empty_thread_window, valid_bounds()).is_err());
    assert!(
        list_transcript_bounded_request(
            v1::Window {
                target: Some(v1::Target {
                    thread_id: Some("thread-1".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            v1::TranscriptReadBounds {
                max_items: Some(akort_proto::MAX_TRANSCRIPT_READ_ITEMS + 1),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(
        list_transcript_bounded_request(
            v1::Window {
                target: Some(v1::Target {
                    thread_id: Some("thread-1".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            v1::TranscriptReadBounds {
                max_tokens: Some(0),
                ..Default::default()
            }
        )
        .is_err()
    );

    let minted = mint_bridge_token_request(None, "profile-1", Some(60)).unwrap();
    assert_eq!(minted.profile_id, "profile-1");
    assert_eq!(minted.ttl_secs, Some(60));
    assert!(mint_bridge_token_request(None, " ", None).is_err());
    assert!(mint_bridge_token_request(None, "profile-1", Some(0)).is_err());

    assert_eq!(get_update_status_request(target()).target, Some(target()));
    assert!(get_model_approval_policy_request(target(), "role", "model").is_ok());
    assert!(get_model_approval_policy_request(target(), "", "model").is_err());
    assert!(get_model_approval_policy_request(target(), "role", " ").is_err());
    assert!(list_review_guide_request(window.clone(), "pr-1").is_ok());
    assert!(list_review_guide_request(window.clone(), "").is_err());
    assert!(list_import_items_request(window.clone(), import_ref()).is_ok());
    assert!(list_import_items_request(window.clone(), v1::Ref::default()).is_err());
    assert!(
        list_import_items_request(
            window.clone(),
            v1::Ref {
                kind: "projects".into(),
                id: "import-1".into(),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(
        list_import_items_request(
            window.clone(),
            v1::Ref {
                kind: "imports".into(),
                id: "  ".into(),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert_eq!(
        list_account_sources_request(window.clone()).window,
        Some(window.clone())
    );
    assert_eq!(
        list_thread_read_grants_request(window.clone()).window,
        Some(window.clone())
    );
    assert_eq!(
        list_tab_bindings_request(window.clone()).window,
        Some(window)
    );
}
