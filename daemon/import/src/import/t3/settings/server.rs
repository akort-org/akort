// SPDX-License-Identifier: AGPL-3.0-only
//! One MCP server definition: decoded on its own, then proven plain as a whole or refused.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::json;
use serde_json::value::RawValue;

use super::args::{plain_args, plain_command};
use super::json::{is_string, pairs, text};
use super::plain::plain_url;
use super::variables::{is_listed, plain_variable};
use crate::import::snapshots::{
    MAX_DETAIL_BYTES, MigrationMcpServer, MigrationMcpTransport, clip_clean, parse_mcp_server,
};
use crate::mcp::pool::{ConfigValue, ExternalMcpTransport, validate_transport};

/// Every text stays an undecoded slice of the file until a check has accepted it.
#[derive(Deserialize)]
struct Definition<'a> {
    enabled: Option<bool>,
    disabled: Option<bool>,
    #[serde(borrow, rename = "type")]
    kind: Option<&'a RawValue>,
    #[serde(borrow)]
    command: Option<&'a RawValue>,
    #[serde(borrow)]
    args: Option<Vec<&'a RawValue>>,
    #[serde(borrow)]
    url: Option<&'a RawValue>,
    #[serde(borrow, rename = "serverUrl")]
    server_url: Option<&'a RawValue>,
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

    fn is_contradictory(&self) -> bool {
        (self.enabled.is_some() && self.disabled.is_some())
            || (self.transport.is_some() && self.has_own_transport())
    }
}

#[derive(Deserialize)]
struct Variable<'a> {
    #[serde(borrow)]
    name: &'a RawValue,
    #[serde(borrow)]
    value: Option<&'a RawValue>,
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

/// True when both define nothing but the same transport in the same text, so a refused one counts once.
pub(super) fn same_transport(a: &RawValue, b: &RawValue) -> bool {
    transport_text(a).is_some_and(|a| transport_text(b) == Some(a))
}

fn transport_text(raw: &RawValue) -> Option<&str> {
    let def: Definition<'_> = serde_json::from_str(raw.get()).ok()?;
    (!def.is_contradictory())
        .then_some(def.transport)?
        .map(RawValue::get)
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
    if outer.is_contradictory() {
        return None;
    }
    let enabled = outer.enabled.or(outer.disabled.map(|off| !off));
    let def = match outer.transport {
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
    let kind = match def.kind {
        Some(raw) => Some(text(raw)?),
        None => None,
    };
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
            let command = text(command)?;
            let args: Vec<&str> = def
                .args
                .iter()
                .flatten()
                .map(|raw| text(raw))
                .collect::<Option<_>>()?;
            if !(plain_command(command) && plain_args(command, &args)) {
                return None;
            }
            let safe_env = match def.env {
                Some(env) => variables(env, &mut variables_left_out)?,
                None => BTreeMap::new(),
            };
            MigrationMcpTransport::Stdio {
                command: command.to_owned(),
                args: args.into_iter().map(str::to_owned).collect(),
                cwd: None,
                safe_env,
            }
        }
        (None, Some(url)) => {
            let known = kind.is_none_or(|kind| {
                matches!(kind, "http" | "sse" | "streamable_http" | "streamable-http")
            });
            if !known || def.args.is_some() || def.env.is_some() {
                return None;
            }
            let url = text(url).filter(|url| plain_url(url))?;
            MigrationMcpTransport::Http {
                url: url.to_owned(),
            }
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

/// `None` refuses the server: a wrong type, a repeated name or a name that cannot be compared.
fn variables<'a>(env: &'a RawValue, left_out: &mut usize) -> Option<BTreeMap<String, String>> {
    let mut kept = BTreeMap::new();
    let mut seen = HashSet::new();
    let mut add = |name: Cow<'a, str>, value: Option<&RawValue>, secret: bool| {
        if !value.is_none_or(is_string) {
            return None;
        }
        // The value of a secret or unlisted variable is not even looked at.
        let value = value
            .filter(|_| !secret && is_listed(&name))
            .and_then(text)
            .filter(|value| plain_variable(&name, value));
        match value {
            Some(value) => {
                kept.insert(name.clone().into_owned(), value.to_owned());
            }
            None => *left_out += 1,
        }
        seen.insert(name).then_some(())
    };
    let source = env.get();
    if source.starts_with('[') {
        for variable in serde_json::from_str::<Vec<Variable<'_>>>(source).ok()? {
            let secret = variable.sensitive == Some(true)
                || variable.value_redacted == Some(true)
                || variable.stored_as.is_some();
            add(Cow::Borrowed(text(variable.name)?), variable.value, secret)?;
        }
    } else {
        for (name, value) in pairs(source, None).ok()? {
            add(name?, Some(value), false)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transport_is_compared_as_a_slice_of_the_source() {
        let def = |text: &str| RawValue::from_string(text.to_owned()).unwrap();
        let a = def(r#"{"transport": {"command": "x", "env": {"A": "\ud800"}}}"#);
        let inside = |text: &str| a.get().as_bytes().as_ptr_range().contains(&text.as_ptr());
        assert!(transport_text(&a).is_some_and(inside));
        let b = def(r#"{"enabled": false, "transport": {"command": "x", "env": {"A": "\ud800"}}}"#);
        assert!(same_transport(&a, &b));
        let c = def(r#"{"transport": {"command": "x", "env": {"A": "b"}}}"#);
        assert!(!same_transport(&a, &c));
        let none = def("{}");
        assert!(!same_transport(&none, &none));
    }
}
