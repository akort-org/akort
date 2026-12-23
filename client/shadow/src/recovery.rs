use std::collections::BTreeSet;

use super::Shared;
use super::world::{ResumeAttempt, World};
use crate::v1::event::Change;
use crate::{ClientError, v1};

type R<T> = Result<T, ClientError>;

const MAX_RESUME_LEADS: usize = 100;
const DEFAULT_OUTCOME_PAGE: usize = 25;

fn offset_page<T: Clone>(
    items: &[T],
    page: Option<&v1::PageRequest>,
    bind: &str,
) -> R<(Vec<T>, v1::PageInfo)> {
    let page = page.cloned().unwrap_or_default();
    let size = match page.page_size {
        0 => DEFAULT_OUTCOME_PAGE,
        n => n.min(500) as usize,
    };
    let start = if page.page_token.is_empty() {
        0
    } else {
        let (token_bind, offset) = page
            .page_token
            .rsplit_once(':')
            .ok_or_else(|| ClientError::InvalidArgument("malformed page token".into()))?;
        if token_bind != bind {
            return Err(ClientError::InvalidArgument(
                "page token belongs to another query".into(),
            ));
        }
        offset
            .parse::<usize>()
            .map_err(|_| ClientError::InvalidArgument("malformed page token".into()))?
    };
    let end = (start + size).min(items.len());
    let rows = items
        .get(start.min(items.len())..end)
        .unwrap_or_default()
        .to_vec();
    let has_more = end < items.len();
    Ok((
        rows,
        v1::PageInfo {
            next_page_token: if has_more {
                format!("{bind}:{end}")
            } else {
                String::new()
            },
            has_more,
            total_count_hint: Some(items.len() as u64),
        },
    ))
}

impl World {
    /// Creates a confirmed recovery batch for leads left paused after connectivity returned.
    pub(crate) fn open_recovery(&mut self, leads: &[String]) -> Option<String> {
        if leads.is_empty() {
            return None;
        }
        let recovery_id = self.next_id("recovery");
        for lead in leads {
            if let Some(rec) = self.agents.get_mut(lead) {
                rec.recovery_paused = true;
            }
            let entry = v1::RecoveryLeadEntry {
                recovery_id: recovery_id.clone(),
                lead_id: lead.clone(),
                unresolved: true,
                last_outcome: None,
            };
            self.recovery_leads
                .insert((recovery_id.clone(), lead.clone()), entry.clone());
            self.emit(Change::RecoveryLead(entry));
        }
        let batch = v1::RecoveryBatch {
            recovery_id: recovery_id.clone(),
            revision: 1,
            created_at: super::world::ts(self.now),
            total_leads: leads.len() as u64,
            unresolved_count: leads.len() as u64,
        };
        self.recovery_batches
            .insert(recovery_id.clone(), batch.clone());
        self.emit(Change::RecoveryBatch(batch));
        Some(recovery_id)
    }

    fn recount_recovery(&mut self, recovery_id: &str) {
        let unresolved = self
            .recovery_leads
            .values()
            .filter(|e| e.recovery_id == recovery_id && e.unresolved)
            .count() as u64;
        if let Some(batch) = self.recovery_batches.get_mut(recovery_id)
            && batch.unresolved_count != unresolved
        {
            batch.unresolved_count = unresolved;
            batch.revision += 1;
            let batch = batch.clone();
            self.emit(Change::RecoveryBatch(batch));
        }
    }

    fn resume_lead(&mut self, recovery_id: &str, lead: &str) -> v1::RecoveryLeadOutcome {
        use v1::RecoveryOutcomeStatus as S;
        let key = (recovery_id.to_owned(), lead.to_owned());
        let outcome =
            |status: S, class: Option<v1::ErrorClass>, detail: &str| v1::RecoveryLeadOutcome {
                lead_id: lead.to_owned(),
                status: Some(status as i32),
                error_class: class.map(|c| c as i32),
                detail: detail.to_owned(),
            };
        let member = self.recovery_leads.get(&key).cloned();
        let result = match member {
            None => outcome(S::RecoveryOutcomeSkipped, None, "not a member"),
            Some(entry) if !entry.unresolved => {
                outcome(S::RecoveryOutcomeSkipped, None, "already resolved")
            }
            Some(_) => {
                let mission_paused = self
                    .agent_mission(lead)
                    .and_then(|m| self.missions.get(&m))
                    .is_some_and(|m| m.mission.pause_phase != Some(v1::PausePhase::Live as i32));
                if mission_paused {
                    outcome(S::RecoveryOutcomeStillPaused, None, "tree paused by owner")
                } else if self.link_down.contains(lead) {
                    outcome(
                        S::RecoveryOutcomeFailedRetryable,
                        Some(v1::ErrorClass::TransientNetwork),
                        "provider link still down",
                    )
                } else {
                    self.update_agent(lead, |rec| rec.recovery_paused = false);
                    outcome(S::RecoveryOutcomeResumed, None, "")
                }
            }
        };
        if let Some(entry) = self.recovery_leads.get_mut(&key) {
            entry.unresolved = result.status != Some(S::RecoveryOutcomeResumed as i32);
            entry.last_outcome = Some(result.clone());
            let entry = entry.clone();
            self.emit(Change::RecoveryLead(entry));
        }
        result
    }
}

