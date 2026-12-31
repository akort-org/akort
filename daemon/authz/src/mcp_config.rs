use std::collections::{BTreeMap, BTreeSet};

use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;
use http::Uri;
use serde_json::json;

use crate::authz::{ActorKind, CanonicalRole};
use crate::mcp::catalog::MCP_TOOL_PREFIX;
use crate::mcp_error::McpError;

pub const EXTERNAL_TOOL_PREFIX: &str = "ext__";
pub const MAX_EXTERNAL_SCHEMA_TOKENS: usize = 1_200;
pub const DEFAULT_EXTERNAL_TOOL_CAP: usize = 8;

const MAX_SEGMENT_LEN: usize = 128;

pub fn validate_external_segment(label: &str, value: &str) -> Result<(), McpError> {
    if value.is_empty() || value.len() > MAX_SEGMENT_LEN {
        return Err(McpError::InvalidArgument(format!(
            "{label} must be 1..={MAX_SEGMENT_LEN} bytes"
        )));
    }
    if value.contains("__") {
        return Err(McpError::InvalidArgument(format!(
            "{label} {value:?} cannot contain '__'"
        )));
    }
    if value.starts_with('_') || value.ends_with('_') {
        return Err(McpError::InvalidArgument(format!(
            "{label} {value:?} cannot start or end with '_'"
        )));
    }
    if value.starts_with(MCP_TOOL_PREFIX)
        || value.eq_ignore_ascii_case("akort")
        || value.starts_with(EXTERNAL_TOOL_PREFIX)
    {
        return Err(McpError::InvalidArgument(format!(
            "{label} {value:?} collides with reserved tool namespace"
        )));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(McpError::InvalidArgument(format!(
            "{label} {value:?} contains disallowed characters"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PoolKey {
    pub server_key: String,
    pub credential_scope_digest: String,
    pub workspace_scope: String,
}

/// One env, header or arg value; `Debug` never prints the value.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ConfigValue {
    Plain(String),
    SecretRef(String),
}

impl std::fmt::Debug for ConfigValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Plain(_) => "Plain(<redacted>)",
            Self::SecretRef(_) => "SecretRef(<redacted>)",
        })
    }
}

impl From<&str> for ConfigValue {
    fn from(value: &str) -> Self {
        Self::Plain(value.to_owned())
    }
}

impl From<String> for ConfigValue {
    fn from(value: String) -> Self {
        Self::Plain(value)
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalMcpTransport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<ConfigValue>,
        #[serde(default)]
        env: BTreeMap<String, ConfigValue>,
    },
    StreamableHttp {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, ConfigValue>,
    },
}

impl std::fmt::Debug for ExternalMcpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdio { args, env, .. } => f
                .debug_struct("Stdio")
                .field("args", &args.len())
                .field("env_keys", &env.keys().collect::<Vec<_>>())
                .finish_non_exhaustive(),
            Self::StreamableHttp { headers, .. } => f
                .debug_struct("StreamableHttp")
                .field("header_keys", &headers.keys().collect::<Vec<_>>())
                .finish_non_exhaustive(),
        }
    }
}

fn env_key_allows_plain_value(key: &str) -> bool {
    matches!(
        key,
        "PATH" | "HOME" | "LANG" | "TZ" | "RUST_LOG" | "NODE_ENV" | "NO_COLOR"
    ) || key.starts_with("LC_")
}

/// A rejected MCP config field; names the field and never carries its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFieldError {
    pub field: String,
    pub reason: &'static str,
    pub unsupported: bool,
}

impl ConfigFieldError {
    fn invalid(field: impl Into<String>, reason: &'static str) -> Self {
        Self {
            field: field.into(),
            reason,
            unsupported: false,
        }
    }
}

impl std::fmt::Display for ConfigFieldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.reason)
    }
}

impl From<ConfigFieldError> for McpError {
    fn from(err: ConfigFieldError) -> Self {
        if err.unsupported {
            McpError::Unsupported(err.to_string())
        } else {
            McpError::InvalidArgument(err.to_string())
        }
    }
}

const CREDENTIAL_FLAGS: [&str; 5] = [
    "--token",
    "--api-key",
    "--api_key",
    "--password",
    "--secret",
];

