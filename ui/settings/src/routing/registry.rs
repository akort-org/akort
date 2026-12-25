//! Other providers: custom agents, local models and what is not connected or turned off.

use super::accounts_model::{ProviderRows, now_unix_secs, table_rows};
use super::*;
use crate::settings::parts::page_title;
use akort_ui_kit::components::Tone;
use akort_ui_kit::form::section;
use akort_ui_session::providers::{descriptor, hooks};

fn verified_pill(harness: &v1::Harness) -> Div {
    let (label, tone) = if harness.handshake_verified {
        ("Verified", Tone::Positive)
    } else {
        ("Not verified", Tone::Neutral)
    };
    components::state_pill(label, tone.fg(), tone.fill())
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The registry's providers beyond the accounts table; local models are in both.
pub(super) struct OtherProviders<'a> {
    custom: Vec<&'a v1::Harness>,
    local: Vec<&'a v1::Harness>,
    not_connected: Vec<&'a v1::Harness>,
    off: Vec<&'a v1::Harness>,
}

impl<'a> OtherProviders<'a> {
    pub(super) fn of(snapshot: &'a StoreSnapshot, table: &[ProviderRows]) -> Self {
        let with = |wanted: &[MatrixFilter]| -> Vec<&'a v1::Harness> {
            build_matrix_rows(snapshot, &HashMap::new())
                .iter()
                .filter(|row| wanted.contains(&row.group))
                .filter_map(|row| snapshot.harnesses.get(&row.harness_key))
                .collect()
        };
        let mut local = with(&[MatrixFilter::Connected]);
        local.retain(|h| descriptor(snapshot, &h.harness_key).is_some_and(|d| hooks(d).endpoint));
        let mut not_connected = with(&[MatrixFilter::Available]);
        not_connected.retain(|h| table.iter().all(|row| row.key != h.harness_key));
        Self {
            custom: with(&[MatrixFilter::CustomAcp]),
            local,
            not_connected,
            off: with(&[MatrixFilter::Disabled]),
        }
    }

    fn is_empty(&self) -> bool {
        [&self.custom, &self.local, &self.not_connected, &self.off]
            .into_iter()
            .all(Vec::is_empty)
    }

    /// "2 custom agents connected, 9 not connected, 1 turned off."
    pub(super) fn summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.custom.is_empty() {
            let agents = plural(self.custom.len() as u64, "custom agent", "custom agents");
            parts.push(format!("{agents} connected"));
        }
        for (list, state) in [
            (&self.not_connected, "not connected"),
            (&self.off, "turned off"),
        ] {
            if !list.is_empty() {
                parts.push(format!("{} {state}", list.len()));
            }
        }
        match (parts.is_empty(), self.local.is_empty()) {
            (false, _) => format!("{}.", parts.join(", ")),
            (true, false) => "Local models on this machine.".to_owned(),
            (true, true) => "No other providers on this machine.".to_owned(),
        }
    }
}

fn counts(harness: &v1::Harness) -> Vec<String> {
    let mut parts = Vec::new();
    if harness.model_count > 0 {
        parts.push(plural(harness.model_count, "model", "models"));
    }
    if harness.account_count > 0 {
        parts.push(plural(harness.account_count, "account", "accounts"));
    }
    parts
}

fn provider_row(
    harness: &v1::Harness,
    detail: Option<String>,
    control: Div,
    bump: f32,
) -> AnyElement {
    let selector = format!("other-provider-{}", harness.harness_key);
    setting_row(harness.label.clone(), detail.map(Into::into), control, bump)
        .debug_selector(move || selector)
        .into_any_element()
}

fn group(
    title: &'static str,
    harnesses: &[&v1::Harness],
    row: impl Fn(&v1::Harness) -> AnyElement,
) -> Option<Div> {
    (!harnesses.is_empty()).then(|| section(title, rows_card(harnesses.iter().map(|h| row(h)))))
}

/// Copy for a registry with nothing to list: unknown, all connected and all turned off differ.
pub(super) fn nothing_to_connect(snapshot: &StoreSnapshot) -> (&'static str, String) {
    let connected = providers::provider_groups(snapshot).connected.len() as u64;
    if snapshot.harnesses.is_empty() {
        (
            "No providers registered",
            "Providers known to this machine appear here. You can already add an account under Accounts."
                .to_owned(),
        )
    } else if connected > 0 {
        (
            "No other providers to connect",
            format!(
                "{} already connected. Manage {} under Accounts.",
                plural(connected, "provider is", "providers are"),
                if connected == 1 { "it" } else { "them" }
            ),
        )
    } else {
        (
            "Every provider is turned off",
            "The providers this machine knows are turned off, so there is nothing to connect."
                .to_owned(),
        )
    }
}

pub(crate) fn render_other_providers(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let snapshot = &session.snapshot;
    let table = table_rows(snapshot, now_unix_secs(session, cx));
    let others = OtherProviders::of(snapshot, &table);
    let content = col().gap(px(24.0)).child(page_title(
        "Other providers",
        Some("Agents and local models this machine knows besides your accounts.".into()),
        None,
        bump,
    ));
    if others.is_empty() {
        let (title, body) = nothing_to_connect(snapshot);
        return content.child(
            components::card()
                .debug_selector(|| "other-providers-empty".to_owned())
                .child(components::empty_state("blocks", title, body)),
        );
    }
    let state = |text: &'static str| components::metadata(theme::size::CHROME_SMALL + bump, text);
    let plain = |text: &'static str| {
        move |h: &v1::Harness| {
            let detail = counts(h);
            let detail = (!detail.is_empty()).then(|| detail.join(", "));
            provider_row(h, detail, state(text), bump)
        }
    };
    content
        .children(group("CUSTOM AGENTS", &others.custom, |h| {
            let permissions = if h.permission_reviewed {
                "Permissions reviewed"
            } else {
                "Permissions not reviewed yet"
            };
            let mut detail = vec![permissions.to_owned()];
            detail.extend(counts(h));
            provider_row(h, Some(detail.join(", ")), verified_pill(h), bump)
        }))
        .children(group("LOCAL MODELS", &others.local, |h| {
            let detail = "Works with llama-server, vLLM, SGLang, MLX, LM Studio and Ollama. No cloud sign-in.";
            provider_row(h, Some(detail.to_owned()), verified_pill(h), bump)
        }))
        .children(group("NOT CONNECTED", &others.not_connected, plain("Not connected")))
        .children(group("TURNED OFF", &others.off, plain("Turned off")))
}

#[cfg(test)]
mod tests {
    use super::matrix_data::tests::{harness, provider, snapshot};
    use super::*;

    #[test]
    fn registry_local_models_are_the_providers_with_an_endpoint() {
        let mut endpoint = provider("house_gpu", &[]);
        endpoint.hooks = Some(v1::ProviderHooks {
            endpoint: true,
            ..Default::default()
        });
        let snapshot = snapshot(
            vec![harness("house_gpu", "house"), harness("cloudy", "cloudy")],
            vec![endpoint, provider("cloudy", &[])],
        );
        let others = OtherProviders::of(&snapshot, &[]);
        let local: Vec<_> = others
            .local
            .iter()
            .map(|h| h.harness_key.as_str())
            .collect();
        assert_eq!(local, ["house_gpu"]);
        assert_eq!(others.summary(), "Local models on this machine.");
    }
}
