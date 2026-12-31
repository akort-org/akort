//! The reasoning efforts a route can ask for: those its model publishes on the route's own host.

use akort_client::StoreSnapshot;

use crate::v1;

pub const DEFAULT_LABEL: &str = "Default";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffortChoice {
    /// `None` leaves the effort to the model.
    pub key: Option<String>,
    pub label: String,
    /// False for a chosen value that the route's model does not publish.
    pub is_supported: bool,
}

impl EffortChoice {
    fn default_effort() -> Self {
        Self {
            key: None,
            label: DEFAULT_LABEL.to_owned(),
            is_supported: true,
        }
    }
}

/// "Default" and what the model publishes on that host, or nothing when it publishes none.
pub fn choices(
    snapshot: &StoreSnapshot,
    harness_key: &str,
    model_key: &str,
    host_environment_id: &str,
) -> Vec<EffortChoice> {
    let mut choices = Vec::new();
    for key in published(snapshot, harness_key, model_key, host_environment_id) {
        if choices.is_empty() {
            choices.push(EffortChoice::default_effort());
        }
        choices.push(EffortChoice {
            key: Some(key.clone()),
            label: label(key),
            is_supported: true,
        });
    }
    choices
}

/// As [`choices`] for `route`; a `selected` effort that is not among them comes last and is marked.
pub fn choices_for(
    snapshot: &StoreSnapshot,
    route: Option<&v1::RouteTarget>,
    selected: Option<&str>,
) -> Vec<EffortChoice> {
    let mut choices = route.map_or_else(Vec::new, |route| {
        choices(
            snapshot,
            &route.harness_key,
            &route.model_key,
            &route.environment_id,
        )
    });
    let selected = selected.filter(|key| !key.is_empty());
    if let Some(key) = selected.filter(|key| !is_listed(&choices, key)) {
        if choices.is_empty() {
            choices.push(EffortChoice::default_effort());
        }
        choices.push(EffortChoice {
            key: Some(key.to_owned()),
            label: format!("{} (not supported)", label(key)),
            is_supported: false,
        });
    }
    choices
}

/// The one of `choices` that is `selected`; `None` when no control is drawn.
pub fn selected_choice<'a>(
    choices: &'a [EffortChoice],
    selected: Option<&str>,
) -> Option<&'a EffortChoice> {
    let selected = selected.filter(|key| !key.is_empty());
    choices
        .iter()
        .find(|choice| choice.key.as_deref() == selected)
}

/// The supported choice after `selected`, back to "Default" at the end and from an unsupported one.
pub fn next_choice(choices: &[EffortChoice], selected: Option<&str>) -> Option<String> {
    let at = choices
        .iter()
        .position(|choice| choice.key.as_deref() == selected)?;
    choices
        .get(at + 1)
        .filter(|next| next.is_supported)
        .and_then(|next| next.key.clone())
}

/// Why `route` cannot be used with its effort; `None` when it can.
pub fn refusal(snapshot: &StoreSnapshot, route: &v1::RouteTarget) -> Option<String> {
    let key = route.effort_key.as_deref()?;
    let choices = choices_for(snapshot, Some(route), Some(key));
    let chosen = selected_choice(&choices, Some(key)).filter(|choice| !choice.is_supported)?;
    chosen.key.as_deref().map(|key| {
        format!(
            "This model does not support {} effort here. Choose another effort first.",
            label(key)
        )
    })
}

fn is_listed(choices: &[EffortChoice], key: &str) -> bool {
    choices
        .iter()
        .any(|choice| choice.key.as_deref() == Some(key))
}

fn published<'a>(
    snapshot: &'a StoreSnapshot,
    harness_key: &str,
    model_key: &str,
    host_environment_id: &str,
) -> impl Iterator<Item = &'a String> + use<'a> {
    let host = if host_environment_id.is_empty() {
        snapshot.environment_id.as_str()
    } else {
        host_environment_id
    };
    let is_model = |row: &&v1::Model| row.harness_key == harness_key && row.model_key == model_key;
    let on = |host: &str| {
        let mut rows = snapshot.models.values().filter(is_model);
        rows.find(|row| row.host_environment_id == host)
    };
    // As the daemon does, a row without a host stands in for any host that has none of its own.
    let row = on(host).or_else(|| on(""));
    row.into_iter()
        .flat_map(|row| row.effort_keys.iter())
        .filter(|key| !key.trim().is_empty())
}

fn label(key: &str) -> String {
    let mut chars = key.trim().chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

#[cfg(test)]
mod tests;