/// Defense in depth, not a boundary: the owner declares each value `plain` or `secret_ref`, and this only
/// catches obvious credentials declared plain (`--token=v`, `--token v`, `-H`/`--header` Authorization).
fn looks_like_inline_credential(arg: &str, previous: Option<&str>) -> bool {
    let arg = arg.trim().to_ascii_lowercase();
    let previous = previous.map(|p| p.trim().to_ascii_lowercase());
    let previous = previous.as_deref();
    if CREDENTIAL_FLAGS.iter().any(|flag| {
        arg.strip_prefix(flag)
            .is_some_and(|rest| rest.starts_with('='))
            || previous == Some(*flag)
    }) {
        return true;
    }
    let header = arg
        .strip_prefix("--header=")
        .or_else(|| arg.strip_prefix("-h"))
        .map(str::trim_start);
    let after_header_flag = matches!(previous, Some("-h" | "--header"));
    header.is_some_and(|h| h.starts_with("authorization"))
        || (after_header_flag && arg.starts_with("authorization"))
}

fn check_value(
    field: &str,
    value: &ConfigValue,
    plain_allowed: bool,
) -> Result<(), ConfigFieldError> {
    match value {
        ConfigValue::SecretRef(id) if id.trim().is_empty() => Err(ConfigFieldError::invalid(
            field,
            "secret_ref must name a host secret",
        )),
        ConfigValue::SecretRef(_) => Ok(()),
        ConfigValue::Plain(_) if plain_allowed => Ok(()),
        ConfigValue::Plain(_) => Err(ConfigFieldError::invalid(
            field,
            "must be a secret_ref; plain values are only allowed for env PATH, HOME, LANG, LC_*, TZ, RUST_LOG, NODE_ENV, NO_COLOR and for args",
        )),
    }
}

fn validate_allowed_roles(roles: Option<&BTreeSet<String>>) -> Result<(), ConfigFieldError> {
    if roles
        .into_iter()
        .flatten()
        .any(|role| CanonicalRole::parse(role).is_none())
    {
        return Err(ConfigFieldError::invalid(
            "config.allowed_roles",
            "names an unknown role",
        ));
    }
    Ok(())
}

fn validate_allowed_tools(tools: Option<&BTreeSet<String>>) -> Result<(), McpError> {
    for tool in tools.into_iter().flatten() {
        validate_external_segment("allowed_tools entry", tool)?;
    }
    Ok(())
}

fn validate_workspace_root_flag(flag: Option<&str>) -> Result<(), McpError> {
    let Some(flag) = flag else {
        return Ok(());
    };
    let rest = flag.strip_prefix("--").ok_or_else(|| {
        McpError::InvalidArgument(format!("workspace_root_flag {flag:?} must start with '--'"))
    })?;
    if rest.is_empty()
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(McpError::InvalidArgument(format!(
            "workspace_root_flag {flag:?} must contain only [A-Za-z0-9_-] after '--'"
        )));
    }
    Ok(())
}

