use super::delta::{ClassifiedDelta, classify_event};
use super::*;

/// A digest that fits no tier is not delivered, so the cursors stay put rather than skip the cut.
fn snapshot_expired_result(
    digest: Option<String>,
    recommended_tools: Vec<String>,
    reason: &str,
    head: u64,
    cursors: DeltaCursorState,
) -> PreambleResult {
    let Some(text) = digest else {
        return PreambleResult::Clean {
            pending_cursors: PendingDeltaCursors {
                critical_cursor_seq: cursors.critical_cursor_seq,
                normal_cursor_seq: cursors.normal_cursor_seq,
                reset_on_snapshot_expired: false,
            },
        };
    };
    PreambleResult::SnapshotExpired {
        estimated_tokens: estimate_tokens(&text),
        text,
        reason: reason.to_owned(),
        recommended_tools,
        pending_cursors: PendingDeltaCursors {
            critical_cursor_seq: head,
            normal_cursor_seq: head,
            reset_on_snapshot_expired: true,
        },
    }
}

pub(super) struct RenderedDelta {
    pub(super) text: String,
    pub(super) rendered_crit: usize,
    pub(super) rendered_norm: usize,
    pub(super) deferred_crit: usize,
    pub(super) deferred_norm: usize,
    pub(super) next_critical: u64,
    pub(super) next_normal: u64,
}

/// Accumulates whole entries under a token budget; entries are never clipped.
struct DeltaWriter {
    out: String,
    meter: TokenMeter,
    max_tokens: usize,
}

impl DeltaWriter {
    fn new(max_tokens: usize) -> Self {
        Self {
            out: String::new(),
            meter: TokenMeter::default(),
            max_tokens,
        }
    }

    /// An entry must leave room for `reserve` (the overflow pointer), except the first entry of the preamble.
    fn fits(&self, piece: &str, reserve: Option<&str>) -> bool {
        let with_piece = self.meter.with(piece);
        let reserved = reserve.map_or(with_piece, |tail| with_piece.with(tail));
        reserved.tokens() <= self.max_tokens
            || (self.out.is_empty() && with_piece.tokens() <= self.max_tokens)
    }

    fn push(&mut self, piece: &str) {
        self.meter.push(piece);
        self.out.push_str(piece);
    }
}

/// Cursors advance only over entries that were serialized whole; omitted events stay queued behind the overflow pointer.
pub(super) fn render_delta(
    critical: &[(u64, String)],
    normal: &[(u64, String)],
    tools: &[String],
    max_tokens: usize,
    cursors: DeltaCursorState,
    head: u64,
) -> RenderedDelta {
    let mut w = DeltaWriter::new(max_tokens);
    let mut rendered_crit = 0usize;
    let mut last_crit_cursor = cursors.critical_cursor_seq;
    let mut rendered_norm = 0usize;
    let mut last_norm_cursor = cursors.normal_cursor_seq;

    for (idx, (cursor, line)) in critical.iter().enumerate() {
        let rem_crit = critical.len() - (idx + 1);
        let reserve = (rem_crit > 0 || !normal.is_empty()).then(|| {
            format!(
                "\n{}",
                format_overflow_pointer(rem_crit, normal.len(), tools)
            )
        });
        let piece = if rendered_crit == 0 {
            format!("[DELTA CRITICAL]\n{line}")
        } else {
            format!("\n{line}")
        };
        if !w.fits(&piece, reserve.as_deref()) {
            break;
        }
        w.push(&piece);
        rendered_crit += 1;
        last_crit_cursor = *cursor;
    }

    if rendered_crit == critical.len() {
        for (idx, (cursor, line)) in normal.iter().enumerate() {
            let rem_norm = normal.len() - (idx + 1);
            let reserve = (rem_norm > 0)
                .then(|| format!("\n{}", format_overflow_pointer(0, rem_norm, tools)));
            let piece = match (rendered_norm, w.out.is_empty()) {
                (0, true) => format!("[DELTA NORMAL]\n{line}"),
                (0, false) => format!("\n[DELTA NORMAL]\n{line}"),
                _ => format!("\n{line}"),
            };
            if !w.fits(&piece, reserve.as_deref()) {
                break;
            }
            w.push(&piece);
            rendered_norm += 1;
            last_norm_cursor = *cursor;
        }
    }

    let deferred_crit = critical.len() - rendered_crit;
    let deferred_norm = normal.len() - rendered_norm;
    if deferred_crit > 0 || deferred_norm > 0 {
        let overflow = format_overflow_pointer(deferred_crit, deferred_norm, tools);
        let piece = if w.out.is_empty() {
            overflow
        } else {
            format!("\n{overflow}")
        };
        if w.fits(&piece, None) {
            w.push(&piece);
        }
    }

    let next_critical = if rendered_crit == critical.len() {
        head
    } else {
        last_crit_cursor
    };
    let next_normal = if rendered_norm == normal.len() {
        head
    } else if rendered_norm > 0 {
        last_norm_cursor
    } else {
        cursors.normal_cursor_seq
    };
    RenderedDelta {
        text: w.out,
        rendered_crit,
        rendered_norm,
        deferred_crit,
        deferred_norm,
        next_critical,
        next_normal,
    }
}

