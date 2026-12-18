use akort_client::{Command, v1};

use crate::outbox::{ClaimKind, OutboxClaim};
use crate::records::{
    MobileAccountDrainPolicy, MobileAccountLifecycleStatus, MobileError, MobileFallbackPolicy,
    MobileReceipt, MobileReceiptPhase, MobileRecoveryLeadEntry, MobileRecoveryLeadsPage,
    MobileRequestAnswer, MobileResumeAllResult, MobileSearchResult, MobileSteerMethod,
    project_receipt, project_recovery_lead, project_resume_all, project_search,
};
use crate::session::MobileSession;

#[uniffi::export]
impl MobileSession {
    pub fn send_message(
        &self,
        thread_id: String,
        text: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("send_message")?;
        let receipt = self
            .runtime
            .block_on(self.store.send_message(&thread_id, &text))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn queue_message(
        &self,
        thread_id: String,
        text: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_open()?;
        if self.is_offline() {
            let entry = self
                .storage
                .enqueue_offline_queue(&self.scope, &thread_id, &text)?;
            self.notify_local_change();
            return Ok(MobileReceipt {
                client_request_id: entry.client_request_id,
                phase: MobileReceiptPhase::PendingOffline,
                revision: 0,
                result_id: None,
                issue_code: None,
            });
        }
        let receipt = self
            .runtime
            .block_on(self.store.queue_message(&thread_id, &text))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn steer_agent(
        &self,
        agent_id: String,
        turn_id: String,
        method: MobileSteerMethod,
        text: Option<String>,
        promote_item_id: Option<String>,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("steer_agent")?;
        let receipt = self
            .runtime
            .block_on(self.store.steer_agent(
                &agent_id,
                &turn_id,
                method.into(),
                text,
                promote_item_id,
            ))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn stop_agent(
        &self,
        agent_id: String,
        turn_id: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("stop_agent")?;
        let receipt = self
            .runtime
            .block_on(self.store.stop_agent(&agent_id, &turn_id))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn pause_tree(&self, mission_id: String) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("pause_tree")?;
        let receipt = self
            .runtime
            .block_on(self.store.pause_tree(&mission_id))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn resume_tree(&self, mission_id: String) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("resume_tree")?;
        let receipt = self
            .runtime
            .block_on(self.store.resume_tree(&mission_id))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn answer_request(
        &self,
        request_id: String,
        answer: MobileRequestAnswer,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("answer_request")?;
        let store = self.store.clone();
        let receipt = self
            .runtime
            .block_on(async move {
                let wire_answer = match answer {
                    MobileRequestAnswer::OptionKey { key } => v1::RequestAnswer {
                        answer: Some(v1::request_answer::Answer::OptionKey(key)),
                    },
                    MobileRequestAnswer::CustomText { text } => {
                        let staged = store
                            .stage(v1::StagePurpose::MessageBody, text.into_bytes())
                            .await?;
                        v1::RequestAnswer {
                            answer: Some(v1::request_answer::Answer::CustomRef(staged)),
                        }
                    }
                    MobileRequestAnswer::Approval { decision } => {
                        let wire: v1::ApprovalDecision = decision.into();
                        v1::RequestAnswer {
                            answer: Some(v1::request_answer::Answer::Approval(wire as i32)),
                        }
                    }
                };
                store.answer_request(&request_id, wire_answer).await
            })
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn resume_all(
        &self,
        recovery_id: String,
        lead_ids: Vec<String>,
    ) -> Result<MobileResumeAllResult, MobileError> {
        self.ensure_online("resume_all")?;
        let resp = self
            .runtime
            .block_on(self.store.resume_all(&recovery_id, lead_ids))
            .map_err(MobileError::from)?;
        Ok(project_resume_all(&resp))
    }

    /// Resumes with a caller-held UUIDv7 idempotency key, so a retry after a lost reply is deduplicated.
    pub fn resume_all_with_key(
        &self,
        recovery_id: String,
        lead_ids: Vec<String>,
        idempotency_key: String,
    ) -> Result<MobileResumeAllResult, MobileError> {
        self.ensure_online("resume_all_with_key")?;
        if idempotency_key.trim().is_empty() {
            return Err(MobileError::InvalidArgument {
                message: "idempotency_key must not be empty".to_owned(),
            });
        }
        let resp = self
            .runtime
            .block_on(self.store.resume_all_with(v1::ResumeAllRequest {
                recovery_id,
                lead_ids,
                idempotency_key,
            }))
            .map_err(MobileError::from)?;
        Ok(project_resume_all(&resp))
    }

    pub fn retry_unresolved(
        &self,
        recovery_id: String,
    ) -> Result<Vec<MobileResumeAllResult>, MobileError> {
        self.ensure_online("retry_unresolved")?;
        let responses = self
            .runtime
            .block_on(self.store.retry_unresolved(&recovery_id))
            .map_err(MobileError::from)?;
        Ok(responses.iter().map(project_resume_all).collect())
    }

    pub fn dismiss_recovery(&self, recovery_id: String) -> Result<(), MobileError> {
        self.ensure_open()?;
        self.store.dismiss_recovery(&recovery_id);
        self.local.lock().dismissed.insert(recovery_id);
        self.notify_local_change();
        Ok(())
    }

    pub fn list_recovery_leads(
        &self,
        recovery_id: String,
        page_size: u32,
        page_token: String,
    ) -> Result<Vec<MobileRecoveryLeadEntry>, MobileError> {
        self.ensure_online("list_recovery_leads")?;
        let resp = self
            .runtime
            .block_on(
                self.store
                    .list_recovery_leads(v1::ListRecoveryLeadsRequest {
                        recovery_id,
                        page: Some(v1::PageRequest {
                            page_size,
                            page_token,
                        }),
                    }),
            )
            .map_err(MobileError::from)?;
        Ok(resp.leads.iter().map(project_recovery_lead).collect())
    }

    pub fn list_recovery_leads_page(
        &self,
        recovery_id: String,
        page_size: u32,
        page_token: String,
    ) -> Result<MobileRecoveryLeadsPage, MobileError> {
        self.ensure_online("list_recovery_leads_page")?;
        let resp = self
            .runtime
            .block_on(
                self.store
                    .list_recovery_leads(v1::ListRecoveryLeadsRequest {
                        recovery_id,
                        page: Some(v1::PageRequest {
                            page_size,
                            page_token,
                        }),
                    }),
            )
            .map_err(MobileError::from)?;
        let page = resp.page_info.unwrap_or_default();
        Ok(MobileRecoveryLeadsPage {
            leads: resp.leads.iter().map(project_recovery_lead).collect(),
            next_page_token: page.next_page_token,
            has_more: page.has_more,
        })
    }

    pub fn list_recovery_outcomes(
        &self,
        recovery_id: String,
        idempotency_key: String,
        page_size: u32,
        page_token: String,
    ) -> Result<MobileResumeAllResult, MobileError> {
        self.ensure_online("list_recovery_outcomes")?;
        let resp = self
            .runtime
            .block_on(
                self.store
                    .list_recovery_outcomes(v1::ListRecoveryOutcomesRequest {
                        recovery_id,
                        idempotency_key,
                        page: Some(v1::PageRequest {
                            page_size,
                            page_token,
                        }),
                    }),
            )
            .map_err(MobileError::from)?;
        Ok(project_resume_all(&resp))
    }

    pub fn set_account_status(
        &self,
        harness_id: String,
        account_id: String,
        status: MobileAccountLifecycleStatus,
        drain_policy: MobileAccountDrainPolicy,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("set_account_status")?;
        let receipt = self
            .runtime
            .block_on(self.store.set_account_status(
                &harness_id,
                &account_id,
                status.into(),
                drain_policy.into(),
            ))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn set_fallback_policy(
        &self,
        policy: MobileFallbackPolicy,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("set_fallback_policy")?;
        let scope = match policy.scope_kind.as_str() {
            "mission" => Some(v1::fallback_policy::Scope::MissionId(policy.scope_value)),
            "role" => Some(v1::fallback_policy::Scope::RoleKey(policy.scope_value)),
            "pool" => Some(v1::fallback_policy::Scope::PoolKey(policy.scope_value)),
            other => {
                return Err(MobileError::InvalidArgument {
                    message: format!("unsupported fallback policy scope `{other}`"),
                });
            }
        };
        let failback: v1::FailbackPolicy = policy.failback.into();
        let wire_policy = v1::FallbackPolicy {
            r#ref: Some(v1::Ref {
                kind: "fallback_policy".to_owned(),
                id: policy.id,
                revision: policy.revision,
                environment_id: self.scope.environment_id.clone(),
            }),
            scope,
            primary: Some(v1::RouteTarget {
                environment_id: policy.primary_environment_id,
                harness_key: policy.primary_harness_key,
                model_key: policy.primary_model_key,
                pool_key: policy.primary_pool_key,
                effort_key: policy.primary_effort_key,
                execution_mode: Some(
                    v1::RouteExecutionMode::from(policy.primary_execution_mode) as i32
                ),
            }),
            chain: None,
            trigger: Some(v1::FallbackTrigger {
                on_macro_quota: policy.on_macro_quota,
                on_provider_outage_after_secs: policy.on_provider_outage_after_secs,
                on_model_error: policy.on_model_error,
                on_offline_use_local: policy.on_offline_use_local,
            }),
            failback: Some(failback as i32),
        };
        let wire_entries: Vec<v1::FallbackEntry> = policy
            .entries
            .into_iter()
            .map(|e| v1::FallbackEntry {
                r#ref: None,
                ordinal: e.ordinal,
                route: Some(v1::RouteTarget {
                    environment_id: e.environment_id,
                    harness_key: e.harness_key,
                    model_key: e.model_key,
                    pool_key: e.pool_key,
                    effort_key: e.effort_key,
                    execution_mode: Some(v1::RouteExecutionMode::from(e.execution_mode) as i32),
                }),
                trigger_override: None,
            })
            .collect();
        let receipt = self
            .runtime
            .block_on(self.store.set_fallback_policy(wire_policy, wire_entries))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn search(
        &self,
        query: String,
        page_size: u32,
        page_token: String,
    ) -> Result<MobileSearchResult, MobileError> {
        self.ensure_online("search")?;
        let resp = self
            .runtime
            .block_on(self.store.search(
                &query,
                v1::PageRequest {
                    page_size,
                    page_token,
                },
            ))
            .map_err(MobileError::from)?;
        Ok(project_search(&resp))
    }

    pub fn outbox_pending_count(&self) -> u64 {
        self.storage.offline_pending_count(&self.scope) as u64
    }

    pub fn flush_outbox(&self) -> Result<Vec<MobileReceipt>, MobileError> {
        self.ensure_online("flush_outbox")?;
        let store = self.store.clone();
        let scope = self.scope.clone();
        let storage = self.storage.clone();

        let receipts = self.runtime.block_on(async move {
            let mut out = Vec::new();
            // Rows awaiting reconciliation stay claimed through restore; each settled intent retires its row as it commits.
            let mut reconciling = Vec::new();
            for id in storage.queued_with_intents(&scope)? {
                reconciling.extend(OutboxClaim::take(
                    &storage,
                    &scope,
                    &id,
                    ClaimKind::Reconciling,
                )?);
            }
            let restored = store.restore_outbox().await.map_err(MobileError::from);
            drop(reconciling);
            let restored = restored?;
            out.extend(restored.iter().map(project_receipt));

            let ids: Vec<String> = storage
                .list_offline_queue(&scope)?
                .into_iter()
                .map(|entry| entry.client_request_id)
                .collect();
            for id in ids {
                // The claim pins the entry's latest body until the send settles; edit and cancel refuse it meanwhile.
                let Some(claim) = OutboxClaim::take(&storage, &scope, &id, ClaimKind::Submitting)?
                else {
                    continue;
                };
                let entry = claim.entry().clone();
                let lookup = store
                    .receipt(v1::ReceiptQuery {
                        environment_id: scope.environment_id.clone(),
                        device_id: scope.device_id.clone(),
                        client_request_id: entry.client_request_id.clone(),
                    })
                    .await
                    .map_err(MobileError::from)?;
                if let Some(v1::receipt_lookup::Lookup::Receipt(existing)) = lookup.lookup {
                    claim.complete()?;
                    out.push(project_receipt(&existing));
                    continue;
                }

                let message_ref = store
                    .stage(
                        v1::StagePurpose::MessageBody,
                        entry.body.clone().into_bytes(),
                    )
                    .await
                    .map_err(MobileError::from)?;
                let agent_id = store
                    .snapshot()
                    .agent_by_thread(&entry.thread_id)
                    .and_then(|a| a.r#ref.as_ref().map(|r| r.id.clone()));
                let request = v1::QueueRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: entry.client_request_id.clone(),
                        target: Some(v1::Target {
                            environment_id: scope.environment_id.clone(),
                            thread_id: Some(entry.thread_id.clone()),
                            entity_id: agent_id,
                            ..Default::default()
                        }),
                        expected_revision: 0,
                        device_id: scope.device_id.clone(),
                    }),
                    message_ref: Some(message_ref),
                };
                let receipt = store
                    .submit(Command::Queue(request))
                    .await
                    .map_err(MobileError::from)?;
                claim.complete()?;
                out.push(project_receipt(&receipt));
            }
            Ok::<Vec<MobileReceipt>, MobileError>(out)
        })?;

        self.notify_local_change();
        Ok(receipts)
    }
}