/// The one MCP transport policy, applied to fresh `SetMcpServer` mutations, committed rows and registration.
/// Committed `meta` keeps owner-declared plain values the pool needs; `receipts.request` stores only value digests.
pub fn validate_transport(transport: &ExternalMcpTransport) -> Result<(), ConfigFieldError> {
    match transport {
        ExternalMcpTransport::Stdio { command, args, env } => {
            if command.trim().is_empty() {
                return Err(ConfigFieldError::invalid(
                    "config.stdio.command",
                    "must be non-empty",
                ));
            }
            for (key, value) in env {
                let field = format!("config.stdio.env[{key}]");
                if key.is_empty() || key.contains(['=', '\0']) {
                    return Err(ConfigFieldError::invalid(field, "is not a valid env name"));
                }
                check_value(&field, value, env_key_allows_plain_value(key))?;
            }
            let mut previous: Option<&str> = None;
            for (index, value) in args.iter().enumerate() {
                let field = format!("config.stdio.args[{index}]");
                check_value(&field, value, true)?;
                match value {
                    ConfigValue::Plain(arg) => {
                        if looks_like_inline_credential(arg, previous) {
                            return Err(ConfigFieldError::invalid(
                                field,
                                "looks like an inline credential; pass it as a secret_ref",
                            ));
                        }
                        previous = Some(arg);
                    }
                    ConfigValue::SecretRef(_) => previous = None,
                }
            }
        }
        ExternalMcpTransport::StreamableHttp { url, headers } => {
            for (key, value) in headers {
                check_value(&format!("config.http.headers[{key}]"), value, false)?;
            }
            const URL: &str = "config.http.url";
            if url.contains('#') {
                return Err(ConfigFieldError::invalid(URL, "must not carry a fragment"));
            }
            let uri: Uri = url
                .parse()
                .map_err(|_| ConfigFieldError::invalid(URL, "is not a valid URL"))?;
            let Some(authority) = uri.authority().filter(|a| !a.host().is_empty()) else {
                return Err(ConfigFieldError::invalid(URL, "must include a host"));
            };
            if authority.as_str().contains('@') {
                return Err(ConfigFieldError::invalid(
                    URL,
                    "must not carry userinfo; pass credentials as a secret_ref header",
                ));
            }
            if uri.query().is_some() {
                return Err(ConfigFieldError::invalid(
                    URL,
                    "must not carry a query string; pass credentials as a secret_ref header",
                ));
            }
            match uri.scheme_str() {
                Some("http" | "https") => {}
                _ => {
                    return Err(ConfigFieldError::invalid(
                        URL,
                        "scheme must be http or https",
                    ));
                }
            }
            if uri.scheme_str() == Some("http")
                && let Some((key, _)) = headers
                    .iter()
                    .find(|(_, value)| matches!(value, ConfigValue::SecretRef(_)))
            {
                return Err(ConfigFieldError::invalid(
                    format!("config.http.headers[{key}]"),
                    "secret headers cannot be sent over plain http; use https, or remove the secret header",
                ));
            }
        }
    }
    Ok(())
}

/// Default-deny: the server must list the role, and the role's committed override (if any) must list the server.
#[doc(hidden)]
pub fn role_admits(
    server_roles: Option<&BTreeSet<String>>,
    role: CanonicalRole,
    role_grant: Option<&BTreeSet<String>>,
    server_key: &str,
) -> bool {
    server_roles.is_some_and(|allowed| {
        allowed
            .iter()
            .any(|entry| CanonicalRole::parse(entry) == Some(role))
    }) && role_grant.is_none_or(|servers| servers.contains(server_key))
}

/// The committed `mcp_server_config:<key>` row, converted from a validated `SetMcpServer.config`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalMcpServerConfig {
    pub transport: ExternalMcpTransport,
    #[serde(default)]
    pub allowed_roles: Option<BTreeSet<String>>,
    #[serde(default)]
    pub require_tool_approval: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root_flag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tools: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_tool_budget_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_budget_tokens: Option<usize>,
}

fn proto_value(field: &str, value: &v1::ConfigValue) -> Result<ConfigValue, ConfigFieldError> {
    use v1::config_value::Value;
    match &value.value {
        Some(Value::Plain(v)) => Ok(ConfigValue::Plain(v.clone())),
        Some(Value::SecretRef(v)) => Ok(ConfigValue::SecretRef(v.clone())),
        None => Err(ConfigFieldError::invalid(
            field,
            "must set plain or secret_ref",
        )),
    }
}

