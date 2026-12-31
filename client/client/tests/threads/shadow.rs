#[path = "shadow/pipelining.rs"]
mod pipelining;

use std::collections::BTreeSet;

use crate::common::*;
use akort_client::shadow::atlas::*;
use akort_client::{AkortClient, ClientError, ScenarioInput, v1};

macro_rules! walk {
    ($client:expr, $method:ident, $request:expr, |$row:ident| $id:expr) => {{
        let mut ids: Vec<String> = Vec::new();
        let mut token = String::new();
        let mut total;
        let mut cut = None;
        let mut pages = 0u32;
        loop {
            let mut request = $request;
            request.window = window(3, &token);
            let response = $client.$method(request).await.expect(stringify!($method));
            let info = response.page.clone().expect("page info");
            let at = response.at.clone().expect("at cursor");
            assert!(
                response.rows.len() <= 3,
                "{} exceeded page size",
                stringify!($method)
            );
            assert_eq!(
                info.has_more,
                !info.next_page_token.is_empty(),
                "{}: token iff has_more",
                stringify!($method)
            );
            if let Some(cut) = cut {
                assert_eq!(
                    cut,
                    at.cursor,
                    "{}: continuation left its cut",
                    stringify!($method)
                );
            }
            cut = Some(at.cursor);
            total = info.total_count_hint;
            for $row in &response.rows {
                ids.push($id);
            }
            pages += 1;
            if !info.has_more {
                break;
            }
            token = info.next_page_token;
        }
        let unique: BTreeSet<&String> = ids.iter().collect();
        assert_eq!(
            unique.len(),
            ids.len(),
            "{}: duplicate rows across pages",
            stringify!($method)
        );
        assert_eq!(
            Some(ids.len() as u64),
            total,
            "{}: rows vs total_count_hint",
            stringify!($method)
        );
        assert!(pages as usize >= ids.len().div_ceil(3).max(1));
        ids
    }};
}

/// A `Window.direction` no protocol version defines.
const UNKNOWN_DIRECTION: i32 = 99;

fn rid(r: &Option<v1::Ref>) -> String {
    r.as_ref().map(|r| r.id.clone()).unwrap_or_default()
}

