//! Capability matrix data: levels, reasons and rows, with their fetch.

use akort_client::ProviderListing;
use akort_ui_session::providers::descriptor;

use super::*;

pub(super) const MATRIX_COLS: [(&str, &str); 9] = [
    ("tools", "Tools"),
    ("mcp", "MCP"),
    ("images", "Images"),
    ("plan", "Plan"),
    ("resume", "Resume"),
    ("subagents", "Subagents"),
    ("effort", "Effort"),
    ("cost", "Cost"),
    ("low_memory", "Low memory"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CapLevel {
    Full,
    Partial,
    None,
    Unverified,
}

impl CapLevel {
    fn from_proto(support: Option<i32>) -> Self {
        match support.and_then(|v| v1::CapabilitySupport::try_from(v).ok()) {
            Some(v1::CapabilitySupport::Supported) => Self::Full,
            Some(v1::CapabilitySupport::Partial) => Self::Partial,
            Some(v1::CapabilitySupport::Unavailable) => Self::None,
            Some(v1::CapabilitySupport::Unknown) | None => Self::Unverified,
        }
    }

    const fn icon_name(self) -> &'static str {
        match self {
            Self::Full => "circle-check",
            Self::Partial => "circle-dot",
            Self::None => "minus",
            Self::Unverified => "info",
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Full => "Supported",
            Self::Partial => "Partly supported",
            Self::None => "Not supported",
            Self::Unverified => "Not checked yet",
        }
    }

    pub(super) const fn color(self) -> Token {
        match self {
            Self::Full => theme::RUNNING_DOT,
            Self::Partial => theme::NEEDS_YOU_DOT,
            Self::None => theme::DISABLED,
            Self::Unverified => theme::TERTIARY,
        }
    }

    pub(super) const fn cell_color(self, selected: bool) -> Token {
        match (self, selected) {
            (Self::Full, _) => theme::RUNNING_DOT,
            (Self::Partial, _) => theme::NEEDS_YOU_DOT,
            (Self::None | Self::Unverified, true) => theme::INK,
            (Self::None, false) => theme::DISABLED,
            (Self::Unverified, false) => theme::TERTIARY,
        }
    }
}

fn cap_level_from_row(cap: &v1::Capability, connected: bool) -> CapLevel {
    if !connected || is_not_ready(&cap.reason) {
        return CapLevel::Unverified;
    }
    CapLevel::from_proto(cap.support)
}

pub(super) fn cap_level_glyph(level: CapLevel, size_px: f32, color: Token) -> AnyElement {
    if level == CapLevel::Unverified {
        div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(size_px))
            .font_family(theme::FONT_MONO)
            .text_size(px((size_px - 1.0).max(10.0)))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(color)
            .child("?")
            .into_any_element()
    } else {
        components::icon(level.icon_name(), size_px, color).into_any_element()
    }
}

#[derive(Clone)]
pub(super) struct MatrixCellData {
    pub(super) level: CapLevel,
    pub(super) reason: String,
}

#[derive(Clone)]
pub(super) struct MatrixRowData {
    /// The host's provider list has not arrived, so what it lists is unknown.
    is_loading: bool,
    pub(super) harness_key: String,
    pub(super) label: String,
    pub(super) group: MatrixFilter,
    pub(super) caps: [MatrixCellData; 9],
}

const CONNECT_FIRST: &str = "Connect this provider to check what it supports.";
const NOT_REPORTED: &str = "This capability is not reported by this host.";
const LOADING: &str = "Loading what this host reports…";

/// Reasons the host sends as codes while a provider is not ready.
fn is_not_ready(reason: &str) -> bool {
    matches!(
        reason,
        "harness_not_connected" | "acp_handshake_pending" | "local_discovery_pending"
    )
}

/// The host's own reason, else its listed note for the same support, else a neutral one for the level.
fn cell_reason(
    cap: &v1::Capability,
    listed: Option<&v1::Capability>,
    level: CapLevel,
    connected: bool,
) -> String {
    if is_not_ready(&cap.reason) || (cap.reason.is_empty() && !connected) {
        return CONNECT_FIRST.to_owned();
    }
    if !cap.reason.is_empty() {
        return cap.reason.clone();
    }
    let same_support = |row: &&v1::Capability| {
        CapLevel::from_proto(row.support) == CapLevel::from_proto(cap.support)
    };
    if let Some(row) = listed
        .filter(same_support)
        .filter(|row| !row.reason.is_empty())
    {
        return row.reason.clone();
    }
    match level {
        CapLevel::Full => "This provider supports it.",
        CapLevel::Partial => "Supported with provider-specific limits.",
        CapLevel::None => "Not available with this provider.",
        CapLevel::Unverified => "The host has not checked this yet.",
    }
    .to_owned()
}

/// The host's live answer first, then what it lists for the provider.
fn matrix_cell(
    key: &str,
    live: Option<&[v1::Capability]>,
    listed: Option<&v1::ProviderDescriptor>,
    connected: bool,
    is_loading: bool,
) -> MatrixCellData {
    let live = live.and_then(|caps| caps.iter().find(|cap| cap.key == key));
    let listed = listed
        .filter(|_| connected)
        .and_then(|provider| provider.turn_support.iter().find(|cap| cap.key == key));
    match live.or(listed) {
        Some(cap) => {
            let level = cap_level_from_row(cap, connected);
            MatrixCellData {
                level,
                reason: cell_reason(cap, listed, level, connected),
            }
        }
        None => MatrixCellData {
            level: CapLevel::Unverified,
            reason: match (connected, is_loading) {
                (false, _) => CONNECT_FIRST,
                (true, true) => LOADING,
                (true, false) => NOT_REPORTED,
            }
            .to_owned(),
        },
    }
}

