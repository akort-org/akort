use std::collections::{BTreeMap, BTreeSet};

use crate::store::{DelegationEfficiency, StoreSnapshot};
use crate::v1;

const LONG_CONTEXT_CLIFF_TOKENS: u128 = 200_000;

impl StoreSnapshot {
    /// Computes multi-agent delegation savings and planning-discipline metrics directly from real snapshot records.
    pub fn delegation_efficiency(&self) -> DelegationEfficiency {
        self.delegation_efficiency_scoped(None, None, None, None)
    }

    pub fn delegation_efficiency_scoped(
        &self,
        mission_id: Option<&str>,
        agent_id: Option<&str>,
        account_key: Option<&str>,
        harness_key: Option<&str>,
    ) -> DelegationEfficiency {
        let mission_id = mission_id.filter(|s| !s.is_empty());
        let agent_id = agent_id.filter(|s| !s.is_empty());
        let account_key = account_key.filter(|s| !s.is_empty());
        let harness_key = harness_key.filter(|s| !s.is_empty());
        let scoped = mission_id.is_some()
            || agent_id.is_some()
            || account_key.is_some()
            || harness_key.is_some();

        let sample_harness = |sample: &v1::UsageSample| -> Option<&str> {
            self.accounts
                .get(&sample.account_key)
                .map(|a| a.harness_key.as_str())
                .filter(|h| !h.is_empty())
                .or_else(|| {
                    self.pins
                        .get(&sample.agent_id)
                        .and_then(|p| p.route.as_ref())
                        .map(|r| r.harness_key.as_str())
                        .filter(|h| !h.is_empty())
                })
                .or_else(|| {
                    self.models
                        .values()
                        .find(|m| m.model_key == sample.model_key)
                        .map(|m| m.harness_key.as_str())
                        .filter(|h| !h.is_empty())
                })
        };

        let mut by_agent: BTreeMap<&str, (u64, u64, u64, u64)> = BTreeMap::new();
        let mut actual_input_tokens = 0u64;
        let mut actual_cached_tokens = 0u64;
        let mut actual_output_tokens = 0u64;
        let mut actual_cost_micros = 0u64;
        let mut priced_sample_count = 0usize;
        let mut total_sample_count = 0usize;

        for (sample_id, sample) in self.usage_samples.iter() {
            if let Some(aid) = agent_id
                && sample.agent_id != aid
            {
                continue;
            }
            if let Some(akey) = account_key
                && sample.account_key != akey
            {
                continue;
            }
            if let Some(mid) = mission_id
                && !self
                    .agent_mission_entry(&sample.agent_id)
                    .is_some_and(|(id, _)| id == mid)
            {
                continue;
            }
            if let Some(hkey) = harness_key
                && sample_harness(sample) != Some(hkey)
            {
                continue;
            }
            total_sample_count += 1;
            if sample.cost_micros.is_some() {
                priced_sample_count += 1;
            }
            let total = sample
                .input_tokens
                .saturating_add(sample.cached_tokens)
                .saturating_add(sample.output_tokens);
            let cost = sample.cost_micros.unwrap_or(0);
            if total == 0 && cost == 0 {
                continue;
            }
            actual_input_tokens = actual_input_tokens.saturating_add(sample.input_tokens);
            actual_cached_tokens = actual_cached_tokens.saturating_add(sample.cached_tokens);
            actual_output_tokens = actual_output_tokens.saturating_add(sample.output_tokens);
            actual_cost_micros = actual_cost_micros.saturating_add(cost);
            let key = if sample.agent_id.is_empty() {
                sample_id.as_str()
            } else {
                sample.agent_id.as_str()
            };
            let entry = by_agent.entry(key).or_default();
            entry.0 = entry.0.saturating_add(sample.input_tokens);
            entry.1 = entry.1.saturating_add(sample.cached_tokens);
            entry.2 = entry.2.saturating_add(sample.output_tokens);
            entry.3 = entry.3.saturating_add(cost);
        }

        let has_cost_data = priced_sample_count > 0;
        let all_samples_priced =
            total_sample_count > 0 && priced_sample_count == total_sample_count;
        let active_agent_count = by_agent.len();
        let actual_prompt = u128::from(actual_input_tokens) + u128::from(actual_cached_tokens);
        let actual_total_tokens = actual_input_tokens
            .saturating_add(actual_cached_tokens)
            .saturating_add(actual_output_tokens);

        let (
            estimated_single_thread_tokens,
            estimated_single_thread_cost_micros,
            input_token_savings_pct,
        ) = if active_agent_count <= 1 || actual_prompt == 0 {
            (
                actual_total_tokens,
                if all_samples_priced {
                    actual_cost_micros
                } else {
                    0
                },
                0u8,
            )
        } else {
            let mut total_context = 0u128;
            let mut agents: Vec<(u128, u128)> = Vec::with_capacity(active_agent_count);
            for &(input, cached, output, _) in by_agent.values() {
                let prompt = u128::from(input) + u128::from(cached);
                let delta = u128::from(input) + u128::from(output);
                let context = if delta > 0 { delta } else { prompt };
                let turns = (2 * prompt)
                    .checked_div(delta)
                    .map_or(1, |q| q.saturating_sub(1).max(1));
                total_context += context;
                agents.push((turns, context));
            }
            let mut extra_prompt_twice = 0u128;
            for (turns, context) in agents {
                let other_context = total_context.saturating_sub(context);
                extra_prompt_twice += turns.saturating_mul(other_context);
            }
            let extra_prompt = extra_prompt_twice / 2;
            let single_prompt = actual_prompt + extra_prompt;
            let single_total =
                (u128::from(actual_total_tokens) + extra_prompt).min(u128::from(u64::MAX)) as u64;
            let savings_pct = (extra_prompt * 100 + single_prompt / 2)
                .checked_div(single_prompt)
                .map_or(0, |v| v.min(99) as u8);
            let single_cost = if actual_cost_micros == 0 || !all_samples_priced {
                0
            } else {
                let actual_in = u128::from(actual_input_tokens);
                let actual_cache = u128::from(actual_cached_tokens);
                let actual_out = u128::from(actual_output_tokens);
                let actual_input_units = actual_in * 10 + actual_cache;
                let actual_units = actual_input_units + actual_out * 50;
                let extra_cached = (extra_prompt * actual_cache) / actual_prompt;
                let extra_uncached = extra_prompt - extra_cached;
                let single_input_units =
                    (actual_in + extra_uncached) * 10 + (actual_cache + extra_cached);
                let surcharge_units = if total_context > LONG_CONTEXT_CLIFF_TOKENS {
                    let c2 = total_context.saturating_mul(total_context);
                    let cliff2 = LONG_CONTEXT_CLIFF_TOKENS * LONG_CONTEXT_CLIFF_TOKENS;
                    single_input_units.saturating_mul(c2 - cliff2) / c2.max(1)
                } else {
                    0
                };
                let single_units = single_input_units + surcharge_units + actual_out * 50;
                u128::from(actual_cost_micros)
                    .saturating_mul(single_units)
                    .saturating_add(actual_units / 2)
                    .checked_div(actual_units)
                    .map_or(actual_cost_micros, |scaled| {
                        scaled
                            .max(u128::from(actual_cost_micros))
                            .min(u128::from(u64::MAX)) as u64
                    })
            };
            (single_total, single_cost, savings_pct)
        };

        let node_in_scope = |node: &v1::PlanNode| -> bool {
            if let Some(aid) = agent_id
                && node.owner != aid
            {
                return false;
            }
            if let Some(mid) = mission_id
                && !self
                    .agent_mission_entry(&node.owner)
                    .is_some_and(|(id, _)| id == mid)
            {
                return false;
            }
            if let Some(akey) = account_key
                && !self
                    .pins
                    .get(&node.owner)
                    .is_some_and(|p| p.account_key == akey)
            {
                return false;
            }
            if let Some(hkey) = harness_key {
                let node_harness = self.pins.get(&node.owner).and_then(|p| {
                    p.route
                        .as_ref()
                        .map(|r| r.harness_key.as_str())
                        .filter(|h| !h.is_empty())
                        .or_else(|| {
                            self.accounts
                                .get(&p.account_key)
                                .map(|a| a.harness_key.as_str())
                                .filter(|h| !h.is_empty())
                        })
                });
                if node_harness != Some(hkey) {
                    return false;
                }
            }
            true
        };

        let mut planned_lane_count = 0usize;
        let mut planned_reviewed = 0u64;
        let mut planned_first_pass = 0u64;
        let mut planned_rounds = 0u64;
        let mut adhoc_lane_count = 0usize;
        let mut adhoc_reviewed = 0u64;
        let mut adhoc_first_pass = 0u64;
        let mut adhoc_rounds = 0u64;
        let mut resolved_spec_decisions = 0usize;
        let mut open_spec_decisions = 0usize;
        let mut precode_spec_catches = 0usize;
        let mut delta_review_saves = 0usize;
        let mut in_scope_nodes: BTreeSet<&str> = BTreeSet::new();

        for node in self.plan_nodes.values().filter(|n| node_in_scope(n)) {
            in_scope_nodes.insert(node.id.as_str());
            let gate = self.lane_gates.get(&node.id);
            let verified_done = node.verdict == Some(v1::Verdict::Approve as i32)
                && node.reviewed_sha.as_deref().is_some_and(|s| !s.is_empty())
                && gate.is_some_and(|g| {
                    g.eligible
                        && g.blocker_count == 0
                        && (g.head_sha.is_empty()
                            || node.reviewed_sha.as_deref() == Some(g.head_sha.as_str()))
                });
            if verified_done {
                delta_review_saves += 1;
            }
            let kind = node
                .kind
                .and_then(|raw| v1::PlanNodeKind::try_from(raw).ok());
            if kind == Some(v1::PlanNodeKind::Decision) {
                if node.verdict == Some(v1::Verdict::Approve as i32) {
                    resolved_spec_decisions += 1;
                    precode_spec_catches += 1;
                } else {
                    open_spec_decisions += 1;
                }
                continue;
            }
            let reviewed = node.review_count > 0 || node.verdict.is_some();
            let rounds = if reviewed {
                node.review_count.max(1)
            } else {
                0
            };
            let first_pass = node.verdict == Some(v1::Verdict::Approve as i32) && rounds == 1;
            match kind {
                Some(
                    v1::PlanNodeKind::Seam
                    | v1::PlanNodeKind::Lane
                    | v1::PlanNodeKind::Build
                    | v1::PlanNodeKind::Review,
                ) => {
                    planned_lane_count += 1;
                    if reviewed {
                        planned_reviewed += 1;
                        planned_rounds = planned_rounds.saturating_add(rounds);
                        if first_pass {
                            planned_first_pass += 1;
                        }
                    }
                }
                Some(v1::PlanNodeKind::Hotfix) | None => {
                    adhoc_lane_count += 1;
                    if reviewed {
                        adhoc_reviewed += 1;
                        adhoc_rounds = adhoc_rounds.saturating_add(rounds);
                        if first_pass {
                            adhoc_first_pass += 1;
                        }
                    }
                }
                Some(v1::PlanNodeKind::Decision) => {}
            }
        }

        let pct = |num: u64, den: u64| -> u8 {
            (num * 100 + den / 2)
                .checked_div(den)
                .map_or(0, |v| v.min(100) as u8)
        };
        let avg_tenths = |sum: u64, den: u64| -> u16 {
            (sum * 10 + den / 2)
                .checked_div(den)
                .map_or(0, |v| v.min(u64::from(u16::MAX)) as u16)
        };

        for finding in self.findings.values() {
            if scoped && !in_scope_nodes.contains(finding.lane_id.as_str()) {
                continue;
            }
            let deferred = finding.disposition == Some(v1::TriageDisposition::Deferred as i32)
                || finding.state == Some(v1::FindingState::Deferred as i32);
            if !deferred {
                let on_spec_node = self
                    .plan_nodes
                    .get(&finding.lane_id)
                    .and_then(|n| n.kind)
                    .and_then(|raw| v1::PlanNodeKind::try_from(raw).ok())
                    .is_some_and(|k| {
                        matches!(k, v1::PlanNodeKind::Decision | v1::PlanNodeKind::Seam)
                    });
                if on_spec_node
                    || finding.disposition == Some(v1::TriageDisposition::BoundLane as i32)
                    || finding.prerequisite.is_some()
                {
                    precode_spec_catches += 1;
                }
            }
        }

        let mut lock_holders: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
        for lock in self.file_locks.values() {
            if lock.canonical_path.is_empty() || lock.holder_lane_id.is_empty() {
                continue;
            }
            if scoped && !in_scope_nodes.contains(lock.holder_lane_id.as_str()) {
                continue;
            }
            let inactive = self
                .plan_nodes
                .get(&lock.holder_lane_id)
                .and_then(|node| self.agents.get(&node.owner))
                .and_then(|agent| agent.state)
                .and_then(|s| v1::AgentState::try_from(s).ok())
                .is_some_and(|state| {
                    matches!(
                        state,
                        v1::AgentState::Done | v1::AgentState::Failed | v1::AgentState::Stopped
                    )
                });
            if inactive {
                continue;
            }
            lock_holders
                .entry((lock.repo_id.as_str(), lock.canonical_path.as_str()))
                .or_default()
                .insert(lock.holder_lane_id.as_str());
        }
        let file_lock_collisions: usize = lock_holders
            .values()
            .map(|holders| holders.len().saturating_sub(1))
            .sum();

        DelegationEfficiency {
            actual_total_tokens,
            actual_input_tokens,
            actual_cached_tokens,
            actual_cost_micros,
            has_cost_data,
            priced_sample_count,
            total_sample_count,
            all_samples_priced,
            usage_pages_complete: self.usage_pages_complete,
            active_agent_count,
            estimated_single_thread_tokens,
            estimated_single_thread_cost_micros,
            input_token_savings_pct,
            planned_lane_count,
            planned_reviewed_count: planned_reviewed as usize,
            planned_first_pass_count: planned_first_pass as usize,
            planned_first_pass_pct: pct(planned_first_pass, planned_reviewed),
            planned_avg_rounds_tenths: avg_tenths(planned_rounds, planned_reviewed),
            adhoc_lane_count,
            adhoc_reviewed_count: adhoc_reviewed as usize,
            adhoc_first_pass_count: adhoc_first_pass as usize,
            adhoc_first_pass_pct: pct(adhoc_first_pass, adhoc_reviewed),
            adhoc_avg_rounds_tenths: avg_tenths(adhoc_rounds, adhoc_reviewed),
            resolved_spec_decisions,
            open_spec_decisions,
            precode_spec_catches,
            delta_review_saves,
            file_lock_collisions,
        }
    }
}
