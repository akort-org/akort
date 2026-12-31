// SPDX-License-Identifier: AGPL-3.0-only
//! MCP server config parsing and URL, argument, and environment redaction.

use std::collections::BTreeMap;

use serde_json::Value;

use super::super::source::{is_sensitive_key_name, scrub_session_text};
use super::title::clip_clean;
use super::types::{MigrationMcpServer, MigrationMcpTransport};
use super::{MAX_DETAIL_BYTES, REDACTED};

pub(super) const MCP_FIELDS: [&str; 5] = ["command", "args", "url", "type", "transport"];

fn redact_flag_values(args: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(args.len());
    let mut redact_next = false;
    for arg in args.iter().filter_map(Value::as_str) {
        if redact_next {
            out.push(Value::from(REDACTED));
            redact_next = false;
            continue;
        }
        redact_next = arg.starts_with('-') && !arg.contains('=') && is_sensitive_key_name(arg);
        out.push(Value::from(arg));
    }
    out
}

fn scrub_http_url_for_transport(raw: &str) -> String {
    let scrubbed = scrub_session_text(raw);
    if scrubbed.fully_scrubbed {
        scrubbed.text
    } else {
        REDACTED.to_owned()
    }
}

fn sanitize_http_url_for_detail(raw: &str) -> String {
    let without_frag = raw.split_once('#').map_or(raw, |(head, _)| head);
    let without_query = without_frag
        .split_once('?')
        .map_or(without_frag, |(head, _)| head);
    let stripped = if let Some(scheme_pos) = without_query.find("://") {
        let after_scheme = scheme_pos + 3;
        let rest = &without_query[after_scheme..];
        let auth_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some(at) = authority.rfind('@') {
            format!(
                "{}{}{}",
                &without_query[..after_scheme],
                &authority[at + 1..],
                &rest[auth_end..]
            )
        } else {
            without_query.to_owned()
        }
    } else {
        let auth_end = without_query.find('/').unwrap_or(without_query.len());
        let authority = &without_query[..auth_end];
        if let Some(at) = authority.rfind('@') {
            format!("{}{}", &authority[at + 1..], &without_query[auth_end..])
        } else {
            without_query.to_owned()
        }
    };
    let scrubbed = scrub_session_text(&stripped);
    if scrubbed.fully_scrubbed {
        scrubbed.text
    } else {
        REDACTED.to_owned()
    }
}

fn scrub_mcp_args(args: Option<&Value>) -> Vec<String> {
    let Some(items) = args.and_then(Value::as_array) else {
        return Vec::new();
    };
    redact_flag_values(items)
        .into_iter()
        .filter_map(|v| {
            v.as_str().map(|s| {
                let scrubbed = scrub_session_text(s);
                if scrubbed.fully_scrubbed {
                    scrubbed.text
                } else {
                    REDACTED.to_owned()
                }
            })
        })
        .collect()
}

fn is_safe_stdio_env_key(key: &str) -> bool {
    matches!(
        key,
        "PATH" | "HOME" | "LANG" | "TZ" | "RUST_LOG" | "NODE_ENV" | "NO_COLOR"
    ) || key.starts_with("LC_")
}

fn is_clean_safe_env_value(val: &str) -> bool {
    let scrubbed = scrub_session_text(val);
    scrubbed.fully_scrubbed && scrubbed.text == val
}

fn extract_safe_stdio_env(env: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(env) = env else {
        return out;
    };
    match env {
        Value::Object(map) => {
            for (k, v) in map {
                if let Some(val) = v.as_str()
                    && is_safe_stdio_env_key(k)
                    && !val.is_empty()
                    && is_clean_safe_env_value(val)
                {
                    out.insert(k.clone(), val.to_owned());
                }
            }
        }
        Value::Array(vars) => {
            for entry in vars {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                if obj.get("sensitive").and_then(Value::as_bool) == Some(true)
                    || obj.get("valueRedacted").and_then(Value::as_bool) == Some(true)
                {
                    continue;
                }
                if let (Some(name), Some(val)) = (
                    obj.get("name").and_then(Value::as_str),
                    obj.get("value").and_then(Value::as_str),
                ) && is_safe_stdio_env_key(name)
                    && !val.is_empty()
                    && is_clean_safe_env_value(val)
                {
                    out.insert(name.to_owned(), val.to_owned());
                }
            }
        }
        _ => {}
    }
    out
}

pub(in crate::import) fn parse_mcp_server(
    source_path: String,
    server_key: String,
    def: &Value,
) -> Option<MigrationMcpServer> {
    let obj = def.as_object()?;
    let disabled = obj.get("disabled").and_then(Value::as_bool) == Some(true);
    let enabled_in_source = obj
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(!disabled);

    let transport_obj = obj.get("transport").and_then(Value::as_object);
    let transport = if let Some(t) = transport_obj {
        let kind = t
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase);
        if kind.as_deref() == Some("stdio") || (kind.is_none() && t.get("command").is_some()) {
            let command = t.get("command").and_then(Value::as_str)?.trim();
            if command.is_empty() {
                return None;
            }
            MigrationMcpTransport::Stdio {
                command: command.to_owned(),
                args: scrub_mcp_args(t.get("args")),
                safe_env: extract_safe_stdio_env(t.get("env")),
            }
        } else if matches!(
            kind.as_deref(),
            Some("http" | "sse" | "streamable_http" | "streamable-http")
        ) || t.get("url").is_some()
        {
            let url = t.get("url").and_then(Value::as_str)?.trim();
            if url.is_empty() {
                return None;
            }
            MigrationMcpTransport::Http {
                url: scrub_http_url_for_transport(url),
            }
        } else {
            return None;
        }
    } else if let Some(command) = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        MigrationMcpTransport::Stdio {
            command: command.to_owned(),
            args: scrub_mcp_args(obj.get("args")),
            safe_env: extract_safe_stdio_env(obj.get("env")),
        }
    } else {
        let url = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        MigrationMcpTransport::Http {
            url: scrub_http_url_for_transport(url),
        }
    };

    let detail = match &transport {
        MigrationMcpTransport::Stdio { command, args, .. } => {
            if args.is_empty() {
                format!("stdio · {command}")
            } else {
                clip_clean(
                    &format!("stdio · {command} {}", args.join(" ")),
                    MAX_DETAIL_BYTES,
                )
            }
        }
        MigrationMcpTransport::Http { url } => {
            let safe_url = sanitize_http_url_for_detail(url);
            clip_clean(&format!("http · {safe_url}"), MAX_DETAIL_BYTES)
        }
    };

    Some(MigrationMcpServer {
        source_path,
        server_key,
        transport,
        enabled_in_source,
        detail,
    })
}

pub(super) fn push_mcp_server(out: &mut Vec<MigrationMcpServer>, server: MigrationMcpServer) {
    if !out.iter().any(|s| s.source_path == server.source_path) {
        out.push(server);
    }
}
