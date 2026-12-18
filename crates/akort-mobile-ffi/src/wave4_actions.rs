use akort_client::{AccountSourceStatus, ClientError, Collection, InterestSpec, Rpc, v1};
use tokio_stream::StreamExt;

use crate::records::{
    DEFAULT_MAX_ROWS, MAX_MOBILE_ARTIFACT_BYTES, MobileApprovalDecision, MobileError,
    MobileOutboxEntry, MobileReceipt, project_receipt,
};
use crate::session::{MobileSession, thread_transcript_interest};
use crate::wave4::{
    MOBILE_CAPABILITY_KEYS, MobileAccountSourceInput, MobileAccountSourcesPage, MobileApplyTiming,
    MobileArtifactBytes, MobileCapabilitySupport, MobileContextPolicy, MobileDelegationEfficiency,
    MobileDesignGate, MobileHandoffNotice, MobileLaneInspection, MobileMissionRoiSummary,
    MobileModelApprovalBinding, MobileModelApprovalPolicy, MobileRef, MobileRouteTarget,
    MobileTabBindingsPage, MobileThreadReadGranteeKind, MobileThreadReadGrantsPage,
    MobileTranscriptItem, MobileTranscriptPage, MobileUpdateApplyTarget, MobileUpdateDrainMode,
    MobileUpdatePolicy, MobileUpdateStatus, capability_columns, project_account_source,
    project_design_gate, project_lane_inspection, project_roi, project_transcript_item,
};

#[uniffi::export]
impl MobileSession {
    pub fn refresh_account_sources(
        &self,
        page_token: Option<String>,
    ) -> Result<MobileAccountSourcesPage, MobileError> {
        self.ensure_online("refresh_account_sources")?;
        let listed = self.block(match page_token.as_deref() {
            Some(token) if !token.is_empty() => self.store.refresh_account_sources_from(token),
            _ => self.store.refresh_account_sources(),
        })?;
        let snap = self.store.snapshot();
        let rows = listed
            .rows
            .iter()
            .map(|source| {
                let id = source.r#ref.as_ref().map_or("", |r| r.id.as_str());
                match snap.account_source_status(id) {
                    Some(status) => project_account_source(&snap, &status),
                    None => project_account_source(
                        &snap,
                        &AccountSourceStatus {
                            source,
                            account: None,
                            in_cooldown: None,
                            window_5h: None,
                            window_7d: None,
                            quotas: Vec::new(),
                        },
                    ),
                }
            })
            .collect();
        Ok(MobileAccountSourcesPage {
            rows,
            complete: listed.complete,
            next_page_token: listed.next_page_token,
        })
    }

    pub fn add_account_source(
        &self,
        input: MobileAccountSourceInput,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("add_account_source")?;
        self.receipt(self.store.add_account_source(input.into()))
    }

    pub fn update_account_source(
        &self,
        input: MobileAccountSourceInput,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("update_account_source")?;
        self.receipt(self.store.update_account_source(input.into()))
    }

    pub fn set_account_source_enabled(
        &self,
        source_id: String,
        enabled: bool,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("set_account_source_enabled")?;
        let mut source = self
            .store
            .snapshot()
            .account_sources
            .get(&source_id)
            .cloned()
            .ok_or_else(|| MobileError::NotFound {
                message: format!("account source {source_id}"),
            })?;
        source.enabled = enabled;
        self.receipt(self.store.update_account_source(source))
    }