impl ExternalMcpServerConfig {
    /// Validates a typed `SetMcpServer.config` into its committed form.
    pub fn from_proto(config: &v1::McpServerConfig) -> Result<Self, ConfigFieldError> {
        use v1::mcp_server_config::Transport;
        let proto_map = |prefix: &str, map: &BTreeMap<String, v1::ConfigValue>| {
            map.iter()
                .map(|(k, v)| Ok((k.clone(), proto_value(&format!("{prefix}[{k}]"), v)?)))
                .collect::<Result<BTreeMap<_, _>, ConfigFieldError>>()
        };
        let transport = match &config.transport {
            Some(Transport::Stdio(stdio)) => ExternalMcpTransport::Stdio {
                command: stdio.command.clone(),
                args: stdio
                    .args
                    .iter()
                    .enumerate()
                    .map(|(i, v)| proto_value(&format!("config.stdio.args[{i}]"), v))
                    .collect::<Result<_, _>>()?,
                env: proto_map("config.stdio.env", &stdio.env)?,
            },
            Some(Transport::Http(http)) => ExternalMcpTransport::StreamableHttp {
                url: http.url.clone(),
                headers: proto_map("config.http.headers", &http.headers)?,
            },
            None => {
                return Err(ConfigFieldError::invalid(
                    "config.transport",
                    "must set stdio or http",
                ));
            }
        };
        let parsed = Self {
            transport,
            allowed_roles: (!config.allowed_roles.is_empty())
                .then(|| config.allowed_roles.iter().cloned().collect()),
            require_tool_approval: config.require_tool_approval,
            allowed_tools: None,
            workspace_root_flag: None,
            max_tools: None,
            raw_tool_budget_tokens: None,
            tool_budget_tokens: None,
        };
        validate_transport(&parsed.transport)?;
        validate_allowed_roles(parsed.allowed_roles.as_ref())?;
        Ok(parsed)
    }

    /// Reads a committed row back under the same policy it was admitted with.
    pub fn parse(server_key: &str, bytes: &[u8]) -> Result<Self, McpError> {
        let config: Self = serde_json::from_slice(bytes).map_err(|err| {
            McpError::InvalidArgument(format!(
                "invalid external MCP server config at line {} column {}",
                err.line(),
                err.column()
            ))
        })?;
        config.to_spec(server_key, "/").validate()?;
        Ok(config)
    }

