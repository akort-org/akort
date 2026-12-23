use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::{
    AkortStore, Command, DeviceScope, list_transcript_bounded_request, v1,
    validate_transcript_attachments,
};

use crate::outbox::{ClaimKind, MobileDeviceStorage, OutboxClaim};
use crate::records::{
    MobileAccountDrainPolicy, MobileAccountLifecycleStatus, MobileDecisionOption, MobileError,
    MobileFallbackPolicy, MobileMission, MobileNeedsYouRequest, MobileReceipt, MobileReceiptPhase,
    MobileRecoveryLeadEntry, MobileRecoveryLeadsPage, MobileRequestAnswer, MobileResumeAllResult,
    MobileSearchResult, MobileSteerMethod, project_receipt, project_recovery_lead,
    project_resume_all, project_search, ref_id, ref_rev, ts_ms,
};
use crate::session::MobileSession;
use crate::wave4::{MobileTranscriptPage, project_needs_you, project_transcript_item};

const MAX_DEEP_LINK_BYTES: usize = 2048;
const MAX_DEEP_LINK_SEGMENT_BYTES: usize = 128;
const MAX_DEEP_LINK_QUERY_PARAMS: usize = 8;
const MAX_PUSH_TOKEN_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePushPlatform {
    Ios,
    Android,
}