#[tokio::test]
#[allow(clippy::field_reassign_with_default)]
async fn cursor_pagination_covers_every_collection() {
    let (c, _controls) = shadow();
    let thread = |t: &str| {
        let mut w = window(3, "").unwrap();
        w.target.as_mut().unwrap().thread_id = Some(t.to_owned());
        w
    };
    assert_eq!(
        walk!(
            c,
            list_project_records,
            v1::ListProjectRecordsRequest::default(),
            |r| rid(&r.r#ref)
        )
        .len(),
        2
    );
    walk!(c, list_imports, v1::ListImportsRequest::default(), |r| rid(
        &r.r#ref
    ));
    let manifest_ref = Some(v1::Ref {
        kind: "imports".into(),
        id: "import-unknown".into(),
        ..Default::default()
    });
    walk!(
        c,
        list_import_items,
        v1::ListImportItemsRequest {
            manifest_ref: manifest_ref.clone(),
            ..Default::default()
        },
        |r| rid(&r.r#ref)
    );
    for bad in [
        None,
        Some(v1::Ref {
            kind: "projects".into(),
            id: "import-unknown".into(),
            ..Default::default()
        }),
    ] {
        assert!(matches!(
            c.list_import_items(v1::ListImportItemsRequest {
                window: window(3, ""),
                manifest_ref: bad,
            })
            .await,
            Err(ClientError::InvalidArgument(_))
        ));
    }
    let sideways = || {
        let mut w = window(3, "").unwrap();
        w.direction = Some(UNKNOWN_DIRECTION);
        Some(w)
    };
    assert!(matches!(
        c.list_imports(v1::ListImportsRequest { window: sideways() })
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        c.list_import_items(v1::ListImportItemsRequest {
            window: sideways(),
            manifest_ref,
        })
        .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert_eq!(
        walk!(c, list_missions, v1::ListMissionsRequest::default(), |r| {
            rid(&r.r#ref)
        })
        .len(),
        4
    );
    assert_eq!(
        walk!(c, list_waves, v1::ListWavesRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        3
    );
    let transcript = walk!(
        c,
        list_transcript,
        v1::ListTranscriptRequest::default(),
        |r| rid(&r.r#ref)
    );
    assert!(transcript.len() > 100);
    assert_eq!(
        walk!(c, list_markers, v1::ListMarkersRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        3
    );
    assert_eq!(
        walk!(c, list_queue, v1::ListQueueRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        2
    );
    assert_eq!(
        walk!(c, list_stages, v1::ListStagesRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        6
    );
    let build = format!("stage-{MISSION_LIVE}-build");
    assert_eq!(
        walk!(
            c,
            list_checks,
            v1::ListChecksRequest {
                window: None,
                stage_id: build.clone()
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        6
    );
    assert_eq!(
        walk!(c, list_todos, v1::ListTodosRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        3
    );
    assert_eq!(
        walk!(c, list_requests, v1::ListRequestsRequest::default(), |r| {
            rid(&r.r#ref)
        })
        .len(),
        2
    );
    let gate_ref = v1::Ref {
        kind: "lane_gate".into(),
        id: NODE_MAP_VIEW.into(),
        revision: 0,
        environment_id: ENV_LOCAL.into(),
    };
    assert_eq!(
        walk!(
            c,
            list_blockers,
            v1::ListBlockersRequest {
                window: None,
                blockers: Some(gate_ref.clone())
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        3
    );
    assert_eq!(
        walk!(
            c,
            list_artifacts,
            v1::ListArtifactsRequest::default(),
            |r| rid(&r.r#ref)
        )
        .len(),
        2
    );
    let body = v1::Ref {
        kind: "message".into(),
        id: "body-queue-001".into(),
        revision: 1,
        environment_id: ENV_LOCAL.into(),
    };
    assert_eq!(
        walk!(
            c,
            list_chunks,
            v1::ListChunksRequest {
                window: None,
                source: Some(body.clone())
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        1
    );
    let subtree = walk!(
        c,
        list_subtree,
        v1::ListSubtreeRequest {
            window: None,
            root_id: AGENT_COORDINATOR.into(),
            min_depth: 0,
            max_depth: 0
        },
        |r| rid(&r.r#ref)
    );
    assert_eq!(subtree.len() as u64, LIVE_COURIER_AGENT_COUNT);
    assert_eq!(
        walk!(
            c,
            list_ancestors,
            v1::ListAncestorsRequest {
                window: None,
                agent_id: AGENT_OFFLINE_SUITE.into()
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        2
    );
    assert_eq!(
        walk!(
            c,
            list_wave_members,
            v1::ListWaveMembersRequest {
                window: None,
                wave_id: WAVE_03.into()
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        6
    );
    assert_eq!(
        walk!(c, list_watchers, v1::ListWatchersRequest::default(), |r| {
            rid(&r.r#ref)
        })
        .len(),
        1
    );
    assert_eq!(
        walk!(
            c,
            list_watcher_runs,
            v1::ListWatcherRunsRequest {
                window: None,
                watcher_id: "watcher-prs".into()
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        2
    );
    assert_eq!(
        walk!(
            c,
            list_processes,
            v1::ListProcessesRequest::default(),
            |r| rid(&r.r#ref)
        )
        .len(),
        2
    );
    assert_eq!(
        walk!(
            c,
            list_logs,
            v1::ListLogsRequest {
                window: None,
                process_id: "proc-map-view-cargo".into()
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        1
    );
    walk!(
        c,
        list_recovery_batches,
        v1::ListRecoveryBatchesRequest::default(),
        |r| r.recovery_id.clone()
    );
    assert_eq!(
        walk!(c, list_nodes, v1::ListNodesRequest::default(), |r| r
            .id
            .clone())
        .len(),
        7
    );
    assert_eq!(
        walk!(c, list_edges, v1::ListEdgesRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        6
    );
    assert_eq!(
        walk!(c, list_findings, v1::ListFindingsRequest::default(), |r| {
            rid(&r.r#ref)
        })
        .len(),
        5
    );
    assert_eq!(
        walk!(
            c,
            list_milestones,
            v1::ListMilestonesRequest::default(),
            |r| rid(&r.r#ref)
        )
        .len(),
        1
    );
    assert_eq!(
        walk!(
            c,
            list_milestone_range,
            v1::ListMilestoneRangeRequest {
                window: None,
                milestone_id: MILESTONE_01.into(),
                from_ordinal: 0,
                to_ordinal: 0
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        18
    );
    assert_eq!(
        walk!(
            c,
            list_file_locks,
            v1::ListFileLocksRequest::default(),
            |r| rid(&r.r#ref)
        )
        .len(),
        2
    );
    assert_eq!(
        walk!(
            c,
            list_contracts,
            v1::ListContractsRequest::default(),
            |r| rid(&r.r#ref)
        )
        .len(),
        6
    );
    walk!(
        c,
        list_landing_stages,
        v1::ListLandingStagesRequest::default(),
        |r| rid(&r.r#ref)
    );
    assert_eq!(
        walk!(
            c,
            list_prs,
            v1::ListPrsRequest::default(),
            |r| rid(&r.r#ref)
        )
        .len(),
        4
    );
    assert_eq!(
        walk!(
            c,
            list_pr_checks,
            v1::ListPrChecksRequest {
                window: None,
                pr_id: PR_248.into()
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        8
    );
    assert_eq!(
        walk!(
            c,
            list_review_guide,
            v1::ListReviewGuideRequest {
                window: None,
                pr_id: PR_248.into()
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        2
    );
    assert_eq!(
        walk!(
            c,
            list_threads,
            v1::ListThreadsRequest {
                window: None,
                pr_id: PR_193.into()
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        1
    );
    assert_eq!(
        walk!(
            c,
            list_changes,
            v1::ListChangesRequest {
                window: None,
                pr_id: PR_248.into()
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        2
    );
    assert_eq!(
        walk!(
            c,
            list_hunks,
            v1::ListHunksRequest {
                window: None,
                file_id: "change-248-map".into()
            },
            |r| rid(&r.r#ref)
        )
        .len(),
        1
    );
    assert_eq!(
        walk!(
            c,
            list_harnesses,
            v1::ListHarnessesRequest::default(),
            |r| r.harness_key.clone()
        )
        .len(),
        17
    );
    assert_eq!(
        walk!(c, list_models, v1::ListModelsRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        6
    );
    assert_eq!(
        walk!(c, list_pools, v1::ListPoolsRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        4
    );
    assert_eq!(
        walk!(c, list_accounts, v1::ListAccountsRequest::default(), |r| {
            rid(&r.r#ref)
        })
        .len(),
        7
    );
    assert_eq!(
        walk!(c, list_pins, v1::ListPinsRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        16
    );
    assert_eq!(
        walk!(c, list_quotas, v1::ListQuotasRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        5
    );
    assert_eq!(
        walk!(c, list_usage, v1::ListUsageRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        6
    );
    assert_eq!(
        walk!(
            c,
            list_capabilities,
            v1::ListCapabilitiesRequest {
                harness_key: HARNESS_LOCAL_V1.into(),
                ..Default::default()
            },
            |r| r.key.clone()
        )
        .len(),
        9
    );
    assert_eq!(
        walk!(c, list_policies, v1::ListPoliciesRequest::default(), |r| {
            rid(&r.r#ref)
        })
        .len(),
        1
    );
    walk!(
        c,
        list_fallback_entries,
        v1::ListFallbackEntriesRequest {
            window: None,
            chain_id: "chain-codex-pool".into()
        },
        |r| rid(&r.r#ref)
    );
    assert_eq!(
        walk!(
            c,
            list_route_history,
            v1::ListRouteHistoryRequest::default(),
            |r| rid(&r.r#ref)
        )
        .len(),
        2
    );
    assert_eq!(
        walk!(c, list_roles, v1::ListRolesRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        6
    );
    assert_eq!(
        walk!(
            c,
            list_mcp_servers,
            v1::ListMcpServersRequest::default(),
            |r| rid(&r.r#ref)
        )
        .len(),
        4
    );
    assert_eq!(
        walk!(
            c,
            list_environments,
            v1::ListEnvironmentsRequest::default(),
            |r| rid(&r.r#ref)
        )
        .len(),
        5
    );
    assert_eq!(
        walk!(c, list_routes, v1::ListRoutesRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        8
    );
    assert_eq!(
        walk!(c, list_devices, v1::ListDevicesRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        3
    );
    assert_eq!(
        walk!(c, list_leases, v1::ListLeasesRequest::default(), |r| rid(
            &r.r#ref
        ))
        .len(),
        7
    );
    walk!(c, list_waiters, v1::ListWaitersRequest::default(), |r| rid(
        &r.r#ref
    ));
    walk!(
        c,
        list_host_receipts,
        v1::ListHostReceiptsRequest::default(),
        |r| rid(&r.r#ref)
    );
    walk!(c, list_handoffs, v1::ListHandoffsRequest::default(), |r| {
        rid(&r.r#ref)
    });
    let hits = walk!(
        c,
        search,
        v1::SearchRequest {
            query: "map".into(),
            ..Default::default()
        },
        |r| format!("{:?}:{}", r.kind, rid(&r.r#ref))
    );
    assert!(hits.len() >= 4);

    let first = c
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(thread(THREAD_COORDINATOR)),
            bounds: None,
        })
        .await
        .unwrap();
    let token = first.page.unwrap().next_page_token;
    let mismatched = c
        .list_queue(v1::ListQueueRequest {
            window: window(3, &token),
        })
        .await;
    assert!(matches!(mismatched, Err(ClientError::InvalidArgument(_))));
    let mut stale = window(3, "").unwrap();
    stale.at = Some(v1::Cursor {
        environment_id: ENV_LOCAL.into(),
        stream_epoch: "epoch-replaced".into(),
        cursor: 1,
    });
    let expired = c
        .list_missions(v1::ListMissionsRequest {
            window: Some(stale),
        })
        .await;
    assert!(matches!(expired, Err(ClientError::InvalidPageCut(_))));
}

#[tokio::test]
async fn transcript_reads_backward() {
    let (c, _controls) = shadow();
    let mut w = window(10, "").unwrap();
    w.target.as_mut().unwrap().thread_id = Some(THREAD_COORDINATOR.into());
    w.direction = Some(v1::Direction::Backward as i32);
    let latest = c
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(w.clone()),
            bounds: None,
        })
        .await
        .unwrap();
    let ordinals: Vec<u64> = latest.rows.iter().map(|r| r.ordinal).collect();
    assert_eq!(ordinals.len(), 10);
    assert!(
        ordinals.windows(2).all(|p| p[0] < p[1]),
        "page is ascending"
    );
    let older = c
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                page: Some(v1::PageRequest {
                    page_size: 10,
                    page_token: latest.page.unwrap().next_page_token,
                }),
                ..w
            }),
            bounds: None,
        })
        .await
        .unwrap();
    assert_eq!(older.rows.last().unwrap().ordinal + 1, ordinals[0]);
}

#[tokio::test]
async fn atlas_fixture_matches_the_reviewed_scene() {
    let (c, _controls) = shadow();
    let visible = c
        .list_subtree(v1::ListSubtreeRequest {
            window: window(VISIBLE_TREE_ROWS, ""),
            root_id: AGENT_COORDINATOR.into(),
            min_depth: 0,
            max_depth: 1,
        })
        .await
        .unwrap();
    let titles: Vec<&str> = visible.rows.iter().map(|a| a.title.as_str()).collect();
    assert_eq!(
        titles,
        [
            "Coordinator",
            "Location stream",
            "Client",
            "PR watch",
            "Quality",
            "Geo fence",
            "Tile cache",
            "Ping schema"
        ]
    );
    let states: Vec<v1::AgentState> = visible.rows.iter().map(state).collect();
    use v1::AgentState::*;
    assert_eq!(
        states,
        [
            Waiting, NeedsYou, Waiting, Waiting, Running, Done, Done, Done
        ]
    );

    let missions = c
        .list_missions(v1::ListMissionsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    let counts = |id: &str| {
        missions
            .iter()
            .find(|m| rid(&m.r#ref) == id)
            .unwrap()
            .counts
            .unwrap()
    };
    let live = counts(MISSION_LIVE);
    let total = live.running
        + live.waiting
        + live.needs_you
        + live.queued
        + live.done
        + live.failed
        + live.stopped;
    assert_eq!(total, LIVE_COURIER_AGENT_COUNT);
    assert_eq!(total - u64::from(VISIBLE_TREE_ROWS), 118);
    assert_eq!((live.running, live.waiting), (18, 6));
    assert_eq!(
        (
            counts(MISSION_SEARCH).running,
            counts(MISSION_SEARCH).waiting
        ),
        (4, 1)
    );
    assert_eq!(counts(MISSION_IMPORT).waiting, 3);
    assert_eq!(counts(MISSION_USAGE).running, 2);
    assert_eq!(
        missions
            .iter()
            .find(|m| rid(&m.r#ref) == MISSION_LIVE)
            .unwrap()
            .request_count,
        2
    );

    let full = c
        .list_subtree(v1::ListSubtreeRequest {
            window: window(500, ""),
            root_id: AGENT_COORDINATOR.into(),
            min_depth: 0,
            max_depth: 0,
        })
        .await
        .unwrap()
        .rows;
    for title in ["Quality", "Offline suite", "Android tests", "iOS tests"] {
        assert!(
            full.iter().any(|a| a.title == title),
            "{title} present for the 4K scene"
        );
    }

    let waves = c
        .list_waves(v1::ListWavesRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    let w3 = waves.iter().find(|w| rid(&w.r#ref) == WAVE_03).unwrap();
    assert_eq!(
        (
            w3.finished_count,
            w3.required_count,
            w3.wake_receipt.is_none()
        ),
        (4, 6, true)
    );
    let markers = c
        .list_markers(v1::ListMarkersRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    let labels: Vec<&str> = markers.iter().map(|m| m.label.as_str()).collect();
    assert!(
        labels.contains(&"01 Location events · 38 turns")
            && labels.contains(&"02 Map prototype · 62 turns")
    );
    assert_eq!(COORDINATOR_DRAFT, "Check the offline state too.");

    let usage = c
        .list_usage(v1::ListUsageRequest {
            window: window(10, ""),
            account_key: None,
        })
        .await
        .unwrap()
        .rows;
    assert_eq!(usage.len(), 6);
    assert!(usage.iter().any(|u| rid(&u.r#ref) == "usage-coordinator"));
    let total_input: u64 = usage.iter().map(|u| u.input_tokens).sum();
    let total_cached: u64 = usage.iter().map(|u| u.cached_tokens).sum();
    let total_output: u64 = usage.iter().map(|u| u.output_tokens).sum();
    let total_cost: u64 = usage.iter().filter_map(|u| u.cost_micros).sum();
    let total_tokens = total_input + total_cached + total_output;
    assert_eq!(total_tokens, 1_240_000);
    assert_eq!(
        (total_cached * 100 / total_tokens, total_cost),
        (86, 8_420_000)
    );

    let requests = c
        .list_requests(v1::ListRequestsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    assert!(requests[0].blocking && rid(&requests[0].r#ref) == REQUEST_REFRESH);
    let Some(v1::owner_request::Body::Decision(decision)) = &requests[0].body else {
        panic!("decision")
    };
    assert_eq!(decision.question, "How often should we refresh the map?");
    assert!(
        decision
            .options
            .iter()
            .any(|o| o.option_key == "every-5s" && o.recommended)
    );

    let harnesses = c
        .list_harnesses(v1::ListHarnessesRequest {
            window: window(50, ""),
        })
        .await
        .unwrap()
        .rows;
    let by = |conn: v1::HarnessConnection| {
        harnesses
            .iter()
            .filter(|h| h.connection == Some(conn as i32))
            .count()
    };
    assert_eq!(
        (
            by(v1::HarnessConnection::Connected),
            by(v1::HarnessConnection::Available),
            by(v1::HarnessConnection::Disabled)
        ),
        (7, 9, 1)
    );
    assert!(harnesses.iter().any(|h| h.label == "Sample adapter 05"));
    let caps = c
        .list_capabilities(v1::ListCapabilitiesRequest {
            window: window(10, ""),
            harness_key: HARNESS_LOCAL_V1.into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .rows;
    use v1::CapabilitySupport as S;
    let symbols: Vec<S> = caps
        .iter()
        .map(|c| S::try_from(c.support.unwrap()).unwrap())
        .collect();
    assert_eq!(
        symbols,
        [
            S::Supported,
            S::Supported,
            S::Partial,
            S::Partial,
            S::Partial,
            S::Supported,
            S::Unavailable,
            S::Partial,
            S::Supported
        ]
    );
    let gpu = account(&c, ACCOUNT_STUDIO_GPU).await;
    assert_eq!(
        (gpu.slots_used, gpu.slots_total, gpu.cache_rate),
        (Some(3), Some(4), Some(0.89))
    );
    assert_eq!(pins_on(&c, ACCOUNT_NORTH).await.len(), 8);
    assert_eq!(pins_on(&c, ACCOUNT_CODEX_TEAM).await.len(), 6);
    assert_eq!(pins_on(&c, ACCOUNT_CODEX_STUDIO).await.len(), 0);
    let studio = account(&c, ACCOUNT_CODEX_STUDIO).await;
    assert_eq!(
        studio.status,
        Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32)
    );
    let history = c
        .list_route_history(v1::ListRouteHistoryRequest {
            window: window(10, ""),
            agent_id: Some(AGENT_MAP_VIEW.into()),
        })
        .await
        .unwrap()
        .rows;
    let rollover = history
        .iter()
        .find(|e| e.kind == Some(v1::RouteEventKind::Rollover as i32))
        .unwrap();
    assert_eq!(
        (
            rollover.from_account_key.as_str(),
            rollover.to_account_key.as_str(),
            rollover.pin_generation
        ),
        (ACCOUNT_CODEX_STUDIO, ACCOUNT_NORTH, 2)
    );

    let checks = c
        .list_pr_checks(v1::ListPrChecksRequest {
            window: window(20, ""),
            pr_id: PR_248.into(),
        })
        .await
        .unwrap()
        .rows;
    let passing = checks
        .iter()
        .filter(|c| c.status == Some(v1::CheckStatus::Success as i32))
        .count();
    assert_eq!(passing, 7);
    let failing = checks
        .iter()
        .find(|c| c.status == Some(v1::CheckStatus::Failure as i32))
        .unwrap();
    assert_eq!(
        (failing.name.as_str(), rid(&failing.log_ref)),
        (CHECK_REPLAY_KEEPS_MARKER, "tests/replay.rs:184".to_owned())
    );
    let hunks = c
        .list_hunks(v1::ListHunksRequest {
            window: window(10, ""),
            file_id: "change-248-map".into(),
        })
        .await
        .unwrap()
        .rows;
    assert_eq!(
        (
            hunks[0].new_start,
            hunks[0].new_start + hunks[0].new_lines - 1
        ),
        (87, 89)
    );

    let envs = c
        .list_environments(v1::ListEnvironmentsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    assert_eq!(envs.iter().filter(|e| e.stale_since.is_none()).count(), 4);
    assert_eq!(
        envs.iter().find(|e| e.stale_since.is_some()).unwrap().name,
        "Build host"
    );
    let leases = c
        .list_leases(v1::ListLeasesRequest {
            window: window(20, ""),
            resource_key: None,
        })
        .await
        .unwrap()
        .rows;
    let local = |r: &str| {
        leases
            .iter()
            .filter(|l| l.environment_id == ENV_LOCAL && l.resource_key == r)
            .count()
    };
    assert_eq!(
        (local("compile"), local("cargo-build"), local("gpu")),
        (2, 1, 0)
    );
}

#[tokio::test]
async fn search_resolves_scope_prefixes_and_pages() {
    let (c, _controls) = shadow();
    let store = store(&c);
    let agents = store
        .search(
            "@map",
            v1::PageRequest {
                page_size: 5,
                page_token: String::new(),
            },
        )
        .await
        .unwrap();
    assert!(
        agents
            .rows
            .iter()
            .all(|h| h.kind == Some(v1::SearchKind::Agent as i32))
    );
    assert_eq!(agents.rows[0].label, "Map view");
    let prs = store
        .search("#248", v1::PageRequest::default())
        .await
        .unwrap();
    assert_eq!(prs.rows[0].label, "#248 Live courier tracking");
    let settings = store
        .search("/north", v1::PageRequest::default())
        .await
        .unwrap();
    assert!(
        settings
            .rows
            .iter()
            .any(|h| h.kind == Some(v1::SearchKind::Account as i32) && h.label == "North")
    );
    let commands = store.search(">", v1::PageRequest::default()).await.unwrap();
    assert!(
        commands
            .rows
            .iter()
            .all(|h| h.kind == Some(v1::SearchKind::Command as i32))
    );
    assert!(commands.rows.iter().any(|h| h.label == "Resume all"));
    let missions = store
        .search("~live", v1::PageRequest::default())
        .await
        .unwrap();
    assert_eq!(missions.rows[0].label, "Live courier tracking");
    let fuzzy = store
        .search(
            "wrkr 1",
            v1::PageRequest {
                page_size: 4,
                page_token: String::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(fuzzy.rows.len(), 4);
    let page = fuzzy.page.unwrap();
    assert!(page.has_more);
    let next = store
        .search(
            "wrkr 1",
            v1::PageRequest {
                page_size: 4,
                page_token: page.next_page_token,
            },
        )
        .await
        .unwrap();
    assert!(
        next.rows
            .iter()
            .all(|h| !fuzzy.rows.iter().any(|f| f.r#ref == h.r#ref))
    );
}

#[tokio::test]
async fn two_untriaged_follow_ups_gate_land_lane_until_both_are_triaged() {
    let (c, controls) = shadow();
    let store = store(&c);
    let node = |id: &'static str| {
        let c = c.clone();
        async move {
            c.list_nodes(v1::ListNodesRequest {
                window: window(20, ""),
            })
            .await
            .unwrap()
            .rows
            .into_iter()
            .find(|n| n.id == id)
            .unwrap()
        }
    };
    let land = |rev: u64| {
        let c = c.clone();
        async move {
            c.land_lane(v1::LandLaneRequest {
                meta: meta(
                    v1::Target {
                        node_id: Some(NODE_MAP_VIEW.into()),
                        ..target()
                    },
                    rev,
                ),
                head_sha: HEAD_248.into(),
                attestation_ref: None,
            })
            .await
            .unwrap()
        }
    };
    let reasons = |c: std::sync::Arc<dyn akort_client::AkortClient>| async move {
        let gate = c
            .get_lane_gate(v1::Target {
                node_id: Some(NODE_MAP_VIEW.into()),
                ..target()
            })
            .await
            .unwrap();
        let rows = c
            .list_blockers(v1::ListBlockersRequest {
                window: window(50, ""),
                blockers: gate.blockers_ref.clone(),
            })
            .await
            .unwrap()
            .rows;
        let mut reasons: Vec<String> = rows.into_iter().map(|b| b.reason_code).collect();
        reasons.sort();
        (gate, reasons)
    };

    let (gate, r) = reasons(c.clone()).await;
    assert!(!gate.eligible);
    assert_eq!(
        r,
        ["check_failed", "untriaged_follow_up", "untriaged_follow_up"]
    );
    let rev = node(NODE_MAP_VIEW).await.revision;
    let rejected = land(rev).await;
    assert_eq!(
        (phase(&rejected), issue_code(&rejected)),
        (v1::ReceiptPhase::Rejected, Some(v1::IssueCode::GateBlocked))
    );
    assert_eq!(rejected.issue.as_ref().unwrap().blocker_count, Some(3));
    let mark = c
        .mark_done(v1::MarkDoneRequest {
            meta: meta(
                v1::Target {
                    node_id: Some(NODE_MAP_VIEW.into()),
                    ..target()
                },
                rev,
            ),
            attestation: None,
        })
        .await
        .unwrap();
    assert_eq!(issue_code(&mark), Some(v1::IssueCode::GateBlocked));

    let stale = land(rev - 1).await;
    assert_eq!(issue_code(&stale), Some(v1::IssueCode::RevisionConflict));

    store.open_environment_interest();
    store.start();
    until(&store, |s| s.findings.len() == 5).await;
    let snapshot = store.snapshot();
    assert_eq!(snapshot.untriaged(NODE_MAP_VIEW).len(), 2);

    let missing_reason = store
        .triage_finding(
            FOLLOW_UP_RECONNECT_TIMER,
            v1::TriageDisposition::Deferred,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        issue_code(&missing_reason),
        Some(v1::IssueCode::InvalidArgument)
    );
    let first = store
        .triage_finding(
            FOLLOW_UP_RECONNECT_TIMER,
            v1::TriageDisposition::FixNow,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(phase(&first), v1::ReceiptPhase::Completed);
    until(&store, |s| s.untriaged(NODE_MAP_VIEW).len() == 1).await;
    let (_, r) = reasons(c.clone()).await;
    assert_eq!(r, ["check_failed", "untriaged_follow_up"]);

    let second = store
        .triage_finding(
            FOLLOW_UP_REPLAY_TEST,
            v1::TriageDisposition::Deferred,
            Some("after the offline suite lands".into()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(phase(&second), v1::ReceiptPhase::Completed);
    let (gate, r) = reasons(c.clone()).await;
    assert_eq!(r, ["check_failed"]);
    assert!(!gate.eligible);
    assert_eq!(
        issue_code(&land(rev).await),
        Some(v1::IssueCode::GateBlocked)
    );

    inject(
        &controls,
        ScenarioInput::CiCheck {
            pr_id: PR_248.into(),
            check_name: CHECK_REPLAY_KEEPS_MARKER.into(),
            status: v1::CheckStatus::Success,
        },
    )
    .await;
    let (gate, r) = reasons(c.clone()).await;
    assert!(gate.eligible && r.is_empty());
    let landed = land(rev).await;
    assert_eq!(phase(&landed), v1::ReceiptPhase::Completed);
    let prs = c
        .list_prs(v1::ListPrsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    assert_eq!(
        prs.iter()
            .find(|p| rid(&p.r#ref) == PR_248)
            .unwrap()
            .queue_state,
        Some(v1::MergeQueueState::Merged as i32)
    );
    store.close();
}

#[tokio::test]
async fn review_submit_follow_ups_gate_a_fresh_head() {
    let (c, controls) = shadow();
    let triage = |id: String| {
        let c = c.clone();
        async move {
            let f = c
                .list_findings(v1::ListFindingsRequest {
                    window: window(50, ""),
                })
                .await
                .unwrap()
                .rows
                .into_iter()
                .find(|f| rid(&f.r#ref) == id)
                .unwrap();
            c.triage_finding(v1::TriageFindingRequest {
                meta: meta(
                    v1::Target {
                        entity_id: Some(id),
                        ..target()
                    },
                    f.r#ref.unwrap().revision,
                ),
                disposition: Some(v1::TriageDisposition::FixNow as i32),
                ..Default::default()
            })
            .await
            .unwrap()
        }
    };
    for id in [FOLLOW_UP_RECONNECT_TIMER, FOLLOW_UP_REPLAY_TEST] {
        assert_eq!(phase(&triage(id.into()).await), v1::ReceiptPhase::Completed);
    }
    inject(
        &controls,
        ScenarioInput::PushHead {
            pr_id: PR_248.into(),
            head_sha: "c4d1e2f".into(),
        },
    )
    .await;
    inject(
        &controls,
        ScenarioInput::CiCheck {
            pr_id: PR_248.into(),
            check_name: "build".into(),
            status: v1::CheckStatus::Success,
        },
    )
    .await;
    let gate = c
        .get_lane_gate(v1::Target {
            node_id: Some(NODE_MAP_VIEW.into()),
            ..target()
        })
        .await
        .unwrap();
    assert!(!gate.eligible, "stale head requires a fresh review");

    let node = c
        .list_nodes(v1::ListNodesRequest {
            window: window(20, ""),
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .find(|n| n.id == NODE_MAP_VIEW)
        .unwrap();
    let follow_up = |kind: v1::FollowUpKind, summary: &str| v1::FollowUp {
        kind: Some(kind as i32),
        summary: summary.into(),
        affected_node_id: NODE_MAP_VIEW.into(),
        evidence_ref: None,
        anchors: vec![],
        code_kind: None,
        silent_false_pass: false,
    };
    let review = c
        .review_submit(v1::ReviewSubmitRequest {
            meta: meta(
                v1::Target {
                    node_id: Some(NODE_MAP_VIEW.into()),
                    ..target()
                },
                node.revision,
            ),
            reviewed_sha: "c4d1e2f".into(),
            review_slot_id: "slot-route-replay".into(),
            review_generation: node.review_generation,
            review_round: 0,
            verdict: Some(v1::ReviewVerdict {
                verdict: Some(v1::Verdict::Approve as i32),
                blocking_findings: vec![],
                follow_ups: vec![
                    follow_up(
                        v1::FollowUpKind::Invariant,
                        "Marker ordinal stays monotonic",
                    ),
                    follow_up(v1::FollowUpKind::Cleanup, "Drop the legacy map tile shim"),
                ],
                batch_ref: None,
            }),
        })
        .await
        .unwrap();
    assert_eq!(phase(&review), v1::ReceiptPhase::Completed);
    let gate = c
        .get_lane_gate(v1::Target {
            node_id: Some(NODE_MAP_VIEW.into()),
            ..target()
        })
        .await
        .unwrap();
    assert_eq!(gate.blocker_count, 2);
    let new: Vec<String> = c
        .list_findings(v1::ListFindingsRequest {
            window: window(50, ""),
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .filter(|f| f.reviewed_sha == "c4d1e2f" && f.disposition.is_none())
        .map(|f| rid(&f.r#ref))
        .collect();
    assert_eq!(new.len(), 2);
    for id in new {
        triage(id).await;
    }
    let gate = c
        .get_lane_gate(v1::Target {
            node_id: Some(NODE_MAP_VIEW.into()),
            ..target()
        })
        .await
        .unwrap();
    assert!(gate.eligible);
}

#[tokio::test]
async fn file_grants_and_compaction_are_atomic() {
    let (c, _controls) = shadow();
    let grant = c
        .grant_files(v1::GrantFilesRequest {
            meta: meta(
                v1::Target {
                    node_id: Some(NODE_FALLBACK_MARKER.into()),
                    ..target()
                },
                0,
            ),
            repo_id: "atlas-app".into(),
            ownership_version: 0,
            paths: vec![STREAM_RS.into(), "src/location/marker.rs".into()],
            batch_ref: None,
        })
        .await
        .unwrap();
    assert_eq!(issue_code(&grant), Some(v1::IssueCode::GateBlocked));
    assert_eq!(rid(&grant.issue.as_ref().unwrap().winner), "lock-stream");
    let locks = c
        .list_file_locks(v1::ListFileLocksRequest {
            window: window(10, ""),
            repo_id: "atlas-app".into(),
        })
        .await
        .unwrap()
        .rows;
    assert_eq!(locks.len(), 2, "no partial grant");

    let nodes = c
        .list_nodes(v1::ListNodesRequest {
            window: window(20, ""),
        })
        .await
        .unwrap()
        .rows;
    let rev = |id: &str| nodes.iter().find(|n| n.id == id).unwrap().revision;
    let compact = |selection: Vec<v1::NodeRevisionPrecondition>| {
        let c = c.clone();
        async move {
            c.compact_plan(v1::CompactPlanRequest {
                meta: meta(
                    v1::Target {
                        entity_id: Some(MILESTONE_01.into()),
                        ..target()
                    },
                    0,
                ),
                milestone_id: MILESTONE_01.into(),
                selection,
                selection_ref: None,
            })
            .await
            .unwrap()
        }
    };
    let pre = |id: &str, r: u64| v1::NodeRevisionPrecondition {
        node_id: id.into(),
        expected_revision: r,
    };
    assert_eq!(
        issue_code(&compact(vec![]).await),
        Some(v1::IssueCode::InvalidArgument)
    );
    let locked = compact(vec![
        pre(NODE_POSITION_EVENT, rev(NODE_POSITION_EVENT)),
        pre(NODE_MAP_VIEW, rev(NODE_MAP_VIEW)),
    ])
    .await;
    assert_eq!(issue_code(&locked), Some(v1::IssueCode::GateBlocked));
    let stale = compact(vec![pre(NODE_POSITION_EVENT, rev(NODE_POSITION_EVENT) - 1)]).await;
    assert_eq!(issue_code(&stale), Some(v1::IssueCode::RevisionConflict));
    let dup = compact(vec![
        pre(NODE_POSITION_EVENT, rev(NODE_POSITION_EVENT)),
        pre(NODE_POSITION_EVENT, rev(NODE_POSITION_EVENT)),
    ])
    .await;
    assert_eq!(issue_code(&dup), Some(v1::IssueCode::InvalidArgument));
    assert_eq!(
        c.list_nodes(v1::ListNodesRequest {
            window: window(20, "")
        })
        .await
        .unwrap()
        .rows
        .len(),
        7
    );
    let folded = compact(vec![pre(NODE_POSITION_EVENT, rev(NODE_POSITION_EVENT))]).await;
    assert_eq!(phase(&folded), v1::ReceiptPhase::Completed);
    assert_eq!(
        c.list_nodes(v1::ListNodesRequest {
            window: window(20, "")
        })
        .await
        .unwrap()
        .rows
        .len(),
        6
    );
    let range = c
        .list_milestone_range(v1::ListMilestoneRangeRequest {
            window: window(50, ""),
            milestone_id: MILESTONE_01.into(),
            from_ordinal: 19,
            to_ordinal: 0,
        })
        .await
        .unwrap()
        .rows;
    assert_eq!(
        range.iter().map(|a| a.node_id.as_str()).collect::<Vec<_>>(),
        [NODE_POSITION_EVENT]
    );
}

#[tokio::test]
async fn reconnecting_overlay_never_cascades_and_recovers_instantly() {
    let (c, controls) = shadow();
    let before = c
        .list_missions(v1::ListMissionsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    let map_pin = pin(&c, AGENT_MAP_VIEW).await.unwrap();
    inject(
        &controls,
        ScenarioInput::LinkDown {
            agent_ids: vec![AGENT_MAP_VIEW.into()],
        },
    )
    .await;
    for _ in 0..3 {
        inject(&controls, ScenarioInput::AdvanceClock { seconds: 7 }).await;
    }
    let map = agent(&c, AGENT_MAP_VIEW).await;
    assert_eq!(state(&map), v1::AgentState::Running);
    let overlay = map.overlay.clone().unwrap();
    assert_eq!(overlay.attempt, 4);
    assert_eq!(
        overlay.error.unwrap().class,
        Some(v1::ErrorClass::TransientNetwork as i32)
    );
    assert_eq!(
        state(&agent(&c, AGENT_COORDINATOR).await),
        v1::AgentState::Waiting
    );
    assert_eq!(
        pin(&c, AGENT_MAP_VIEW).await.unwrap(),
        map_pin,
        "same pin and session"
    );
    let during = c
        .list_missions(v1::ListMissionsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    let live = |ms: &[v1::Mission]| {
        ms.iter()
            .find(|m| rid(&m.r#ref) == MISSION_LIVE)
            .unwrap()
            .clone()
    };
    assert_eq!(
        live(&during).counts,
        live(&before).counts,
        "no [failed] cascade"
    );
    assert_eq!(live(&during).request_count, 2, "no new Needs you item");

    inject(
        &controls,
        ScenarioInput::CompleteChild {
            agent_id: AGENT_EVENTS.into(),
        },
    )
    .await;
    inject(
        &controls,
        ScenarioInput::CompleteChild {
            agent_id: AGENT_EVENTS.into(),
        },
    )
    .await;
    let w3 = |c: std::sync::Arc<dyn akort_client::AkortClient>| async move {
        c.list_waves(v1::ListWavesRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .find(|w| rid(&w.r#ref) == WAVE_03)
        .unwrap()
    };
    assert_eq!(
        w3(c.clone()).await.finished_count,
        5,
        "sibling delivered exactly once"
    );

    inject(
        &controls,
        ScenarioInput::LinkUp {
            recovery_paused: vec![],
        },
    )
    .await;
    let map = agent(&c, AGENT_MAP_VIEW).await;
    assert!(map.overlay.is_none());
    assert_eq!(state(&map), v1::AgentState::Running);
    assert_eq!(
        pin(&c, AGENT_MAP_VIEW).await.unwrap().generation,
        map_pin.generation
    );
    assert_eq!(controls.wake_count(), 0, "barrier still armed");

    inject(
        &controls,
        ScenarioInput::CompleteChild {
            agent_id: AGENT_MAP_VIEW.into(),
        },
    )
    .await;
    inject(
        &controls,
        ScenarioInput::CompleteChild {
            agent_id: AGENT_MAP_VIEW.into(),
        },
    )
    .await;
    let wave = w3(c.clone()).await;
    assert_eq!(
        (wave.finished_count, wave.wake_receipt.is_some()),
        (6, true)
    );
    assert_eq!(controls.wake_count(), 1, "exactly one wave wake");
    assert_eq!(
        state(&agent(&c, AGENT_COORDINATOR).await),
        v1::AgentState::Running
    );
}

#[tokio::test]
async fn completions_for_a_disconnected_parent_queue_until_link_up() {
    let (c, controls) = shadow();
    inject(
        &controls,
        ScenarioInput::LinkDown {
            agent_ids: vec![AGENT_LOCATION_STREAM.into()],
        },
    )
    .await;
    inject(
        &controls,
        ScenarioInput::CompleteChild {
            agent_id: AGENT_EVENTS.into(),
        },
    )
    .await;
    let wave = || {
        let c = c.clone();
        async move {
            c.list_waves(v1::ListWavesRequest {
                window: window(10, ""),
            })
            .await
            .unwrap()
            .rows
            .into_iter()
            .find(|w| rid(&w.r#ref) == WAVE_03)
            .unwrap()
        }
    };
    assert_eq!(wave().await.finished_count, 4);
    inject(
        &controls,
        ScenarioInput::LinkUp {
            recovery_paused: vec![],
        },
    )
    .await;
    assert_eq!(wave().await.finished_count, 5);
    inject(
        &controls,
        ScenarioInput::LinkUp {
            recovery_paused: vec![],
        },
    )
    .await;
    assert_eq!(wave().await.finished_count, 5);
}

#[tokio::test]
async fn provider_error_classes_follow_their_contract() {
    let (c, controls) = shadow();
    inject(
        &controls,
        ScenarioInput::MicroRateLimit {
            account_key: ACCOUNT_NORTH.into(),
            retry_after_ms: 4_000,
        },
    )
    .await;
    let map = agent(&c, AGENT_MAP_VIEW).await;
    let error = map.overlay.unwrap().error.unwrap();
    assert_eq!(
        (error.class, error.retry_after_ms),
        (Some(v1::ErrorClass::MicroRateLimit as i32), Some(4_000))
    );
    assert_eq!(
        pin(&c, AGENT_MAP_VIEW).await.unwrap().account_key,
        ACCOUNT_NORTH,
        "burst 429 retains the pin"
    );
    inject(&controls, ScenarioInput::AdvanceClock { seconds: 5 }).await;
    assert!(agent(&c, AGENT_MAP_VIEW).await.overlay.is_none());

    inject(
        &controls,
        ScenarioInput::SessionLost {
            agent_id: AGENT_EVENTS.into(),
        },
    )
    .await;
    assert_eq!(
        agent(&c, AGENT_EVENTS)
            .await
            .overlay
            .unwrap()
            .error
            .unwrap()
            .class,
        Some(v1::ErrorClass::SessionLost as i32)
    );
    inject(&controls, ScenarioInput::AdvanceClock { seconds: 1 }).await;
    let events = agent(&c, AGENT_EVENTS).await;
    assert!(events.overlay.is_none());
    assert_eq!(
        state(&events),
        v1::AgentState::Running,
        "reattached without replay"
    );

    let before = pin(&c, AGENT_MAP_VIEW).await.unwrap();
    inject(
        &controls,
        ScenarioInput::MacroQuotaExhausted {
            account_key: ACCOUNT_NORTH.into(),
        },
    )
    .await;
    let after = pin(&c, AGENT_MAP_VIEW).await.unwrap();
    assert_eq!(
        (after.account_key.as_str(), after.generation),
        (ACCOUNT_CODEX_TEAM, before.generation + 1),
        "Tier 1 rollover"
    );
    let north = account(&c, ACCOUNT_NORTH).await;
    assert_eq!(
        north.status,
        Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32)
    );
    assert!(north.resets_at.is_some());

    let fatal = c
        .spawn(v1::SpawnRequest {
            meta: meta(target(), 0),
            parent_id: AGENT_COORDINATOR.into(),
            role_key: "worker".into(),
            route_ref: Some(v1::Ref {
                kind: "account".into(),
                id: ACCOUNT_NORTH.into(),
                revision: 0,
                environment_id: ENV_LOCAL.into(),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        issue_code(&fatal),
        Some(v1::IssueCode::GateBlocked),
        "cooling account admits no spawn"
    );
}

#[tokio::test]
async fn keep_pins_drain_waits_for_zero_pins_before_disconnect() {
    let (c, controls) = shadow();
    let store = store(&c);
    let receipt = store
        .set_account_status(
            HARNESS_CODEX,
            ACCOUNT_NORTH,
            v1::AccountLifecycleStatus::AccountStatusDisconnected,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
        .await
        .unwrap();
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted);
    let north = account(&c, ACCOUNT_NORTH).await;
    assert_eq!(
        north.status,
        Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32)
    );
    assert_eq!(
        north.pending_status,
        Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32)
    );
    let pinned = pins_on(&c, ACCOUNT_NORTH).await;
    assert_eq!(pinned.len(), 8, "DRAINING preserves active pins");

    let replay = c
        .get_receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.into(),
            device_id: DEVICE.into(),
            client_request_id: receipt.client_request_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(
        replay.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(receipt.clone()))
    );

    let blocked = store
        .spawn(
            AGENT_COORDINATOR,
            "worker",
            Some(v1::Ref {
                kind: "account".into(),
                id: ACCOUNT_NORTH.into(),
                revision: 0,
                environment_id: ENV_LOCAL.into(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(issue_code(&blocked), Some(v1::IssueCode::GateBlocked));
    let pooled = store
        .spawn(
            AGENT_COORDINATOR,
            "worker",
            Some(v1::Ref {
                kind: "pool".into(),
                id: POOL_CODEX_ATLAS.into(),
                revision: 0,
                environment_id: ENV_LOCAL.into(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(phase(&pooled), v1::ReceiptPhase::Completed);
    assert_eq!(
        pin(&c, &rid(&pooled.result)).await.unwrap().account_key,
        ACCOUNT_CODEX_TEAM
    );

    for (index, p) in pinned.iter().enumerate() {
        inject(
            &controls,
            ScenarioInput::CompleteChild {
                agent_id: p.agent_id.clone(),
            },
        )
        .await;
        let status = account(&c, ACCOUNT_NORTH).await.status;
        let expected = if index + 1 < pinned.len() {
            v1::AccountLifecycleStatus::AccountStatusDraining
        } else {
            v1::AccountLifecycleStatus::AccountStatusDisconnected
        };
        assert_eq!(status, Some(expected as i32));
    }
    assert!(pins_on(&c, ACCOUNT_NORTH).await.is_empty());
    assert!(account(&c, ACCOUNT_NORTH).await.pending_status.is_none());
    let reactivate = store
        .set_account_status(
            HARNESS_CODEX,
            ACCOUNT_NORTH,
            v1::AccountLifecycleStatus::AccountStatusActive,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
        .await
        .unwrap();
    assert_eq!(
        phase(&reactivate),
        v1::ReceiptPhase::Completed,
        "ACTIVE reconnects a DISCONNECTED account"
    );
    let north = account(&c, ACCOUNT_NORTH).await;
    assert_eq!(
        (north.status, north.health),
        (
            Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            Some(v1::AccountHealth::Unknown as i32)
        )
    );
    assert!(north.measured_at.is_none());
}

#[tokio::test]
async fn force_migrate_drain_reconciles_each_pin_once() {
    let (c, _controls) = shadow();
    let store = store(&c);
    let pinned = pins_on(&c, ACCOUNT_NORTH).await;
    let receipt = store
        .set_account_status(
            HARNESS_CODEX,
            ACCOUNT_NORTH,
            v1::AccountLifecycleStatus::AccountStatusDisconnected,
            v1::AccountDrainPolicy::AccountDrainForceMigratePins,
        )
        .await
        .unwrap();
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    assert_eq!(
        account(&c, ACCOUNT_NORTH).await.status,
        Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32)
    );
    assert!(pins_on(&c, ACCOUNT_NORTH).await.is_empty());
    for old in &pinned {
        let new = pin(&c, &old.agent_id).await.unwrap();
        assert_eq!(
            (new.account_key.as_str(), new.generation),
            (ACCOUNT_CODEX_TEAM, old.generation + 1)
        );
        let history = c
            .list_route_history(v1::ListRouteHistoryRequest {
                window: window(50, ""),
                agent_id: Some(old.agent_id.clone()),
            })
            .await
            .unwrap()
            .rows;
        let migrations = history
            .iter()
            .filter(|e| e.reason_code == "forced_drain")
            .count();
        assert_eq!(
            migrations, 1,
            "one deterministic rollover per old generation"
        );
    }

    store
        .set_account_status(
            HARNESS_CLAUDE,
            ACCOUNT_CLAUDE_MAX,
            v1::AccountLifecycleStatus::AccountStatusDraining,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
        .await
        .unwrap();
    let stop = store
        .set_account_status(
            HARNESS_CLAUDE,
            ACCOUNT_CLAUDE_TEAM,
            v1::AccountLifecycleStatus::AccountStatusDisabled,
            v1::AccountDrainPolicy::AccountDrainForceMigratePins,
        )
        .await
        .unwrap();
    assert_eq!(phase(&stop), v1::ReceiptPhase::Completed);
    assert_eq!(
        state(&agent(&c, AGENT_LOCATION_STREAM).await),
        v1::AgentState::Stopped,
        "scoped stop when no eligible account"
    );
    assert!(pin(&c, AGENT_LOCATION_STREAM).await.is_none());
}

struct Probe {
    c: std::sync::Arc<dyn akort_client::AkortClient>,
    controls: akort_client::ShadowControls,
    store: akort_client::AkortStore,
    id: String,
}

async fn probe_on_tier_two(failback: v1::FailbackPolicy, fill_gpu: bool) -> Probe {
    let (c, controls) = shadow();
    let store = store(&c);
    let entry = |route: v1::RouteTarget| v1::FallbackEntry {
        route: Some(route),
        ..Default::default()
    };
    let local = |h: &str, m: &str, p: &str| v1::RouteTarget {
        environment_id: ENV_LOCAL.into(),
        harness_key: h.into(),
        model_key: m.into(),
        pool_key: p.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    let qwen = v1::RouteTarget {
        environment_id: ENV_STUDIO.into(),
        harness_key: HARNESS_LOCAL_V1.into(),
        model_key: MODEL_QWEN.into(),
        pool_key: POOL_STUDIO_GPU.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32),
    };
    let policy = v1::FallbackPolicy {
        scope: Some(v1::fallback_policy::Scope::RoleKey(ROLE_PROBE.into())),
        primary: Some(local(HARNESS_CLAUDE, MODEL_CLAUDE_OPUS, POOL_CLAUDE)),
        trigger: Some(v1::FallbackTrigger {
            on_macro_quota: true,
            on_provider_outage_after_secs: Some(60),
            on_model_error: true,
            on_offline_use_local: true,
        }),
        failback: Some(failback as i32),
        ..Default::default()
    };
    let mut wrong = qwen.clone();
    wrong.execution_mode = Some(v1::RouteExecutionMode::LocalExecution as i32);
    let rejected = store
        .set_fallback_policy(policy.clone(), vec![entry(wrong)])
        .await
        .unwrap();
    assert_eq!(
        issue_code(&rejected),
        Some(v1::IssueCode::InvalidArgument),
        "mode must match the inference host"
    );
    let set = store
        .set_fallback_policy(
            policy,
            vec![
                entry(local(HARNESS_CODEX, MODEL_GPT5, POOL_CODEX_ATLAS)),
                entry(local(HARNESS_ANTIGRAVITY, MODEL_NEON, POOL_ANTIGRAVITY)),
                entry(qwen),
            ],
        )
        .await
        .unwrap();
    assert_eq!(phase(&set), v1::ReceiptPhase::Completed);
    let team = v1::Ref {
        kind: "account".into(),
        id: ACCOUNT_CLAUDE_TEAM.into(),
        revision: 0,
        environment_id: ENV_LOCAL.into(),
    };
    let spawned = store
        .spawn(AGENT_COORDINATOR, ROLE_PROBE, Some(team))
        .await
        .unwrap();
    let id = rid(&spawned.result);
    let p = Probe {
        c,
        controls,
        store,
        id,
    };
    let current = |p: &Probe| {
        let (c, id) = (p.c.clone(), p.id.clone());
        async move { pin(&c, &id).await.unwrap() }
    };
    assert_eq!(
        (
            current(&p).await.account_key.as_str(),
            current(&p).await.generation
        ),
        (ACCOUNT_CLAUDE_TEAM, 1)
    );

    inject(
        &p.controls,
        ScenarioInput::ProviderOutage {
            account_key: ACCOUNT_CLAUDE_TEAM.into(),
        },
    )
    .await;
    inject(&p.controls, ScenarioInput::AdvanceClock { seconds: 30 }).await;
    assert_eq!(
        current(&p).await.account_key,
        ACCOUNT_CLAUDE_TEAM,
        "below the sustained-outage threshold"
    );
    assert_eq!(
        state(&agent(&p.c, AGENT_COORDINATOR).await),
        v1::AgentState::Waiting
    );
    inject(&p.controls, ScenarioInput::AdvanceClock { seconds: 31 }).await;
    let tier1 = current(&p).await;
    assert_eq!(
        (tier1.account_key.as_str(), tier1.generation),
        (ACCOUNT_CLAUDE_MAX, 2),
        "Tier 1: another eligible Claude profile"
    );
    assert_eq!(
        pin(&p.c, AGENT_COORDINATOR).await.unwrap().account_key,
        ACCOUNT_CLAUDE_TEAM,
        "no threshold configured for the coordinator"
    );

    inject(
        &p.controls,
        ScenarioInput::MacroQuotaExhausted {
            account_key: ACCOUNT_CLAUDE_MAX.into(),
        },
    )
    .await;
    let codex = current(&p).await;
    assert_eq!(
        (
            codex.route.as_ref().unwrap().harness_key.as_str(),
            codex.account_key.as_str(),
            codex.generation
        ),
        (HARNESS_CODEX, ACCOUNT_NORTH, 3)
    );
    inject(
        &p.controls,
        ScenarioInput::FatalConfig {
            agent_id: p.id.clone(),
        },
    )
    .await;
    let neon = current(&p).await;
    assert_eq!(
        (
            neon.route.as_ref().unwrap().model_key.as_str(),
            neon.account_key.as_str(),
            neon.generation
        ),
        (MODEL_NEON, ACCOUNT_ANTIGRAVITY_MAIN, 4)
    );

    if fill_gpu {
        let lease =
            p.c.acquire_lease(v1::AcquireLeaseRequest {
                meta: meta(
                    v1::Target {
                        entity_id: Some(ENV_STUDIO.into()),
                        ..target()
                    },
                    0,
                ),
                resource_key: "gpu".into(),
                holder_id: "vllm-session-4".into(),
                slots: 1,
                phase: None,
                plan_node_id: String::new(),
            })
            .await
            .unwrap();
        assert_eq!(phase(&lease), v1::ReceiptPhase::Completed);
    }
    inject(
        &p.controls,
        ScenarioInput::FatalConfig {
            agent_id: p.id.clone(),
        },
    )
    .await;
    p
}

#[tokio::test]
async fn full_studio_gpu_leaves_no_usable_tier_two_route() {
    let p = probe_on_tier_two(v1::FailbackPolicy::FailbackNewAgentsImmediately, true).await;
    let current = pin(&p.c, &p.id).await.unwrap();
    assert_eq!(
        (current.account_key.as_str(), current.generation),
        (ACCOUNT_ANTIGRAVITY_MAIN, 4)
    );
    assert_eq!(
        state(&agent(&p.c, &p.id).await),
        v1::AgentState::Failed,
        "actionable route failure"
    );
}

async fn assert_on_qwen(p: &Probe) -> v1::Pin {
    let qwen = pin(&p.c, &p.id).await.unwrap();
    let route = qwen.route.clone().unwrap();
    assert_eq!(
        (
            route.model_key.as_str(),
            route.environment_id.as_str(),
            qwen.generation
        ),
        (MODEL_QWEN, ENV_STUDIO, 5)
    );
    assert_eq!(
        route.execution_mode,
        Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32)
    );
    assert!(qwen.inference_slot_lease_id.is_some());
    assert_eq!(account(&p.c, ACCOUNT_STUDIO_GPU).await.slots_used, Some(4));
    let probe = agent(&p.c, &p.id).await;
    assert_eq!(
        probe.execution_environment_id, ENV_LOCAL,
        "origin keeps execution authority"
    );
    inject(
        &p.controls,
        ScenarioInput::ToolProposal {
            agent_id: p.id.clone(),
            call_id: "call-1".into(),
        },
    )
    .await;
    inject(
        &p.controls,
        ScenarioInput::ToolProposal {
            agent_id: p.id.clone(),
            call_id: "call-1".into(),
        },
    )
    .await;
    let executions = p.controls.tool_executions();
    assert_eq!(executions.len(), 1);
    assert_eq!(executions["call-1"], ENV_LOCAL);
    qwen
}

async fn assert_failed_back(p: &Probe, generation: u64) {
    let back = pin(&p.c, &p.id).await.unwrap();
    assert_eq!(
        (
            back.account_key.as_str(),
            back.generation,
            back.inference_slot_lease_id.as_deref()
        ),
        (ACCOUNT_CLAUDE_TEAM, generation, None)
    );
    assert_eq!(
        account(&p.c, ACCOUNT_STUDIO_GPU).await.slots_used,
        Some(3),
        "one released lease"
    );
    let history =
        p.c.list_route_history(v1::ListRouteHistoryRequest {
            window: window(50, ""),
            agent_id: Some(p.id.clone()),
        })
        .await
        .unwrap()
        .rows;
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == Some(v1::RouteEventKind::Failback as i32))
            .count(),
        1
    );
    assert_eq!(agent(&p.c, &p.id).await.execution_environment_id, ENV_LOCAL);
    let handoffs =
        p.c.list_handoffs(v1::ListHandoffsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    assert!(
        handoffs.is_empty(),
        "fallback and failback never hand off authority"
    );
    assert_eq!(p.controls.tool_executions().len(), 1);
}

#[tokio::test]
async fn failback_new_agents_immediately_keeps_active_fallback_pins() {
    let p = probe_on_tier_two(v1::FailbackPolicy::FailbackNewAgentsImmediately, false).await;
    let qwen = assert_on_qwen(&p).await;
    inject(
        &p.controls,
        ScenarioInput::ProviderRecovered {
            account_key: ACCOUNT_CLAUDE_TEAM.into(),
        },
    )
    .await;
    inject(
        &p.controls,
        ScenarioInput::TurnBoundary {
            agent_id: p.id.clone(),
        },
    )
    .await;
    assert_eq!(
        pin(&p.c, &p.id).await.unwrap().generation,
        qwen.generation,
        "active fallback pin preserved"
    );
    let fresh = p
        .store
        .spawn(AGENT_COORDINATOR, ROLE_PROBE, None)
        .await
        .unwrap();
    assert_eq!(
        pin(&p.c, &rid(&fresh.result)).await.unwrap().account_key,
        ACCOUNT_CLAUDE_TEAM,
        "new agents start on the primary"
    );
}

#[tokio::test]
async fn failback_next_turn_moves_at_a_safe_boundary() {
    let p = probe_on_tier_two(v1::FailbackPolicy::FailbackNextTurn, false).await;
    let qwen = assert_on_qwen(&p).await;
    inject(
        &p.controls,
        ScenarioInput::ProviderRecovered {
            account_key: ACCOUNT_CLAUDE_TEAM.into(),
        },
    )
    .await;
    assert_eq!(pin(&p.c, &p.id).await.unwrap().generation, qwen.generation);
    inject(
        &p.controls,
        ScenarioInput::TurnBoundary {
            agent_id: p.id.clone(),
        },
    )
    .await;
    assert_failed_back(&p, qwen.generation + 1).await;
}

#[tokio::test]
async fn failback_manual_waits_for_an_explicit_switch() {
    let p = probe_on_tier_two(v1::FailbackPolicy::FailbackManual, false).await;
    let qwen = assert_on_qwen(&p).await;
    inject(
        &p.controls,
        ScenarioInput::ProviderRecovered {
            account_key: ACCOUNT_CLAUDE_TEAM.into(),
        },
    )
    .await;
    inject(
        &p.controls,
        ScenarioInput::TurnBoundary {
            agent_id: p.id.clone(),
        },
    )
    .await;
    assert_eq!(pin(&p.c, &p.id).await.unwrap().generation, qwen.generation);
    let stale = p.store.failback(&p.id, qwen.generation - 1).await.unwrap();
    assert_eq!(issue_code(&stale), Some(v1::IssueCode::RevisionConflict));
    let switched = p.store.failback(&p.id, qwen.generation).await.unwrap();
    assert_eq!(phase(&switched), v1::ReceiptPhase::Completed);
    assert_failed_back(&p, qwen.generation + 1).await;
}

#[tokio::test]
async fn handoff_requires_the_next_fence() {
    let (c, controls) = shadow();
    let mission_target = || v1::Target {
        mission_id: Some(MISSION_LIVE.into()),
        ..target()
    };
    let handoff = |fence: u64, dest: &str, checkpoint: Option<v1::Ref>| {
        let c = c.clone();
        let dest = dest.to_owned();
        async move {
            c.handoff_mission(v1::HandoffMissionRequest {
                meta: meta(mission_target(), 0),
                destination_id: dest,
                checkpoint_ref: checkpoint,
                handoff_fence: fence,
            })
            .await
            .unwrap()
        }
    };
    let prepare = |dest: &str, epoch: u64, checkpoint: v1::Ref| {
        let c = c.clone();
        let dest = dest.to_owned();
        async move {
            c.prepare_transfer(v1::PrepareTransferRequest {
                meta: meta(
                    v1::Target {
                        entity_id: Some(dest),
                        ..mission_target()
                    },
                    epoch,
                ),
                transfer_ref: Some(checkpoint),
            })
            .await
            .unwrap()
        }
    };

    assert_eq!(
        issue_code(&handoff(2, ENV_STUDIO, None).await),
        Some(v1::IssueCode::InvalidArgument)
    );
    let paused = c
        .pause_tree(v1::PauseTreeRequest {
            meta: meta(mission_target(), 1),
        })
        .await
        .unwrap();
    assert_eq!(phase(&paused), v1::ReceiptPhase::Completed);
    let ckpt1 = controls
        .mission_checkpoint(MISSION_LIVE)
        .expect("pause records checkpoint");

    assert_eq!(
        issue_code(&handoff(1, ENV_STUDIO, Some(ckpt1.clone())).await),
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(
        issue_code(&handoff(2, ENV_BUILD, Some(ckpt1.clone())).await),
        Some(v1::IssueCode::OwnershipUncertain)
    );
    assert_eq!(
        issue_code(&handoff(2, ENV_STUDIO, Some(ckpt1.clone())).await),
        Some(v1::IssueCode::GateBlocked),
        "unprepared handoff is blocked"
    );

    let prepared = prepare(ENV_STUDIO, 1, ckpt1.clone()).await;
    assert_eq!(phase(&prepared), v1::ReceiptPhase::Accepted);
    let handoff_id = prepared.result.expect("handoff ref").id;

    let unacked = handoff(2, ENV_STUDIO, Some(ckpt1.clone())).await;
    assert_eq!(issue_code(&unacked), Some(v1::IssueCode::GateBlocked));
    assert_eq!(
        unacked
            .issue
            .as_ref()
            .and_then(|i| i.blockers.as_ref())
            .map(|b| b.kind.as_str()),
        Some("transfer_acknowledgment")
    );
    controls
        .confirm_transfer(&handoff_id)
        .expect("confirm transfer");
    assert_eq!(
        phase(&handoff(2, ENV_STUDIO, Some(ckpt1)).await),
        v1::ReceiptPhase::Accepted
    );

    let mission_rev = c
        .list_missions(v1::ListMissionsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .find(|m| rid(&m.r#ref) == MISSION_LIVE)
        .unwrap()
        .r#ref
        .unwrap()
        .revision;
    let resumed = c
        .resume_tree(v1::ResumeTreeRequest {
            meta: meta(mission_target(), mission_rev),
        })
        .await
        .unwrap();
    assert_eq!(phase(&resumed), v1::ReceiptPhase::Completed);
    let paused_return = c
        .pause_tree(v1::PauseTreeRequest {
            meta: meta(mission_target(), resumed.revision),
        })
        .await
        .unwrap();
    assert_eq!(phase(&paused_return), v1::ReceiptPhase::Completed);
    let ckpt2 = controls
        .mission_checkpoint(MISSION_LIVE)
        .expect("fresh checkpoint for return");
    let prepared_return = prepare(ENV_LOCAL, 2, ckpt2.clone()).await;
    assert_eq!(phase(&prepared_return), v1::ReceiptPhase::Accepted);
    let return_id = prepared_return.result.expect("return handoff ref").id;
    controls
        .confirm_transfer(&return_id)
        .expect("confirm return transfer");
    assert_eq!(
        phase(&handoff(3, ENV_LOCAL, Some(ckpt2)).await),
        v1::ReceiptPhase::Accepted,
        "return also advances the fence after prepare + confirm"
    );
}

#[tokio::test]
async fn answering_races_resolve_to_one_winner() {
    let (base, _controls) = akort_client::ShadowBackend::atlas();
    let c: std::sync::Arc<dyn akort_client::AkortClient> =
        std::sync::Arc::new(base.clone().with_device_id(DEVICE));
    let answer = |device: &str, key: &str| {
        let client = base.clone().with_device_id(device);
        let (device, key) = (device.to_owned(), key.to_owned());
        async move {
            let mut m = meta(
                v1::Target {
                    entity_id: Some(REQUEST_REFRESH.into()),
                    ..target()
                },
                1,
            )
            .unwrap();
            m.device_id = device;
            client
                .answer_request(v1::AnswerRequestRequest {
                    meta: Some(m),
                    request_id: REQUEST_REFRESH.into(),
                    answer: Some(v1::RequestAnswer {
                        answer: Some(v1::request_answer::Answer::OptionKey(key)),
                    }),
                })
                .await
                .unwrap()
        }
    };
    assert_eq!(
        issue_code(&answer("device-phone", "every-10m").await),
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        phase(&answer("device-desktop", "every-5s").await),
        v1::ReceiptPhase::Completed
    );
    let loser = answer("device-phone", "every-15s").await;
    assert_eq!(issue_code(&loser), Some(v1::IssueCode::RevisionConflict));
    assert_eq!(rid(&loser.issue.unwrap().winner), "device-desktop");
    assert_eq!(
        state(&agent(&c, AGENT_LOCATION_STREAM).await),
        v1::AgentState::Running
    );
}

#[tokio::test]
async fn beacon_ci_failure_raises_one_failed_ci_request() {
    let (c, controls) = shadow();
    inject(&controls, ScenarioInput::BeaconCiFailed).await;
    inject(&controls, ScenarioInput::BeaconCiFailed).await;
    let requests = c
        .list_requests(v1::ListRequestsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    let ci: Vec<_> = requests
        .iter()
        .filter(|r| r.origin == Some(v1::RequestOrigin::FailedCi as i32))
        .collect();
    assert_eq!(ci.len(), 1);
    let Some(v1::owner_request::Body::FailedCi(body)) = &ci[0].body else {
        panic!("failed ci")
    };
    assert_eq!(
        (
            body.pr_id.as_str(),
            body.check_name.as_str(),
            rid(&body.log_ref)
        ),
        (PR_92, BEACON_FAILING_CHECK, "src/export.rs:216".to_owned())
    );
}

#[tokio::test]
async fn registering_an_eighteenth_harness_is_an_ordinary_mutation() {
    let (c, _controls) = shadow();
    let store = store(&c);
    let harness = v1::Harness {
        harness_key: "lab-acp-2".into(),
        label: "Lab runner 2".into(),
        adapter_key: "acp".into(),
        ..Default::default()
    };
    let config = store
        .stage(
            v1::StagePurpose::Config,
            prost::Message::encode_to_vec(&harness),
        )
        .await
        .unwrap();
    let receipt = c
        .register_harness(v1::RegisterHarnessRequest {
            meta: meta(target(), 0),
            config_ref: Some(config),
        })
        .await
        .unwrap();
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    let rows = c
        .list_harnesses(v1::ListHarnessesRequest {
            window: window(50, ""),
        })
        .await
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 18);
    let added = rows.iter().find(|h| h.harness_key == "lab-acp-2").unwrap();
    assert!(
        !added.handshake_verified && !added.permission_reviewed,
        "presence grants no capability"
    );
}

#[tokio::test]
async fn idempotency_is_checked_before_revision() {
    let (c, controls) = shadow();
    let request = v1::PauseTreeRequest {
        meta: meta(
            v1::Target {
                mission_id: Some(MISSION_LIVE.into()),
                ..target()
            },
            1,
        ),
    };
    let first = c.pause_tree(request.clone()).await.unwrap();
    let replay = c.pause_tree(request.clone()).await.unwrap();
    assert_eq!(first, replay);
    assert_eq!(controls.dispatch_count("pause_tree"), 1);
    let mut changed = v1::ResumeTreeRequest {
        meta: request.meta.clone(),
    };
    changed.meta.as_mut().unwrap().expected_revision = 99;
    let conflict = c.resume_tree(changed).await.unwrap();
    assert_eq!(
        issue_code(&conflict),
        Some(v1::IssueCode::IdempotencyConflict)
    );
    let not_v7 = c
        .pause_tree(v1::PauseTreeRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: "4b5d1f3e-0000-4000-8000-000000000000".into(),
                ..request.meta.unwrap()
            }),
        })
        .await;
    assert!(matches!(not_v7, Err(ClientError::InvalidArgument(_))));
}

#[tokio::test]
async fn pause_tree_waits_for_every_participating_machine() {
    let (c, controls) = shadow();
    inject(
        &controls,
        ScenarioInput::HostUnreachable {
            environment_id: ENV_STUDIO.into(),
        },
    )
    .await;
    let pause = c
        .pause_tree(v1::PauseTreeRequest {
            meta: meta(
                v1::Target {
                    mission_id: Some(MISSION_LIVE.into()),
                    ..target()
                },
                1,
            ),
        })
        .await
        .unwrap();
    assert_eq!(phase(&pause), v1::ReceiptPhase::Accepted);
    let phase_of = || {
        let c = c.clone();
        async move {
            c.list_missions(v1::ListMissionsRequest {
                window: window(10, ""),
            })
            .await
            .unwrap()
            .rows
            .into_iter()
            .find(|m| rid(&m.r#ref) == MISSION_LIVE)
            .unwrap()
            .pause_phase
        }
    };
    assert_eq!(phase_of().await, Some(v1::PausePhase::PausePending as i32));
    inject(
        &controls,
        ScenarioInput::HostReachable {
            environment_id: ENV_STUDIO.into(),
        },
    )
    .await;
    assert_eq!(phase_of().await, Some(v1::PausePhase::Paused as i32));
}

#[tokio::test]
async fn low_memory_capability_and_fixture_enrichments_are_populated() {
    let (c, controls) = shadow();
    use v1::CapabilitySupport as S;
    let low_mem = |harness: &'static str| {
        let c = c.clone();
        async move {
            let caps = c
                .list_capabilities(v1::ListCapabilitiesRequest {
                    window: window(16, ""),
                    harness_key: harness.into(),
                    ..Default::default()
                })
                .await
                .unwrap()
                .rows;
            assert_eq!(caps.len(), 9);
            let cap = caps
                .into_iter()
                .find(|cap| cap.key == "low_memory")
                .expect("low_memory column");
            (S::try_from(cap.support.unwrap()).unwrap(), cap.reason)
        }
    };
    let (claude_s, claude_r) = low_mem(HARNESS_CLAUDE).await;
    assert_eq!(claude_s, S::Unavailable);
    assert!(claude_r.contains("Bun/Node CLI process"));
    let (codex_s, codex_r) = low_mem(HARNESS_CODEX).await;
    assert_eq!(codex_s, S::Supported);
    assert!(codex_r.contains("codex app-server"));
    let (oc_s, oc_r) = low_mem(HARNESS_OPENCODE).await;
    assert_eq!(oc_s, S::Supported);
    assert!(oc_r.contains("opencode serve"));
    let (ag_s, ag_r) = low_mem(HARNESS_ANTIGRAVITY).await;
    assert_eq!(ag_s, S::Supported);
    assert!(ag_r.contains("ACP server"));
    let (local_s, local_r) = low_mem(HARNESS_LOCAL_V1).await;
    assert_eq!(local_s, S::Supported);
    assert!(local_r.contains("Direct Rust HTTP streaming"));
    let (acp_s, acp_r) = low_mem("lab-runner").await;
    assert_eq!(acp_s, S::Partial);
    assert!(acp_r.contains("custom ACP binary"));

    let mut map_w = window(50, "").unwrap();
    map_w.target.as_mut().unwrap().thread_id = Some(THREAD_MAP_VIEW.into());
    let map_items = c
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(map_w),
            bounds: None,
        })
        .await
        .unwrap()
        .rows;
    let handoff = map_items
        .iter()
        .find_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Handoff(h)) => Some(h),
            _ => None,
        })
        .expect("seeded handoff on thread-map-view");
    assert_eq!(handoff.from_account_key, ACCOUNT_CODEX_STUDIO);
    assert_eq!(handoff.to_account_key, ACCOUNT_NORTH);
    assert_eq!(handoff.reason, Some(v1::HandoffReason::Quota as i32));
    assert_eq!(handoff.cache_impact, Some(v1::CacheImpact::Partial as i32));

    let text_item = map_items
        .iter()
        .find_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(t)) => Some(t),
            _ => None,
        })
        .expect("seeded text item");
    assert_eq!(
        text_item.author_role,
        Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32)
    );
    assert_eq!(text_item.author_label.as_deref(), Some("Coordinator"));

    let queue = c
        .list_queue(v1::ListQueueRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    assert!(queue.iter().all(|q| !q.text_preview.is_empty()));

    let nodes = c
        .list_nodes(v1::ListNodesRequest {
            window: window(20, ""),
        })
        .await
        .unwrap()
        .rows;
    assert!(
        nodes
            .iter()
            .all(|n| n.title.as_deref().is_some_and(|t| !t.is_empty()))
    );

    inject(&controls, ScenarioInput::BeaconCiFailed).await;
    let requests = c
        .list_requests(v1::ListRequestsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows;
    for req in &requests {
        assert!(req.source_mission_id.is_some());
        assert!(req.source_mission_title.is_some());
        assert!(req.source_agent_title.is_some());
        assert!(req.source_agent_role.is_some());
    }
    let approval = requests
        .iter()
        .find(|r| rid(&r.r#ref) == REQUEST_SNAPSHOTS)
        .unwrap();
    let Some(v1::owner_request::Body::Approval(app_body)) = &approval.body else {
        panic!("approval body");
    };
    assert!(app_body.command_preview.is_some());
    assert!(app_body.payload_preview.is_some());
    let ci = requests
        .iter()
        .find(|r| rid(&r.r#ref) == REQUEST_BEACON_CI)
        .unwrap();
    let Some(v1::owner_request::Body::FailedCi(ci_body)) = &ci.body else {
        panic!("failed ci body");
    };
    assert_eq!(ci_body.location.as_deref(), Some("src/export.rs:216"));
    assert!(ci_body.excerpt.as_deref().is_some_and(|e| !e.is_empty()));
}

#[tokio::test]
async fn set_agent_route_and_handoff_reasons_work_end_to_end() {
    let (c, controls) = shadow();
    let claude = v1::RouteTarget {
        environment_id: ENV_LOCAL.into(),
        harness_key: HARNESS_CLAUDE.into(),
        model_key: MODEL_CLAUDE_OPUS.into(),
        pool_key: POOL_CLAUDE.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    let stale = c
        .set_agent_route(v1::SetAgentRouteRequest {
            meta: meta(target(), 0),
            agent_id: AGENT_MAP_VIEW.into(),
            target_route: Some(claude.clone()),
            context_policy: Some(v1::ContextPolicy::Compact as i32),
            apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
            expected_generation: 1,
            target_account_key: Some(ACCOUNT_CLAUDE_MAX.into()),
        })
        .await
        .unwrap();
    assert_eq!(issue_code(&stale), Some(v1::IssueCode::RevisionConflict));
    assert_eq!(stale.revision, 2);

    // NextTurn on Running agent defers until TurnBoundary.
    let deferred = c
        .set_agent_route(v1::SetAgentRouteRequest {
            meta: meta(target(), 0),
            agent_id: AGENT_MAP_VIEW.into(),
            target_route: Some(claude.clone()),
            context_policy: Some(v1::ContextPolicy::Compact as i32),
            apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
            expected_generation: 2,
            target_account_key: Some(ACCOUNT_CLAUDE_MAX.into()),
        })
        .await
        .unwrap();
    assert_eq!(phase(&deferred), v1::ReceiptPhase::Accepted);
    assert_eq!(deferred.revision, 2);
    assert_eq!(pin(&c, AGENT_MAP_VIEW).await.unwrap().generation, 2);

    inject(
        &controls,
        ScenarioInput::TurnBoundary {
            agent_id: AGENT_MAP_VIEW.into(),
        },
    )
    .await;
    let moved = pin(&c, AGENT_MAP_VIEW).await.unwrap();
    assert_eq!(moved.generation, 3);
    assert_eq!(moved.account_key, ACCOUNT_CLAUDE_MAX);

    // L9b: an immediate switch to the already-pinned route and account is a
    // no-op at the current session_gen (no new generation, no handoff).
    let warm = c
        .set_agent_route(v1::SetAgentRouteRequest {
            meta: meta(target(), 0),
            agent_id: AGENT_MAP_VIEW.into(),
            target_route: Some(claude.clone()),
            context_policy: Some(v1::ContextPolicy::Keep as i32),
            apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
            expected_generation: 3,
            target_account_key: Some(ACCOUNT_CLAUDE_MAX.into()),
        })
        .await
        .unwrap();
    assert_eq!(phase(&warm), v1::ReceiptPhase::Completed);
    assert_eq!(warm.revision, 3);
    assert_eq!(pin(&c, AGENT_MAP_VIEW).await.unwrap().generation, 3);

    let mut map_w = window(50, "").unwrap();
    map_w.target.as_mut().unwrap().thread_id = Some(THREAD_MAP_VIEW.into());
    let handoffs: Vec<v1::HandoffNotice> = c
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(map_w),
            bounds: None,
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .filter_map(|item| match item.body {
            Some(v1::transcript_item::Body::Handoff(h)) => Some(h),
            _ => None,
        })
        .collect();
    assert!(
        handoffs.iter().any(|h| {
            h.reason == Some(v1::HandoffReason::Manual as i32)
                && h.cache_impact == Some(v1::CacheImpact::Cold as i32)
                && h.pin_generation == 3
        }),
        "cross-harness switch emits Cold Manual handoff"
    );
    assert!(
        handoffs.iter().all(|h| h.pin_generation <= 3),
        "a same-route switch emits no handoff"
    );

    // Outage + Failback handoffs via policy >= 45s.
    let too_short = c
        .set_fallback_policy(v1::SetFallbackPolicyRequest {
            meta: meta(target(), 1),
            policy: Some(v1::FallbackPolicy {
                r#ref: Some(v1::Ref {
                    kind: "policy".into(),
                    id: POLICY_CODEX_POOL.into(),
                    revision: 1,
                    environment_id: ENV_LOCAL.into(),
                }),
                scope: Some(v1::fallback_policy::Scope::PoolKey(POOL_CODEX_ATLAS.into())),
                primary: Some(v1::RouteTarget {
                    environment_id: ENV_LOCAL.into(),
                    harness_key: HARNESS_CODEX.into(),
                    model_key: MODEL_GPT5.into(),
                    pool_key: POOL_CODEX_ATLAS.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                trigger: Some(v1::FallbackTrigger {
                    on_macro_quota: true,
                    on_provider_outage_after_secs: Some(30),
                    on_model_error: false,
                    on_offline_use_local: false,
                }),
                failback: Some(v1::FailbackPolicy::FailbackNextTurn as i32),
                ..Default::default()
            }),
            entries_ref: None,
        })
        .await
        .unwrap();
    assert_eq!(issue_code(&too_short), Some(v1::IssueCode::InvalidArgument));

    let valid_policy = store(&c)
        .set_fallback_policy(
            v1::FallbackPolicy {
                r#ref: Some(v1::Ref {
                    kind: "policy".into(),
                    id: POLICY_CODEX_POOL.into(),
                    revision: 1,
                    environment_id: ENV_LOCAL.into(),
                }),
                scope: Some(v1::fallback_policy::Scope::PoolKey(POOL_CODEX_ATLAS.into())),
                primary: Some(v1::RouteTarget {
                    environment_id: ENV_LOCAL.into(),
                    harness_key: HARNESS_CODEX.into(),
                    model_key: MODEL_GPT5.into(),
                    pool_key: POOL_CODEX_ATLAS.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                trigger: Some(v1::FallbackTrigger {
                    on_macro_quota: true,
                    on_provider_outage_after_secs: Some(45),
                    on_model_error: false,
                    on_offline_use_local: false,
                }),
                failback: Some(v1::FailbackPolicy::FailbackNextTurn as i32),
                ..Default::default()
            },
            vec![v1::FallbackEntry {
                route: Some(claude),
                ..Default::default()
            }],
        )
        .await
        .unwrap();
    assert_eq!(phase(&valid_policy), v1::ReceiptPhase::Completed);

    inject(
        &controls,
        ScenarioInput::ProviderOutage {
            account_key: ACCOUNT_NORTH.into(),
        },
    )
    .await;
    inject(&controls, ScenarioInput::AdvanceClock { seconds: 44 }).await;
    assert_eq!(
        pin(&c, AGENT_EVENTS).await.unwrap().account_key,
        ACCOUNT_NORTH
    );
    inject(&controls, ScenarioInput::AdvanceClock { seconds: 1 }).await;
    assert_eq!(
        pin(&c, AGENT_EVENTS).await.unwrap().account_key,
        ACCOUNT_CODEX_TEAM
    );

    inject(
        &controls,
        ScenarioInput::ProviderRecovered {
            account_key: ACCOUNT_NORTH.into(),
        },
    )
    .await;
    inject(
        &controls,
        ScenarioInput::TurnBoundary {
            agent_id: AGENT_EVENTS.into(),
        },
    )
    .await;
    let same_pool = pin(&c, AGENT_EVENTS).await.unwrap();
    assert_eq!(
        same_pool.account_key, ACCOUNT_CODEX_TEAM,
        "a move within the pool arms no failback"
    );

    for id in [ACCOUNT_NORTH, ACCOUNT_CODEX_TEAM] {
        inject(
            &controls,
            ScenarioInput::ProviderOutage {
                account_key: id.into(),
            },
        )
        .await;
    }
    inject(&controls, ScenarioInput::AdvanceClock { seconds: 45 }).await;
    let chained = pin(&c, AGENT_EVENTS).await.unwrap();
    assert_eq!(
        (chained.account_key.as_str(), chained.generation),
        (ACCOUNT_CLAUDE_MAX, same_pool.generation + 1),
        "with the whole pool out the agent moves down the chain"
    );
    inject(
        &controls,
        ScenarioInput::ProviderRecovered {
            account_key: ACCOUNT_NORTH.into(),
        },
    )
    .await;
    assert_eq!(pin(&c, AGENT_EVENTS).await.unwrap(), chained);
    inject(
        &controls,
        ScenarioInput::TurnBoundary {
            agent_id: AGENT_EVENTS.into(),
        },
    )
    .await;
    let back = pin(&c, AGENT_EVENTS).await.unwrap();
    assert_eq!(
        (back.account_key.as_str(), back.generation),
        (ACCOUNT_NORTH, chained.generation + 1)
    );

    let mut ev_w = window(50, "").unwrap();
    ev_w.target.as_mut().unwrap().thread_id = Some("thread-events".into());
    let ev_handoffs: Vec<v1::HandoffReason> = c
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(ev_w),
            bounds: None,
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .filter_map(|item| match item.body {
            Some(v1::transcript_item::Body::Handoff(h)) => {
                h.reason.and_then(|r| v1::HandoffReason::try_from(r).ok())
            }
            _ => None,
        })
        .collect();
    assert!(ev_handoffs.contains(&v1::HandoffReason::Outage));
    let failbacks = ev_handoffs
        .iter()
        .filter(|reason| **reason == v1::HandoffReason::Failback);
    assert_eq!(failbacks.count(), 1);
}

#[tokio::test]
async fn live_ui_commands_execute_without_stubs() {
    let (c, _controls) = shadow();

    // CreateMission
    let created = c
        .create_mission(v1::CreateMissionRequest {
            meta: meta(
                v1::Target {
                    project_id: Some(PROJECT_ATLAS.into()),
                    ..target()
                },
                0,
            ),
            goal: "Ship live telemetry alerts".into(),
            stages_ref: None,
            runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
            interaction_mode: Some(v1::InteractionMode::Default as i32),
            worktree_policy: Some(v1::WorktreePolicy::IsolatedPerLane as i32),
            title: Some("Telemetry alerts".into()),
            initial_route: None,
            target_folders: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(phase(&created), v1::ReceiptPhase::Completed);
    assert_eq!(created.revision, 1);
    let new_mission_id = rid(&created.result);
    let new_mission = c
        .list_missions(v1::ListMissionsRequest {
            window: window(20, ""),
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .find(|m| rid(&m.r#ref) == new_mission_id)
        .expect("created mission present");
    assert_eq!(new_mission.title, "Telemetry alerts");
    assert_eq!(new_mission.counts.unwrap().running, 1);

    // StopAgent + ResumeAgent + RestartAgent
    let stop_turn = c
        .list_subtree(v1::ListSubtreeRequest {
            window: window(5, ""),
            root_id: new_mission.root_id.clone(),
            min_depth: 0,
            max_depth: 0,
        })
        .await
        .unwrap();
    assert_eq!(stop_turn.rows.len(), 1);
    let root_target = v1::Target {
        mission_id: Some(new_mission_id.clone()),
        entity_id: Some(new_mission.root_id.clone()),
        ..target()
    };
    let stopped = c
        .stop_agent(v1::StopAgentRequest {
            meta: meta(root_target.clone(), 0),
            turn_id: format!("turn-{}-01", new_mission.root_id),
        })
        .await
        .unwrap();
    assert_eq!(phase(&stopped), v1::ReceiptPhase::Completed);

    let resumed_agent = c
        .resume_agent(v1::ResumeAgentRequest {
            meta: meta(root_target.clone(), 0),
            checkpoint_ref: None,
        })
        .await
        .unwrap();
    assert_eq!(phase(&resumed_agent), v1::ReceiptPhase::Accepted);
    let root_after_resume = c
        .list_subtree(v1::ListSubtreeRequest {
            window: window(5, ""),
            root_id: new_mission.root_id.clone(),
            min_depth: 0,
            max_depth: 0,
        })
        .await
        .unwrap();
    assert_eq!(state(&root_after_resume.rows[0]), v1::AgentState::Running);

    let restarted = c
        .restart_agent(v1::RestartAgentRequest {
            meta: meta(root_target.clone(), 0),
            context_policy: Some(v1::ContextPolicy::Fresh as i32),
        })
        .await
        .unwrap();
    assert_eq!(phase(&restarted), v1::ReceiptPhase::Accepted);
    let mut root_w = window(20, "").unwrap();
    root_w.target.as_mut().unwrap().thread_id = Some(format!("thread-{}", new_mission.root_id));
    let root_items = c
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(root_w),
            bounds: None,
        })
        .await
        .unwrap()
        .rows;
    assert!(root_items.iter().any(|item| matches!(
        &item.body,
        Some(v1::transcript_item::Body::Marker(m)) if m.label == "restarted:fresh"
    )));

    // SetWatcher syncs watcher + linked agent
    let disabled = c
        .set_watcher(v1::SetWatcherRequest {
            meta: meta(
                v1::Target {
                    entity_id: Some(AGENT_PR_WATCH.into()),
                    ..target()
                },
                0,
            ),
            rule_ref: None,
            action: Some(v1::WatcherAction::Disable as i32),
        })
        .await
        .unwrap();
    assert_eq!(phase(&disabled), v1::ReceiptPhase::Completed);
    assert_eq!(
        state(&agent(&c, AGENT_PR_WATCH).await),
        v1::AgentState::Stopped
    );

    // WatchPr + ApprovePr
    let watched = c
        .watch_pr(v1::WatchPrRequest {
            meta: meta(
                v1::Target {
                    entity_id: Some(PR_248.into()),
                    ..target()
                },
                0,
            ),
            enabled: true,
        })
        .await
        .unwrap();
    assert_eq!(phase(&watched), v1::ReceiptPhase::Completed);
    let pr = c
        .list_prs(v1::ListPrsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .find(|p| rid(&p.r#ref) == PR_248)
        .unwrap();
    assert!(pr.watched);

    let bad_approve = c
        .approve_pr(v1::ApprovePrRequest {
            meta: meta(
                v1::Target {
                    entity_id: Some(PR_248.into()),
                    ..target()
                },
                0,
            ),
            head_sha: "wrong-sha".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        issue_code(&bad_approve),
        Some(v1::IssueCode::RevisionConflict)
    );
    let approved = c
        .approve_pr(v1::ApprovePrRequest {
            meta: meta(
                v1::Target {
                    entity_id: Some(PR_248.into()),
                    ..target()
                },
                0,
            ),
            head_sha: HEAD_248.into(),
        })
        .await
        .unwrap();
    assert_eq!(phase(&approved), v1::ReceiptPhase::Completed);
    let pr = c
        .list_prs(v1::ListPrsRequest {
            window: window(10, ""),
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .find(|p| rid(&p.r#ref) == PR_248)
        .unwrap();
    assert_eq!(pr.approved_head_sha.as_deref(), Some(HEAD_248));

    // RunReady launches ready nodes
    let run_ready = c
        .run_ready(v1::RunReadyRequest {
            meta: meta(
                v1::Target {
                    mission_id: Some(MISSION_LIVE.into()),
                    ..target()
                },
                0,
            ),
            selection_ref: None,
        })
        .await
        .unwrap();
    assert_eq!(phase(&run_ready), v1::ReceiptPhase::Accepted);
    assert!(run_ready.revision >= 1);
}

#[tokio::test]
async fn bounded_transcript_reads_are_refused_by_the_shadow() {
    let (c, _controls) = shadow();
    let mut w = window(10, "").unwrap();
    w.target.as_mut().unwrap().thread_id = Some(THREAD_COORDINATOR.into());
    let refused = c
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(w),
            bounds: Some(v1::TranscriptReadBounds {
                max_items: Some(2),
                ..Default::default()
            }),
        })
        .await;
    match refused {
        Err(ClientError::IncompatibleProtocol(message)) => {
            assert!(message.contains("ListTranscript bounds"), "{message}");
        }
        other => panic!("bounded ListTranscript must be refused, got {other:?}"),
    }
}

#[tokio::test]
async fn mark_done_refuses_any_attestation_it_cannot_persist() {
    let (c, _controls) = shadow();
    for attestation in [
        v1::LaneAttestation {
            head_sha: "a".repeat(40),
            diffstat: " 1 file changed".into(),
            ..Default::default()
        },
        v1::LaneAttestation::default(),
    ] {
        let receipt = c
            .mark_done(v1::MarkDoneRequest {
                meta: meta(
                    v1::Target {
                        node_id: Some(NODE_MAP_VIEW.into()),
                        ..target()
                    },
                    0,
                ),
                attestation: Some(attestation),
            })
            .await
            .unwrap();
        assert_eq!(issue_code(&receipt), Some(v1::IssueCode::Unsupported));
    }
}

fn model_approval_binding(
    role: &str,
    model: &str,
    account: &str,
    generation: u64,
    policy_revision: u64,
) -> v1::ModelApprovalBinding {
    v1::ModelApprovalBinding {
        route_spec: r#"["shadow","","unspecified","shadow","default"]"#.into(),
        selected_model: model.into(),
        reasoning_effort: "<absent>".into(),
        account_id: account.into(),
        account_generation: generation,
        policy_revision,
        role_key: role.into(),
    }
}

async fn request_resolution(
    c: &std::sync::Arc<dyn AkortClient>,
    request_id: &str,
) -> Option<v1::RequestResolution> {
    let rows = c
        .list_requests(v1::ListRequestsRequest {
            window: window(100, ""),
        })
        .await
        .unwrap()
        .rows;
    rows.into_iter()
        .find(|r| rid(&r.r#ref) == request_id)
        .and_then(|r| r.resolution)
}

#[tokio::test]
async fn model_approval_once_scope_resolves_the_card_and_is_consumed() {
    let (c, controls) = shadow();
    let (role, model, account) = ("builder", "gpt-6.3-astra", ACCOUNT_NORTH);
    inject(
        &controls,
        ScenarioInput::SeedModelApprovalPending {
            request_id: "appr-once-wire".into(),
            agent_id: AGENT_MAP_VIEW.into(),
            mission_id: MISSION_LIVE.into(),
            role_key: role.into(),
            model_key: model.into(),
            account_id: account.into(),
            account_generation: 1,
            policy_revision: 1,
        },
    )
    .await;
    let dispatch = || {
        controls.inject(ScenarioInput::CheckModelDispatch {
            mission_id: MISSION_LIVE.into(),
            role_key: role.into(),
            model_key: model.into(),
            account_id: account.into(),
        })
    };
    assert!(
        dispatch().await.is_err(),
        "a pending approval does not authorize dispatch"
    );
    let approved = c
        .approve_model(v1::ApproveModelRequest {
            meta: meta(target(), 0),
            request_id: "appr-once-wire".into(),
            binding: Some(model_approval_binding(role, model, account, 1, 1)),
        })
        .await
        .unwrap();
    assert_eq!(phase(&approved), v1::ReceiptPhase::Completed);
    let resolution = request_resolution(&c, "appr-once-wire")
        .await
        .expect("resolution");
    assert_eq!(
        resolution.answer.and_then(|a| a.answer),
        Some(v1::request_answer::Answer::Approval(
            v1::ApprovalDecision::AllowOnce as i32
        ))
    );
    dispatch()
        .await
        .expect("first dispatch consumes the once approval");
    assert!(
        dispatch().await.is_err(),
        "a once approval is consumed after the first dispatch"
    );

    // The scenario-driver `once` scope behaves the same: one dispatch, no reusable grant.
    inject(
        &controls,
        ScenarioInput::SeedModelApprovalPending {
            request_id: "appr-once-scope".into(),
            agent_id: AGENT_EVENTS.into(),
            mission_id: MISSION_LIVE.into(),
            role_key: role.into(),
            model_key: model.into(),
            account_id: ACCOUNT_CODEX_TEAM.into(),
            account_generation: 1,
            policy_revision: 1,
        },
    )
    .await;
    inject(
        &controls,
        ScenarioInput::ApproveModelWithScope {
            request_id: "appr-once-scope".into(),
            scope: "once".into(),
        },
    )
    .await;
    controls
        .inject(ScenarioInput::CheckModelDispatch {
            mission_id: MISSION_LIVE.into(),
            role_key: role.into(),
            model_key: model.into(),
            account_id: ACCOUNT_CODEX_TEAM.into(),
        })
        .await
        .expect("first dispatch succeeds");
    assert!(
        controls
            .inject(ScenarioInput::CheckModelDispatch {
                mission_id: MISSION_LIVE.into(),
                role_key: role.into(),
                model_key: model.into(),
                account_id: ACCOUNT_CODEX_TEAM.into(),
            })
            .await
            .is_err(),
        "once-scope grant is consumed"
    );
}

#[tokio::test]
async fn model_approval_mission_scope_is_mission_bound_and_staled_by_generation_and_policy() {
    let (c, controls) = shadow();
    let (role, model, account) = ("builder", "gpt-6.3-astra", ACCOUNT_NORTH);
    inject(
        &controls,
        ScenarioInput::SeedModelApprovalPending {
            request_id: "appr-mission".into(),
            agent_id: AGENT_CLIENT.into(),
            mission_id: MISSION_LIVE.into(),
            role_key: role.into(),
            model_key: model.into(),
            account_id: account.into(),
            account_generation: 1,
            policy_revision: 1,
        },
    )
    .await;
    inject(
        &controls,
        ScenarioInput::ApproveModelWithScope {
            request_id: "appr-mission".into(),
            scope: "mission".into(),
        },
    )
    .await;
    let dispatch = |mission: &'static str, account: &'static str| {
        controls.inject(ScenarioInput::CheckModelDispatch {
            mission_id: mission.into(),
            role_key: role.into(),
            model_key: model.into(),
            account_id: account.into(),
        })
    };
    for _ in 0..3 {
        dispatch(MISSION_LIVE, account)
            .await
            .expect("mission grant is reusable within its mission");
    }
    assert!(
        dispatch(MISSION_SEARCH, account).await.is_err(),
        "another mission is not covered"
    );

    // Bumping the account generation stales the grant.
    inject(
        &controls,
        ScenarioInput::SetAccountGeneration {
            account_id: account.into(),
            generation: 2,
        },
    )
    .await;
    assert!(
        dispatch(MISSION_LIVE, account).await.is_err(),
        "a new account generation stales a mission grant"
    );

    // A fresh grant at generation 2 is staled by a policy revision bump.
    let account2 = ACCOUNT_CODEX_TEAM;
    inject(
        &controls,
        ScenarioInput::SeedModelApprovalPending {
            request_id: "appr-mission-policy".into(),
            agent_id: AGENT_CLIENT.into(),
            mission_id: MISSION_LIVE.into(),
            role_key: role.into(),
            model_key: model.into(),
            account_id: account2.into(),
            account_generation: 1,
            policy_revision: 1,
        },
    )
    .await;
    inject(
        &controls,
        ScenarioInput::ApproveModelWithScope {
            request_id: "appr-mission-policy".into(),
            scope: "mission".into(),
        },
    )
    .await;
    dispatch(MISSION_LIVE, account2)
        .await
        .expect("live grant at the current policy revision");
    let bumped = c
        .set_model_approval_policy(v1::SetModelApprovalPolicyRequest {
            meta: meta(target(), 0),
            policy: Some(v1::ModelApprovalPolicy {
                role_key: role.into(),
                model_key: model.into(),
                require_owner_approval: true,
                min_remaining_quota_pct: None,
                policy_revision: 1,
            }),
        })
        .await
        .unwrap();
    assert_eq!(phase(&bumped), v1::ReceiptPhase::Completed);
    assert_eq!(bumped.revision, 2);
    assert!(
        dispatch(MISSION_LIVE, account2).await.is_err(),
        "a new policy revision stales a mission grant"
    );
}

#[tokio::test]
async fn model_approval_role_scope_crosses_missions_and_is_staled_by_generation_and_policy() {
    let (c, controls) = shadow();
    let (role, model, account) = ("reviewer", "gpt-6.3-astra", ACCOUNT_NORTH);
    inject(
        &controls,
        ScenarioInput::SeedModelApprovalPending {
            request_id: "appr-role".into(),
            agent_id: AGENT_QUALITY.into(),
            mission_id: MISSION_LIVE.into(),
            role_key: role.into(),
            model_key: model.into(),
            account_id: account.into(),
            account_generation: 1,
            policy_revision: 1,
        },
    )
    .await;
    inject(
        &controls,
        ScenarioInput::ApproveModelWithScope {
            request_id: "appr-role".into(),
            scope: "role".into(),
        },
    )
    .await;
    let dispatch = |mission: &'static str, role: &'static str, account: &'static str| {
        controls.inject(ScenarioInput::CheckModelDispatch {
            mission_id: mission.into(),
            role_key: role.into(),
            model_key: model.into(),
            account_id: account.into(),
        })
    };
    for mission in [MISSION_LIVE, MISSION_SEARCH, MISSION_IMPORT] {
        dispatch(mission, role, account)
            .await
            .expect("a role grant covers every mission");
    }
    assert!(
        dispatch(MISSION_LIVE, "builder", account).await.is_err(),
        "a different role is not covered"
    );

    inject(
        &controls,
        ScenarioInput::SetAccountGeneration {
            account_id: account.into(),
            generation: 2,
        },
    )
    .await;
    assert!(
        dispatch(MISSION_LIVE, role, account).await.is_err(),
        "a new account generation stales a role grant"
    );

    let account2 = ACCOUNT_CODEX_TEAM;
    inject(
        &controls,
        ScenarioInput::SeedModelApprovalPending {
            request_id: "appr-role-policy".into(),
            agent_id: AGENT_QUALITY.into(),
            mission_id: MISSION_LIVE.into(),
            role_key: role.into(),
            model_key: model.into(),
            account_id: account2.into(),
            account_generation: 1,
            policy_revision: 1,
        },
    )
    .await;
    inject(
        &controls,
        ScenarioInput::ApproveModelWithScope {
            request_id: "appr-role-policy".into(),
            scope: "role".into(),
        },
    )
    .await;
    dispatch(MISSION_SEARCH, role, account2)
        .await
        .expect("live role grant");
    let bumped = c
        .set_model_approval_policy(v1::SetModelApprovalPolicyRequest {
            meta: meta(target(), 0),
            policy: Some(v1::ModelApprovalPolicy {
                role_key: role.into(),
                model_key: model.into(),
                require_owner_approval: true,
                min_remaining_quota_pct: Some(10),
                policy_revision: 1,
            }),
        })
        .await
        .unwrap();
    assert_eq!(phase(&bumped), v1::ReceiptPhase::Completed);
    assert_eq!(bumped.revision, 2);
    assert!(
        dispatch(MISSION_SEARCH, role, account2).await.is_err(),
        "a new policy revision stales a role grant"
    );
}

#[tokio::test]
async fn model_approval_deny_resolves_card_and_later_decisions_conflict() {
    let (c, controls) = shadow();
    let (role, model, account) = ("builder", "gpt-6.3-astra", ACCOUNT_NORTH);
    inject(
        &controls,
        ScenarioInput::SeedModelApprovalPending {
            request_id: "appr-deny".into(),
            agent_id: AGENT_PR_WATCH.into(),
            mission_id: MISSION_LIVE.into(),
            role_key: role.into(),
            model_key: model.into(),
            account_id: account.into(),
            account_generation: 1,
            policy_revision: 1,
        },
    )
    .await;
    let denied = c
        .deny_model(v1::DenyModelRequest {
            meta: meta(target(), 0),
            request_id: "appr-deny".into(),
        })
        .await
        .unwrap();
    assert_eq!(phase(&denied), v1::ReceiptPhase::Completed);
    let resolution = request_resolution(&c, "appr-deny")
        .await
        .expect("resolution");
    assert_eq!(
        resolution.answer.and_then(|a| a.answer),
        Some(v1::request_answer::Answer::Approval(
            v1::ApprovalDecision::Deny as i32
        ))
    );
    assert!(
        controls
            .inject(ScenarioInput::CheckModelDispatch {
                mission_id: MISSION_LIVE.into(),
                role_key: role.into(),
                model_key: model.into(),
                account_id: account.into(),
            })
            .await
            .is_err(),
        "a denied approval authorizes no dispatch"
    );
    let reapprove = c
        .approve_model(v1::ApproveModelRequest {
            meta: meta(target(), 0),
            request_id: "appr-deny".into(),
            binding: Some(model_approval_binding(role, model, account, 1, 1)),
        })
        .await
        .unwrap();
    assert_eq!(phase(&reapprove), v1::ReceiptPhase::Rejected);
    assert_eq!(
        issue_code(&reapprove),
        Some(v1::IssueCode::RevisionConflict)
    );
    let redeny = c
        .deny_model(v1::DenyModelRequest {
            meta: meta(target(), 0),
            request_id: "appr-deny".into(),
        })
        .await
        .unwrap();
    assert_eq!(phase(&redeny), v1::ReceiptPhase::Rejected);
    assert_eq!(issue_code(&redeny), Some(v1::IssueCode::RevisionConflict));
}

/// An account of the Codex pool whose source the tests take away.
const SOURCELESS: &str = ACCOUNT_CODEX_TEAM;

/// Adds a Local source of `provider`'s for the account `id`.
async fn add_local(c: &std::sync::Arc<dyn AkortClient>, provider: &str, id: &str) -> v1::Receipt {
    c.add_account_source(v1::AddAccountSourceRequest {
        meta: meta(target(), 0),
        source: Some(v1::AccountSource {
            r#ref: Some(v1::Ref {
                kind: "account_sources".into(),
                id: id.into(),
                ..Default::default()
            }),
            kind: Some(v1::AccountSourceKind::Local as i32),
            harness_key: provider.into(),
            label: "Now registered".into(),
            enabled: true,
            upstream_identity: format!("up-{id}"),
            refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
            generation: 1,
            ..Default::default()
        }),
        import_source_path: None,
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn give_it_a_source(c: &std::sync::Arc<dyn AkortClient>) {
    let added = add_local(c, HARNESS_CODEX, SOURCELESS).await;
    assert_eq!(phase(&added), v1::ReceiptPhase::Completed, "{added:?}");
}

/// Only the demo host can lose a source; no client call leaves an account without one.
#[tokio::test]
async fn an_account_without_a_source_does_not_reconnect_or_give_its_id_away() {
    let (c, controls) = shadow();
    let store = store(&c);
    let set_max = |status: v1::AccountLifecycleStatus| {
        store.set_account_status(
            HARNESS_CLAUDE,
            ACCOUNT_CLAUDE_MAX,
            status,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
    };
    let gone = set_max(v1::AccountLifecycleStatus::AccountStatusDisconnected).await;
    assert_eq!(phase(&gone.unwrap()), v1::ReceiptPhase::Completed);
    let taken = add_local(&c, HARNESS_CODEX, ACCOUNT_CLAUDE_MAX).await;
    assert_eq!(issue_code(&taken), Some(v1::IssueCode::RevisionConflict));

    assert!(controls.drop_account_source(ACCOUNT_CLAUDE_MAX));
    assert!(!controls.drop_account_source(ACCOUNT_CLAUDE_MAX));
    let refused = set_max(v1::AccountLifecycleStatus::AccountStatusActive).await;
    assert_eq!(issue_code(&refused.unwrap()), Some(v1::IssueCode::NotFound));
    let foreign = add_local(&c, HARNESS_CODEX, ACCOUNT_CLAUDE_MAX).await;
    assert_eq!(issue_code(&foreign), Some(v1::IssueCode::InvalidArgument));
    assert_eq!(
        account(&c, ACCOUNT_CLAUDE_MAX).await.status,
        Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32)
    );

    let other = add_local(&c, HARNESS_ANTIGRAVITY, "codex-work").await;
    assert_eq!(phase(&other), v1::ReceiptPhase::Completed, "{other:?}");
    let sign_in = || store.launch_named_account_login(HARNESS_CODEX, "Work");
    let taken = sign_in().await.unwrap();
    assert_eq!(issue_code(&taken), Some(v1::IssueCode::RevisionConflict));
    assert!(controls.drop_account_source("codex-work"));
    let foreign = sign_in().await.unwrap();
    assert_eq!(issue_code(&foreign), Some(v1::IssueCode::RevisionConflict));
}

#[tokio::test]
async fn selection_refuses_an_account_without_a_source() {
    let (c, controls) = shadow();
    assert!(controls.drop_account_source(SOURCELESS));
    let route_to = |account: Option<&str>| {
        c.set_agent_route(v1::SetAgentRouteRequest {
            meta: meta(target(), 0),
            agent_id: AGENT_MAP_VIEW.into(),
            target_route: Some(v1::RouteTarget {
                environment_id: ENV_LOCAL.into(),
                harness_key: HARNESS_CODEX.into(),
                model_key: MODEL_GPT5.into(),
                pool_key: POOL_CODEX_ATLAS.into(),
                effort_key: None,
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            }),
            context_policy: Some(v1::ContextPolicy::Compact as i32),
            apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
            expected_generation: 2,
            target_account_key: account.map(str::to_owned),
        })
    };
    let before = pin(&c, AGENT_MAP_VIEW).await.unwrap();

    let named = route_to(Some(SOURCELESS)).await.unwrap();
    assert_eq!(issue_code(&named), Some(v1::IssueCode::NotFound));
    let spawned = store(&c)
        .spawn(
            AGENT_COORDINATOR,
            "worker",
            Some(v1::Ref {
                kind: "account".into(),
                id: SOURCELESS.into(),
                revision: 0,
                environment_id: ENV_LOCAL.into(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(issue_code(&spawned), Some(v1::IssueCode::GateBlocked));

    let drained = store(&c)
        .set_account_status(
            HARNESS_CODEX,
            ACCOUNT_NORTH,
            v1::AccountLifecycleStatus::AccountStatusDraining,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
        .await
        .unwrap();
    assert_eq!(phase(&drained), v1::ReceiptPhase::Completed, "{drained:?}");
    let pooled = route_to(None).await.unwrap();
    assert_eq!(
        issue_code(&pooled),
        Some(v1::IssueCode::GateBlocked),
        "the only active account of the pool has no source"
    );
    assert_eq!(pin(&c, AGENT_MAP_VIEW).await.unwrap(), before);

    give_it_a_source(&c).await;
    let routed = route_to(Some(SOURCELESS)).await.unwrap();
    assert_eq!(phase(&routed), v1::ReceiptPhase::Completed, "{routed:?}");
    assert_eq!(
        pin(&c, AGENT_MAP_VIEW).await.unwrap().account_key,
        SOURCELESS,
        "only the source was missing"
    );
}

#[tokio::test]
async fn ungated_dispatch_refuses_an_account_without_a_source() {
    let (c, controls) = shadow();
    assert!(controls.drop_account_source(SOURCELESS));
    let dispatch = |account: &str| {
        controls.inject(ScenarioInput::CheckModelDispatch {
            mission_id: MISSION_LIVE.into(),
            role_key: "builder".into(),
            model_key: MODEL_GPT5.into(),
            account_id: account.into(),
        })
    };
    dispatch(ACCOUNT_NORTH)
        .await
        .expect("the model needs no approval");
    for id in [SOURCELESS, "acct-nowhere"] {
        let refused = dispatch(id).await;
        assert!(
            matches!(refused, Err(ClientError::NotFound(_))),
            "{id}: {refused:?}"
        );
    }

    let seeded = controls
        .inject(ScenarioInput::SeedModelApprovalPending {
            request_id: "appr-sourceless".into(),
            agent_id: AGENT_MAP_VIEW.into(),
            mission_id: MISSION_LIVE.into(),
            role_key: "builder".into(),
            model_key: "gpt-6.3-astra".into(),
            account_id: SOURCELESS.into(),
            account_generation: 1,
            policy_revision: 1,
        })
        .await;
    assert!(
        matches!(seeded, Err(ClientError::NotFound(_))),
        "{seeded:?}"
    );
    let moved = controls
        .inject(ScenarioInput::SetAccountGeneration {
            account_id: SOURCELESS.into(),
            generation: 2,
        })
        .await;
    assert!(matches!(moved, Err(ClientError::NotFound(_))), "{moved:?}");

    give_it_a_source(&c).await;
    dispatch(SOURCELESS)
        .await
        .expect("only the source was missing");
}

#[tokio::test]
async fn pr_check_ids_are_collision_free_and_upserts_bump_revision_and_keep_log() {
    let (c, controls) = shadow();
    let beacon = c
        .list_pr_checks(v1::ListPrChecksRequest {
            window: window(20, ""),
            pr_id: PR_92.into(),
        })
        .await
        .unwrap()
        .rows;
    let ids: BTreeSet<String> = beacon.iter().map(|r| rid(&r.r#ref)).collect();
    assert_eq!(
        ids,
        BTreeSet::from([
            format!("check:v2:5:{PR_92}:build"),
            format!("check:v2:5:{PR_92}:{BEACON_FAILING_CHECK}"),
        ])
    );
    assert!(ids.iter().all(|id| !id.starts_with("check-")));
    assert!(ids.iter().all(|id| id.starts_with("check:v2:5:pr-92:")));

    let marker = |rows: &[v1::PrCheck]| {
        rows.iter()
            .find(|r| r.name == CHECK_REPLAY_KEEPS_MARKER)
            .expect("marker check")
            .clone()
    };
    let before = marker(
        &c.list_pr_checks(v1::ListPrChecksRequest {
            window: window(20, ""),
            pr_id: PR_248.into(),
        })
        .await
        .unwrap()
        .rows,
    );
    assert_eq!(
        rid(&before.r#ref),
        format!("check:v2:6:{PR_248}:{CHECK_REPLAY_KEEPS_MARKER}")
    );
    assert_eq!(before.r#ref.as_ref().unwrap().revision, 1);
    assert_eq!(rid(&before.log_ref), "tests/replay.rs:184");
    inject(
        &controls,
        ScenarioInput::CiCheck {
            pr_id: PR_92.into(),
            check_name: "build".into(),
            status: v1::CheckStatus::Success,
        },
    )
    .await;
    let bumped = c
        .list_pr_checks(v1::ListPrChecksRequest {
            window: window(20, ""),
            pr_id: PR_92.into(),
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .find(|r| r.name == "build")
        .unwrap();
    assert_eq!(rid(&bumped.r#ref), format!("check:v2:5:{PR_92}:build"));
    assert_eq!(bumped.r#ref.as_ref().unwrap().revision, 2);
    inject(
        &controls,
        ScenarioInput::CiCheck {
            pr_id: PR_248.into(),
            check_name: CHECK_REPLAY_KEEPS_MARKER.into(),
            status: v1::CheckStatus::Failure,
        },
    )
    .await;
    let after = marker(
        &c.list_pr_checks(v1::ListPrChecksRequest {
            window: window(20, ""),
            pr_id: PR_248.into(),
        })
        .await
        .unwrap()
        .rows,
    );
    assert_eq!(after.r#ref.as_ref().unwrap().revision, 2);
    assert_eq!(rid(&after.log_ref), "tests/replay.rs:184");
}

#[tokio::test]
async fn update_service_commands_are_owner_only_live_and_replayable() {
    let (c, _controls) = shadow();
    let foreign = || v1::Target {
        environment_id: "env-unknown".into(),
        ..Default::default()
    };
    let status = async || {
        c.get_update_status(v1::GetUpdateStatusRequest {
            target: Some(target()),
        })
        .await
        .expect("update status is served")
    };
    let initial = status().await;
    assert_eq!(initial.phase, Some(v1::UpdatePhase::Idle as i32));
    assert_eq!(
        (&initial.available, &initial.staged, &initial.last_error),
        (&None, &None, &None)
    );
    let misdirected = c
        .get_update_status(v1::GetUpdateStatusRequest {
            target: Some(foreign()),
        })
        .await;
    assert!(
        matches!(misdirected, Err(ClientError::InvalidArgument(_))),
        "foreign status target rejected: {misdirected:?}"
    );

    macro_rules! assert_update_command {
        ($method:ident, $request:expr, $phase:expr, $issue:expr, $result:expr) => {{
            let request = $request;
            let first = c.$method(request.clone()).await.unwrap();
            assert_eq!(phase(&first), $phase);
            assert_eq!(issue_code(&first), $issue);
            let expected: Option<(&str, u64)> = $result;
            assert_eq!(
                first
                    .result
                    .as_ref()
                    .map(|r| (r.kind.as_str(), r.id.as_str(), r.revision)),
                expected.map(|(id, revision)| ("update", id, revision))
            );
            let settled = status().await;
            let replay = c.$method(request.clone()).await.unwrap();
            assert_eq!(replay, first, "same id and payload replays identically");
            assert_eq!(status().await, settled, "a replay changes nothing");

            let mut spoofed = request.clone();
            spoofed.meta.as_mut().unwrap().device_id = "device-spoofed".into();
            let denied = c.$method(spoofed).await;
            assert!(
                matches!(denied, Err(ClientError::Unauthorized(_))),
                "spoofed device rejected: {denied:?}"
            );

            let mut unknown_env = request.clone();
            unknown_env.meta = meta(foreign(), 0);
            let client_request_id = unknown_env.meta.as_ref().unwrap().client_request_id.clone();
            let missing = c.$method(unknown_env).await;
            assert!(
                matches!(missing, Err(ClientError::NotFound(_))),
                "unknown environment refused: {missing:?}"
            );
            let lookup = c
                .get_receipt(v1::ReceiptQuery {
                    environment_id: ENV_LOCAL.into(),
                    device_id: DEVICE.into(),
                    client_request_id,
                })
                .await
                .unwrap();
            assert!(
                matches!(lookup.lookup, Some(v1::receipt_lookup::Lookup::Absent(_))),
                "a refused target records no receipt: {lookup:?}"
            );
            assert_eq!(status().await, settled, "refused callers change nothing");
        }};
    }

    assert_update_command!(
        check_for_update,
        v1::CheckForUpdateRequest {
            meta: meta(target(), 0),
            manifest_url: None,
        },
        v1::ReceiptPhase::Rejected,
        Some(v1::IssueCode::GateBlocked),
        None
    );
    assert_update_command!(
        stage_update,
        v1::StageUpdateRequest {
            meta: meta(target(), 0),
            version: "1.2.3".into(),
        },
        v1::ReceiptPhase::Rejected,
        Some(v1::IssueCode::NotFound),
        None
    );
    assert_update_command!(
        apply_update,
        v1::ApplyUpdateRequest {
            meta: meta(target(), 0),
            version: "1.2.3".into(),
            apply_target: None,
            drain_mode: None,
            grace_secs: None,
        },
        v1::ReceiptPhase::Rejected,
        Some(v1::IssueCode::NotFound),
        None
    );
    assert_update_command!(
        cancel_update,
        v1::CancelUpdateRequest {
            meta: meta(target(), 0),
            version: None,
        },
        v1::ReceiptPhase::Completed,
        None,
        Some(("active", 1))
    );
    let policy = v1::UpdatePolicy {
        auto_check: true,
        auto_stage: false,
        channel: Some(v1::UpdateChannel::Stable as i32),
        drain_grace_secs: 30,
        manifest_url: None,
    };
    assert_ne!(initial.policy.as_ref(), Some(&policy));
    assert_update_command!(
        set_update_policy,
        v1::SetUpdatePolicyRequest {
            meta: meta(target(), 0),
            policy: Some(policy.clone()),
        },
        v1::ReceiptPhase::Completed,
        None,
        Some(("policy", 2))
    );
    assert_eq!(status().await.policy, Some(policy));
}

#[tokio::test]
async fn signed_forwarding_refuses_owner_only_paths_without_recording_a_receipt() {
    use akort_client::identity::{ForwardOptions, sign_forwarded_command};
    use akort_client::{Command, DeviceSigner, PairingInput, ShadowBackend};

    let (backend, controls) = ShadowBackend::atlas();
    let client = backend.with_device_id(DEVICE);
    let offer = client
        .create_pairing_offer(v1::CreatePairingOfferRequest {
            requested_scopes: vec!["forward".into(), "read".into(), "write".into()],
            ..Default::default()
        })
        .await
        .expect("offer");
    client
        .pair_with_offer(PairingInput::Qr(offer.qr.expect("qr")))
        .await
        .expect("pair");
    let signer = DeviceSigner::new(client.device_keys(), DEVICE, "principal-owner", ENV_LOCAL);
    let now = controls.now().timestamp_millis() as u64;
    let command = Command::RevokeDevice(v1::RevokeDeviceRequest {
        meta: meta(target(), 0),
        device_id: "device-someone-else".into(),
    });
    let request_id = command.client_request_id().to_owned();
    let envelope = sign_forwarded_command(
        &signer,
        &command,
        ForwardOptions {
            operation_scope: "write",
            dispatch_fence: 0,
            expires_at_ms: now + 60_000,
        },
        now,
    )
    .expect("sign");
    let refused = client.forward_signed_command(envelope).await;
    assert!(
        matches!(&refused, Err(ClientError::Unauthorized(message)) if message.contains("forwardable")),
        "owner-only path must be refused by the forward allowlist: {refused:?}"
    );
    assert_eq!(controls.dispatch_count("revoke_device"), 0);
    let lookup = client
        .get_receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.into(),
            device_id: DEVICE.into(),
            client_request_id: request_id,
        })
        .await
        .expect("receipt lookup");
    assert!(
        matches!(lookup.lookup, Some(v1::receipt_lookup::Lookup::Absent(_))),
        "refused forward records no receipt: {lookup:?}"
    );
}
