// SPDX-License-Identifier: AGPL-3.0-only
//! One MCP server definition: decoded on its own, then proven plain as a whole or refused.

use std::collections::{BTreeMap, HashSet};

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::json;
use serde_json::value::RawValue;

use super::args::{plain_args, plain_command};
use super::json::pairs;
use super::plain::{plain_url, plain_variable};
use crate::import::snapshots::{
    MAX_DETAIL_BYTES, MigrationMcpServer, MigrationMcpTransport, clip_clean, parse_mcp_server,
};
use crate::mcp::pool::{ConfigValue, ExternalMcpTransport, validate_transport};

/// Holds unchecked text, so it has no `Debug` and never leaves this module.
#[derive(Deserialize)]
struct Definition<'a> {
    enabled: Option<bool>,
    disabled: Option<bool>,
    #[serde(rename = "type")]
    kind: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
    url: Option<String>,
    #[serde(rename = "serverUrl")]
    server_url: Option<String>,
    cwd: Option<IgnoredAny>,
    #[serde(borrow)]
    env: Option<&'a RawValue>,
    headers: Option<IgnoredAny>,
    oauth: Option<IgnoredAny>,
    #[serde(borrow)]
    transport: Option<&'a RawValue>,
}

impl Definition<'_> {
    fn has_own_transport(&self) -> bool {
        self.kind.is_some()
            || self.command.is_some()
            || self.args.is_some()
            || self.url.is_some()
            || self.server_url.is_some()
            || self.cwd.is_some()
            || self.env.is_some()
            || self.headers.is_some()
            || self.oauth.is_some()
    }
}

#[derive(Deserialize)]
struct Variable {
    name: String,
    value: Option<String>,
    sensitive: Option<bool>,
    #[serde(rename = "valueRedacted")]
    value_redacted: Option<bool>,
    #[serde(rename = "storedAs")]
    stored_as: Option<IgnoredAny>,
}

/// Holds proven values only.
#[derive(PartialEq)]
pub(super) struct Checked {
    pub(super) enabled: Option<bool>,
    transport: MigrationMcpTransport,
    variables_left_out: usize,
    headers_left_out: bool,
    sign_in_left_out: bool,
}

pub(super) enum Outcome {
    Plain(Checked),
    /// Switches an inherited server on or off and defines nothing.
    ToggleOnly,
    Refused,
}

/// True when both define the same transport in the same text, so a refused one counts once.
pub(super) fn same_transport(a: &RawValue, b: &RawValue) -> bool {
    let transport = |raw: &RawValue| {
        serde_json::from_str::<Definition<'_>>(raw.get())
            .ok()
            .and_then(|def| def.transport.map(|t| t.get().to_owned()))
    };
    transport(a).is_some_and(|a| transport(b).is_some_and(|b| a == b))
}

pub(super) fn check(def: &RawValue) -> Outcome {
    let Ok(outer) = serde_json::from_str::<Definition<'_>>(def.get()) else {
        return Outcome::Refused;
    };
    if outer.transport.is_none() && !outer.has_own_transport() {
        return Outcome::ToggleOnly;
    }
    check_transport(outer).map_or(Outcome::Refused, Outcome::Plain)
}

fn check_transport(outer: Definition<'_>) -> Option<Checked> {
    let enabled = match (outer.enabled, outer.disabled) {
        (Some(_), Some(_)) => return None,
        (enabled, disabled) => enabled.or(disabled.map(|off| !off)),
    };
    let def = match outer.transport {
        Some(_) if outer.has_own_transport() => return None,
        Some(raw) => {
            let inner: Definition<'_> = serde_json::from_str(raw.get()).ok()?;
            if inner.transport.is_some() || inner.enabled.is_some() || inner.disabled.is_some() {
                return None;
            }
            inner
        }
        None => outer,
    };
    if def.cwd.is_some() {
        return None;
    }
    let kind = def.kind.as_deref();
    let url = match (def.url, def.server_url) {
        (Some(_), Some(_)) => return None,
        (url, server_url) => url.or(server_url),
    };
    let mut variables_left_out = 0;
    let transport = match (def.command, url) {
        (Some(command), None) => {
            if kind.is_some_and(|kind| kind != "stdio")
                || def.headers.is_some()
                || def.oauth.is_some()
            {
                return None;
            }
            let args = def.args.unwrap_or_default();
            if !(plain_command(&command) && plain_args(&command, &args)) {
                return None;
            }
            let safe_env = match def.env {
                Some(env) => variables(env, &mut variables_left_out)?,
                None => BTreeMap::new(),
            };
            MigrationMcpTransport::Stdio {
                command,
                args,
                cwd: None,
                safe_env,
            }
        }
        (None, Some(url)) => {
            let known = kind.is_none_or(|kind| {
                matches!(kind, "http" | "sse" | "streamable_http" | "streamable-http")
            });
            if !known || def.args.is_some() || def.env.is_some() || !plain_url(&url) {
                return None;
            }
            MigrationMcpTransport::Http { url }
        }
        _ => return None,
    };
    let checked = Checked {
        enabled,
        transport,
        variables_left_out,
        headers_left_out: def.headers.is_some(),
        sign_in_left_out: def.oauth.is_some(),
    };
    validate_transport(&checked.external()).ok()?;
    Some(checked)
}