    pub fn transport_key(&self) -> &'static str {
        match self.transport {
            ExternalMcpTransport::Stdio { .. } => "stdio",
            ExternalMcpTransport::StreamableHttp { .. } => "streamable_http",
        }
    }

    pub fn credential_scope_digest(&self) -> String {
        use sha2::{Digest, Sha256};
        let credentials = match &self.transport {
            ExternalMcpTransport::Stdio { env, .. } => json!({ "env": env }),
            ExternalMcpTransport::StreamableHttp { url, headers } => {
                json!({ "url": url, "headers": headers })
            }
        };
        let digest = Sha256::digest(credentials.to_string().as_bytes());
        format!("sha256:{}", hex::encode(digest))
    }

    pub fn to_spec(&self, server_key: &str, workspace_scope: &str) -> ExternalMcpServerSpec {
        let mut spec = ExternalMcpServerSpec::new(
            server_key,
            self.transport.clone(),
            self.credential_scope_digest(),
            workspace_scope,
        )
        .with_require_tool_approval(self.require_tool_approval);
        spec.allowed_roles = self.allowed_roles.clone();
        spec.allowed_tools = self.allowed_tools.clone();
        spec.workspace_root_flag = self.workspace_root_flag.clone();
        if let Some(max_tools) = self.max_tools {
            spec.max_tools = Some(max_tools);
        }
        spec.raw_tool_budget_tokens = self.raw_tool_budget_tokens;
        if let Some(tool_budget_tokens) = self.tool_budget_tokens {
            spec.tool_budget_tokens = tool_budget_tokens;
        }
        spec
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalMcpServerSpec {
    pub server_key: String,
    pub transport: ExternalMcpTransport,
    pub credential_scope_digest: String,
    pub workspace_scope: String,
    pub raw_tool_budget_tokens: Option<usize>,
    pub tool_budget_tokens: usize,
    pub max_tools: Option<usize>,
    pub allowed_roles: Option<BTreeSet<String>>,
    pub require_tool_approval: bool,
    pub allowed_tools: Option<BTreeSet<String>>,
    pub workspace_root_flag: Option<String>,
    pub generation: u64,
}

impl ExternalMcpServerSpec {
    pub fn new(
        server_key: impl Into<String>,
        transport: ExternalMcpTransport,
        credential_scope_digest: impl Into<String>,
        workspace_scope: impl Into<String>,
    ) -> Self {
        Self {
            server_key: server_key.into(),
            transport,
            credential_scope_digest: credential_scope_digest.into(),
            workspace_scope: workspace_scope.into(),
            raw_tool_budget_tokens: None,
            tool_budget_tokens: MAX_EXTERNAL_SCHEMA_TOKENS,
            max_tools: Some(DEFAULT_EXTERNAL_TOOL_CAP),
            allowed_roles: None,
            require_tool_approval: false,
            allowed_tools: None,
            workspace_root_flag: None,
            generation: 0,
        }
    }

    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    pub fn with_raw_tool_budget_tokens(mut self, tokens: Option<usize>) -> Self {
        self.raw_tool_budget_tokens = tokens;
        self
    }

    pub fn with_tool_budget_tokens(mut self, tokens: usize) -> Self {
        self.tool_budget_tokens = tokens;
        self
    }

    pub fn with_max_tools(mut self, max_tools: Option<usize>) -> Self {
        self.max_tools = max_tools;
        self
    }

    pub fn with_allowed_roles(
        mut self,
        roles: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.allowed_roles = Some(roles.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_require_tool_approval(mut self, required: bool) -> Self {
        self.require_tool_approval = required;
        self
    }

    pub fn with_allowed_tools(
        mut self,
        tools: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.allowed_tools = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_workspace_root_flag(mut self, flag: impl Into<String>) -> Self {
        self.workspace_root_flag = Some(flag.into());
        self
    }

    pub fn pool_key(&self) -> PoolKey {
        PoolKey {
            server_key: self.server_key.clone(),
            credential_scope_digest: self.credential_scope_digest.clone(),
            workspace_scope: self.workspace_scope.clone(),
        }
    }

    pub fn validate(&self) -> Result<(), McpError> {
        validate_external_segment("server_key", &self.server_key)?;
        if self.credential_scope_digest.trim().is_empty() {
            return Err(McpError::InvalidArgument(
                "credential_scope_digest is required for pool isolation".into(),
            ));
        }
        if self.workspace_scope.trim().is_empty() {
            return Err(McpError::InvalidArgument(
                "workspace_scope is required for pool isolation".into(),
            ));
        }
        if let Some(raw_budget) = self.raw_tool_budget_tokens
            && (raw_budget == 0 || raw_budget > MAX_EXTERNAL_SCHEMA_TOKENS)
        {
            return Err(McpError::InvalidArgument(format!(
                "raw_tool_budget_tokens ({raw_budget}) must be in 1..={MAX_EXTERNAL_SCHEMA_TOKENS}"
            )));
        }
        if self.tool_budget_tokens == 0 || self.tool_budget_tokens > MAX_EXTERNAL_SCHEMA_TOKENS {
            return Err(McpError::InvalidArgument(format!(
                "tool_budget_tokens ({}) must be in 1..={MAX_EXTERNAL_SCHEMA_TOKENS}",
                self.tool_budget_tokens
            )));
        }
        validate_transport(&self.transport)?;
        validate_allowed_roles(self.allowed_roles.as_ref())?;
        validate_allowed_tools(self.allowed_tools.as_ref())?;
        validate_workspace_root_flag(self.workspace_root_flag.as_deref())?;
        if self.workspace_root_flag.is_some()
            && !matches!(self.transport, ExternalMcpTransport::Stdio { .. })
        {
            return Err(McpError::InvalidArgument(
                "workspace_root_flag is only supported for stdio transports".into(),
            ));
        }
        Ok(())
    }

    /// `class` is the agent's `resolve_role_class`; owners and devices ignore it.
    #[doc(hidden)]
    pub fn allows_actor(&self, actor: &Actor, class: Option<CanonicalRole>) -> bool {
        match &actor.kind {
            ActorKind::Owner | ActorKind::Device => true,
            ActorKind::Agent { .. } => class.is_some_and(|role| {
                role_admits(self.allowed_roles.as_ref(), role, None, &self.server_key)
            }),
            ActorKind::Bridge { .. } => false,
        }
    }
}

pub const MCP_SERVER_CONFIG_META_PREFIX: &str = "mcp_server_config:";

pub const MCP_SERVER_GENERATION_META_PREFIX: &str = "mcp_server_generation:";
