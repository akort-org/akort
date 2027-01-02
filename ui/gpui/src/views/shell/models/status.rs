//! What the status strip draws.

use super::ArcMemo;
use crate::v1;
use crate::views::shell::status::{UpdatePillModel, footer_update_pill};
use akort_client::ConnectionState;
use akort_ui_session::session::DesktopSession;

/// Whether akortd answers this window, by the connection itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Link {
    Connecting,
    Connected,
    Lost,
}

impl Link {
    const fn of(connection: ConnectionState) -> Self {
        match connection {
            ConnectionState::Idle | ConnectionState::Connecting => Self::Connecting,
            ConnectionState::Live => Self::Connected,
            ConnectionState::Reconnecting { .. } | ConnectionState::Closed => Self::Lost,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusModel {
    pub(crate) link: Link,
    pub(crate) host_name: Option<String>,
    pub(crate) latency_ms: Option<u32>,
    pub(crate) notice: Option<String>,
    /// This window is outdated; shown whenever no other notice is.
    pub(crate) version_notice: Option<String>,
    pub(crate) update: Option<UpdatePillModel>,
    pub(crate) usage: Option<StatusUsage>,
    /// Which backend this is; shown in dev mode only.
    pub(crate) backend: Option<String>,
}

type UsageSamples = std::collections::BTreeMap<String, v1::UsageSample>;

/// The usage totals, added up once per published list of samples.
#[derive(Default)]
pub(crate) struct UsageTotals(ArcMemo<UsageSamples, Option<StatusUsage>>);

impl StatusModel {
    pub(crate) fn of(session: &DesktopSession, totals: &UsageTotals) -> Self {
        let snapshot = &session.snapshot;
        let host = snapshot.environments.get(&snapshot.environment_id);
        Self {
            link: Link::of(snapshot.connection),
            host_name: host
                .map(|e| e.name.trim())
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
            latency_ms: host.and_then(|e| e.latency_ms).filter(|ms| *ms > 0),
            notice: session.status_notice.clone(),
            version_notice: session.version_notice(),
            update: footer_update_pill(session.update_status()),
            usage: totals.0.get(&snapshot.usage_samples, status_usage),
            backend: session.dev_mode.then(|| session.backend_label.clone()),
        }
    }
}

/// Totals behind the usage readout; `None` until a sample reports tokens or cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusUsage {
    pub(crate) tokens: String,
    pub(crate) cached_pct: u32,
    pub(crate) cost: String,
}

fn status_usage(samples: &UsageSamples) -> Option<StatusUsage> {
    let (mut input, mut cached, mut output, mut cost_micros) = (0u64, 0u64, 0u64, 0u64);
    for sample in samples.values() {
        input = input.saturating_add(sample.input_tokens);
        cached = cached.saturating_add(sample.cached_tokens);
        output = output.saturating_add(sample.output_tokens);
        cost_micros = cost_micros.saturating_add(sample.cost_micros.unwrap_or(0));
    }
    let total = input.saturating_add(cached).saturating_add(output);
    if total == 0 && cost_micros == 0 {
        return None;
    }
    let tokens = if total >= 1_000_000 {
        format!("{:.2}M", total as f64 / 1_000_000.0)
    } else if total >= 1_000 {
        format!("{:.1}k", total as f64 / 1_000.0)
    } else {
        total.to_string()
    };
    Some(StatusUsage {
        tokens,
        cached_pct: (cached as f64 / total.max(1) as f64 * 100.0).round() as u32,
        cost: format!("${:.2}", cost_micros as f64 / 1_000_000.0),
    })
}
