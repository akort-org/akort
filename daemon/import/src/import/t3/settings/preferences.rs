// SPDX-License-Identifier: AGPL-3.0-only
//! The default provider, model and effort.

use std::borrow::Cow;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::json::{Pairs, is_null, is_repeated, pairs, text};
use super::plain::plain;
use crate::import::snapshots::MigrationPlan;

const EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
const SELECTION_KEYS: [&str; 5] = ["instanceId", "provider", "model", "options", "effort"];
const OPTION_KEYS: [&str; 3] = ["reasoningEffort", "effort", "thought_level"];

#[derive(Deserialize)]
struct ModelOption<'a> {
    #[serde(borrow)]
    id: &'a RawValue,
    #[serde(borrow)]
    value: Option<&'a RawValue>,
}

pub(super) fn read(top: &Pairs<'_>, plan: &mut MigrationPlan) {
    let (mut selection, mut options) = (Vec::new(), Vec::new());
    let mut options_broken = false;
    match single(top, "defaultModelSelection")
        .map(|raw| raw.map(|raw| pairs(raw.get(), Some(&SELECTION_KEYS))))
    {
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

/// `[{ "id": "effort", "value": "high" }]` or `{ "effort": "high" }`; `None` when it has another shape.
fn model_options(raw: &RawValue) -> Option<Pairs<'_>> {
    if !raw.get().starts_with('[') {
        return pairs(raw.get(), Some(&OPTION_KEYS)).ok();
    }
    let mut options = Vec::new();
    for option in serde_json::from_str::<Vec<ModelOption<'_>>>(raw.get()).ok()? {
        let id = text(option.id)?;
        if let Some(known) = OPTION_KEYS.iter().find(|known| **known == id) {
            let value = option.value.unwrap_or(RawValue::NULL);
            options.push((Some(Cow::Borrowed(*known)), value));
        }
    }
    Some(options)
}

/// The first setting that is present decides; a refused one is dropped, not replaced.
fn first(
    places: &[(&Pairs<'_>, &str)],
    field: &'static str,
    accepted: impl Fn(&str) -> bool,
) -> Option<String> {
    for (source, key) in places {
        let value = match single(source, key) {
            Ok(None) => continue,
            Ok(Some(raw)) => text(raw),
            Err(()) => None,
        };
        if value.is_some_and(|value| value.trim().is_empty()) {
            continue;
        }
        let value = value.filter(|value| accepted(value));
        if value.is_none() {
            dropped(field);
        }
        return value.map(str::to_owned);
    }
    None
}

/// The value of `key`, or an error when it occurs twice.
fn single<'a>(source: &Pairs<'a>, key: &str) -> Result<Option<&'a RawValue>, ()> {
    if is_repeated(source, key) {
        return Err(());
    }
    Ok(source
        .iter()
        .find(|(name, raw)| name.as_deref() == Some(key) && !is_null(raw))
        .map(|(_, raw)| *raw))
}

fn dropped(field: &'static str) {
    tracing::warn!(reason = "umcode_preference_dropped", field);
}