    pub fn remove_account_source(&self, source_id: String) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("remove_account_source")?;
        self.receipt(self.store.remove_account_source(&source_id))
    }

    pub fn reorder_account_sources(
        &self,
        harness_key: String,
        source_ids: Vec<String>,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("reorder_account_sources")?;
        self.receipt(self.store.reorder_account_sources(&harness_key, source_ids))
    }

    pub fn approve_model(
        &self,
        request_id: String,
        binding: MobileModelApprovalBinding,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("approve_model")?;
        self.receipt(self.store.approve_model(&request_id, binding.into()))
    }

    pub fn deny_model(&self, request_id: String) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("deny_model")?;
        self.receipt(self.store.deny_model(&request_id))
    }

    pub fn get_model_approval_policy(
        &self,
        role_key: String,
        model_key: String,
    ) -> Result<MobileModelApprovalPolicy, MobileError> {
        self.ensure_online("get_model_approval_policy")?;
        let policy = self.block(self.store.model_approval_policy(&role_key, &model_key))?;
        Ok((&policy).into())
    }

    pub fn set_model_approval_policy(
        &self,
        policy: MobileModelApprovalPolicy,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("set_model_approval_policy")?;
        self.receipt(self.store.set_model_approval_policy(policy.into()))
    }

    pub fn answer_browser_origin_approval(
        &self,
        request_id: String,
        decision: MobileApprovalDecision,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("answer_browser_origin_approval")?;
        self.receipt(
            self.store
                .answer_browser_origin_approval(&request_id, decision.into()),
        )
    }

    pub fn refresh_tab_bindings(
        &self,
        page_token: Option<String>,
    ) -> Result<MobileTabBindingsPage, MobileError> {
        self.ensure_online("refresh_tab_bindings")?;
        let listed = self.block(match page_token.as_deref() {
            Some(token) if !token.is_empty() => self.store.refresh_tab_bindings_from(token),
            _ => self.store.refresh_tab_bindings(),
        })?;
        Ok(MobileTabBindingsPage {
            rows: listed.rows.iter().map(Into::into).collect(),
            complete: listed.complete,
            next_page_token: listed.next_page_token,
        })
    }

    pub fn open_thread_transcript(&self, thread_id: String) {
        if self.is_closed() {
            return;
        }
        self.store.open_interest(InterestSpec {
            interest_id: thread_transcript_interest(&thread_id),
            collection: Collection::Transcript,
            target: v1::Target {
                environment_id: self.scope.environment_id.clone(),
                thread_id: Some(thread_id),
                ..Default::default()
            },
            filter: String::new(),
            page_size: u32::try_from(DEFAULT_MAX_ROWS).unwrap_or(200),
        });
    }

    pub fn close_thread_transcript(&self, thread_id: String) {
        self.close_interest(&thread_transcript_interest(&thread_id));
    }

    /// Fetches a harness's capability matrix into its `MobileHarnessRow.capabilities` columns.
    pub fn refresh_harness_capabilities(
        &self,
        harness_key: String,
    ) -> Result<Vec<MobileCapabilitySupport>, MobileError> {
        self.ensure_online("refresh_harness_capabilities")?;
        let request = v1::ListCapabilitiesRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: self.scope.environment_id.clone(),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: MOBILE_CAPABILITY_KEYS.len() as u32 * 4,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
            harness_key: harness_key.clone(),
            ..Default::default()
        };
        let response = self.block(self.store.client().list_capabilities(request))?;
        let columns = capability_columns(&response.rows);
        self.local
            .lock()
            .harness_capabilities
            .insert(harness_key, columns.clone());
        self.notify_local_change();
        Ok(columns)
    }

    /// The most recent `max_items` cached items of a thread, oldest first.
    pub fn thread_transcript(
        &self,
        thread_id: String,
        max_items: u32,
    ) -> Vec<MobileTranscriptItem> {
        let cap = max_items.clamp(1, DEFAULT_MAX_ROWS as u32) as usize;
        let snap = self.store.snapshot();
        let items = snap.thread_transcript(&thread_id);
        let skip = items.len().saturating_sub(cap);
        items
            .into_iter()
            .skip(skip)
            .map(project_transcript_item)
            .collect()
    }

    pub fn list_transcript_bounded(
        &self,
        thread_id: String,
        after_ordinal: Option<u64>,
        tail: Option<u32>,
        max_tokens: Option<u32>,
        max_items: Option<u32>,
    ) -> Result<MobileTranscriptPage, MobileError> {
        self.ensure_online("list_transcript_bounded")?;
        let start = match (after_ordinal, tail) {
            (Some(_), Some(_)) => {
                return Err(MobileError::InvalidArgument {
                    message: "pass at most one of after_ordinal and tail".to_owned(),
                });
            }
            (Some(after), None) => Some(v1::transcript_read_bounds::Start::AfterOrdinal(after)),
            (None, Some(tail)) => Some(v1::transcript_read_bounds::Start::Tail(tail)),
            (None, None) => None,
        };
        let target = v1::Target {
            environment_id: self.scope.environment_id.clone(),
            thread_id: Some(thread_id),
            ..Default::default()
        };
        let bounds = v1::TranscriptReadBounds {
            start,
            max_tokens,
            max_items,
        };
        let response = self.block(self.store.list_transcript_bounded(target, bounds))?;
        let page = response.page.clone().unwrap_or_default();
        Ok(MobileTranscriptPage {
            items: response.rows.iter().map(project_transcript_item).collect(),
            next_page_token: page.next_page_token,
            has_more: page.has_more,
            truncated: response.next_after_ordinal.is_some(),
            next_after_ordinal: response.next_after_ordinal,
        })
    }

    /// Streams one artifact under a byte cap, checking framing and the SHA-256 of the bytes received.
    pub fn fetch_artifact(
        &self,
        artifact_id: String,
        expected_sha256: String,
        max_bytes: Option<u64>,
    ) -> Result<MobileArtifactBytes, MobileError> {
        self.ensure_online("fetch_artifact")?;
        let cap = max_bytes
            .unwrap_or(MAX_MOBILE_ARTIFACT_BYTES)
            .min(MAX_MOBILE_ARTIFACT_BYTES);
        if cap == 0 {
            return Err(MobileError::InvalidArgument {
                message: "max_bytes must be positive".to_owned(),
            });
        }
        let target = v1::Target {
            environment_id: self.scope.environment_id.clone(),
            ..Default::default()
        };
        let opened = self
            .store
            .fetch_artifact(target, &artifact_id, &expected_sha256, 0);
        self.runtime.block_on(async move {
            let mut stream = opened.await?;
            let mut assembler = ArtifactAssembler::new(expected_sha256, cap);
            while let Some(chunk) = stream.next().await {
                if assembler.push(chunk.map_err(artifact_stream_error)?)? {
                    if stream.next().await.is_some() {
                        return Err(MobileError::Transport {
                            message: "artifact stream continued past its final chunk".to_owned(),
                        });
                    }
                    return assembler.finish(artifact_id);
                }
            }
            Err(MobileError::Transport {
                message: "artifact stream ended before its final chunk".to_owned(),
            })
        })
    }

    pub fn refresh_design_gate(&self, node_id: String) -> Result<MobileDesignGate, MobileError> {
        self.ensure_online("refresh_design_gate")?;
        let gate = self.block(self.store.design_gate(&node_id))?;
        Ok(project_design_gate(&self.store.snapshot(), &node_id, &gate))
    }

    pub fn attach_design_path(
        &self,
        node_id: String,
        path: String,
        content_digest: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("attach_design_path")?;
        self.receipt(
            self.store
                .attach_design_path(&node_id, &path, &content_digest),
        )
    }

    pub fn attach_design_external(
        &self,
        node_id: String,
        external_ref: String,
        content_digest: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("attach_design_external")?;
        self.receipt(
            self.store
                .attach_design_external(&node_id, &external_ref, &content_digest),
        )
    }

    pub fn approve_design(
        &self,
        node_id: String,
        reviewed_structural_revision: u64,
        artifact_revision: u64,
        content_digest: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("approve_design")?;
        self.receipt(self.store.approve_design(
            &node_id,
            reviewed_structural_revision,
            artifact_revision,
            &content_digest,
        ))
    }

    pub fn revise_design(
        &self,
        node_id: String,
        reviewed_structural_revision: u64,
        artifact_revision: u64,
        feedback: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("revise_design")?;
        self.receipt(self.store.revise_design(
            &node_id,
            reviewed_structural_revision,
            artifact_revision,
            &feedback,
        ))
    }

    pub fn waive_design_gate(
        &self,
        node_id: String,
        reviewed_structural_revision: u64,
        reason: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("waive_design_gate")?;
        self.receipt(
            self.store
                .waive_design_gate(&node_id, reviewed_structural_revision, &reason),
        )
    }

    pub fn adopt_agent(
        &self,
        node_id: String,
        agent_id: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("adopt_agent")?;
        self.receipt(self.store.adopt_agent(&node_id, &agent_id))
    }

    pub fn inspect_lane(&self, node_id: String) -> Result<MobileLaneInspection, MobileError> {
        self.ensure_online("inspect_lane")?;
        let inspection = self.block(self.store.lane_inspection(&node_id))?;
        Ok(project_lane_inspection(
            &self.store.snapshot(),
            &node_id,
            &inspection,
        ))
    }

    pub fn refresh_thread_read_grants(
        &self,
        page_token: Option<String>,
    ) -> Result<MobileThreadReadGrantsPage, MobileError> {
        self.ensure_online("refresh_thread_read_grants")?;
        let listed = self.block(match page_token.as_deref() {
            Some(token) if !token.is_empty() => self.store.refresh_thread_read_grants_from(token),
            _ => self.store.refresh_thread_read_grants(),
        })?;
        Ok(MobileThreadReadGrantsPage {
            rows: listed.rows.iter().map(Into::into).collect(),
            complete: listed.complete,
            next_page_token: listed.next_page_token,
        })
    }

    pub fn create_thread_read_grant(
        &self,
        thread_id: String,
        grantee_id: String,
        grantee_kind: MobileThreadReadGranteeKind,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("create_thread_read_grant")?;
        self.receipt(self.store.create_thread_read_grant(
            &thread_id,
            &grantee_id,
            grantee_kind.into(),
        ))
    }

    pub fn revoke_thread_read_grant(&self, grant_id: String) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("revoke_thread_read_grant")?;
        self.receipt(self.store.revoke_thread_read_grant(&grant_id))
    }

    pub fn latest_handoff(&self, thread_id: String) -> Option<MobileHandoffNotice> {
        self.store
            .snapshot()
            .latest_handoff(&thread_id)
            .map(Into::into)
    }

    pub fn set_agent_route(
        &self,
        agent_id: String,
        target: MobileRouteTarget,
        apply_timing: MobileApplyTiming,
        context_policy: MobileContextPolicy,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("set_agent_route")?;
        self.receipt(self.store.set_agent_route(
            &agent_id,
            target.into(),
            context_policy.into(),
            apply_timing.into(),
            None,
        ))
    }

    pub fn restart_agent(
        &self,
        agent_id: String,
        context_policy: MobileContextPolicy,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("restart_agent")?;
        self.receipt(self.store.restart_agent(&agent_id, context_policy.into()))
    }

    pub fn failback_agent(
        &self,
        agent_id: String,
        pin_generation: u64,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("failback_agent")?;
        self.receipt(self.store.failback(&agent_id, pin_generation))
    }

    /// The final, fenced step of a prepared handoff; `handoff_fence` is the mission's next owner epoch.
    pub fn handoff_mission(
        &self,
        mission_id: String,
        destination_environment_id: String,
        checkpoint: Option<MobileRef>,
        handoff_fence: u64,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("handoff_mission")?;
        let checkpoint = checkpoint.map(|r| v1::Ref {
            kind: r.kind,
            id: r.id,
            revision: r.revision,
            environment_id: self.scope.environment_id.clone(),
        });
        self.receipt(self.store.handoff_mission(
            &mission_id,
            &destination_environment_id,
            checkpoint,
            handoff_fence,
        ))
    }

    pub fn delegation_efficiency(
        &self,
        mission_id: Option<String>,
        agent_id: Option<String>,
        account_key: Option<String>,
        harness_key: Option<String>,
    ) -> MobileDelegationEfficiency {
        self.store
            .snapshot()
            .delegation_efficiency_scoped(
                mission_id.as_deref(),
                agent_id.as_deref(),
                account_key.as_deref(),
                harness_key.as_deref(),
            )
            .into()
    }

    pub fn refresh_mission_roi(
        &self,
        mission_id: String,
    ) -> Result<MobileMissionRoiSummary, MobileError> {
        self.ensure_online("refresh_mission_roi")?;
        let summary = self.block(self.store.mission_roi_summary(&mission_id))?;
        Ok(project_roi(&mission_id, &summary))
    }

    pub fn refresh_update_status(&self) -> Result<MobileUpdateStatus, MobileError> {
        self.ensure_online("refresh_update_status")?;
        let status = self.block(self.store.refresh_update_status())?;
        Ok((&status).into())
    }

    pub fn check_for_update(
        &self,
        manifest_url: Option<String>,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("check_for_update")?;
        self.receipt(self.store.check_for_update(manifest_url))
    }

    pub fn stage_update(&self, version: String) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("stage_update")?;
        self.receipt(self.store.stage_update(&version))
    }

    pub fn apply_update(
        &self,
        version: String,
        apply_target: Option<MobileUpdateApplyTarget>,
        drain_mode: Option<MobileUpdateDrainMode>,
        grace_secs: Option<u32>,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("apply_update")?;
        self.receipt(self.store.apply_update(
            &version,
            apply_target.map(Into::into),
            drain_mode.map(Into::into),
            grace_secs,
        ))
    }

    pub fn cancel_update(&self, version: Option<String>) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("cancel_update")?;
        self.receipt(self.store.cancel_update(version))
    }

    pub fn set_update_policy(
        &self,
        policy: MobileUpdatePolicy,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("set_update_policy")?;
        self.receipt(self.store.set_update_policy(policy.into()))
    }

    /// Drops a queued offline message before it is sent; works offline.
    pub fn cancel_outbox_entry(&self, client_request_id: String) -> Result<bool, MobileError> {
        self.ensure_open()?;
        self.ensure_not_in_flight(&client_request_id)?;
        let removed = self
            .storage
            .cancel_offline_queue(&self.scope, &client_request_id)?;
        self.notify_local_change();
        Ok(removed)
    }

    /// Rewrites a queued offline message's body in place; works offline.
    pub fn edit_outbox_entry(
        &self,
        client_request_id: String,
        new_body: String,
    ) -> Result<MobileOutboxEntry, MobileError> {
        self.ensure_open()?;
        self.ensure_not_in_flight(&client_request_id)?;
        let entry = self
            .storage
            .edit_offline_queue(&self.scope, &client_request_id, &new_body)?
            .ok_or_else(|| MobileError::NotFound {
                message: format!("outbox entry {client_request_id}"),
            })?;
        self.notify_local_change();
        Ok(entry)
    }
}

