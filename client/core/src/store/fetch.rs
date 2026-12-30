use parking_lot::Mutex;

use super::account_listing::list_account_sources;
use super::bounded::BoundedRow;
use super::limits::MAX_USAGE_SAMPLES;
use super::listing::{
    ListLoad, ListReport, MAX_LIST_PAGES, collect_pages, list_all_pages, with_page,
};
use super::load::{Loaded, ScopedRows, optional, scope_of};
use super::publish::dispatch;
use super::transcript_tail::TranscriptTail;
use super::{Inner, listing};
use crate::client::{
    get_update_status_request, list_changes_request, list_hunks_request, list_markers_request,
    list_pr_checks_request, list_project_records_request, list_scheduled_tasks_request,
    list_tab_bindings_request, list_thread_read_grants_request, list_threads_request,
};
use crate::sync::{Collection, InterestSpec};
use crate::v1::event::Change;
use crate::{ClientError, v1};

impl Inner {
    pub(super) async fn fetch(
        &self,
        spec: &InterestSpec,
        generation: u64,
        cut: u64,
        epoch: Option<String>,
    ) -> Result<(Vec<Loaded>, Option<v1::Cursor>), ClientError> {
        let mut target = spec.target.clone();
        if target.environment_id.is_empty() {
            target.environment_id = self.scope.environment_id.clone();
        }
        let window = |direction: v1::Direction| {
            Some(v1::Window {
                target: Some(target.clone()),
                page: Some(v1::PageRequest {
                    page_size: spec.page_size,
                    page_token: String::new(),
                }),
                at: Some(v1::Cursor {
                    environment_id: target.environment_id.clone(),
                    stream_epoch: epoch.clone().unwrap_or_default(),
                    cursor: cut,
                }),
                direction: Some(direction as i32),
                filter: spec.filter.clone(),
            })
        };
        let fwd = || window(v1::Direction::Forward);
        let project_scope = scope_of(target.project_id.as_deref());
        let client = &self.client;
        let load = ListLoad {
            inner: self,
            interest_id: &spec.interest_id,
            generation,
            window: fwd().unwrap_or_default(),
        };
        let mut rows = Vec::new();
        let mut at = None;
        let collections: Vec<Collection> = match spec.collection {
            Collection::All if project_scope.is_some() => vec![
                Collection::Projects,
                Collection::Missions,
                Collection::Waves,
                Collection::Requests,
                Collection::Plan,
                Collection::Prs,
                Collection::Routing,
                Collection::ScheduledTasks,
            ],
            Collection::All => vec![
                Collection::Projects,
                Collection::Missions,
                Collection::Waves,
                Collection::Requests,
                Collection::Plan,
                Collection::Prs,
                Collection::Routing,
                Collection::Environments,
                Collection::Recovery,
                Collection::ScheduledTasks,
            ],
            other => vec![other],
        };
        for collection in collections {
            match collection {
                Collection::Projects => {
                    let first_at = Mutex::new(None);
                    let res = collect_pages(
                        MAX_LIST_PAGES,
                        v1::Project::MAX_ROWS,
                        None,
                        |token, size| {
                            let call = client.list_project_records(list_project_records_request(
                                with_page(fwd(), token, size).unwrap_or_default(),
                                Some(v1::ProjectArchiveFilter::All),
                            ));
                            let first_at = &first_at;
                            async move {
                                call.await.map(|r| {
                                    if let Some(cursor) = r.at {
                                        first_at.lock().get_or_insert(cursor);
                                    }
                                    (r.rows, r.page)
                                })
                            }
                        },
                    )
                    .await;
                    let listed = if spec.collection == Collection::All {
                        optional(res)?
                    } else {
                        Some(res?)
                    };
                    if let Some(listed) = listed {
                        let first_at = first_at.into_inner();
                        let listing_cut = first_at.as_ref().map_or(cut, |c| c.cursor);
                        at = first_at.or(at);
                        rows.push(Loaded::List(ListReport::new("projects", &listed)));
                        rows.push(Loaded::Projects {
                            rows: listed.rows,
                            complete: listed.complete,
                            cut: listing_cut,
                            scoped_project_id: project_scope.clone(),
                        });
                    }
                }
                Collection::Missions => {
                    let mut missions = Vec::new();
                    load.list(
                        listing::MISSIONS,
                        |window| client.list_missions(v1::ListMissionsRequest { window }),
                        |r: v1::ListMissionsResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::Mission(x)),
                        (&mut missions, &mut at),
                    )
                    .await?;
                    rows.extend(missions.into_iter().filter(|row| {
                        match row {
                            Loaded::Change(Change::Mission(m)) => project_scope
                                .as_deref()
                                .is_none_or(|pid| m.project_id == pid),
                            _ => true,
                        }
                    }));
                    if project_scope.is_none() {
                        if let Some(listed) = optional(
                            collect_pages(
                                MAX_LIST_PAGES,
                                v1::ImportManifest::MAX_ROWS,
                                None,
                                |token, size| {
                                    let call = client.list_imports(v1::ListImportsRequest {
                                        window: with_page(fwd(), token, size),
                                    });
                                    async move { call.await.map(|r| (r.rows, r.page)) }
                                },
                            )
                            .await,
                        )? {
                            rows.push(Loaded::List(ListReport::new("import_manifests", &listed)));
                            rows.push(Loaded::ImportManifests(listed.rows, listed.complete));
                        }
                        if let Some(listed) = optional(
                            collect_pages(
                                MAX_LIST_PAGES,
                                v1::ThreadReadGrant::MAX_ROWS,
                                None,
                                |token, size| {
                                    let call = client.list_thread_read_grants(
                                        list_thread_read_grants_request(
                                            with_page(fwd(), token, size).unwrap_or_default(),
                                        ),
                                    );
                                    async move { call.await.map(|r| (r.rows, r.page)) }
                                },
                            )
                            .await,
                        )? {
                            rows.push(Loaded::List(ListReport::new("thread_read_grants", &listed)));
                            rows.push(Loaded::ThreadReadGrants(listed.rows, listed.complete));
                        }
                    }
                }
                Collection::Agents => {
                    let root_id = target.entity_id.clone().unwrap_or_default();
                    load.list(
                        listing::AGENTS,
                        |window| {
                            client.list_subtree(v1::ListSubtreeRequest {
                                window,
                                root_id: root_id.clone(),
                                min_depth: 0,
                                max_depth: 0,
                            })
                        },
                        |r: v1::ListSubtreeResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::Agent(x)),
                        (&mut rows, &mut at),
                    )
                    .await?;
                }
                Collection::Waves => {
                    load.list(
                        listing::WAVES,
                        |window| client.list_waves(v1::ListWavesRequest { window }),
                        |r: v1::ListWavesResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::Wave(x)),
                        (&mut rows, &mut at),
                    )
                    .await?;
                }
                Collection::Queue => {
                    let r = client
                        .list_queue(v1::ListQueueRequest { window: fwd() })
                        .await?;
                    at = r.at;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::QueueItem(x))),
                    );
                }
                Collection::Transcript => {
                    let r = client
                        .list_transcript(v1::ListTranscriptRequest {
                            window: window(v1::Direction::Backward),
                            bounds: None,
                        })
                        .await?;
                    at = r.at;
                    match TranscriptTail::of(spec, r.rows, r.page) {
                        Ok(tail) => rows.push(Loaded::TranscriptTail(tail)),
                        Err(listed) => rows.extend(
                            listed
                                .into_iter()
                                .map(|x| Loaded::Change(Change::TranscriptItem(x))),
                        ),
                    }
                }
                Collection::Requests => {
                    load.list(
                        listing::REQUESTS,
                        |window| client.list_requests(v1::ListRequestsRequest { window }),
                        |r: v1::ListRequestsResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::OwnerRequest(x)),
                        (&mut rows, &mut at),
                    )
                    .await?;
                }
                Collection::Plan => {
                    load.list(
                        listing::PLAN_NODES,
                        |window| client.list_nodes(v1::ListNodesRequest { window }),
                        |r: v1::ListNodesResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::PlanNode(x)),
                        (&mut rows, &mut at),
                    )
                    .await?;
                    load.list(
                        listing::PLAN_EDGES,
                        |window| client.list_edges(v1::ListEdgesRequest { window }),
                        |r: v1::ListEdgesResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::Edge(x)),
                        (&mut rows, &mut at),
                    )
                    .await?;
                    load.list(
                        listing::FINDINGS,
                        |window| client.list_findings(v1::ListFindingsRequest { window }),
                        |r: v1::ListFindingsResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::Finding(x)),
                        (&mut rows, &mut at),
                    )
                    .await?;
                    load.list(
                        listing::FILE_LOCKS,
                        |window| {
                            client.list_file_locks(v1::ListFileLocksRequest {
                                window,
                                repo_id: String::new(),
                            })
                        },
                        |r: v1::ListFileLocksResponse| (r.rows, r.page, r.at),
                        Loaded::FileLock,
                        (&mut rows, &mut at),
                    )
                    .await?;
                }
                Collection::Prs => {
                    load.list(
                        listing::PRS,
                        |window| client.list_prs(v1::ListPrsRequest { window }),
                        |r: v1::ListPrsResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::PullRequest(x)),
                        (&mut rows, &mut at),
                    )
                    .await?;
                }
                Collection::Routing => {
                    if project_scope.is_none() {
                        load.list(
                            listing::ACCOUNTS,
                            |window| {
                                client.list_accounts(v1::ListAccountsRequest {
                                    window,
                                    harness_key: None,
                                    pool_key: None,
                                })
                            },
                            |r: v1::ListAccountsResponse| (r.rows, r.page, r.at),
                            |x| Loaded::Change(Change::Account(x)),
                            (&mut rows, &mut at),
                        )
                        .await?;
                    }
                    load.list(
                        listing::PINS,
                        |window| {
                            client.list_pins(v1::ListPinsRequest {
                                window,
                                account_key: None,
                                agent_id: None,
                            })
                        },
                        |r: v1::ListPinsResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::Pin(x)),
                        (&mut rows, &mut at),
                    )
                    .await?;
                    if project_scope.is_none() {
                        load.list(
                            listing::POLICIES,
                            |window| client.list_policies(v1::ListPoliciesRequest { window }),
                            |r: v1::ListPoliciesResponse| (r.rows, r.page, r.at),
                            Loaded::Policy,
                            (&mut rows, &mut at),
                        )
                        .await?;
                    }
                    let r = client
                        .list_route_history(v1::ListRouteHistoryRequest {
                            window: fwd(),
                            agent_id: None,
                        })
                        .await?;
                    at = r.at.or(at);
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::RouteEvent(x))),
                    );
                    if project_scope.is_none() {
                        load.list(
                            listing::QUOTAS,
                            |window| {
                                client.list_quotas(v1::ListQuotasRequest {
                                    window,
                                    account_key: String::new(),
                                })
                            },
                            |r: v1::ListQuotasResponse| (r.rows, r.page, r.at),
                            |x| Loaded::Change(Change::QuotaWindow(x)),
                            (&mut rows, &mut at),
                        )
                        .await?;
                        load.list(
                            listing::HARNESSES,
                            |window| client.list_harnesses(v1::ListHarnessesRequest { window }),
                            |r: v1::ListHarnessesResponse| (r.rows, r.page, r.at),
                            Loaded::Harness,
                            (&mut rows, &mut at),
                        )
                        .await?;
                        load.list(
                            listing::MODELS,
                            |window| {
                                client.list_models(v1::ListModelsRequest {
                                    window,
                                    harness_key: None,
                                })
                            },
                            |r: v1::ListModelsResponse| (r.rows, r.page, r.at),
                            Loaded::Model,
                            (&mut rows, &mut at),
                        )
                        .await?;
                        load.list(
                            listing::POOLS,
                            |window| {
                                client.list_pools(v1::ListPoolsRequest {
                                    window,
                                    harness_key: None,
                                })
                            },
                            |r: v1::ListPoolsResponse| (r.rows, r.page, r.at),
                            Loaded::Pool,
                            (&mut rows, &mut at),
                        )
                        .await?;
                        let usage = collect_pages(
                            MAX_LIST_PAGES,
                            MAX_USAGE_SAMPLES,
                            None,
                            |token, size| {
                                let call = client.list_usage(v1::ListUsageRequest {
                                    window: with_page(fwd(), token, size),
                                    account_key: None,
                                });
                                async move { call.await.map(|r| (r.rows, r.page)) }
                            },
                        )
                        .await?;
                        rows.push(Loaded::List(ListReport::new("usage_samples", &usage)));
                        rows.extend(usage.rows.into_iter().map(Loaded::UsageSample));
                        rows.push(Loaded::UsagePagesComplete(usage.complete));
                        let account_listing =
                            list_account_sources(client.as_ref(), None, |token, size| {
                                with_page(fwd(), token, size).unwrap_or_default()
                            })
                            .await;
                        rows.extend(account_listing.providers.map(Loaded::Providers));
                        if let Some((listed, root)) = optional(account_listing.sources)? {
                            rows.push(Loaded::List(ListReport::new("account_sources", &listed)));
                            rows.push(Loaded::AccountSources(listed.rows, listed.complete, root));
                        }
                    }
                }
                Collection::Environments => {
                    load.list(
                        listing::ENVIRONMENTS,
                        |window| client.list_environments(v1::ListEnvironmentsRequest { window }),
                        |r: v1::ListEnvironmentsResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::Environment(x)),
                        (&mut rows, &mut at),
                    )
                    .await?;
                    load.list(
                        listing::CONNECTION_ROUTES,
                        |window| client.list_routes(v1::ListRoutesRequest { window }),
                        |r: v1::ListRoutesResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::ConnectionRoute(x)),
                        (&mut rows, &mut at),
                    )
                    .await?;
                    if let Some(status) = optional(
                        client
                            .get_update_status(get_update_status_request(target.clone()))
                            .await,
                    )? {
                        rows.push(Loaded::UpdateStatus(status));
                    }
                    if let Some(listed) = optional(
                        collect_pages(
                            MAX_LIST_PAGES,
                            v1::BrowserTabBinding::MAX_ROWS,
                            None,
                            |token, size| {
                                let call = client.list_tab_bindings(list_tab_bindings_request(
                                    with_page(fwd(), token, size).unwrap_or_default(),
                                ));
                                async move { call.await.map(|r| (r.rows, r.page)) }
                            },
                        )
                        .await,
                    )? {
                        rows.push(Loaded::List(ListReport::new("tab_bindings", &listed)));
                        rows.push(Loaded::TabBindings(listed.rows, listed.complete));
                    }
                }
                Collection::Recovery => {
                    load.list(
                        listing::RECOVERY_BATCHES,
                        |window| {
                            client.list_recovery_batches(v1::ListRecoveryBatchesRequest { window })
                        },
                        |r: v1::ListRecoveryBatchesResponse| (r.rows, r.page, r.at),
                        |x| Loaded::Change(Change::RecoveryBatch(x)),
                        (&mut rows, &mut at),
                    )
                    .await?;
                }
                Collection::PrChecks => {
                    let scope = scope_of(target.entity_id.as_deref());
                    let (listed, first_at) = list_all_pages(
                        None,
                        |token, size| {
                            let window = with_page(fwd(), token, size).unwrap_or_default();
                            let request = match &scope {
                                Some(pr_id) => list_pr_checks_request(window, pr_id.clone()),
                                None => Ok(v1::ListPrChecksRequest {
                                    window: Some(window),
                                    pr_id: String::new(),
                                }),
                            };
                            dispatch(request, |request| client.list_pr_checks(request))
                        },
                        |r: v1::ListPrChecksResponse| (r.rows, r.page, r.at),
                    )
                    .await?;
                    at = first_at.or(at);
                    rows.push(Loaded::List(ListReport::new("pr_checks", &listed)));
                    rows.push(Loaded::PrChecks(ScopedRows::new(listed, scope)));
                }
                Collection::PrThreads => {
                    let scope = scope_of(target.entity_id.as_deref());
                    let (listed, first_at) = list_all_pages(
                        None,
                        |token, size| {
                            let window = with_page(fwd(), token, size).unwrap_or_default();
                            let request = match &scope {
                                Some(pr_id) => list_threads_request(window, pr_id.clone()),
                                None => Ok(v1::ListThreadsRequest {
                                    window: Some(window),
                                    pr_id: String::new(),
                                }),
                            };
                            dispatch(request, |request| client.list_threads(request))
                        },
                        |r: v1::ListThreadsResponse| (r.rows, r.page, r.at),
                    )
                    .await?;
                    at = first_at.or(at);
                    rows.push(Loaded::List(ListReport::new("pr_threads", &listed)));
                    rows.push(Loaded::PrThreads(ScopedRows::new(listed, scope)));
                }
                Collection::PrChanges => {
                    let scope = scope_of(target.entity_id.as_deref());
                    let (listed, first_at) = list_all_pages(
                        None,
                        |token, size| {
                            let window = with_page(fwd(), token, size).unwrap_or_default();
                            let request = match &scope {
                                Some(pr_id) => list_changes_request(window, pr_id.clone()),
                                None => Ok(v1::ListChangesRequest {
                                    window: Some(window),
                                    pr_id: String::new(),
                                }),
                            };
                            dispatch(request, |request| client.list_changes(request))
                        },
                        |r: v1::ListChangesResponse| (r.rows, r.page, r.at),
                    )
                    .await?;
                    at = first_at.or(at);
                    rows.push(Loaded::List(ListReport::new("pr_changes", &listed)));
                    rows.push(Loaded::PrChanges(ScopedRows::new(listed, scope)));
                }
                Collection::PrHunks => {
                    let scope = scope_of(target.entity_id.as_deref());
                    let (listed, first_at) = list_all_pages(
                        None,
                        |token, size| {
                            let window = with_page(fwd(), token, size).unwrap_or_default();
                            let request = match &scope {
                                Some(file_id) => list_hunks_request(window, file_id.clone()),
                                None => Ok(v1::ListHunksRequest {
                                    window: Some(window),
                                    file_id: String::new(),
                                }),
                            };
                            dispatch(request, |request| client.list_hunks(request))
                        },
                        |r: v1::ListHunksResponse| (r.rows, r.page, r.at),
                    )
                    .await?;
                    at = first_at.or(at);
                    rows.push(Loaded::List(ListReport::new("pr_hunks", &listed)));
                    rows.push(Loaded::PrHunks(ScopedRows::new(listed, scope)));
                }
                Collection::Markers => {
                    let scope = scope_of(target.thread_id.as_deref());
                    let (listed, first_at) = list_all_pages(
                        None,
                        |token, size| {
                            let window = with_page(fwd(), token, size).unwrap_or_default();
                            dispatch(Ok(list_markers_request(window)), |request| {
                                client.list_markers(request)
                            })
                        },
                        |r: v1::ListMarkersResponse| (r.rows, r.page, r.at),
                    )
                    .await?;
                    at = first_at.or(at);
                    rows.push(Loaded::List(ListReport::new("markers", &listed)));
                    rows.push(Loaded::Markers(ScopedRows::new(listed, scope)));
                }
                Collection::ScheduledTasks => {
                    let scope = scope_of(target.project_id.as_deref());
                    let scheduled_task_id = scope_of(target.entity_id.as_deref());
                    if let Some((listed, first_at)) = optional(
                        list_all_pages(
                            None,
                            |token, size| {
                                let window = with_page(fwd(), token, size).unwrap_or_default();
                                client.list_scheduled_tasks(list_scheduled_tasks_request(
                                    window,
                                    scope.clone(),
                                    scheduled_task_id.clone(),
                                    None,
                                ))
                            },
                            |r: v1::ListScheduledTasksResponse| (r.rows, r.page, r.at),
                        )
                        .await,
                    )? {
                        at = first_at.clone().or(at);
                        rows.push(Loaded::List(ListReport::new("scheduled_tasks", &listed)));
                        rows.push(Loaded::ScheduledTasks(
                            ScopedRows::new(listed, scope),
                            first_at,
                        ));
                    }
                }
                Collection::Activity => {
                    let request = v1::GetActivityRequest {
                        target: Some(target.clone()),
                    };
                    let journal = client.get_activity(request).await?;
                    at = journal.at.clone();
                    rows.push(Loaded::Activity(journal));
                }
                Collection::Receipts | Collection::All => {}
            }
        }
        Ok((rows, at))
    }
}
