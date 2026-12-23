//! Capability matrix data: levels, reasons and rows, with their fetch.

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
    if !connected
        || matches!(
            cap.reason.as_str(),
            "harness_not_connected" | "acp_handshake_pending" | "local_discovery_pending"
        )
    {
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
    pub(super) harness_key: String,
    pub(super) label: String,
    pub(super) group: MatrixFilter,
    pub(super) caps: [MatrixCellData; 9],
}

fn fallback_low_memory_reason(adapter_key: &str, connected: bool) -> &'static str {
    if !connected {
        return "Connect this provider to check what it supports.";
    }
    match adapter_key {
        "claude" => {
            "Spawns one Bun/Node CLI process per active agent (~350–800 MB each); cannot multiplex sessions in one process."
        }
        "codex" => "Single shared codex app-server multiplexes concurrent threads in one process.",
        "opencode" => "Single shared opencode serve daemon serves unlimited concurrent sessions.",
        "antigravity" => "Single shared ACP server per account multiplexes concurrent sessions.",
        "local-v1" => {
            "Direct Rust HTTP streaming (~1 MB/agent in akortd; zero per-agent CLI subprocess)."
        }
        "acp" => "Depends on whether the custom ACP binary multiplexes sessions.",
        _ => "Memory sharing depends on the adapter implementation.",
    }
}

fn fallback_capability_levels(adapter_key: &str, connected: bool) -> [CapLevel; 9] {
    use CapLevel::{Full as F, None as N, Partial as P, Unverified as U};
    if !connected {
        return [U; 9];
    }
    match adapter_key {
        "claude" => [F, F, F, F, F, F, F, F, N],
        "codex" => [F, F, F, F, F, F, F, F, F],
        "opencode" => [F, F, P, F, F, P, P, P, F],
        "antigravity" => [F, F, F, F, P, F, F, P, F],
        "local-v1" => [F, F, P, P, P, F, N, P, F],
        "acp" => [F, P, U, P, P, U, U, U, P],
        _ => [U; 9],
    }
}

fn fallback_cell_reason(
    adapter_key: &str,
    col_key: &str,
    level: CapLevel,
    connected: bool,
) -> String {
    if level == CapLevel::Unverified || !connected {
        return "Connect this provider to check what it supports.".to_owned();
    }
    if col_key == "low_memory" {
        return fallback_low_memory_reason(adapter_key, connected).to_owned();
    }
    if adapter_key == "local-v1" {
        return match col_key {
            "images" => "Vision depends on the served /v1/models checkpoint.".to_owned(),
            "plan" => "Plan mode uses structured tool calls over OpenAI /v1.".to_owned(),
            "resume" => "Resume replays compacted transcript over local prefix cache.".to_owned(),
            "effort" => "Reasoning effort is not exposed by this endpoint.".to_owned(),
            "cost" => "Local GPU compute reports slot hours instead of cloud tokens.".to_owned(),
            _ => "Reported by the local server.".to_owned(),
        };
    }
    match level {
        CapLevel::Full => "This provider supports it.".to_owned(),
        CapLevel::Partial => "Supported with provider-specific limits.".to_owned(),
        CapLevel::None => "Not available with this provider.".to_owned(),
        CapLevel::Unverified => "Connect this provider to check what it supports.".to_owned(),
    }
}

