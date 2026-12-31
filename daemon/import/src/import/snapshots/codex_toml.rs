// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded `config.toml` parser for Codex CLI MCP servers and default preferences.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::mcp::MCP_FIELDS;
use super::types::MigrationPreferences;

type Servers = BTreeMap<String, Value>;

/// Bounded `[mcp_servers.<name>]` reader keeping only allowlisted fields (no env/headers/tokens).
#[cfg(test)]
pub(super) fn toml_mcp_servers(text: &str) -> Servers {
    parse_config_toml(text).0
}

pub(super) fn parse_config_toml(text: &str) -> (Servers, MigrationPreferences) {
    let mut servers = Servers::new();
    let mut prefs = MigrationPreferences::default();
    let mut in_section = false;
    let mut current: Option<String> = None;
    let mut pending = String::new();
    for line in text.lines() {
        let line = strip_comment(line);
        let line = line.trim();
        if !pending.is_empty() {
            pending.push(' ');
            pending.push_str(line);
            if !balanced(&pending) {
                continue;
            }
            let assignment = std::mem::take(&mut pending);
            assign(&mut servers, current.as_deref(), &assignment);
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_section = true;
            current = table(line)
                .filter(|keys| keys.len() == 2 && keys[0] == "mcp_servers")
                .map(|keys| {
                    servers
                        .entry(keys[1].clone())
                        .or_insert_with(|| Value::Object(Map::new()));
                    keys[1].clone()
                });
            continue;
        }
        if !in_section {
            assign_top_level_pref(&mut prefs, line);
            continue;
        }
        if current.is_some() && !balanced(line) {
            pending = line.to_owned();
            continue;
        }
        assign(&mut servers, current.as_deref(), line);
    }
    if prefs.default_model.is_some() || prefs.default_effort.is_some() {
        prefs.default_provider = Some("codex".into());
    }
    (servers, prefs)
}

fn assign_top_level_pref(prefs: &mut MigrationPreferences, line: &str) {
    let Some((key, value)) = line.split_once('=') else {
        return;
    };
    let Some(keys) = key_path(key.trim()) else {
        return;
    };
    let [key] = keys.as_slice() else {
        return;
    };
    if let Some(Value::String(val)) = toml_value(value.trim()) {
        let trimmed = val.trim();
        if trimmed.is_empty() {
            return;
        }
        match key.as_str() {
            "model" => prefs.default_model = Some(trimmed.to_owned()),
            "model_reasoning_effort" | "reasoning_effort" | "effort" => {
                prefs.default_effort = Some(trimmed.to_owned());
            }
            _ => {}
        }
    }
}

fn assign(servers: &mut Servers, current: Option<&str>, line: &str) {
    let Some(server) = current else {
        return;
    };
    let Some((key, value)) = line.split_once('=') else {
        return;
    };
    let Some(keys) = key_path(key.trim()) else {
        return;
    };
    let [key] = keys.as_slice() else {
        return;
    };
    if key == "enabled" {
        let trimmed = value.trim();
        if let (Some(flag), Some(Value::Object(def))) = (
            match trimmed {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
            servers.get_mut(server),
        ) {
            def.insert(key.clone(), Value::Bool(flag));
        }
        return;
    }
    if !MCP_FIELDS.contains(&key.as_str()) {
        return;
    }
    if let (Some(value), Some(Value::Object(def))) =
        (toml_value(value.trim()), servers.get_mut(server))
    {
        def.insert(key.clone(), value);
    }
}

fn table(line: &str) -> Option<Vec<String>> {
    if line.starts_with("[[") {
        return None;
    }
    key_path(line.strip_prefix('[')?.strip_suffix(']')?.trim())
}

fn key_path(raw: &str) -> Option<Vec<String>> {
    let mut keys = Vec::new();
    let mut rest = raw.trim();
    loop {
        let (key, after) = if let Some(quoted) = rest.strip_prefix('"') {
            let end = closing_quote(quoted, '"')?;
            (
                serde_json::from_str::<String>(&rest[..end + 2]).ok()?,
                &quoted[end + 1..],
            )
        } else if let Some(quoted) = rest.strip_prefix('\'') {
            let end = quoted.find('\'')?;
            (quoted[..end].to_owned(), &quoted[end + 1..])
        } else {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                .unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            (rest[..end].to_owned(), &rest[end..])
        };
        keys.push(key);
        let after = after.trim_start();
        if after.is_empty() {
            return Some(keys);
        }
        rest = after.strip_prefix('.')?.trim_start();
    }
}

fn closing_quote(body: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (index, c) in body.char_indices() {
        match c {
            '\\' if !escaped => escaped = true,
            c if c == quote && !escaped => return Some(index),
            _ => escaped = false,
        }
    }
    None
}

fn toml_value(raw: &str) -> Option<Value> {
    if let Some(body) = raw.strip_prefix('[') {
        let body = body.trim_end().strip_suffix(']')?;
        let mut items = Vec::new();
        let mut rest = body.trim();
        while !rest.is_empty() {
            let (item, after) = toml_string(rest)?;
            items.push(Value::from(item));
            rest = after.trim_start();
            rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
        }
        return Some(Value::Array(items));
    }
    let (text, after) = toml_string(raw)?;
    after.trim().is_empty().then(|| Value::from(text))
}

fn toml_string(raw: &str) -> Option<(String, &str)> {
    if let Some(body) = raw.strip_prefix('"') {
        let end = closing_quote(body, '"')?;
        let text = serde_json::from_str::<String>(&raw[..end + 2]).ok()?;
        Some((text, &body[end + 1..]))
    } else {
        let body = raw.strip_prefix('\'')?;
        let end = body.find('\'')?;
        Some((body[..end].to_owned(), &body[end + 1..]))
    }
}

fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, c) in line.char_indices() {
        match (quote, c) {
            (Some('"'), '\\') if !escaped => {
                escaped = true;
                continue;
            }
            (Some(q), c) if c == q && !escaped => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None, '#') => return &line[..index],
            _ => {}
        }
        escaped = false;
    }
    line
}

fn balanced(text: &str) -> bool {
    let mut depth = 0i64;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in text.chars() {
        match (quote, c) {
            (Some('"'), '\\') if !escaped => {
                escaped = true;
                continue;
            }
            (Some(q), c) if c == q && !escaped => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None, '[') => depth += 1,
            (None, ']') => depth -= 1,
            _ => {}
        }
        escaped = false;
    }
    depth <= 0
}