impl MobileSession {
    /// The SDK still holds this request in memory; the storage claim and intent checks cover the rest.
    fn ensure_not_in_flight(&self, client_request_id: &str) -> Result<(), MobileError> {
        if self
            .store
            .snapshot()
            .pending
            .contains_key(client_request_id)
        {
            return Err(MobileError::Conflict {
                message: format!("outbox entry {client_request_id} awaits send reconciliation"),
            });
        }
        Ok(())
    }

    fn block<T>(&self, rpc: Rpc<T>) -> Result<T, MobileError> {
        self.runtime.block_on(rpc).map_err(MobileError::from)
    }

    fn receipt(&self, rpc: Rpc<v1::Receipt>) -> Result<MobileReceipt, MobileError> {
        self.block(rpc).map(|receipt| project_receipt(&receipt))
    }
}

/// Classifies an error raised while streaming an opened artifact; the peer reports integrity faults as protocol errors.
fn artifact_stream_error(error: ClientError) -> MobileError {
    match error {
        ClientError::IncompatibleProtocol(message) => {
            if message.contains("sha256") {
                MobileError::Conflict { message }
            } else if message.contains("cap") {
                MobileError::InvalidArgument { message }
            } else {
                MobileError::Transport { message }
            }
        }
        other => other.into(),
    }
}

