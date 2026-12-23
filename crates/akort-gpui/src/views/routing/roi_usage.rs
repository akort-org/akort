//! Thread token breakdown, its fingerprint cache and the ROI summary fetch.

use super::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct UsageBreakdown {
    pub(super) cache_read: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
    uncached: u64,
    pub(super) output: u64,
}

impl UsageBreakdown {
    pub(super) fn prompt_total(&self) -> u64 {
        self.cache_read
            .saturating_add(self.cache_write_5m)
            .saturating_add(self.cache_write_1h)
            .saturating_add(self.uncached)
    }

    pub(super) fn total(&self) -> u64 {
        self.prompt_total().saturating_add(self.output)
    }

    pub(super) fn segments(&self) -> Vec<UsageSegment> {
        let total = self.total();
        let frac = |tokens: u64| {
            if total == 0 {
                0.0
            } else {
                (tokens as f32 / total as f32).clamp(0.0, 1.0)
            }
        };
        [
            ("Cache read", theme::RUNNING_DOT, self.cache_read),
            ("Cache write 5m", theme::NEEDS_YOU_DOT, self.cache_write_5m),
            ("Cache write 1h", theme::RECONNECT, self.cache_write_1h),
            ("Uncached", theme::PRIMARY, self.uncached),
            ("Output", theme::ACCENT, self.output),
        ]
        .into_iter()
        .map(|(label, color, tokens)| UsageSegment {
            label,
            color,
            tokens,
            frac: frac(tokens),
        })
        .collect()
    }
}

#[derive(Debug, Clone)]
pub(super) struct UsageSegment {
    pub(super) label: &'static str,
    pub(super) color: Token,
    pub(super) tokens: u64,
    pub(super) frac: f32,
}

fn mission_usage_breakdown(snapshot: &StoreSnapshot, mission_id: &str) -> UsageBreakdown {
    let mut out = UsageBreakdown::default();
    for sample in snapshot.usage_samples.values() {
        if snapshot.agent_mission(&sample.agent_id).as_deref() != Some(mission_id) {
            continue;
        }
        out.cache_read = out.cache_read.saturating_add(sample.cached_tokens);
        out.cache_write_5m = out
            .cache_write_5m
            .saturating_add(sample.cache_write_5m_tokens);
        out.cache_write_1h = out
            .cache_write_1h
            .saturating_add(sample.cache_write_1h_tokens);
        out.uncached = out.uncached.saturating_add(sample.input_tokens);
        out.output = out.output.saturating_add(sample.output_tokens);
    }
    out
}

/// Identity of everything a mission ROI summary is derived from, as far as the client store can see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RoiFingerprint(u64);

fn ref_revision(r: &Option<v1::Ref>) -> u64 {
    r.as_ref().map_or(0, |r| r.revision)
}