impl MobilePushPlatform {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ios => "ios",
            Self::Android => "android",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePushPrivacy {
    /// Generic wakeups only; zero metadata leaves the daemon.
    Generic,
    /// Typed wakeups (`NeedsYou`, `Done`, etc.); zero message content or secrets.
    Typed,
}

impl MobilePushPrivacy {
    fn as_topic(self) -> &'static str {
        match self {
            Self::Generic => "privacy:generic",
            Self::Typed => "privacy:typed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeepLinkTarget {
    Mission {
        environment_id: Option<String>,
        mission_id: String,
    },
    Thread {
        environment_id: Option<String>,
        thread_id: String,
        mission_id: Option<String>,
    },
    NeedsYou {
        environment_id: Option<String>,
        request_id: Option<String>,
    },
    Pr {
        environment_id: Option<String>,
        pr_id: String,
    },
    Doc {
        environment_id: Option<String>,
        project_id: String,
        doc_id: String,
        section: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePairedDevice {
    pub id: String,
    pub revision: u64,
    pub label: String,
    pub principal_id: String,
    pub platform_key: String,
    pub paired_at_ms: Option<i64>,
    pub last_seen_ms: Option<i64>,
    pub revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDevicesPage {
    pub rows: Vec<MobilePairedDevice>,
    pub next_page_token: String,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileMissionsPage {
    pub rows: Vec<MobileMission>,
    pub next_page_token: String,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRequestsPage {
    pub rows: Vec<MobileNeedsYouRequest>,
    pub next_page_token: String,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileMarker {
    pub id: String,
    pub revision: u64,
    pub thread_id: String,
    pub turn_id: String,
    pub ordinal: u64,
    pub label: String,
    pub occurred_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileMarkersPage {
    pub rows: Vec<MobileMarker>,
    pub complete: bool,
    pub next_page_token: Option<String>,
}

/// Strictly parses an `akort://` mobile deep link, failing closed on hostile or malformed input.
#[uniffi::export]
pub fn parse_deep_link(url: String) -> Result<MobileDeepLinkTarget, MobileError> {
    let invalid = |message: &str| MobileError::InvalidArgument {
        message: message.to_owned(),
    };
    if url.is_empty() || url.len() > MAX_DEEP_LINK_BYTES {
        return Err(invalid("deep link is empty or exceeds maximum length"));
    }
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\' || c == '#' || c == '@')
    {
        return Err(invalid("deep link contains forbidden characters"));
    }
    if url.contains('%') {
        return Err(invalid(
            "deep link percent-encoding is forbidden; pass canonical IDs",
        ));
    }
    let rest = url
        .strip_prefix("akort://")
        .ok_or_else(|| invalid("deep link must use the `akort://` scheme"))?;
    if rest.is_empty() || rest.starts_with('/') {
        return Err(invalid("deep link target must not be empty"));
    }
    let (path_part, query_part) = match rest.split_once('?') {
        Some((path, query)) => {
            if query.is_empty() || query.contains('?') {
                return Err(invalid("deep link query string is malformed"));
            }
            (path, Some(query))
        }
        None => (rest, None),
    };
    if path_part.ends_with('/') || path_part.contains("//") {
        return Err(invalid("deep link path contains empty segments"));
    }
    let segments: Vec<&str> = path_part.split('/').collect();
    for segment in &segments {
        validate_deep_link_segment(segment)?;
    }

    let mut params = BTreeMap::new();
    if let Some(query) = query_part {
        let pairs: Vec<&str> = query.split('&').collect();
        if pairs.len() > MAX_DEEP_LINK_QUERY_PARAMS {
            return Err(invalid("deep link has too many query parameters"));
        }
        for pair in pairs {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| invalid("deep link query parameter must be `key=value`"))?;
            validate_deep_link_segment(key)?;
            validate_deep_link_segment(value)?;
            if params.insert(key, value).is_some() {
                return Err(invalid("deep link contains duplicate query parameter"));
            }
        }
    }

    let (path_env, route) = match segments.as_slice() {
        ["env", env_id, tail @ ..] => {
            if tail.is_empty() {
                return Err(invalid("deep link env prefix requires a target route"));
            }
            (Some((*env_id).to_owned()), tail)
        }
        all => (None, all),
    };

    let query_env = params.remove("env").map(str::to_owned);
    if path_env.is_some() && query_env.is_some() {
        return Err(invalid(
            "deep link must not specify environment in both path and query",
        ));
    }
    let environment_id = path_env.or(query_env);

    let target = match route {
        ["mission", mission_id] => MobileDeepLinkTarget::Mission {
            environment_id,
            mission_id: (*mission_id).to_owned(),
        },
        ["thread", thread_id] => {
            let mission_id = params.remove("mission").map(str::to_owned);
            MobileDeepLinkTarget::Thread {
                environment_id,
                thread_id: (*thread_id).to_owned(),
                mission_id,
            }
        }
        ["needs-you"] => MobileDeepLinkTarget::NeedsYou {
            environment_id,
            request_id: None,
        },
        ["needs-you", request_id] => MobileDeepLinkTarget::NeedsYou {
            environment_id,
            request_id: Some((*request_id).to_owned()),
        },
        ["pr", pr_id] => MobileDeepLinkTarget::Pr {
            environment_id,
            pr_id: (*pr_id).to_owned(),
        },
        ["doc", project_id, doc_id] => {
            let section = params.remove("section").map(str::to_owned);
            MobileDeepLinkTarget::Doc {
                environment_id,
                project_id: (*project_id).to_owned(),
                doc_id: (*doc_id).to_owned(),
                section,
            }
        }
        _ => {
            return Err(invalid("unsupported deep link target"));
        }
    };

    if let Some((unknown, _)) = params.into_iter().next() {
        return Err(MobileError::InvalidArgument {
            message: format!("unsupported deep link query parameter `{unknown}`"),
        });
    }
    Ok(target)
}

fn validate_deep_link_segment(segment: &str) -> Result<(), MobileError> {
    if segment.is_empty() || segment.len() > MAX_DEEP_LINK_SEGMENT_BYTES {
        return Err(MobileError::InvalidArgument {
            message: "deep link segment is empty or oversized".to_owned(),
        });
    }
    if segment == "." || segment == ".." || segment.starts_with('.') || segment.contains("..") {
        return Err(MobileError::InvalidArgument {
            message: "deep link segment contains path traversal".to_owned(),
        });
    }
    if !segment
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(MobileError::InvalidArgument {
            message: format!("deep link segment `{segment}` contains invalid characters"),
        });
    }
    Ok(())
}

fn project_mission(m: &v1::Mission) -> MobileMission {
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

fn project_owner_request(
    snap: &akort_client::StoreSnapshot,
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

fn project_device(device: &v1::Device) -> MobilePairedDevice {
    MobilePairedDevice {
        id: ref_id(&device.r#ref),
        revision: ref_rev(&device.r#ref),
        label: device.label.clone(),
        principal_id: device.principal_id.clone(),
        platform_key: device.platform_key.clone(),
        paired_at_ms: ts_ms(device.paired_at),
        last_seen_ms: ts_ms(device.last_seen),
        revoked: device.revoked,
    }
}

fn project_marker(marker: &v1::Marker) -> MobileMarker {
    MobileMarker {
        id: ref_id(&marker.r#ref),
        revision: ref_rev(&marker.r#ref),
        thread_id: marker.thread_id.clone(),
        turn_id: marker.turn_id.clone(),
        ordinal: marker.ordinal,
        label: marker.label.clone(),
        occurred_at_ms: ts_ms(marker.occurred_at),
    }
}

/// Shared outbox flush runner used by both explicit `flush_outbox` and automatic reconnect/resume flush.
pub(crate) async fn flush_outbox_async(
    store: AkortStore,
    scope: DeviceScope,
    storage: Arc<MobileDeviceStorage>,
) -> Result<Vec<MobileReceipt>, MobileError> {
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
        let Some(claim) = OutboxClaim::take(&storage, &scope, &id, ClaimKind::Submitting)? else {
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
                    owner_epoch: entry.owner_epoch,
                    ..Default::default()
                }),
                expected_revision: entry.expected_revision,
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
    Ok(out)
}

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
        self.queue_message_fenced(thread_id, text, 0, 0)
    }

    /// Queues a message with explicit `expected_revision` and `owner_epoch` fences persisted in the outbox.
    pub fn queue_message_fenced(
        &self,
        thread_id: String,
        text: String,
        expected_revision: u64,
        owner_epoch: u64,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_open()?;
        if self.is_offline() {
            let entry = self.storage.enqueue_offline_queue_fenced(
                &self.scope,
                &thread_id,
                &text,
                expected_revision,
                owner_epoch,
            )?;
            self.notify_local_change();
            return Ok(MobileReceipt {
                client_request_id: entry.client_request_id,
                phase: MobileReceiptPhase::PendingOffline,
                revision: 0,
                result_id: None,
                issue_code: None,
            });
        }
        if expected_revision == 0 && owner_epoch == 0 {
            let receipt = self
                .runtime
                .block_on(self.store.queue_message(&thread_id, &text))
                .map_err(MobileError::from)?;
            return Ok(project_receipt(&receipt));
        }
        let store = self.store.clone();
        let scope = self.scope.clone();
        let receipt = self
            .runtime
            .block_on(async move {
                let message_ref = store
                    .stage(v1::StagePurpose::MessageBody, text.into_bytes())
                    .await?;
                let agent_id = store
                    .snapshot()
                    .agent_by_thread(&thread_id)
                    .and_then(|a| a.r#ref.as_ref().map(|r| r.id.clone()));
                let request = v1::QueueRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: String::new(),
                        target: Some(v1::Target {
                            environment_id: scope.environment_id,
                            thread_id: Some(thread_id),
                            entity_id: agent_id,
                            owner_epoch,
                            ..Default::default()
                        }),
                        expected_revision,
                        device_id: scope.device_id,
                    }),
                    message_ref: Some(message_ref),
                };
                store.submit(Command::Queue(request)).await
            })
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn revoke_device(&self, device_id: String) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("revoke_device")?;
        if device_id.trim().is_empty() || device_id.chars().any(char::is_control) {
            return Err(MobileError::InvalidArgument {
                message: "device_id must be non-empty without control characters".to_owned(),
            });
        }
        let request = v1::RevokeDeviceRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: String::new(),
                target: Some(v1::Target {
                    environment_id: self.scope.environment_id.clone(),
                    ..Default::default()
                }),
                expected_revision: 0,
                device_id: self.scope.device_id.clone(),
            }),
            device_id,
        };
        let receipt = self
            .runtime
            .block_on(self.store.submit(Command::RevokeDevice(request)))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn register_push_token(
        &self,
        platform: MobilePushPlatform,
        token: String,
        privacy: MobilePushPrivacy,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("register_push_token")?;
        let token = token.trim();
        if token.is_empty()
            || token.len() > MAX_PUSH_TOKEN_BYTES
            || token.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(MobileError::InvalidArgument {
                message: "push token must be non-empty, bounded, and free of whitespace or control characters".to_owned(),
            });
        }
        let receipt = self
            .runtime
            .block_on(self.store.register_push_token(
                &self.scope.device_id,
                platform.as_str(),
                token,
                None,
                Some(privacy.as_topic().to_owned()),
                false,
            ))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn unregister_push_token(
        &self,
        platform: Option<MobilePushPlatform>,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("unregister_push_token")?;
        let receipt = self
            .runtime
            .block_on(self.store.register_push_token(
                &self.scope.device_id,
                platform.map_or("", MobilePushPlatform::as_str),
                "",
                None,
                None,
                true,
            ))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    /// Cursor-paged transcript read forwarding `page_size` and `page_token` plus optional bounds.
    #[allow(clippy::too_many_arguments)]
    pub fn list_transcript_page(
        &self,
        thread_id: String,
        page_size: u32,
        page_token: String,
        after_ordinal: Option<u64>,
        tail: Option<u32>,
        max_tokens: Option<u32>,
        max_items: Option<u32>,
    ) -> Result<MobileTranscriptPage, MobileError> {
        self.ensure_online("list_transcript_page")?;
        if thread_id.trim().is_empty() {
            return Err(MobileError::InvalidArgument {
                message: "thread_id must not be empty".to_owned(),
            });
        }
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
        let window = v1::Window {
            target: Some(v1::Target {
                environment_id: self.scope.environment_id.clone(),
                thread_id: Some(thread_id),
                ..Default::default()
            }),
            page: Some(v1::PageRequest {
                page_size,
                page_token,
            }),
            ..Default::default()
        };
        let request = if start.is_some() || max_tokens.is_some() || max_items.is_some() {
            let bounds = v1::TranscriptReadBounds {
                start,
                max_tokens,
                max_items,
            };
            list_transcript_bounded_request(window, bounds).map_err(MobileError::from)?
        } else {
            v1::ListTranscriptRequest {
                window: Some(window),
                bounds: None,
            }
        };
        let response = self
            .runtime
            .block_on(self.store.client().list_transcript(request))
            .map_err(MobileError::from)?;
        for item in &response.rows {
            validate_transcript_attachments(&item.attachments).map_err(MobileError::from)?;
        }
        let page = response.page.clone().unwrap_or_default();
        Ok(MobileTranscriptPage {
            items: response.rows.iter().map(project_transcript_item).collect(),
            next_page_token: page.next_page_token,
            has_more: page.has_more,
            truncated: response.next_after_ordinal.is_some(),
            next_after_ordinal: response.next_after_ordinal,
        })
    }

    pub fn list_missions_page(
        &self,
        project_id: Option<String>,
        page_size: u32,
        page_token: String,
    ) -> Result<MobileMissionsPage, MobileError> {
        self.ensure_online("list_missions_page")?;
        let request = v1::ListMissionsRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: self.scope.environment_id.clone(),
                    project_id,
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size,
                    page_token,
                }),
                ..Default::default()
            }),
        };
        let response = self
            .runtime
            .block_on(self.store.client().list_missions(request))
            .map_err(MobileError::from)?;
        let page = response.page.unwrap_or_default();
        Ok(MobileMissionsPage {
            rows: response.rows.iter().map(project_mission).collect(),
            next_page_token: page.next_page_token,
            has_more: page.has_more,
        })
    }

    pub fn list_requests_page(
        &self,
        mission_id: Option<String>,
        page_size: u32,
        page_token: String,
    ) -> Result<MobileRequestsPage, MobileError> {
        self.ensure_online("list_requests_page")?;
        let request = v1::ListRequestsRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: self.scope.environment_id.clone(),
                    mission_id,
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size,
                    page_token,
                }),
                ..Default::default()
            }),
        };
        let response = self
            .runtime
            .block_on(self.store.client().list_requests(request))
            .map_err(MobileError::from)?;
        let snap = self.store.snapshot();
        let page = response.page.unwrap_or_default();
        Ok(MobileRequestsPage {
            rows: response
                .rows
                .iter()
                .map(|row| project_owner_request(&snap, row))
                .collect(),
            next_page_token: page.next_page_token,
            has_more: page.has_more,
        })
    }

    pub fn list_devices_page(
        &self,
        page_size: u32,
        page_token: String,
    ) -> Result<MobileDevicesPage, MobileError> {
        self.ensure_online("list_devices_page")?;
        let request = v1::ListDevicesRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: self.scope.environment_id.clone(),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size,
                    page_token,
                }),
                ..Default::default()
            }),
        };
        let response = self
            .runtime
            .block_on(self.store.client().list_devices(request))
            .map_err(MobileError::from)?;
        let page = response.page.unwrap_or_default();
        Ok(MobileDevicesPage {
            rows: response.rows.iter().map(project_device).collect(),
            next_page_token: page.next_page_token,
            has_more: page.has_more,
        })
    }

    pub fn list_markers_page(
        &self,
        thread_id: String,
        page_token: Option<String>,
    ) -> Result<MobileMarkersPage, MobileError> {
        self.ensure_online("list_markers_page")?;
        let listed = self
            .runtime
            .block_on(match page_token.as_deref() {
                Some(token) if !token.is_empty() => self.store.markers_from(&thread_id, token),
                _ => self.store.markers(&thread_id),
            })
            .map_err(MobileError::from)?;
        Ok(MobileMarkersPage {
            rows: listed.rows.iter().map(project_marker).collect(),
            complete: listed.complete,
            next_page_token: listed.next_page_token,
        })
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
        let receipts = self.runtime.block_on(flush_outbox_async(
            self.store.clone(),
            self.scope.clone(),
            self.storage.clone(),
        ))?;
        self.notify_local_change();
        Ok(receipts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_deep_link_accepts_canonical_targets() {
        assert_eq!(
            parse_deep_link("akort://mission/mission-live".into()).unwrap(),
            MobileDeepLinkTarget::Mission {
                environment_id: None,
                mission_id: "mission-live".to_owned(),
            }
        );
        assert_eq!(
            parse_deep_link("akort://mission/mission-live?env=env-local".into()).unwrap(),
            MobileDeepLinkTarget::Mission {
                environment_id: Some("env-local".to_owned()),
                mission_id: "mission-live".to_owned(),
            }
        );
        assert_eq!(
            parse_deep_link("akort://env/env-prod/thread/thread-1?mission=m-1".into()).unwrap(),
            MobileDeepLinkTarget::Thread {
                environment_id: Some("env-prod".to_owned()),
                thread_id: "thread-1".to_owned(),
                mission_id: Some("m-1".to_owned()),
            }
        );
        assert_eq!(
            parse_deep_link("akort://needs-you".into()).unwrap(),
            MobileDeepLinkTarget::NeedsYou {
                environment_id: None,
                request_id: None,
            }
        );
        assert_eq!(
            parse_deep_link("akort://needs-you/req-42?env=env-1".into()).unwrap(),
            MobileDeepLinkTarget::NeedsYou {
                environment_id: Some("env-1".to_owned()),
                request_id: Some("req-42".to_owned()),
            }
        );
        assert_eq!(
            parse_deep_link("akort://pr/pr-99".into()).unwrap(),
            MobileDeepLinkTarget::Pr {
                environment_id: None,
                pr_id: "pr-99".to_owned(),
            }
        );
        assert_eq!(
            parse_deep_link(
                "akort://doc/proj-atlas/atlas-overview?env=env-local&section=layout".into()
            )
            .unwrap(),
            MobileDeepLinkTarget::Doc {
                environment_id: Some("env-local".to_owned()),
                project_id: "proj-atlas".to_owned(),
                doc_id: "atlas-overview".to_owned(),
                section: Some("layout".to_owned()),
            }
        );
    }

    #[test]
    fn parse_deep_link_fails_closed_on_malformed_or_hostile_inputs() {
        let oversized_segment = format!("akort://mission/{}", "a".repeat(129));
        let oversized_url = format!("akort://mission/m?env={}", "a".repeat(2048));
        let cases = [
            "",
            "https://akort.dev/mission/m1",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "AKORT://mission/m1",
            "akort:/mission/m1",
            "akort://",
            "akort:///mission/m1",
            "akort://mission/m1/",
            "akort://mission//m1",
            "akort://mission/..",
            "akort://mission/.",
            "akort://mission/.hidden",
            "akort://mission/a..b",
            "akort://mission/m1%2f..%2fetc",
            "akort://mission/m1\\etc",
            "akort://mission/m1\n",
            "akort://mission/m1\0",
            "akort://mission/m1#frag",
            "akort://user@mission/m1",
            "akort://mission/m1?env=e1&env=e2",
            "akort://mission/m1?unknown=1",
            "akort://mission/m1?token=secret",
            "akort://env/e1/mission/m1?env=e2",
            "akort://env/e1",
            "akort://daemon/execute",
            "akort://mission/m1/extra",
            "akort://mission/m1?",
            "akort://mission/m1?env",
            "akort://mission/m1?env=",
            oversized_segment.as_str(),
            oversized_url.as_str(),
        ];
        for bad in cases {
            assert!(
                matches!(
                    parse_deep_link(bad.to_owned()),
                    Err(MobileError::InvalidArgument { .. })
                ),
                "expected InvalidArgument for {bad:?}"
            );
        }
    }
}
