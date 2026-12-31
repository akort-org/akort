//! Projections from host rows and store snapshots to the FFI records.

use super::*;

pub(crate) fn ref_id(r: &Option<v1::Ref>) -> String {
    r.as_ref().map(|r| r.id.clone()).unwrap_or_default()
}

pub(crate) fn ref_rev(r: &Option<v1::Ref>) -> u64 {
    r.as_ref().map_or(0, |r| r.revision)
}

pub(crate) fn ts_ms(ts: Option<prost_types::Timestamp>) -> Option<i64> {
    ts.map(|t| {
        t.seconds
            .saturating_mul(1_000)
            .saturating_add(i64::from(t.nanos / 1_000_000))
    })
}

fn error_class_name(raw: Option<i32>) -> String {
    raw.and_then(|v| v1::ErrorClass::try_from(v).ok())
        .map_or_else(|| "UNKNOWN".to_owned(), |c| format!("{c:?}"))
}

/// An error, never an outcome, when the receipt does not say what became of the request.
pub(crate) fn project_receipt(receipt: &v1::Receipt) -> Result<MobileReceipt, MobileError> {
    let phase = match AkortStore::receipt_phase(receipt)? {
        v1::ReceiptPhase::Accepted => MobileReceiptPhase::Accepted,
        v1::ReceiptPhase::Completed => MobileReceiptPhase::Completed,
        v1::ReceiptPhase::Rejected => MobileReceiptPhase::Rejected,
        v1::ReceiptPhase::Failed => MobileReceiptPhase::Failed,
    };
    let issue_code = receipt
        .issue
        .as_ref()
        .and_then(|i| i.code)
        .and_then(|c| v1::IssueCode::try_from(c).ok())
        .map(|c| format!("{c:?}"));
    Ok(MobileReceipt {
        client_request_id: receipt.client_request_id.clone(),
        phase,
        revision: receipt.revision,
        result_id: receipt.result.as_ref().map(|r| r.id.clone()),
        issue_code,
    })
}

fn project_recovery_outcome(outcome: &v1::RecoveryLeadOutcome) -> MobileRecoveryLeadOutcome {
    let status = outcome
        .status
        .and_then(|s| v1::RecoveryOutcomeStatus::try_from(s).ok())
        .map_or(MobileRecoveryOutcomeStatus::Skipped, Into::into);
    let error_class = outcome
        .error_class
        .and_then(|c| v1::ErrorClass::try_from(c).ok())
        .map(|c| format!("{c:?}"));
    MobileRecoveryLeadOutcome {
        lead_id: outcome.lead_id.clone(),
        status,
        error_class,
        detail: outcome.detail.clone(),
    }
}

pub(crate) fn project_recovery_lead(entry: &v1::RecoveryLeadEntry) -> MobileRecoveryLeadEntry {
    MobileRecoveryLeadEntry {
        recovery_id: entry.recovery_id.clone(),
        lead_id: entry.lead_id.clone(),
        unresolved: entry.unresolved,
        last_outcome: entry.last_outcome.as_ref().map(project_recovery_outcome),
    }
}

pub(crate) fn project_resume_all(resp: &v1::ResumeAllResponse) -> MobileResumeAllResult {
    let page = resp.page_info.clone().unwrap_or_default();
    MobileResumeAllResult {
        recovery_id: resp.recovery_id.clone(),
        outcomes: resp.outcomes.iter().map(project_recovery_outcome).collect(),
        next_page_token: page.next_page_token,
        has_more: page.has_more,
        remaining_unresolved: resp.remaining_unresolved,
    }
}

fn agent_depth(agents: &BTreeMap<String, v1::Agent>, id: &str) -> u32 {
    let mut depth = 0u32;
    let mut cursor = agents.get(id).and_then(|a| a.parent_id.as_deref());
    while let Some(parent_id) = cursor {
        depth = depth.saturating_add(1);
        if depth >= 64 {
            break;
        }
        cursor = agents.get(parent_id).and_then(|a| a.parent_id.as_deref());
    }
    depth
}