pub(super) fn build_matrix_rows(
    snapshot: &StoreSnapshot,
    cache: &HashMap<String, Vec<v1::Capability>>,
) -> Vec<MatrixRowData> {
    let mut harnesses: Vec<&v1::Harness> = snapshot.harnesses.values().collect();
    harnesses.sort_by(|a, b| {
        let rank = |h: &v1::Harness| match h
            .connection
            .and_then(|c| v1::HarnessConnection::try_from(c).ok())
        {
            Some(v1::HarnessConnection::Connected) if h.adapter_key != "acp" => 0,
            Some(v1::HarnessConnection::Connected) => 1,
            Some(v1::HarnessConnection::Available) => 2,
            _ => 3,
        };
        let order = |k: &str| match k {
            "claude" => 0,
            "codex" => 1,
            "opencode" => 2,
            "antigravity" => 3,
            "local-v1" => 4,
            _ => 10,
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| order(&a.harness_key).cmp(&order(&b.harness_key)))
            .then_with(|| a.label.cmp(&b.label))
    });

    harnesses
        .into_iter()
        .map(|h| {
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
            let fallback_levels = fallback_capability_levels(&h.adapter_key, connected);
            let cached = cache.get(&h.harness_key);
            let caps: [MatrixCellData; 9] = std::array::from_fn(|idx| {
                let (col_key, _) = MATRIX_COLS[idx];
                if let Some(cap) = cached.and_then(|list| list.iter().find(|c| c.key == col_key)) {
                    let level = cap_level_from_row(cap, connected);
                    let reason = if cap.reason.is_empty()
                        || matches!(
                            cap.reason.as_str(),
                            "harness_not_connected"
                                | "acp_handshake_pending"
                                | "local_discovery_pending"
                        ) {
                        fallback_cell_reason(&h.adapter_key, col_key, level, connected)
                    } else {
                        cap.reason.clone()
                    };
                    MatrixCellData { level, reason }
                } else {
                    let level = fallback_levels[idx];
                    MatrixCellData {
                        level,
                        reason: fallback_cell_reason(&h.adapter_key, col_key, level, connected),
                    }
                }
            });
            MatrixRowData {
                harness_key: h.harness_key.clone(),
                label: h.label.clone(),
                group,
                caps,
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

/// Keeps what the host answered; a provider without an answer shows built-in values and is named in the notice.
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
                tracing::warn!(provider = %key, %error, "capabilities were not read; showing built-in values");
                unread.insert(key);
            }
        }
    }
    let mut st = ui_state().lock();
    st.capabilities_cache = cache;
    st.capabilities_unread = unread;
}