#[derive(Debug, Clone)]
pub struct DeltaPreambleBuilder {
    max_tokens: usize,
    max_cursor_lag: u64,
}

impl Default for DeltaPreambleBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DeltaPreambleBuilder {
    pub const fn new() -> Self {
        Self {
            max_tokens: MAX_DELTA_PREAMBLE_TOKENS,
            max_cursor_lag: DEFAULT_MAX_CURSOR_LAG,
        }
    }

    pub fn with_max_tokens(mut self, max_tokens: usize) -> Self {
        self.max_tokens = max_tokens.clamp(1, MAX_DELTA_PREAMBLE_TOKENS);
        self
    }

    pub fn with_max_cursor_lag(mut self, max_cursor_lag: u64) -> Self {
        self.max_cursor_lag = max_cursor_lag;
        self
    }

    pub async fn build(
        &self,
        daemon: &AkortDaemon,
        agent_id: &str,
        expected_stream_epoch: Option<&str>,
    ) -> Result<PreambleResult, McpError> {
        if agent_id.is_empty() {
            return Err(McpError::InvalidArgument("agent_id is required".into()));
        }
        let max_tokens = self.max_tokens;
        let cursors = read_cursors(daemon, agent_id).await?;

        let env = daemon.environment_id().to_owned();
        let epoch = daemon.stream_epoch().to_owned();
        let env_q = env.clone();
        let epoch_q = epoch.clone();
        let LogBounds {
            head,
            pruned_through,
        } = daemon
            .query_ledger(move |conn| log_bounds(conn, &env_q, &epoch_q))
            .await?;

        let ctx = daemon.read(|state| {
            let agent = state
                .get::<v1::Agent>(agent_id)
                .ok_or_else(|| McpError::NotFound(format!("agent {agent_id:?} not found")))?;
            let role = CanonicalRole::parse(&agent.role_key).ok_or_else(|| {
                McpError::PermissionDenied(format!("unknown agent role {:?}", agent.role_key))
            })?;
            let mission_id = authz::canonical_agent_mission(state, agent_id)
                .ok_or_else(|| McpError::NotFound(format!("mission for agent {agent_id:?}")))?
                .to_owned();
            let mut mission_repos = BTreeSet::new();
            for meta in state.internal.nodes.values() {
                if meta.mission_id == mission_id && !meta.repo_id.is_empty() {
                    mission_repos.insert(meta.repo_id.clone());
                }
            }
            let owned_lanes: BTreeSet<String> = state
                .tables
                .plan_nodes
                .values()
                .filter(|node| node.owner == agent_id)
                .map(|node| node.id.clone())
                .collect();
            Ok::<_, McpError>(AgentDeltaContext {
                agent_id: agent_id.to_owned(),
                role,
                mission_id,
                thread_id: agent.thread_id.clone(),
                device_id: authz::agent_device_id(agent_id),
                mission_repos,
                owned_lanes,
            })
        })?;

        let expired_reason = if expected_stream_epoch.is_some_and(|expected| expected != epoch) {
            Some("stream_epoch_changed")
        } else if cursors.critical_cursor_seq > head || cursors.normal_cursor_seq > head {
            Some("cursor_ahead_of_head")
        } else if cursors.critical_cursor_seq < pruned_through
            || cursors.normal_cursor_seq < pruned_through
        {
            Some("event_log_pruned")
        } else if head.saturating_sub(cursors.critical_cursor_seq) > self.max_cursor_lag
            || head.saturating_sub(cursors.normal_cursor_seq) > self.max_cursor_lag
        {
            Some("cursor_lag_exceeded")
        } else {
            None
        };

        let expired = |reason: &str| {
            let (digest, recommended_tools) = daemon
                .read(|state| synthesize_snapshot_expired(state, &ctx, head, reason, max_tokens));
            snapshot_expired_result(digest, recommended_tools, reason, head, cursors)
        };
        if let Some(reason) = expired_reason {
            return Ok(expired(reason));
        }

        if cursors.critical_cursor_seq == head && cursors.normal_cursor_seq == head {
            return Ok(PreambleResult::Clean {
                pending_cursors: PendingDeltaCursors {
                    critical_cursor_seq: head,
                    normal_cursor_seq: head,
                    reset_on_snapshot_expired: false,
                },
            });
        }

        let mut scan_after = cursors.critical_cursor_seq.min(cursors.normal_cursor_seq);
        let mut raw_events: Vec<LoggedEvent> = Vec::new();
        while scan_after < head {
            let env_p = env.clone();
            let epoch_p = epoch.clone();
            let after = scan_after;
            let page = daemon
                .query_ledger(move |conn| {
                    read_events(conn, &env_p, &epoch_p, after, head, EVENT_SCAN_PAGE_SIZE)
                })
                .await?;
            let page = match page {
                EventPage::Pruned { .. } => return Ok(expired("event_log_pruned")),
                EventPage::Events(events) => events,
            };
            let Some((last_cursor, _, _)) = page.last() else {
                return Ok(expired("replay_gap"));
            };
            scan_after = *last_cursor;
            raw_events.extend(page);
            crate::failpoint_async!(
                daemon.mesh(),
                akort_daemon_kernel::mesh::failpoint::Point::PreambleBetweenEventPages
            )?;
        }

        let (critical_items, normal_items) = daemon.read(|state| {
            let mut critical = Vec::new();
            let mut normal = Vec::new();
            for (cursor, event, scope) in &raw_events {
                match classify_event(state, &ctx, *cursor, event, scope) {
                    Some(ClassifiedDelta::Critical(line))
                        if *cursor > cursors.critical_cursor_seq =>
                    {
                        critical.push((*cursor, line));
                    }
                    Some(ClassifiedDelta::Normal(line)) if *cursor > cursors.normal_cursor_seq => {
                        normal.push((*cursor, line));
                    }
                    _ => {}
                }
            }
            (critical, normal)
        });

        if critical_items.is_empty() && normal_items.is_empty() {
            return Ok(PreambleResult::Clean {
                pending_cursors: PendingDeltaCursors {
                    critical_cursor_seq: head,
                    normal_cursor_seq: head,
                    reset_on_snapshot_expired: false,
                },
            });
        }

        let hint_tools = recommended_reread_tools(ctx.role);
        let rendered = render_delta(
            &critical_items,
            &normal_items,
            &hint_tools,
            max_tokens,
            cursors,
            head,
        );
        let pending_cursors = PendingDeltaCursors {
            critical_cursor_seq: rendered.next_critical,
            normal_cursor_seq: rendered.next_normal,
            reset_on_snapshot_expired: false,
        };
        if rendered.text.is_empty() {
            return Ok(PreambleResult::Clean {
                pending_cursors: PendingDeltaCursors {
                    critical_cursor_seq: cursors.critical_cursor_seq,
                    normal_cursor_seq: cursors.normal_cursor_seq,
                    reset_on_snapshot_expired: false,
                },
            });
        }

        let estimated_tokens = estimate_tokens(&rendered.text);
        Ok(PreambleResult::Delta {
            text: rendered.text,
            estimated_tokens,
            critical_count: rendered.rendered_crit,
            normal_count: rendered.rendered_norm,
            deferred_normal_count: rendered.deferred_norm,
            deferred_critical_count: rendered.deferred_crit,
            pending_cursors,
        })
    }
}