impl Shared {
    pub(crate) fn list_recovery_leads(
        &self,
        req: v1::ListRecoveryLeadsRequest,
    ) -> R<v1::ListRecoveryLeadsResponse> {
        let w = self.world.lock();
        if !w.recovery_batches.contains_key(&req.recovery_id) {
            return Err(ClientError::NotFound(format!(
                "recovery {}",
                req.recovery_id
            )));
        }
        let leads: Vec<v1::RecoveryLeadEntry> = w
            .recovery_leads
            .values()
            .filter(|e| e.recovery_id == req.recovery_id)
            .cloned()
            .collect();
        let (leads, page_info) = offset_page(
            &leads,
            req.page.as_ref(),
            &format!("leads|{}", req.recovery_id),
        )?;
        Ok(v1::ListRecoveryLeadsResponse {
            leads,
            page_info: Some(page_info),
        })
    }

    /// Persists ordered outcomes by `(recovery_id, idempotency_key)`; a replay returns the first page without dispatch.
    pub(crate) fn resume_all(&self, req: v1::ResumeAllRequest) -> R<v1::ResumeAllResponse> {
        akort_proto::parse_request_id("idempotency_key", &req.idempotency_key)?;
        let distinct: BTreeSet<&String> = req.lead_ids.iter().collect();
        if req.lead_ids.is_empty()
            || req.lead_ids.len() > MAX_RESUME_LEADS
            || distinct.len() != req.lead_ids.len()
        {
            return Err(ClientError::InvalidArgument(
                "lead_ids must be 1..=100 distinct IDs".into(),
            ));
        }
        let mut w = self.world.lock();
        if !w.recovery_batches.contains_key(&req.recovery_id) {
            return Err(ClientError::NotFound(format!(
                "recovery {}",
                req.recovery_id
            )));
        }
        let key = (req.recovery_id.clone(), req.idempotency_key.clone());
        let attempt = match w.resume_attempts.get(&key) {
            Some(existing) if existing.lead_ids == req.lead_ids => existing.clone(),
            Some(_) => {
                return Err(ClientError::Conflict(
                    "idempotency key reused with a different selection".into(),
                ));
            }
            None => {
                w.request_id = Some(req.idempotency_key.clone());
                let outcomes: Vec<v1::RecoveryLeadOutcome> = req
                    .lead_ids
                    .iter()
                    .map(|lead| w.resume_lead(&req.recovery_id, lead))
                    .collect();
                w.recount_recovery(&req.recovery_id);
                w.request_id = None;
                *w.dispatch_count.entry("resume_all").or_default() += 1;
                let remaining = w
                    .recovery_batches
                    .get(&req.recovery_id)
                    .map_or(0, |b| b.unresolved_count);
                let attempt = ResumeAttempt {
                    lead_ids: req.lead_ids.clone(),
                    outcomes,
                    remaining,
                };
                w.resume_attempts.insert(key, attempt.clone());
                attempt
            }
        };
        let bind = format!("outcomes|{}|{}", req.recovery_id, req.idempotency_key);
        let (outcomes, page_info) = offset_page(&attempt.outcomes, None, &bind)?;
        if std::mem::take(&mut w.lose_next_reply) {
            return Err(ClientError::Transport("reply lost after commit".into()));
        }
        Ok(v1::ResumeAllResponse {
            recovery_id: req.recovery_id,
            outcomes,
            page_info: Some(page_info),
            remaining_unresolved: attempt.remaining,
        })
    }

    pub(crate) fn list_recovery_outcomes(
        &self,
        req: v1::ListRecoveryOutcomesRequest,
    ) -> R<v1::ResumeAllResponse> {
        let w = self.world.lock();
        let attempt = w
            .resume_attempts
            .get(&(req.recovery_id.clone(), req.idempotency_key.clone()))
            .ok_or_else(|| ClientError::NotFound("no attempt under that key".into()))?;
        let bind = format!("outcomes|{}|{}", req.recovery_id, req.idempotency_key);
        let (outcomes, page_info) = offset_page(&attempt.outcomes, req.page.as_ref(), &bind)?;
        Ok(v1::ResumeAllResponse {
            recovery_id: req.recovery_id,
            outcomes,
            page_info: Some(page_info),
            remaining_unresolved: attempt.remaining,
        })
    }
}
