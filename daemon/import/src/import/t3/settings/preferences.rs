// SPDX-License-Identifier: AGPL-3.0-only
//! The default provider, model and effort.

use serde::Deserialize;
use serde_json::value::RawValue;

use super::json::{Pairs, is_null, pairs};
use super::plain::plain;
use crate::import::snapshots::MigrationPlan;

const EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

#[derive(Deserialize)]
struct ModelOption<'a> {
    id: String,
    #[serde(borrow)]
    value: Option<&'a RawValue>,
}

enum Setting {
    Absent,
    Broken,
    Text(String),
}

pub(super) fn read(top: &Pairs<'_>, plan: &mut MigrationPlan) {
    let (mut selection, mut options) = (Vec::new(), Vec::new());
    let mut options_broken = false;
    match single(top, "defaultModelSelection").map(|raw| raw.map(|raw| pairs(raw.get(), None))) {
        Ok(None) => {}
        Ok(Some(Ok(found))) => selection = found,
        Ok(Some(Err(_))) | Err(()) => dropped("defaultModelSelection"),
    }
    match single(&selection, "options").map(|raw| raw.map(model_options)) {
        Ok(None) => {}
        Ok(Some(Some(found))) => options = found,
        Ok(Some(None)) | Err(()) => options_broken = true,
    }

    let name = |text: &str| text.bytes().all(|b| b.is_ascii_graphic()) && plain(text);
    let mut prefs = plan.preferences.take().unwrap_or_default();
    prefs.default_provider = prefs.default_provider.or_else(|| {
        let places = [
            (&selection, "instanceId"),
            (&selection, "provider"),
            (top, "defaultProvider"),
        ];
        first(&places, "provider", name)
    });
    prefs.default_model = prefs.default_model.or_else(|| {
        first(
            &[(&selection, "model"), (top, "defaultModel")],
            "model",
            name,
        )
    });
    if options_broken {
        dropped("effort");
    } else {
        let places = [
            (&options, "reasoningEffort"),
            (&options, "effort"),
            (&options, "thought_level"),
            (&selection, "effort"),
            (top, "defaultEffort"),
        ];
        prefs.default_effort = prefs
            .default_effort
            .or_else(|| first(&places, "effort", |text| EFFORTS.contains(&text)));
    }
    plan.preferences = (!prefs.is_empty()).then_some(prefs);
}

/// `[{ "id": "effort", "value": "high" }]` or `{ "effort": "high" }`.
fn model_options(raw: &RawValue) -> Option<Pairs<'_>> {
    if !raw.get().starts_with('[') {
        return pairs(raw.get(), None).ok();
    }
    let list: Vec<ModelOption<'_>> = serde_json::from_str(raw.get()).ok()?;
    Some(
        list.into_iter()
            .filter_map(|option| Some((option.id, option.value?)))
            .collect(),
    )
}

/// The first setting that is present decides; a refused one is dropped, not replaced.
fn first(
    places: &[(&Pairs<'_>, &str)],
    field: &'static str,
    accepted: impl Fn(&str) -> bool,
) -> Option<String> {
    let found = places
        .iter()
        .map(|(source, key)| setting(source, key))
        .find(|setting| !matches!(setting, Setting::Absent))?;
    match found {
        Setting::Text(text) if accepted(&text) => Some(text),
        _ => {
            dropped(field);
            None
        }
    }
}

fn setting(source: &Pairs<'_>, key: &str) -> Setting {
    match single(source, key) {
        Ok(None) => Setting::Absent,
        Ok(Some(raw)) => match serde_json::from_str::<String>(raw.get()) {
            Ok(text) if text.trim().is_empty() => Setting::Absent,
            Ok(text) => Setting::Text(text),
            Err(_) => Setting::Broken,
        },
        Err(()) => Setting::Broken,
    }
}

/// The value of `key`, or an error when it occurs twice.
fn single<'a>(source: &Pairs<'a>, key: &str) -> Result<Option<&'a RawValue>, ()> {
    let mut found = source.iter().filter(|(name, _)| name == key);
    match (found.next(), found.next()) {
        (_, Some(_)) => Err(()),
        (Some((_, raw)), None) if !is_null(raw) => Ok(Some(*raw)),
        _ => Ok(None),
    }
}

fn dropped(field: &'static str) {
    tracing::warn!(reason = "umcode_preference_dropped", field);
}
