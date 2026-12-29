use crate::store::bounded::rid;
use crate::store::validate::non_empty;
use crate::store::{AccountSourceStatus, NeedsYouKind, StoreSnapshot};
use crate::v1;

fn is_5h_window(key: &str) -> bool {
    ["5h", "five_hour", "5_hour"]
        .iter()
        .any(|k| key.eq_ignore_ascii_case(k))
}

fn is_7d_window(key: &str) -> bool {
    ["7d", "seven_day", "7_day", "weekly"]
        .iter()
        .any(|k| key.eq_ignore_ascii_case(k))
}

/// The spelling sign-in sources use for a provider; the registry and accounts call the local one "local-v1".
pub fn account_provider(harness_key: &str) -> &str {
    match harness_key {
        "local-v1" => "local_v1",
        other => other,
    }
}

impl StoreSnapshot {
    pub fn account_sources_for_harness(&self, harness_key: &str) -> Vec<&v1::AccountSource> {
        let mut sources: Vec<&v1::AccountSource> = self
            .account_sources
            .values()
            .filter(|s| s.harness_key == harness_key)
            .collect();
        sources.sort_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        sources
    }

    /// Joins the runtime account by exact source id or `{harness}:{upstream}` key, of the same provider only.
    pub fn account_source_status(&self, source_id: &str) -> Option<AccountSourceStatus<'_>> {
        let source = self.account_sources.get(source_id)?;
        let source_key = rid(&source.r#ref);
        let qualified = format!("{}:{}", source.harness_key, source.upstream_identity);
        let qualified = (!source.harness_key.is_empty() && !source.upstream_identity.is_empty())
            .then_some(qualified.as_str());
        let (account_key, account) = [non_empty(source_key), qualified]
            .into_iter()
            .flatten()
            .find_map(|key| {
                self.accounts.get_key_value(key).filter(|(_, account)| {
                    account_provider(&account.harness_key) == account_provider(&source.harness_key)
                })
            })
            .map_or((source_id, None), |(key, account)| {
                (key.as_str(), Some(account))
            });
        let cooldown = Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32);
        let in_cooldown = account.map(|a| a.status == cooldown || a.pending_status == cooldown);
        let mut quotas: Vec<&v1::QuotaWindow> = self
            .quotas
            .values()
            .filter(|q| q.account_key == account_key)
            .collect();
        quotas.sort_by(|a, b| {
            a.window_key
                .cmp(&b.window_key)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        let window_5h = quotas.iter().copied().find(|q| is_5h_window(&q.window_key));
        let window_7d = quotas.iter().copied().find(|q| is_7d_window(&q.window_key));
        Some(AccountSourceStatus {
            source,
            account,
            in_cooldown,
            window_5h,
            window_7d,
            quotas,
        })
    }

    pub fn needs_you_kind(req: &v1::OwnerRequest) -> NeedsYouKind {
        use v1::owner_request::Body;
        match &req.body {
            Some(Body::ModelApproval(_)) => NeedsYouKind::ModelApproval,
            Some(Body::BrowserOrigin(_)) => NeedsYouKind::BrowserOrigin,
            Some(Body::ActionPrompt(_)) => NeedsYouKind::ActionPrompt,
            Some(Body::Decision(_)) => NeedsYouKind::Decision,
            Some(Body::Approval(_)) => NeedsYouKind::Approval,
            Some(Body::Escalation(_)) => NeedsYouKind::Escalation,
            Some(Body::Grant(_)) => NeedsYouKind::Grant,
            Some(Body::FailedCi(_)) => NeedsYouKind::FailedCi,
            None => NeedsYouKind::Other,
        }
    }

    pub fn open_model_approvals(&self) -> Vec<(&v1::OwnerRequest, &v1::ModelApprovalBody)> {
        self.open_requests()
            .into_iter()
            .filter_map(|req| match &req.body {
                Some(v1::owner_request::Body::ModelApproval(body)) => Some((req, body)),
                _ => None,
            })
            .collect()
    }

    pub fn open_browser_origin_approvals(
        &self,
    ) -> Vec<(&v1::OwnerRequest, &v1::BrowserOriginApprovalBody)> {
        self.open_requests()
            .into_iter()
            .filter_map(|req| match &req.body {
                Some(v1::owner_request::Body::BrowserOrigin(body)) => Some((req, body)),
                _ => None,
            })
            .collect()
    }

    pub fn open_action_prompts(&self) -> Vec<(&v1::OwnerRequest, &v1::ActionPromptBody)> {
        self.open_requests()
            .into_iter()
            .filter_map(|req| match &req.body {
                Some(v1::owner_request::Body::ActionPrompt(body)) => Some((req, body)),
                _ => None,
            })
            .collect()
    }

    pub fn active_thread_read_grants(&self, thread_id: &str) -> Vec<&v1::ThreadReadGrant> {
        self.thread_read_grants
            .values()
            .filter(|g| g.thread_id == thread_id && g.revoked_at.is_none())
            .collect()
    }

    pub fn thread_read_grants_for_grantee(&self, grantee_id: &str) -> Vec<&v1::ThreadReadGrant> {
        self.thread_read_grants
            .values()
            .filter(|g| g.grantee_id == grantee_id)
            .collect()
    }

    /// An adoption is live until the node's synced owner names someone else.
    fn is_live_adoption(&self, adoption: &v1::PlanAdoption) -> bool {
        self.plan_nodes
            .get(&adoption.node_id)
            .is_none_or(|node| node.owner.is_empty() || node.owner == adoption.agent_id)
    }

    pub fn plan_adoption(&self, node_id: &str) -> Option<&v1::PlanAdoption> {
        self.plan_adoptions
            .get(node_id)
            .filter(|a| self.is_live_adoption(a))
    }

    /// Live adoptions in `node_id` order.
    pub fn live_plan_adoptions(&self) -> Vec<&v1::PlanAdoption> {
        self.plan_adoptions
            .values()
            .filter(|a| self.is_live_adoption(a))
            .collect()
    }

    pub fn adoptions_for_agent(&self, agent_id: &str) -> Vec<&v1::PlanAdoption> {
        self.live_plan_adoptions()
            .into_iter()
            .filter(|a| a.agent_id == agent_id)
            .collect()
    }

    pub fn design_gate(&self, node_id: &str) -> Option<&v1::DesignGate> {
        self.design_gates.get(node_id)
    }

    pub fn design_artifact(&self, artifact_id: &str) -> Option<&v1::DesignArtifact> {
        self.design_artifacts.get(artifact_id)
    }

    pub fn design_artifacts_for_node(&self, node_id: &str) -> Vec<&v1::DesignArtifact> {
        let mut artifacts: Vec<&v1::DesignArtifact> = self
            .design_artifacts
            .values()
            .filter(|a| a.node_id == node_id)
            .collect();
        artifacts.sort_by(|a, b| {
            a.revision
                .cmp(&b.revision)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        artifacts
    }

    pub fn update_status(&self) -> Option<&v1::UpdateStatus> {
        self.update_status.as_deref()
    }

    pub fn update_phase(&self) -> Option<v1::UpdatePhase> {
        self.update_status()?
            .phase
            .and_then(|p| v1::UpdatePhase::try_from(p).ok())
    }

    pub fn has_available_update(&self) -> bool {
        self.update_status()
            .and_then(|s| s.available.as_ref())
            .is_some_and(|c| !c.version.is_empty())
    }

    pub fn has_staged_update(&self) -> bool {
        self.update_status()
            .and_then(|s| s.staged.as_ref())
            .is_some_and(|c| !c.version.is_empty())
    }

    pub fn import_items_for_manifest(&self, manifest_id: &str) -> Vec<&v1::ImportItem> {
        self.indexes
            .import_items_by_manifest
            .get(manifest_id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.import_items.get(id))
            .filter(|i| i.manifest_id == manifest_id)
            .collect()
    }

    pub fn pr_guide(&self, pr_id: &str) -> Vec<&v1::GuideEntry> {
        let mut entries: Vec<&v1::GuideEntry> = self
            .pr_guides
            .values()
            .filter(|e| e.pr_id == pr_id)
            .collect();
        entries.sort_by(|a, b| {
            a.ordinal
                .cmp(&b.ordinal)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        entries
    }

    pub fn is_pr_guide_stale(&self, pr_id: &str) -> bool {
        self.stale_pr_guides.contains(pr_id) || self.stale.contains("guides")
    }

    pub fn tab_bindings_for_mission(&self, mission_id: &str) -> Vec<&v1::BrowserTabBinding> {
        self.tab_bindings
            .values()
            .filter(|b| b.mission_id == mission_id)
            .collect()
    }

    pub fn tab_bindings_for_actor(&self, actor_id: &str) -> Vec<&v1::BrowserTabBinding> {
        self.tab_bindings
            .values()
            .filter(|b| b.actor_id == actor_id)
            .collect()
    }

    pub fn active_projects(&self) -> Vec<&v1::Project> {
        let mut rows: Vec<&v1::Project> = self
            .projects
            .values()
            .filter(|p| !p.settings.as_ref().is_some_and(|s| s.archived))
            .collect();
        rows.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        rows
    }

    pub fn archived_projects(&self) -> Vec<&v1::Project> {
        let mut rows: Vec<&v1::Project> = self
            .projects
            .values()
            .filter(|p| p.settings.as_ref().is_some_and(|s| s.archived))
            .collect();
        rows.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        rows
    }
}