pub(crate) fn project_owner_request(
    snap: &StoreSnapshot,
    req: &v1::OwnerRequest,
) -> MobileNeedsYouRequest {
    let (kind, question, detail, options) = match req.body.as_ref() {
        Some(v1::owner_request::Body::Decision(d)) => (
            "Decision".to_owned(),
            d.question.clone(),
            String::new(),
            d.options
                .iter()
                .map(|o| MobileDecisionOption {
                    option_key: o.option_key.clone(),
                    label: o.label.clone(),
                    recommended: o.recommended,
                })
                .collect(),
        ),
        Some(v1::owner_request::Body::Escalation(e)) => (
            "Escalation".to_owned(),
            e.question.clone(),
            e.from_agent_id.clone(),
            Vec::new(),
        ),
        Some(v1::owner_request::Body::Grant(g)) => (
            "Grant".to_owned(),
            g.reason.clone(),
            format!("{} ({} paths)", g.repo_id, g.path_count),
            Vec::new(),
        ),
        Some(v1::owner_request::Body::Approval(a)) => (
            "Approval".to_owned(),
            a.summary.clone(),
            a.kind
                .and_then(|k| v1::ApprovalKind::try_from(k).ok())
                .map_or_else(String::new, |k| format!("{k:?}")),
            Vec::new(),
        ),
        Some(v1::owner_request::Body::FailedCi(f)) => (
            "FailedCi".to_owned(),
            format!("{} ({})", f.check_name, f.pr_id),
            f.head_sha.clone(),
            Vec::new(),
        ),
        Some(v1::owner_request::Body::ModelApproval(m)) => {
            let binding = m.binding.clone().unwrap_or_default();
            (
                "ModelApproval".to_owned(),
                format!("{} ({})", binding.selected_model, binding.reasoning_effort),
                format!("{} → {}", m.role_key, m.primary_model),
                Vec::new(),
            )
        }
        Some(v1::owner_request::Body::BrowserOrigin(b)) => (
            "BrowserOrigin".to_owned(),
            b.summary.clone(),
            b.target_origin.clone(),
            Vec::new(),
        ),
        Some(v1::owner_request::Body::ActionPrompt(p)) => (
            "ActionPrompt".to_owned(),
            p.title.clone(),
            p.body.clone(),
            p.actions
                .iter()
                .filter(|a| {
                    !a.keeps_open
                        && matches!(a.behavior, Some(v1::prompt_action::Behavior::Resolve(true)))
                })
                .map(|a| MobileDecisionOption {
                    option_key: a.action_id.clone(),
                    label: a.label.clone(),
                    recommended: a.style == Some(v1::PromptActionStyle::Primary as i32),
                })
                .collect(),
        ),
        None => (
            "Unknown".to_owned(),
            String::new(),
            String::new(),
            Vec::new(),
        ),
    };
    let wave4 = project_needs_you(snap, req);
    let origin = req
        .origin
        .and_then(|o| v1::RequestOrigin::try_from(o).ok())
        .map_or_else(|| "Unknown".to_owned(), |o| format!("{o:?}"));
    MobileNeedsYouRequest {
        request_id: ref_id(&req.r#ref),
        revision: ref_rev(&req.r#ref),
        source_id: req.source_id.clone(),
        origin,
        blocking: req.blocking,
        created_at_ms: ts_ms(req.created_at).unwrap_or(0),
        kind,
        question,
        detail,
        options,
        resolved: req.resolution.is_some(),
        typed_kind: wave4.typed_kind,
        mission_id: wave4.mission_id,
        mission_title: wave4.mission_title,
        agent_title: wave4.agent_title,
        agent_role: wave4.agent_role,
        model_approval: wave4.model_approval,
        browser_origin: wave4.browser_origin,
    }
}

pub(crate) fn project_mission(m: &v1::Mission) -> MobileMission {
    let counts = m.counts.unwrap_or_default();
    let pause_phase = m
        .pause_phase
        .and_then(|p| v1::PausePhase::try_from(p).ok())
        .map_or_else(|| "Live".to_owned(), |p| format!("{p:?}"));
    MobileMission {
        id: ref_id(&m.r#ref),
        revision: ref_rev(&m.r#ref),
        project_id: m.project_id.clone(),
        root_id: m.root_id.clone(),
        title: m.title.clone(),
        pause_phase,
        running_count: counts.running,
        waiting_count: counts.waiting,
        needs_you_count: counts.needs_you,
        queued_count: counts.queued,
        done_count: counts.done,
        failed_count: counts.failed,
        stopped_count: counts.stopped,
        request_count: m.request_count,
        stale_since_ms: ts_ms(m.stale_since),
        archived: m.archived,
    }
}

pub(crate) fn project_snapshot(
    snap: &StoreSnapshot,
    is_offline: bool,
    max_rows: usize,
    outbox: Vec<MobileOutboxEntry>,
    outbox_error: Option<String>,
    local: &LocalProjection,
) -> MobileSnapshot {
    let limit = max_rows.max(1);
    let mut truncated = false;

    let mut missions = Vec::with_capacity(snap.missions.len().min(limit));
    for (idx, m) in snap.missions.values().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        missions.push(project_mission(m));
    }

    let mut agent_plan_nodes: BTreeMap<&str, String> = BTreeMap::new();
    for node in snap.plan_nodes.values() {
        if !node.owner.is_empty() && !node.id.is_empty() {
            agent_plan_nodes
                .entry(node.owner.as_str())
                .or_insert(node.id.clone());
        }
    }
    for adoption in snap.live_plan_adoptions() {
        if !adoption.agent_id.is_empty() && !adoption.node_id.is_empty() {
            agent_plan_nodes
                .entry(adoption.agent_id.as_str())
                .or_insert(adoption.node_id.clone());
        }
    }

    let mut agents = Vec::with_capacity(snap.agents.len().min(limit));
    for (idx, (id, a)) in snap.agents.iter().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        let actual_depth = agent_depth(&snap.agents, id);
        let depth = u8::try_from(actual_depth.min(4)).unwrap_or(4);
        let state = a
            .state
            .and_then(|s| v1::AgentState::try_from(s).ok())
            .map_or(MobileAgentState::Queued, Into::into);
        let overlay = a.overlay.as_ref().map(|o| MobileReconnectingOverlay {
            error_class: error_class_name(o.error.as_ref().and_then(|e| e.class)),
            reason_code: o
                .error
                .as_ref()
                .map(|e| e.reason_code.clone())
                .unwrap_or_default(),
            attempt: o.attempt,
            retry_after_ms: o.error.as_ref().and_then(|e| e.retry_after_ms),
            since_ms: ts_ms(o.since),
            next_probe_at_ms: ts_ms(o.next_probe_at),
            last_ok_ms: ts_ms(o.last_ok),
            recovery_id: o.recovery_id.clone(),
        });
        agents.push(MobileAgentRow {
            id: ref_id(&a.r#ref),
            revision: ref_rev(&a.r#ref),
            parent_id: a.parent_id.clone(),
            thread_id: a.thread_id.clone(),
            title: a.title.clone(),
            role_key: a.role_key.clone(),
            depth,
            actual_depth,
            state,
            overlay,
            child_count: a.child_count,
            wave_id: a.wave_id.clone(),
            execution_environment_id: a.execution_environment_id.clone(),
            mission_id: snap.agent_mission(id),
            plan_node_id: agent_plan_nodes.get(id.as_str()).cloned(),
        });
    }

    let open = snap.open_requests();
    let mut needs_you = Vec::with_capacity(open.len().min(limit));
    for (idx, req) in open.into_iter().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        needs_you.push(project_owner_request(snap, req));
    }

    // Merge store batches with monotonic local batches; revision strictly wins.
    let mut merged_batches: BTreeMap<String, MobileRecoveryBatch> = snap
        .recovery_batches
        .values()
        .map(|b| {
            (
                b.recovery_id.clone(),
                MobileRecoveryBatch {
                    recovery_id: b.recovery_id.clone(),
                    revision: b.revision,
                    created_at_ms: ts_ms(b.created_at).unwrap_or(0),
                    total_leads: b.total_leads,
                    unresolved_count: b.unresolved_count,
                },
            )
        })
        .collect();
    for (id, batch) in &local.batches {
        let replace = merged_batches
            .get(id)
            .is_none_or(|cur| batch.revision >= cur.revision);
        if replace {
            merged_batches.insert(id.clone(), batch.clone());
        }
    }
    let recovery_banner = merged_batches
        .values()
        .filter(|b| b.unresolved_count > 0 && !snap.dismissed_recoveries.contains(&b.recovery_id))
        .max_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.recovery_id.cmp(&b.recovery_id))
        })
        .cloned();

    let mut merged_outcomes: BTreeMap<(String, String), MobileRecoveryLeadOutcome> = snap
        .recovery_outcomes
        .iter()
        .map(|(k, v)| (k.clone(), project_recovery_outcome(v)))
        .collect();
    for (k, v) in &local.outcomes {
        merged_outcomes.insert(k.clone(), v.clone());
    }
    let mut recovery_outcomes = Vec::with_capacity(merged_outcomes.len().min(limit));
    for (idx, outcome) in merged_outcomes.into_values().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        recovery_outcomes.push(outcome);
    }

    let mut accounts = Vec::with_capacity(snap.accounts.len().min(limit));
    for (idx, acct) in snap.accounts.values().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        let id = ref_id(&acct.r#ref);
        let status = acct
            .status
            .and_then(|s| v1::AccountLifecycleStatus::try_from(s).ok())
            .map_or(MobileAccountLifecycleStatus::Active, Into::into);
        let pending_status = acct
            .pending_status
            .and_then(|s| v1::AccountLifecycleStatus::try_from(s).ok())
            .map(Into::into);
        let health = acct
            .health
            .and_then(|h| v1::AccountHealth::try_from(h).ok())
            .map_or_else(|| "Unknown".to_owned(), |h| format!("{h:?}"));
        accounts.push(MobileAccountRow {
            id: id.clone(),
            revision: ref_rev(&acct.r#ref),
            harness_key: acct.harness_key.clone(),
            label: acct.label.clone(),
            status,
            pending_status,
            health,
            active_pins: snap.pins_on(&id) as u64,
            resets_at_ms: ts_ms(acct.resets_at),
            slots_used: acct.slots_used,
            slots_total: acct.slots_total,
            measured_at_ms: ts_ms(acct.measured_at),
        });
    }

    let mut fallback_policies = Vec::with_capacity(snap.policies.len().min(limit));
    for (idx, p) in snap.policies.values().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        let (scope_kind, scope_value) = match p.scope.as_ref() {
            Some(v1::fallback_policy::Scope::MissionId(v)) => ("mission".to_owned(), v.clone()),
            Some(v1::fallback_policy::Scope::RoleKey(v)) => ("role".to_owned(), v.clone()),
            Some(v1::fallback_policy::Scope::PoolKey(v)) => ("pool".to_owned(), v.clone()),
            None => (String::new(), String::new()),
        };
        let primary = p.primary.clone().unwrap_or_default();
        let trigger = p.trigger.unwrap_or_default();
        let failback = p
            .failback
            .and_then(|f| v1::FailbackPolicy::try_from(f).ok())
            .map_or(MobileFailbackPolicy::NewAgentsImmediately, Into::into);
        fallback_policies.push(MobileFallbackPolicy {
            id: ref_id(&p.r#ref),
            revision: ref_rev(&p.r#ref),
            scope_kind,
            scope_value,
            primary_environment_id: primary.environment_id,
            primary_harness_key: primary.harness_key,
            primary_model_key: primary.model_key,
            primary_pool_key: primary.pool_key,
            primary_effort_key: primary.effort_key,
            primary_execution_mode: from_wire::<v1::RouteExecutionMode, _>(primary.execution_mode),
            entries: Vec::new(),
            on_macro_quota: trigger.on_macro_quota,
            on_provider_outage_after_secs: trigger.on_provider_outage_after_secs,
            on_model_error: trigger.on_model_error,
            on_offline_use_local: trigger.on_offline_use_local,
            failback,
        });
    }

    let mut environments = Vec::with_capacity(snap.environments.len().min(limit));
    for (idx, env) in snap.environments.values().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        environments.push(MobileEnvironmentRow {
            id: ref_id(&env.r#ref),
            revision: ref_rev(&env.r#ref),
            name: env.name.clone(),
            latency_ms: env.latency_ms,
            last_contact_ms: ts_ms(env.last_contact),
            active_roots: env.active_roots,
            stale_since_ms: ts_ms(env.stale_since),
        });
    }

    let wave4 = project_wave4(snap, limit, &local.harness_capabilities, &mut truncated);

    let outbox_bounded = if outbox.len() > limit {
        truncated = true;
        outbox.into_iter().take(limit).collect()
    } else {
        outbox
    };

    MobileSnapshot {
        revision: snap.revision,
        environment_id: snap.environment_id.clone(),
        connection: snap.connection.into(),
        is_offline,
        missions,
        agents,
        needs_you,
        recovery_banner,
        recovery_outcomes,
        accounts,
        fallback_policies,
        environments,
        outbox: outbox_bounded,
        outbox_error,
        account_sources: wave4.account_sources,
        model_approval_policies: wave4.model_approval_policies,
        design_gates: wave4.design_gates,
        design_artifacts: wave4.design_artifacts,
        plan_adoptions: wave4.plan_adoptions,
        thread_read_grants: wave4.thread_read_grants,
        tab_bindings: wave4.tab_bindings,
        update_status: wave4.update_status,
        harnesses: wave4.harnesses,
        mission_roi_summaries: wave4.mission_roi_summaries,
        delegation_efficiency: wave4.delegation_efficiency,
        stale_collections: wave4.stale_collections,
        truncated,
    }
}

/// Projects a bare store snapshot with no local outbox or recovery state, for hosts and tests.
pub fn project_store_snapshot(
    snap: &StoreSnapshot,
    is_offline: bool,
    max_rows: usize,
) -> MobileSnapshot {
    project_snapshot(
        snap,
        is_offline,
        max_rows,
        Vec::new(),
        None,
        &LocalProjection::default(),
    )
}