/// The host's descriptor and its place in the host's list; custom ACP agents have none.
fn listed_provider<'a>(
    snapshot: &'a StoreSnapshot,
    harness: &v1::Harness,
) -> Option<(usize, &'a v1::ProviderDescriptor)> {
    if harness.adapter_key == "acp" {
        return None;
    }
    let found = descriptor(snapshot, &harness.harness_key)?;
    let mut listed = snapshot.provider_listing.providers().iter().enumerate();
    listed.find(|(_, provider)| std::ptr::eq(*provider, found))
}

pub(super) fn build_matrix_rows(
    snapshot: &StoreSnapshot,
    cache: &HashMap<String, Vec<v1::Capability>>,
) -> Vec<MatrixRowData> {
    let rank = |h: &v1::Harness| match h
        .connection
        .and_then(|c| v1::HarnessConnection::try_from(c).ok())
    {
        Some(v1::HarnessConnection::Connected) if h.adapter_key != "acp" => 0,
        Some(v1::HarnessConnection::Connected) => 1,
        Some(v1::HarnessConnection::Available) => 2,
        _ => 3,
    };
    let mut harnesses: Vec<_> = snapshot
        .harnesses
        .values()
        .map(|h| (h, listed_provider(snapshot, h)))
        .collect();
    harnesses.sort_by_key(|(h, listed)| {
        let place = listed.map_or(usize::MAX, |(place, _)| place);
        (rank(h), place, &h.label)
    });

    let is_loading = snapshot.provider_listing == ProviderListing::Unloaded;
    harnesses
        .into_iter()
        .map(|(h, listed)| {
            let conn = h
                .connection
                .and_then(|c| v1::HarnessConnection::try_from(c).ok())
                .unwrap_or(v1::HarnessConnection::Available);
            let connected = conn == v1::HarnessConnection::Connected;
            let group = match conn {
                v1::HarnessConnection::Connected if h.adapter_key == "acp" => {
                    MatrixFilter::CustomAcp
                }
                v1::HarnessConnection::Connected => MatrixFilter::Connected,
                v1::HarnessConnection::Disabled => MatrixFilter::Disabled,
                _ => MatrixFilter::Available,
            };
            let live = cache.get(&h.harness_key).map(Vec::as_slice);
            let listed = listed.map(|(_, provider)| provider);
            MatrixRowData {
                is_loading,
                harness_key: h.harness_key.clone(),
                label: h.label.clone(),
                group,
                caps: MATRIX_COLS
                    .map(|(key, _)| matrix_cell(key, live, listed, connected, is_loading)),
            }
        })
        .collect()
}

pub(super) fn ensure_capabilities_fetched(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) {
    let rev = session.snapshot.revision;
    let harness_keys: Vec<String> = session.snapshot.harnesses.keys().cloned().collect();
    if harness_keys.is_empty() {
        return;
    }
    {
        let mut st = ui_state().lock();
        if st.capabilities_fetched_rev == Some(rev) {
            return;
        }
        st.capabilities_fetched_rev = Some(rev);
    }
    let client = session.store.client();
    let handle = session.rt.spawn(async move {
        let mut results = Vec::with_capacity(harness_keys.len());
        for key in harness_keys {
            let request = v1::ListCapabilitiesRequest {
                harness_key: key.clone(),
                ..Default::default()
            };
            let rows = client.list_capabilities(request).await.map(|r| r.rows);
            results.push((key, rows.map_err(|error| error.to_string())));
        }
        results
    });
    cx.spawn(async move |this, cx| {
        match handle.await {
            Ok(results) => record_capabilities(results),
            Err(error) => {
                tracing::warn!(%error, "the capability read stopped; the last values stay on screen");
                return;
            }
        }
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

/// Keeps what the host answered; a provider without an answer shows what the host lists for it and is named in the notice.
pub(super) fn record_capabilities(results: Vec<(String, Result<Vec<v1::Capability>, String>)>) {
    let mut cache = HashMap::with_capacity(results.len());
    let mut unread = HashSet::new();
    for (key, result) in results {
        match result {
            Ok(rows) if !rows.is_empty() => {
                cache.insert(key, rows);
            }
            other => {
                let error = other.err().unwrap_or_else(|| "no rows".to_owned());
                tracing::warn!(provider = %key, %error, "capabilities were not read; showing what the host lists for the provider, or not reported");
                unread.insert(key);
            }
        }
    }
    let mut st = ui_state().lock();
    st.capabilities_cache = cache;
    st.capabilities_unread = unread;
}

/// What to say when the host did not answer for connected providers in `rows`, and what they show instead; silent while its list loads.
pub(super) fn built_in_notice(rows: &[MatrixRowData], unread: &HashSet<String>) -> Option<String> {
    let connected = |row: &&MatrixRowData| {
        !row.is_loading && matches!(row.group, MatrixFilter::Connected | MatrixFilter::CustomAcp)
    };
    let shown: Vec<&MatrixRowData> = rows.iter().filter(connected).collect();
    let unanswered: Vec<&str> = shown
        .iter()
        .filter(|row| unread.contains(&row.harness_key))
        .map(|row| row.label.as_str())
        .collect();
    match unanswered.as_slice() {
        [] => None,
        all if all.len() == shown.len() => Some(
            "The host did not answer with live capabilities. Showing what it lists for each provider, or that it is not reported."
                .to_owned(),
        ),
        some => Some(format!(
            "The host did not answer with live capabilities for {}. Showing what it lists there, or that it is not reported.",
            some.join(", ")
        )),
    }
}

#[cfg(test)]
pub(super) mod tests;