fn variables(env: &RawValue, left_out: &mut usize) -> Option<BTreeMap<String, String>> {
    let text = env.get();
    let list: Vec<Variable> = if text.starts_with('[') {
        serde_json::from_str(text).ok()?
    } else {
        let mut list = Vec::new();
        for (name, raw) in pairs(text, None).ok()? {
            list.push(Variable {
                name,
                value: Some(serde_json::from_str(raw.get()).ok()?),
                sensitive: None,
                value_redacted: None,
                stored_as: None,
            });
        }
        list
    };
    let mut seen = HashSet::new();
    if !list
        .iter()
        .all(|variable| seen.insert(variable.name.as_str()))
    {
        return None;
    }
    let mut kept = BTreeMap::new();
    for variable in &list {
        let secret = variable.sensitive == Some(true)
            || variable.value_redacted == Some(true)
            || variable.stored_as.is_some();
        match &variable.value {
            Some(value) if !secret && plain_variable(&variable.name, value) => {
                kept.insert(variable.name.clone(), value.clone());
            }
            _ => *left_out += 1,
        }
    }
    Some(kept)
}

impl Checked {
    /// Equal stored configuration with nothing left out that could tell the two apart.
    pub(super) fn stores_the_same(&self, other: &Self) -> bool {
        let complete =
            self.variables_left_out == 0 && !self.headers_left_out && !self.sign_in_left_out;
        let enabled = other.enabled;
        complete
            && Self {
                enabled,
                ..self.copy()
            } == *other
    }

    fn copy(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            ..*self
        }
    }

    /// What the commit would store.
    fn external(&self) -> ExternalMcpTransport {
        match &self.transport {
            MigrationMcpTransport::Stdio {
                command,
                args,
                safe_env,
                ..
            } => ExternalMcpTransport::Stdio {
                command: command.clone(),
                args: args.iter().cloned().map(ConfigValue::Plain).collect(),
                env: safe_env
                    .iter()
                    .map(|(name, value)| (name.clone(), ConfigValue::Plain(value.clone())))
                    .collect(),
            },
            MigrationMcpTransport::Http { url } => ExternalMcpTransport::StreamableHttp {
                url: url.clone(),
                headers: BTreeMap::new(),
            },
        }
    }

    /// Runs the shared parser on the proven values; any change it makes refuses the server.
    pub(super) fn build(
        &self,
        source_path: String,
        key: String,
        inherited: Option<bool>,
    ) -> Option<MigrationMcpServer> {
        let enabled = self.enabled.or(inherited).unwrap_or(true);
        let def = match &self.transport {
            MigrationMcpTransport::Stdio {
                command,
                args,
                safe_env,
                ..
            } => json!({"enabled": enabled, "command": command, "args": args, "env": safe_env}),
            MigrationMcpTransport::Http { url } => json!({"enabled": enabled, "url": url}),
        };
        let mut server = parse_mcp_server(source_path, key, &def)?;
        if server.transport != self.transport {
            return None;
        }
        let mut notes = Vec::new();
        match self.variables_left_out {
            0 => {}
            1 => notes.push("1 variable not imported".to_owned()),
            n => notes.push(format!("{n} variables not imported")),
        }
        if self.headers_left_out {
            notes.push("headers not imported".to_owned());
        }
        if self.sign_in_left_out {
            notes.push("sign-in not imported".to_owned());
        }
        if !notes.is_empty() {
            notes.push(server.detail);
            server.detail = clip_clean(&notes.join(" · "), MAX_DETAIL_BYTES);
        }
        Some(server)
    }
}