/// Usage rows, review outcomes (node review counts, findings, PR revisions), command receipts (guardrail
/// rejections) and the mission revision; transcript and presence churn leave it unchanged.
fn roi_fingerprint(snapshot: &StoreSnapshot, mission_id: &str) -> RoiFingerprint {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    mission_id.hash(&mut h);
    snapshot
        .missions
        .get(mission_id)
        .map_or(0, |m| ref_revision(&m.r#ref))
        .hash(&mut h);
    snapshot.usage_samples.len().hash(&mut h);
    snapshot
        .usage_samples
        .values()
        .fold(0u64, |acc, u| acc.wrapping_add(ref_revision(&u.r#ref)))
        .hash(&mut h);
    snapshot.usage_pages_complete.hash(&mut h);
    snapshot.findings.len().hash(&mut h);
    snapshot.receipts.len().hash(&mut h);
    snapshot.plan_nodes.len().hash(&mut h);
    snapshot
        .plan_nodes
        .values()
        .fold(0u64, |acc, n| acc.wrapping_add(n.review_count))
        .hash(&mut h);
    snapshot
        .prs
        .values()
        .fold(0u64, |acc, p| acc.wrapping_add(ref_revision(&p.r#ref)))
        .hash(&mut h);
    RoiFingerprint(h.finish())
}

/// The fingerprint is recomputed only when the store revision moves; the usage scan only when the fingerprint does.
pub(super) fn cached_roi_inputs(
    snapshot: &StoreSnapshot,
    mission_id: &str,
) -> (RoiFingerprint, UsageBreakdown) {
    let cached = {
        let st = ui_state().lock();
        st.roi_fingerprint_cache
            .as_ref()
            .filter(|(id, rev, _)| id == mission_id && *rev == snapshot.revision)
            .map(|(_, _, fp)| *fp)
    };
    let fingerprint = cached.unwrap_or_else(|| {
        let fresh = roi_fingerprint(snapshot, mission_id);
        ui_state().lock().roi_fingerprint_cache =
            Some((mission_id.to_owned(), snapshot.revision, fresh));
        fresh
    });
    if let Some((id, fp, hit)) = &ui_state().lock().usage_breakdown_cache
        && id == mission_id
        && *fp == fingerprint
    {
        return (fingerprint, *hit);
    }
    let fresh = mission_usage_breakdown(snapshot, mission_id);
    ui_state().lock().usage_breakdown_cache = Some((mission_id.to_owned(), fingerprint, fresh));
    (fingerprint, fresh)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoiFetchPhase {
    InFlight,
    Done,
    Failed { attempts: u32, retry_at: Instant },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RoiFetch {
    mission_id: String,
    fingerprint: RoiFingerprint,
    phase: RoiFetchPhase,
}

const ROI_RETRY_BASE: Duration = Duration::from_secs(2);
const ROI_RETRY_MAX: Duration = Duration::from_secs(60);

fn roi_retry_delay(attempts: u32) -> Duration {
    ROI_RETRY_BASE
        .saturating_mul(1u32 << attempts.saturating_sub(1).min(5))
        .min(ROI_RETRY_MAX)
}

/// Failed attempts so far when a fetch is due: a new mission or fingerprint, or a failure past its backoff.
fn roi_fetch_due(
    prev: Option<&RoiFetch>,
    mission_id: &str,
    fingerprint: RoiFingerprint,
    now: Instant,
) -> Option<u32> {
    let Some(prev) = prev.filter(|p| p.mission_id == mission_id && p.fingerprint == fingerprint)
    else {
        return Some(0);
    };
    match prev.phase {
        RoiFetchPhase::Failed { attempts, retry_at } if now >= retry_at => Some(attempts),
        _ => None,
    }
}

/// Records a finished fetch unless a newer one has replaced it; returns the backoff to wait on failure.
fn roi_fetch_settled(
    slot: &mut Option<RoiFetch>,
    mission_id: &str,
    fingerprint: RoiFingerprint,
    failed_attempts: Option<u32>,
    now: Instant,
) -> Option<Duration> {
    let current = slot
        .as_mut()
        .filter(|f| f.mission_id == mission_id && f.fingerprint == fingerprint)?;
    let Some(prior) = failed_attempts else {
        current.phase = RoiFetchPhase::Done;
        return None;
    };
    let attempts = prior + 1;
    let delay = roi_retry_delay(attempts);
    current.phase = RoiFetchPhase::Failed {
        attempts,
        retry_at: now + delay,
    };
    Some(delay)
}

/// True while the last read of a thread's savings failed and the next one waits.
pub(super) fn roi_fetch_failed(mission_id: &str) -> bool {
    let st = ui_state().lock();
    st.roi_fetch.as_ref().is_some_and(|fetch| {
        fetch.mission_id == mission_id && matches!(fetch.phase, RoiFetchPhase::Failed { .. })
    })
}

pub(super) fn ensure_roi_fetched(
    session: &DesktopSession,
    fingerprint: RoiFingerprint,
    cx: &mut Context<DesktopSession>,
) {
    let mission_id = session.active_mission_id.clone();
    if mission_id.is_empty() {
        return;
    }
    let prior_failures = {
        let mut st = ui_state().lock();
        let Some(prior) = roi_fetch_due(
            st.roi_fetch.as_ref(),
            &mission_id,
            fingerprint,
            Instant::now(),
        ) else {
            return;
        };
        st.roi_fetch = Some(RoiFetch {
            mission_id: mission_id.clone(),
            fingerprint,
            phase: RoiFetchPhase::InFlight,
        });
        prior
    };
    let handle = session
        .rt
        .spawn(session.store.mission_roi_summary(&mission_id));
    cx.spawn(async move |this, cx| {
        let error = match handle.await {
            Ok(Ok(_)) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(join) => Some(join.to_string()),
        };
        if let Some(error) = &error {
            tracing::warn!(%mission_id, %error, "thread savings unavailable");
        }
        let ok = error.is_none();
        let backoff = roi_fetch_settled(
            &mut ui_state().lock().roi_fetch,
            &mission_id,
            fingerprint,
            (!ok).then_some(prior_failures),
            Instant::now(),
        );
        if let Some(delay) = backoff {
            let _ = this.update(cx, |_, cx| cx.notify());
            cx.background_executor().timer(delay).await;
        }
        if ok || backoff.is_some() {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
}

#[cfg(test)]
pub(super) mod tests;