/// What to say when `rows` show built-in values because the host did not answer.
pub(super) fn built_in_notice(rows: &[MatrixRowData], unread: &HashSet<String>) -> Option<String> {
    let checked = |row: &&MatrixRowData| row.caps.iter().any(|c| c.level != CapLevel::Unverified);
    let shown: Vec<&MatrixRowData> = rows.iter().filter(checked).collect();
    let built_in: Vec<&str> = shown
        .iter()
        .filter(|row| unread.contains(&row.harness_key))
        .map(|row| row.label.as_str())
        .collect();
    match built_in.as_slice() {
        [] => None,
        all if all.len() == shown.len() => {
            Some("Could not read live capabilities. Showing Akort's built-in list.".to_owned())
        }
        some => Some(format!(
            "Could not read live capabilities for {}. Showing Akort's built-in list there.",
            some.join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::*;

    #[test]
    fn capability_matrix_has_nine_columns_including_low_memory_reasons() {
        assert_eq!(MATRIX_COLS.len(), 9);
        assert_eq!(MATRIX_COLS[8], ("low_memory", "Low memory"));

        let mut harnesses = BTreeMap::new();
        for (key, label, adapter) in [
            ("claude", "Claude", "claude"),
            ("codex", "Codex", "codex"),
            ("opencode", "OpenCode", "opencode"),
            ("antigravity", "Antigravity", "antigravity"),
            ("local-v1", "Local /v1", "local-v1"),
            ("lab-runner", "Lab runner", "acp"),
        ] {
            harnesses.insert(
                key.to_owned(),
                v1::Harness {
                    harness_key: key.to_owned(),
                    label: label.to_owned(),
                    adapter_key: adapter.to_owned(),
                    connection: Some(v1::HarnessConnection::Connected as i32),
                    ..Default::default()
                },
            );
        }
        let snap = StoreSnapshot {
            harnesses: Arc::new(harnesses),
            ..StoreSnapshot::default()
        };
        let rows = build_matrix_rows(&snap, &HashMap::new());
        let find = |k: &str| rows.iter().find(|r| r.harness_key == k).unwrap();

        assert_eq!(find("claude").caps[8].level, CapLevel::None);
        assert!(find("claude").caps[8].reason.contains("Bun/Node"));
        assert_eq!(find("codex").caps[8].level, CapLevel::Full);
        assert!(find("codex").caps[8].reason.contains("app-server"));
        assert_eq!(find("opencode").caps[8].level, CapLevel::Full);
        assert_eq!(find("antigravity").caps[8].level, CapLevel::Full);
        assert_eq!(find("local-v1").caps[8].level, CapLevel::Full);
        assert!(find("local-v1").caps[8].reason.contains("Rust HTTP"));
        assert_eq!(find("lab-runner").caps[8].level, CapLevel::Partial);
        assert!(find("lab-runner").caps[8].reason.contains("multiplex"));

        assert_eq!(
            CapLevel::from_proto(Some(v1::CapabilitySupport::Unknown as i32)),
            CapLevel::Unverified
        );
        assert_eq!(
            CapLevel::from_proto(Some(v1::CapabilitySupport::Unavailable as i32)),
            CapLevel::None
        );
        assert_eq!(CapLevel::None.cell_color(true), theme::INK);
        assert_eq!(CapLevel::Unverified.cell_color(true), theme::INK);

        let mut disconnected_harnesses = BTreeMap::new();
        disconnected_harnesses.insert(
            "cursor".to_owned(),
            v1::Harness {
                harness_key: "cursor".to_owned(),
                label: "Cursor".to_owned(),
                adapter_key: "cursor".to_owned(),
                connection: Some(v1::HarnessConnection::Available as i32),
                ..Default::default()
            },
        );
        let disconnected_snap = StoreSnapshot {
            harnesses: Arc::new(disconnected_harnesses),
            ..StoreSnapshot::default()
        };
        let disc_rows = build_matrix_rows(&disconnected_snap, &HashMap::new());
        assert_eq!(disc_rows[0].caps[0].level, CapLevel::Unverified);
        assert_eq!(disc_rows[0].caps[0].level.label(), "Not checked yet");

        let mut cached = HashMap::new();
        cached.insert(
            "cursor".to_owned(),
            vec![v1::Capability {
                key: "streaming".to_owned(),
                support: Some(v1::CapabilitySupport::Unavailable as i32),
                reason: "harness_not_connected".to_owned(),
                ..Default::default()
            }],
        );
        let disc_cached_rows = build_matrix_rows(&disconnected_snap, &cached);
        assert_eq!(disc_cached_rows[0].caps[0].level, CapLevel::Unverified);

        let mut acp_cached = HashMap::new();
        acp_cached.insert(
            "lab-runner".to_owned(),
            vec![v1::Capability {
                key: "images".to_owned(),
                support: Some(v1::CapabilitySupport::Unknown as i32),
                reason: String::new(),
                ..Default::default()
            }],
        );
        acp_cached.insert(
            "claude".to_owned(),
            vec![v1::Capability {
                key: "low_memory".to_owned(),
                support: Some(v1::CapabilitySupport::Unavailable as i32),
                reason: "Spawns one Bun/Node CLI process per active agent.".to_owned(),
                ..Default::default()
            }],
        );
        let conn_cached_rows = build_matrix_rows(&snap, &acp_cached);
        let find_cached = |k: &str| {
            conn_cached_rows
                .iter()
                .find(|r| r.harness_key == k)
                .unwrap()
        };
        assert_eq!(
            find_cached("lab-runner").caps[2].level,
            CapLevel::Unverified
        );
        assert_eq!(find_cached("claude").caps[8].level, CapLevel::None);
    }
}