/// Accumulates `ArtifactChunk`s under a byte cap and verifies framing and the final digest.
struct ArtifactAssembler {
    expected_sha256: String,
    cap: u64,
    total_bytes: Option<u64>,
    buf: Vec<u8>,
}

impl ArtifactAssembler {
    fn new(expected_sha256: String, cap: u64) -> Self {
        Self {
            expected_sha256: expected_sha256.to_ascii_lowercase(),
            cap,
            total_bytes: None,
            buf: Vec::new(),
        }
    }

    /// Returns `true` once the final chunk is accepted.
    fn push(&mut self, chunk: v1::ArtifactChunk) -> Result<bool, MobileError> {
        let integrity = |message: String| MobileError::Transport {
            message: format!("artifact integrity: {message}"),
        };
        if chunk.total_bytes > self.cap {
            return Err(MobileError::InvalidArgument {
                message: format!(
                    "artifact is {} bytes; cap is {}",
                    chunk.total_bytes, self.cap
                ),
            });
        }
        match self.total_bytes {
            None => {
                self.total_bytes = Some(chunk.total_bytes);
                self.buf.reserve_exact(chunk.total_bytes as usize);
            }
            Some(total) if total != chunk.total_bytes => {
                return Err(integrity(format!(
                    "total_bytes changed from {total} to {}",
                    chunk.total_bytes
                )));
            }
            Some(_) => {}
        }
        if !chunk.sha256.eq_ignore_ascii_case(&self.expected_sha256) {
            return Err(MobileError::Conflict {
                message: "artifact sha256 does not match the expected digest".to_owned(),
            });
        }
        if chunk.data.is_empty() && (!chunk.final_chunk || chunk.total_bytes != 0) {
            return Err(integrity(
                "empty chunk; only a 0-byte artifact may end with one".to_owned(),
            ));
        }
        if chunk.offset != self.buf.len() as u64 {
            return Err(integrity(format!(
                "chunk offset {} but {} bytes received",
                chunk.offset,
                self.buf.len()
            )));
        }
        let next_len = self.buf.len() as u64 + chunk.data.len() as u64;
        if next_len > self.cap || next_len > chunk.total_bytes {
            return Err(integrity(format!(
                "{next_len} bytes exceed the declared {} (cap {})",
                chunk.total_bytes, self.cap
            )));
        }
        self.buf.extend_from_slice(&chunk.data);
        if !chunk.final_chunk {
            return Ok(false);
        }
        if next_len != chunk.total_bytes {
            return Err(integrity(format!(
                "final chunk at {next_len} of {} bytes",
                chunk.total_bytes
            )));
        }
        Ok(true)
    }

    fn finish(self, artifact_id: String) -> Result<MobileArtifactBytes, MobileError> {
        let actual: String = akort_mesh::canon::sha256(&self.buf)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if actual != self.expected_sha256 {
            return Err(MobileError::Conflict {
                message: "artifact bytes do not hash to the expected sha256".to_owned(),
            });
        }
        Ok(MobileArtifactBytes {
            artifact_id,
            sha256: actual,
            total_bytes: self.buf.len() as u64,
            bytes: self.buf,
        })
    }
}
