use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::store::bounded::{remove_row, rrev};
use crate::store::{PendingPhase, StoreSnapshot};
use crate::v1;

impl StoreSnapshot {
    pub(super) fn delete(&mut self, r: &v1::Ref) {
        fn remove<T: Clone>(map: &mut Arc<BTreeMap<String, T>>, id: &str) {
            remove_row(map, id);
        }
        match r.kind.as_str() {
            "projects" => {
                let before = Arc::clone(&self.projects);
                remove(&mut self.projects, &r.id);
                self.note_projects_since(&before);
            }
            "agent" | "agents" => remove(&mut self.agents, &r.id),
            "mission" | "missions" => remove(&mut self.missions, &r.id),
            "wave" | "waves" => remove(&mut self.waves, &r.id),
            "queue_item" | "queue" => remove(&mut self.queue, &r.id),
            "transcript_item" | "transcript" => self.delete_transcript_item(&r.id),
            "owner_request" | "requests" => {
                remove(&mut self.requests, &r.id);
                self.index_request(&r.id, false);
            }
            "plan_node" | "plan_nodes" => {
                remove(&mut self.plan_nodes, &r.id);
                remove(&mut self.lane_gates, &r.id);
                remove(&mut self.plan_adoptions, &r.id);
                remove(&mut self.design_gates, &r.id);
                remove(&mut self.design_gate_needs, &r.id);
                self.raise_design_gate_epoch();
            }
            "edge" | "edges" => remove(&mut self.plan_edges, &r.id),
            "finding" | "findings" => {
                if let Some(lane_id) = self.findings.get(&r.id).map(|f| f.lane_id.clone()) {
                    remove(&mut self.lane_gates, &lane_id);
                }
                remove(&mut self.findings, &r.id);
            }
            "lane_gate" | "lane_gates" => remove(&mut self.lane_gates, &r.id),
            "file_lock" | "file_locks" => {
                remove(&mut self.file_locks, &r.id);
                self.raise_design_gate_epoch();
            }
            "pull_request" | "prs" => {
                if let Some(lane_id) = self.prs.get(&r.id).map(|pr| pr.lane_id.clone()) {
                    remove(&mut self.lane_gates, &lane_id);
                }
                remove(&mut self.prs, &r.id);
            }
            "pin" | "pins" => {
                let agent = r.id.trim_start_matches("pin-").to_owned();
                if self
                    .pins
                    .get(&agent)
                    .is_some_and(|p| r.revision == 0 || p.generation < r.revision)
                {
                    Arc::make_mut(&mut self.pins).remove(&agent);
                }
            }
            "account" | "accounts" => remove(&mut self.accounts, &r.id),
            "quota" | "quota_window" | "quotas" => remove(&mut self.quotas, &r.id),
            "harness" | "harnesses" => remove(&mut self.harnesses, &r.id),
            "model" | "models" => remove(&mut self.models, &r.id),
            "pool" | "pools" => remove(&mut self.pools, &r.id),
            "route_event" | "route_events" => remove(&mut self.route_events, &r.id),
            "policy" | "policies" => remove(&mut self.policies, &r.id),
            "usage" | "usage_sample" | "usage_samples" => remove(&mut self.usage_samples, &r.id),
            "environment" | "environments" => remove(&mut self.environments, &r.id),
            "connection_route" | "routes" => remove(&mut self.connection_routes, &r.id),
            "account_source" | "account_sources" => remove(&mut self.account_sources, &r.id),
            "model_approval_policy" | "model_approval_policies" => {
                let key = [':', '/']
                    .into_iter()
                    .filter_map(|sep| r.id.split_once(sep))
                    .map(|(role, model)| (role.to_owned(), model.to_owned()))
                    .find(|key| self.model_approval_policies.contains_key(key));
                if let Some(key) = key {
                    Arc::make_mut(&mut self.model_approval_policies).remove(&key);
                }
            }
            "tab_binding" | "tab_bindings" | "browser_tab_binding" => {
                remove(&mut self.tab_bindings, &r.id)
            }
            "thread_read_grant" | "thread_read_grants" => {
                remove(&mut self.thread_read_grants, &r.id)
            }
            "plan_adoption" | "plan_adoptions" | "adoption" => {
                remove(&mut self.plan_adoptions, &r.id)
            }
            "design_gate" | "design_gates" => {
                remove(&mut self.design_gates, &r.id);
                remove(&mut self.design_gate_needs, &r.id);
                self.raise_design_gate_epoch();
            }
            "design_artifact" | "design_artifacts" => remove(&mut self.design_artifacts, &r.id),
            "import_manifest" | "import_manifests" | "import" | "imports" => {
                remove(&mut self.import_manifests, &r.id);
                self.remove_manifest_items(&r.id);
            }
            "import_item" | "import_items" => self.remove_import_item(&r.id),
            "guide" | "guides" | "guide_entry" | "guide_entries" => {
                remove(&mut self.pr_guides, &r.id)
            }
            "pr_check" | "pr_checks" => remove(&mut self.pr_checks, &r.id),
            "review_thread" | "review_threads" | "pr_thread" | "pr_threads" => {
                remove(&mut self.pr_threads, &r.id)
            }
            "pr_change" | "pr_changes" | "changed_file" | "changed_files" => {
                remove(&mut self.pr_changes, &r.id)
            }
            "pr_hunk" | "pr_hunks" | "hunk" | "hunks" => remove(&mut self.pr_hunks, &r.id),
            "marker" | "markers" => remove(&mut self.markers, &r.id),
            "scheduled_tasks" => remove(&mut self.scheduled_tasks, &r.id),
            "update_status" | "update" => {
                if self.update_status.is_some() {
                    self.update_status = None;
                }
            }
            other => self.mark_stale(other),
        }
    }

    /// A later acceptance never regresses a terminal phase; rejection removes only that intent.
    pub(in crate::store) fn reduce_receipt(
        &mut self,
        receipt: v1::Receipt,
        seen: &mut BTreeSet<String>,
    ) {
        let id = receipt.client_request_id.clone();
        let phase = receipt
            .phase
            .and_then(|p| v1::ReceiptPhase::try_from(p).ok());
        let terminal = |p: Option<v1::ReceiptPhase>| {
            matches!(
                p,
                Some(
                    v1::ReceiptPhase::Completed
                        | v1::ReceiptPhase::Rejected
                        | v1::ReceiptPhase::Failed
                )
            )
        };
        let regresses = self.receipts.get(&id).is_some_and(|current| {
            terminal(
                current
                    .phase
                    .and_then(|p| v1::ReceiptPhase::try_from(p).ok()),
            ) && !terminal(phase)
        });
        if !regresses {
            Arc::make_mut(&mut self.receipts).insert(id.clone(), receipt.clone());
        }
        if !self.pending.contains_key(&id) {
            return;
        }
        let settled = match phase {
            Some(v1::ReceiptPhase::Rejected | v1::ReceiptPhase::Failed) => true,
            Some(v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed) => {
                seen.contains(&id) || self.confirmed(receipt.result.as_ref())
            }
            None => false,
        };
        if settled {
            Arc::make_mut(&mut self.pending).remove(&id);
        } else if let Some(p) = Arc::make_mut(&mut self.pending).get_mut(&id) {
            p.phase = PendingPhase::Accepted;
        }
    }

    /// Whether the receipt's result is already visible in confirmed state (or is not a tracked entity).
    fn confirmed(&self, result: Option<&v1::Ref>) -> bool {
        let Some(r) = result else { return true };
        let at_least = |rev: Option<u64>| rev.is_some_and(|rev| rev >= r.revision);
        match r.kind.as_str() {
            "projects" => at_least(self.projects.get(&r.id).map(|x| rrev(&x.r#ref))),
            "agent" | "agents" => at_least(self.agents.get(&r.id).map(|x| rrev(&x.r#ref))),
            "mission" | "missions" => at_least(self.missions.get(&r.id).map(|x| rrev(&x.r#ref))),
            "wave" | "waves" => at_least(self.waves.get(&r.id).map(|x| rrev(&x.r#ref))),
            "queue_item" | "queue" => {
                at_least(self.queue.get(&r.id).map(|x| rrev(&x.r#ref)))
                    || !self.queue.contains_key(&r.id)
            }
            "transcript_item" | "transcript" => {
                at_least(self.transcript.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "owner_request" | "requests" => {
                at_least(self.requests.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "plan_node" | "plan_nodes" => at_least(self.plan_nodes.get(&r.id).map(|x| x.revision)),
            "edge" | "edges" => at_least(self.plan_edges.get(&r.id).map(|x| rrev(&x.r#ref))),
            "finding" | "findings" => at_least(self.findings.get(&r.id).map(|x| rrev(&x.r#ref))),
            "lane_gate" | "lane_gates" => {
                at_least(self.lane_gates.get(&r.id).map(|x| x.target_revision))
            }
            "pull_request" | "prs" => at_least(self.prs.get(&r.id).map(|x| rrev(&x.r#ref))),
            "pin" | "pins" => {
                let agent = r.id.trim_start_matches("pin-");
                at_least(self.pins.get(agent).map(|x| x.generation))
            }
            "account" | "accounts" => at_least(self.accounts.get(&r.id).map(|x| rrev(&x.r#ref))),
            "quota" | "quota_window" | "quotas" => {
                at_least(self.quotas.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "harness" | "harnesses" => at_least(self.harnesses.get(&r.id).map(|x| rrev(&x.r#ref))),
            "model" | "models" => at_least(self.models.get(&r.id).map(|x| rrev(&x.r#ref))),
            "pool" | "pools" => at_least(self.pools.get(&r.id).map(|x| rrev(&x.r#ref))),
            "route_event" | "route_events" => {
                at_least(self.route_events.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "policy" | "policies" => at_least(self.policies.get(&r.id).map(|x| rrev(&x.r#ref))),
            "usage" | "usage_sample" | "usage_samples" => {
                at_least(self.usage_samples.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "environment" | "environments" => {
                at_least(self.environments.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "connection_route" | "routes" => {
                at_least(self.connection_routes.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "scheduled_tasks" => at_least(self.scheduled_tasks.get(&r.id).map(|x| x.revision)),
            // SQL-only Wave 4 entities (account sources, read grants, design gates/artifacts, tab bindings, update status,
            // imports, guides, model approval policies) emit no SyncEvents delta, so they settle on Completed here.
            _ => true,
        }
    }
}
