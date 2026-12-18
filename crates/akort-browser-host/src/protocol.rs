//! Native Messaging framing and strict v1 message validation; mirrors `apps/browser-extension/src/core/protocol.ts`.

use std::fmt;

use akort_client::v1;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 1_048_576;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    BadJson,
    FrameTooLarge,
    UnsupportedVersion,
    UnknownType,
    InvalidBinding,
    NotBound,
    IdentityMismatch,
    ToolUnavailable,
    ApprovalDenied,
    DaemonUnavailable,
    Stopped,
    Internal,
}

impl ErrorCode {
    pub const ALL: [Self; 12] = [
        Self::BadJson,
        Self::FrameTooLarge,
        Self::UnsupportedVersion,
        Self::UnknownType,
        Self::InvalidBinding,
        Self::NotBound,
        Self::IdentityMismatch,
        Self::ToolUnavailable,
        Self::ApprovalDenied,
        Self::DaemonUnavailable,
        Self::Stopped,
        Self::Internal,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadJson => "bad_json",
            Self::FrameTooLarge => "frame_too_large",
            Self::UnsupportedVersion => "unsupported_version",
            Self::UnknownType => "unknown_type",
            Self::InvalidBinding => "invalid_binding",
            Self::NotBound => "not_bound",
            Self::IdentityMismatch => "identity_mismatch",
            Self::ToolUnavailable => "tool_unavailable",
            Self::ApprovalDenied => "approval_denied",
            Self::DaemonUnavailable => "daemon_unavailable",
            Self::Stopped => "stopped",
            Self::Internal => "internal",
        }
    }

    /// Codes after which the stream cannot continue; the host replies once and closes.
    pub fn is_fatal(self) -> bool {
        matches!(self, Self::FrameTooLarge | Self::UnsupportedVersion)
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
}

impl ProtocolError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ProtocolError {}

fn bad_json(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorCode::BadJson, message)
}

fn invalid_binding(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorCode::InvalidBinding, message)
}

pub const BROWSER_TOOLS: [(&str, v1::BrowserTool); 16] = [
    ("tabs_context", v1::BrowserTool::TabsContext),
    ("tabs_create", v1::BrowserTool::TabsCreate),
    ("navigate", v1::BrowserTool::Navigate),
    ("resize_window", v1::BrowserTool::ResizeWindow),
    ("read_page", v1::BrowserTool::ReadPage),
    ("find", v1::BrowserTool::Find),
    ("get_page_text", v1::BrowserTool::GetPageText),
    ("screenshot", v1::BrowserTool::Screenshot),
    ("computer", v1::BrowserTool::Computer),
    ("form_input", v1::BrowserTool::FormInput),
    ("javascript_tool", v1::BrowserTool::JavascriptTool),
    ("upload_image", v1::BrowserTool::UploadImage),
    (
        "read_console_messages",
        v1::BrowserTool::ReadConsoleMessages,
    ),
    (
        "read_network_requests",
        v1::BrowserTool::ReadNetworkRequests,
    ),
    ("clip_capture", v1::BrowserTool::ClipCapture),
    ("gif_capture", v1::BrowserTool::GifCapture),
];

pub fn tool_from_name(name: &str) -> Option<v1::BrowserTool> {
    BROWSER_TOOLS
        .iter()
        .find(|(wire, _)| *wire == name)
        .map(|(_, tool)| *tool)
}

pub fn tool_name(tool: v1::BrowserTool) -> &'static str {
    BROWSER_TOOLS
        .iter()
        .find(|(_, t)| *t == tool)
        .map(|(wire, _)| *wire)
        .expect("every BrowserTool has a wire name")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attachment {
    AkortTabGroup,
    UserAttached,
}

impl Attachment {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "akort_tab_group" => Some(Self::AkortTabGroup),
            "user_attached" => Some(Self::UserAttached),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AkortTabGroup => "akort_tab_group",
            Self::UserAttached => "user_attached",
        }
    }

    fn to_proto(self) -> v1::BrowserTabAttachment {
        match self {
            Self::AkortTabGroup => v1::BrowserTabAttachment::AkortTabGroup,
            Self::UserAttached => v1::BrowserTabAttachment::UserAttached,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    NotRequired,
    Pending,
    Approved,
    Denied,
}

impl Approval {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "not_required" => Some(Self::NotRequired),
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "denied" => Some(Self::Denied),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRequired => "not_required",
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
        }
    }

    fn to_proto(self) -> v1::ExternalOriginApproval {
        match self {
            Self::NotRequired => v1::ExternalOriginApproval::NotRequired,
            Self::Pending => v1::ExternalOriginApproval::Pending,
            Self::Approved => v1::ExternalOriginApproval::Approved,
            Self::Denied => v1::ExternalOriginApproval::Denied,
        }
    }
}

/// How strictly a binding object is read: calls need `binding_id`, a bind may omit it and may not pre-decide approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingMode {
    Bound,
    BindRequest,
    Echo,
}

const BINDING_KEYS: [&str; 10] = [
    "binding_id",
    "actor_id",
    "mission_id",
    "profile_id",
    "tab_id",
    "frame_id",
    "document_id",
    "origin",
    "attachment",
    "external_origin_approval",
];

pub const TAB_BINDING_REF_KIND: &str = "tab_binding";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub binding_id: Option<String>,
    pub actor_id: String,
    pub mission_id: String,
    pub profile_id: String,
    pub tab_id: String,
    pub frame_id: String,
    pub document_id: String,
    pub origin: String,
    pub attachment: Option<Attachment>,
    pub external_origin_approval: Option<Approval>,
}

impl Binding {
    pub fn parse(input: &Value, mode: BindingMode) -> Result<Self, ProtocolError> {
        let Value::Object(fields) = input else {
            return Err(invalid_binding("binding must be an object"));
        };
        reject_unknown(fields, &BINDING_KEYS, ErrorCode::InvalidBinding, "binding")?;
        let binding_id = match (mode, fields.get("binding_id")) {
            (BindingMode::Bound, _) => Some(require_string(
                fields,
                "binding_id",
                "binding",
                ErrorCode::InvalidBinding,
            )?),
            (_, None) => None,
            (_, Some(Value::String(id))) => Some(id.clone()),
            (_, Some(_)) => {
                return Err(invalid_binding(r#"binding: "binding_id" must be a string"#));
            }
        };
        let field = |key| require_string(fields, key, "binding", ErrorCode::InvalidBinding);
        let mut binding = Self {
            binding_id,
            actor_id: field("actor_id")?,
            mission_id: field("mission_id")?,
            profile_id: field("profile_id")?,
            tab_id: field("tab_id")?,
            frame_id: field("frame_id")?,
            document_id: field("document_id")?,
            origin: String::new(),
            attachment: None,
            external_origin_approval: None,
        };
        binding.origin = validate_origin(&field("origin")?)?;
        if let Some(value) = fields.get("attachment") {
            binding.attachment = Some(
                value
                    .as_str()
                    .and_then(Attachment::parse)
                    .ok_or_else(|| invalid_binding("binding: bad attachment"))?,
            );
        }
        if let Some(value) = fields.get("external_origin_approval") {
            let approval = value
                .as_str()
                .and_then(Approval::parse)
                .ok_or_else(|| invalid_binding("binding: bad external_origin_approval"))?;
            if mode == BindingMode::BindRequest && approval != Approval::NotRequired {
                return Err(invalid_binding(
                    "bind may not pre-decide external_origin_approval",
                ));
            }
            binding.external_origin_approval = Some(approval);
        }
        Ok(binding)
    }

    /// The assigned id, or an empty string for a bind request that has none yet.
    pub fn id(&self) -> &str {
        self.binding_id.as_deref().unwrap_or_default()
    }

    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        if let Some(id) = &self.binding_id {
            out.insert("binding_id".into(), id.clone().into());
        }
        for (key, value) in [
            ("actor_id", &self.actor_id),
            ("mission_id", &self.mission_id),
            ("profile_id", &self.profile_id),
            ("tab_id", &self.tab_id),
            ("frame_id", &self.frame_id),
            ("document_id", &self.document_id),
            ("origin", &self.origin),
        ] {
            out.insert(key.into(), value.clone().into());
        }
        if let Some(attachment) = self.attachment {
            out.insert("attachment".into(), attachment.as_str().into());
        }
        if let Some(approval) = self.external_origin_approval {
            out.insert("external_origin_approval".into(), approval.as_str().into());
        }
        Value::Object(out)
    }

    pub fn to_proto(&self, environment_id: &str) -> v1::BrowserTabBinding {
        v1::BrowserTabBinding {
            r#ref: self
                .binding_id
                .as_ref()
                .filter(|id| !id.is_empty())
                .map(|id| v1::Ref {
                    kind: TAB_BINDING_REF_KIND.into(),
                    id: id.clone(),
                    revision: 0,
                    environment_id: environment_id.into(),
                }),
            actor_id: self.actor_id.clone(),
            mission_id: self.mission_id.clone(),
            profile_id: self.profile_id.clone(),
            tab_id: self.tab_id.clone(),
            frame_id: self.frame_id.clone(),
            document_id: self.document_id.clone(),
            origin: self.origin.clone(),
            attachment: self.attachment.map(|a| a.to_proto() as i32),
            external_origin_approval: self.external_origin_approval.map(|a| a.to_proto() as i32),
        }
    }
}

/// Accepts only a bare `http(s)://host[:port]` and returns its serialized origin, as `protocol.ts` `validateOrigin`.
pub fn validate_origin(origin: &str) -> Result<String, ProtocolError> {
    let invalid = || invalid_binding(format!("invalid origin: {}", Value::from(origin)));
    let lower = origin.get(..8).unwrap_or(origin).to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &origin[8..]
    } else if lower.starts_with("http://") {
        &origin[7..]
    } else {
        return Err(invalid());
    };
    if rest.is_empty()
        || rest
            .chars()
            .any(|c| matches!(c, '/' | '?' | '#' | '@' | '\\') || c.is_whitespace())
    {
        return Err(invalid());
    }
    let url = url::Url::parse(origin).map_err(|_| invalid())?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    let serialized = url.origin().ascii_serialization();
    if serialized == "null" {
        return Err(invalid());
    }
    Ok(serialized)
}

/// The request id echoed on a reply: absent, `null`, or the string the request carried.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ReplyId {
    #[default]
    Absent,
    Null,
    Id(String),
}

impl ReplyId {
    /// The id a reply to `fields` echoes; an empty string is not an id (`protocol.ts` `parseId`).
    pub fn of_header(fields: &Map<String, Value>) -> Self {
        match fields.get("id") {
            Some(Value::String(id)) if !id.is_empty() => Self::Id(id.clone()),
            Some(Value::Null) => Self::Null,
            _ => Self::Absent,
        }
    }

    /// Optional-id replies (`stop`) answer `null` rather than omitting the id.
    pub fn or_null(self) -> Self {
        match self {
            Self::Absent => Self::Null,
            other => other,
        }
    }

    pub fn insert_into(&self, out: &mut Map<String, Value>) {
        match self {
            Self::Absent => {}
            Self::Null => {
                out.insert("id".into(), Value::Null);
            }
            Self::Id(id) => {
                out.insert("id".into(), id.clone().into());
            }
        }
    }
}

impl From<&str> for ReplyId {
    fn from(id: &str) -> Self {
        if id.is_empty() {
            Self::Absent
        } else {
            Self::Id(id.to_owned())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventName {
    TabChanged,
    TabClosed,
    ApprovalUpdated,
    Stopped,
}

impl EventName {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "tab_changed" => Some(Self::TabChanged),
            "tab_closed" => Some(Self::TabClosed),
            "approval_updated" => Some(Self::ApprovalUpdated),
            "stopped" => Some(Self::Stopped),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TabChanged => "tab_changed",
            Self::TabClosed => "tab_closed",
            Self::ApprovalUpdated => "approval_updated",
            Self::Stopped => "stopped",
        }
    }

    /// Events after which the binding may no longer be used and the daemon grant is revoked.
    pub fn revokes_binding(self) -> bool {
        !matches!(self, Self::ApprovalUpdated)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserKind {
    Chrome,
    Firefox,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Hello {
        id: String,
        extension_version: String,
        browser: BrowserKind,
    },
    Bind {
        id: String,
        binding: Binding,
    },
    Unbind {
        id: String,
        binding_id: String,
    },
    Invoke {
        id: String,
        call_id: String,
        tool: v1::BrowserTool,
        arguments: Map<String, Value>,
        binding: Binding,
    },
    Event {
        id: ReplyId,
        event: EventName,
        binding: Binding,
        detail: Option<Map<String, Value>>,
    },
    Stop {
        id: ReplyId,
        binding: Binding,
    },
    /// A validated `result`/`error` frame answering a host-issued `invoke`.
    Reply(Reply),
}

impl Message {
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "hello",
            Self::Bind { .. } => "bind",
            Self::Unbind { .. } => "unbind",
            Self::Invoke { .. } => "invoke",
            Self::Event { .. } => "event",
            Self::Stop { .. } => "stop",
            Self::Reply(reply) => reply.kind.as_str(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyKind {
    Result,
    Error,
}

impl ReplyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Result => "result",
            Self::Error => "error",
        }
    }
}

/// A `result` or `error` frame, validated like `protocol.ts`; `frame` is the exact validated object.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub kind: ReplyKind,
    pub id: ReplyId,
    pub call_id: Option<String>,
    pub binding: Option<Binding>,
    pub frame: Map<String, Value>,
}

/// A rejected frame: the id and binding the reply should echo, and the error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub id: ReplyId,
    pub binding: Option<Box<Binding>>,
    pub error: ProtocolError,
}

impl Rejection {
    fn bare(error: ProtocolError) -> Self {
        Self {
            id: ReplyId::Absent,
            binding: None,
            error,
        }
    }
}

fn reject_unknown(
    fields: &Map<String, Value>,
    allowed: &[&str],
    code: ErrorCode,
    what: &str,
) -> Result<(), ProtocolError> {
    match fields.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(ProtocolError::new(
            code,
            format!("{what}: unknown field {}", Value::from(key.as_str())),
        )),
        None => Ok(()),
    }
}

fn require_string(
    fields: &Map<String, Value>,
    key: &str,
    what: &str,
    code: ErrorCode,
) -> Result<String, ProtocolError> {
    match fields.get(key) {
        Some(Value::String(value)) if !value.is_empty() => Ok(value.clone()),
        _ => Err(ProtocolError::new(
            code,
            format!(r#"{what}: "{key}" must be a non-empty string"#),
        )),
    }
}

fn require_id(fields: &Map<String, Value>, what: &str) -> Result<String, ProtocolError> {
    match fields.get("id") {
        None => Err(bad_json(format!(r#"{what}: "id" is required"#))),
        Some(Value::String(id)) if !id.is_empty() => Ok(id.clone()),
        Some(_) => Err(bad_json(format!(
            r#"{what}: "id" must be a non-empty string"#
        ))),
    }
}

fn optional_id(fields: &Map<String, Value>, what: &str) -> Result<ReplyId, ProtocolError> {
    match fields.get("id") {
        None => Ok(ReplyId::Absent),
        Some(Value::Null) => Ok(ReplyId::Null),
        Some(Value::String(id)) if !id.is_empty() => Ok(ReplyId::Id(id.clone())),
        Some(_) => Err(bad_json(format!(
            r#"{what}: "id" must be a non-empty string"#
        ))),
    }
}

fn json_object(value: Option<&Value>, what: &str) -> Result<Map<String, Value>, ProtocolError> {
    match value {
        Some(Value::Object(map)) => Ok(map.clone()),
        _ => Err(bad_json(format!("{what} must be a JSON object"))),
    }
}

const MESSAGE_TYPES: [&str; 8] = [
    "hello", "bind", "unbind", "invoke", "result", "event", "stop", "error",
];

/// Decodes one frame payload into a validated message; a failure names the id and binding to echo.
pub fn parse_frame(payload: &[u8]) -> Result<Message, Rejection> {
    let text = std::str::from_utf8(payload)
        .map_err(|_| Rejection::bare(bad_json("frame is not valid UTF-8")))?;
    let value: Value = serde_json::from_str(text)
        .map_err(|_| Rejection::bare(bad_json("frame is not valid JSON")))?;
    parse_message(&value)
}

pub fn parse_message(value: &Value) -> Result<Message, Rejection> {
    let Value::Object(fields) = value else {
        return Err(Rejection::bare(bad_json("message must be a JSON object")));
    };
    let id = ReplyId::of_header(fields);
    let reject = |error: ProtocolError| Rejection {
        id: id.clone(),
        binding: None,
        error,
    };
    let Some(version) = fields.get("v").and_then(Value::as_f64) else {
        return Err(reject(bad_json(r#"message: "v" must be a number"#)));
    };
    if version != f64::from(PROTOCOL_VERSION) {
        return Err(reject(ProtocolError::new(
            ErrorCode::UnsupportedVersion,
            format!("unsupported protocol version {}", fields["v"]),
        )));
    }
    let kind = match fields.get("type") {
        Some(Value::String(kind)) if MESSAGE_TYPES.contains(&kind.as_str()) => kind.as_str(),
        other => {
            return Err(reject(ProtocolError::new(
                ErrorCode::UnknownType,
                format!(
                    "unknown message type {}",
                    other.cloned().unwrap_or(Value::Null)
                ),
            )));
        }
    };
    parse_typed(kind, fields).map_err(|error| Rejection {
        id: id.clone(),
        binding: echo_binding(kind, fields),
        error,
    })
}

/// The binding an error reply echoes: only one that is itself valid, and never an unassigned bind request.
fn echo_binding(kind: &str, fields: &Map<String, Value>) -> Option<Box<Binding>> {
    if kind == "bind" {
        return None;
    }
    fields
        .get("binding")
        .and_then(|raw| Binding::parse(raw, BindingMode::Echo).ok())
        .map(Box::new)
}

fn parse_typed(kind: &str, f: &Map<String, Value>) -> Result<Message, ProtocolError> {
    match kind {
        "hello" => {
            reject_unknown(
                f,
                &["v", "id", "type", "extension_version", "browser"],
                ErrorCode::BadJson,
                "hello",
            )?;
            let browser = match f.get("browser").and_then(Value::as_str) {
                Some("chrome") => BrowserKind::Chrome,
                Some("firefox") => BrowserKind::Firefox,
                _ => {
                    return Err(bad_json(
                        r#"hello: "browser" must be "chrome" or "firefox""#,
                    ));
                }
            };
            Ok(Message::Hello {
                id: require_id(f, "hello")?,
                extension_version: require_string(
                    f,
                    "extension_version",
                    "hello",
                    ErrorCode::BadJson,
                )?,
                browser,
            })
        }
        "bind" => {
            reject_unknown(
                f,
                &["v", "id", "type", "binding"],
                ErrorCode::BadJson,
                "bind",
            )?;
            Ok(Message::Bind {
                id: require_id(f, "bind")?,
                binding: Binding::parse(
                    f.get("binding").unwrap_or(&Value::Null),
                    BindingMode::BindRequest,
                )?,
            })
        }
        "unbind" => {
            reject_unknown(
                f,
                &["v", "id", "type", "binding_id"],
                ErrorCode::BadJson,
                "unbind",
            )?;
            Ok(Message::Unbind {
                id: require_id(f, "unbind")?,
                binding_id: require_string(f, "binding_id", "unbind", ErrorCode::BadJson)?,
            })
        }
        "invoke" => {
            reject_unknown(
                f,
                &["v", "id", "type", "call_id", "tool", "arguments", "binding"],
                ErrorCode::BadJson,
                "invoke",
            )?;
            let Some(name) = f.get("tool").and_then(Value::as_str) else {
                return Err(bad_json(r#"invoke: "tool" must be a string"#));
            };
            let tool = tool_from_name(name).ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::ToolUnavailable,
                    format!(r#"unknown browser tool "{name}""#),
                )
            })?;
            Ok(Message::Invoke {
                id: require_id(f, "invoke")?,
                call_id: require_string(f, "call_id", "invoke", ErrorCode::BadJson)?,
                tool,
                arguments: json_object(f.get("arguments"), "invoke: arguments")?,
                binding: Binding::parse(
                    f.get("binding").unwrap_or(&Value::Null),
                    BindingMode::Bound,
                )?,
            })
        }
        "event" => {
            reject_unknown(
                f,
                &["v", "id", "type", "event", "binding", "detail"],
                ErrorCode::BadJson,
                "event",
            )?;
            let event = f
                .get("event")
                .and_then(Value::as_str)
                .and_then(EventName::parse)
                .ok_or_else(|| {
                    bad_json(format!(
                        "event: unknown event {}",
                        f.get("event").cloned().unwrap_or(Value::Null)
                    ))
                })?;
            let binding =
                Binding::parse(f.get("binding").unwrap_or(&Value::Null), BindingMode::Bound)?;
            let detail = match f.get("detail") {
                None => None,
                some => Some(json_object(some, "event: detail")?),
            };
            Ok(Message::Event {
                id: optional_id(f, "event")?,
                event,
                binding,
                detail,
            })
        }
        "stop" => {
            reject_unknown(
                f,
                &["v", "id", "type", "binding"],
                ErrorCode::BadJson,
                "stop",
            )?;
            Ok(Message::Stop {
                binding: Binding::parse(
                    f.get("binding").unwrap_or(&Value::Null),
                    BindingMode::Bound,
                )?,
                id: optional_id(f, "stop")?,
            })
        }
        "result" => parse_result(f).map(Message::Reply),
        _ => parse_error(f).map(Message::Reply),
    }
}

const RESULT_KEYS: [&str; 12] = [
    "v",
    "id",
    "type",
    "call_id",
    "outcome",
    "result",
    "approval_request",
    "error",
    "receipt",
    "stopped",
    "attachments",
    "binding",
];

/// Mirrors `protocol.ts` `parseResult`: per-outcome required and forbidden fields.
fn parse_result(f: &Map<String, Value>) -> Result<Reply, ProtocolError> {
    reject_unknown(f, &RESULT_KEYS, ErrorCode::BadJson, "result")?;
    let call_id = match f.get("call_id") {
        None => None,
        Some(_) => Some(require_string(f, "call_id", "result", ErrorCode::BadJson)?),
    };
    if let Some(attachments) = f.get("attachments") {
        let Value::Array(items) = attachments else {
            return Err(bad_json("result: attachments must be an array"));
        };
        for item in items {
            json_object(Some(item), "result: attachment")?;
        }
    }
    let binding = f
        .get("binding")
        .map(|raw| Binding::parse(raw, BindingMode::Bound))
        .transpose()?;
    let id = optional_id(f, "result")?;
    let outcome = f.get("outcome").and_then(Value::as_str).unwrap_or_default();
    let forbid = |keys: &[&str]| match keys.iter().find(|key| f.contains_key(**key)) {
        Some(key) => Err(bad_json(format!(
            r#"result: "{key}" not allowed with outcome "{outcome}""#
        ))),
        None => Ok(()),
    };
    match outcome {
        "ok" => {
            forbid(&["approval_request", "error"])?;
            if let Some(receipt) = f.get("receipt") {
                json_object(Some(receipt), "result: receipt")?;
            }
            if f.get("stopped")
                .is_some_and(|stopped| !stopped.is_boolean())
            {
                return Err(bad_json("result: stopped must be a boolean"));
            }
            if !["result", "receipt", "stopped"]
                .iter()
                .any(|key| f.contains_key(*key))
            {
                return Err(bad_json(
                    r#"result: outcome "ok" needs result, receipt or stopped"#,
                ));
            }
        }
        "approval_request" => {
            forbid(&["result", "error", "receipt", "stopped"])?;
            if !f.contains_key("approval_request") {
                return Err(bad_json("result: approval_request is required"));
            }
            json_object(f.get("approval_request"), "result: approval_request")?;
        }
        "error" => {
            forbid(&["result", "approval_request", "receipt", "stopped"])?;
            let Some(Value::Object(error)) = f.get("error") else {
                return Err(bad_json("result: error is required"));
            };
            reject_unknown(
                error,
                &["code", "message"],
                ErrorCode::BadJson,
                "result.error",
            )?;
            if !error.get("message").is_some_and(Value::is_string) {
                return Err(bad_json("result.error: message must be a string"));
            }
            require_string(error, "code", "result.error", ErrorCode::BadJson)?;
        }
        _ => {
            return Err(bad_json(
                "result: outcome must be one of ok, approval_request, error",
            ));
        }
    }
    Ok(Reply {
        kind: ReplyKind::Result,
        id,
        call_id,
        binding,
        frame: f.clone(),
    })
}

/// Mirrors `protocol.ts` `error` parsing: a known code, a string message and an optional echoed binding.
fn parse_error(f: &Map<String, Value>) -> Result<Reply, ProtocolError> {
    reject_unknown(
        f,
        &["v", "id", "type", "code", "message", "binding"],
        ErrorCode::BadJson,
        "error",
    )?;
    let known = f
        .get("code")
        .and_then(Value::as_str)
        .is_some_and(|code| ErrorCode::ALL.iter().any(|known| known.as_str() == code));
    if !known {
        return Err(bad_json(format!(
            "error: unknown code {}",
            f.get("code").cloned().unwrap_or(Value::Null)
        )));
    }
    if !f.get("message").is_some_and(Value::is_string) {
        return Err(bad_json("error: message must be a string"));
    }
    let binding = f
        .get("binding")
        .map(|raw| Binding::parse(raw, BindingMode::Echo))
        .transpose()?;
    Ok(Reply {
        kind: ReplyKind::Error,
        id: optional_id(f, "error")?,
        call_id: None,
        binding,
        frame: f.clone(),
    })
}

pub fn hello_reply(id: &str, daemon_connected: bool) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "id": id,
        "type": "hello",
        "host_version": env!("CARGO_PKG_VERSION"),
        "protocol_version": PROTOCOL_VERSION,
        "daemon_connected": daemon_connected,
    })
}

pub fn error_frame(
    id: &ReplyId,
    code: ErrorCode,
    message: &str,
    binding: Option<&Binding>,
) -> Value {
    let mut out = Map::new();
    out.insert("v".into(), PROTOCOL_VERSION.into());
    id.insert_into(&mut out);
    out.insert("type".into(), "error".into());
    out.insert("code".into(), code.as_str().into());
    out.insert("message".into(), message.into());
    if let Some(binding) = binding {
        out.insert("binding".into(), binding.to_json());
    }
    Value::Object(out)
}

/// Prefixes a payload with its little-endian length; refuses payloads over [`MAX_FRAME_BYTES`].
pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::new(
            ErrorCode::FrameTooLarge,
            format!(
                "outgoing frame of {} bytes exceeds {MAX_FRAME_BYTES} bytes",
                payload.len()
            ),
        ));
    }
    let len = u32::try_from(payload.len()).expect("MAX_FRAME_BYTES fits in u32");
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

/// An `io::Write` sink that refuses, rather than allocates, past `max` bytes.
pub struct BoundedVecWriter {
    buf: Vec<u8>,
    max: usize,
}

impl BoundedVecWriter {
    pub fn new(max: usize) -> Self {
        Self {
            buf: Vec::new(),
            max,
        }
    }

    pub fn into_inner(self) -> Vec<u8> {
        self.buf
    }
}

impl std::io::Write for BoundedVecWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let needed = self.buf.len() + data.len();
        if needed > self.max {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                format!("frame exceeds {} bytes", self.max),
            ));
        }
        if needed > self.buf.capacity() {
            let target = needed.max(self.buf.capacity() * 2).min(self.max);
            self.buf.reserve_exact(target - self.buf.len());
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A message that cannot fit one frame; `error_frame` is the encoded `frame_too_large` reply to send before closing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OversizedFrame {
    pub error_frame: Vec<u8>,
}

const FRAME_HEADER: usize = 4;

/// Serializes `message` straight into a length-prefixed frame without ever buffering past [`MAX_FRAME_BYTES`].
pub fn encode_message(message: &Value) -> Result<Vec<u8>, OversizedFrame> {
    bounded_frame(message).ok_or_else(|| OversizedFrame {
        error_frame: oversized_reply(message),
    })
}

fn bounded_frame(message: &Value) -> Option<Vec<u8>> {
    let mut writer = BoundedVecWriter::new(FRAME_HEADER + MAX_FRAME_BYTES);
    std::io::Write::write_all(&mut writer, &[0; FRAME_HEADER]).ok()?;
    serde_json::to_writer(&mut writer, message).ok()?;
    let mut frame = writer.into_inner();
    let len = u32::try_from(frame.len() - FRAME_HEADER).ok()?;
    frame[..FRAME_HEADER].copy_from_slice(&len.to_le_bytes());
    Some(frame)
}

fn oversized_reply(message: &Value) -> Vec<u8> {
    let what = format!("outgoing frame exceeds {MAX_FRAME_BYTES} bytes");
    let id = match message {
        Value::Object(fields) => ReplyId::of_header(fields),
        _ => ReplyId::Absent,
    };
    [id, ReplyId::Absent]
        .iter()
        .find_map(|id| bounded_frame(&error_frame(id, ErrorCode::FrameTooLarge, &what, None)))
        .expect("an id-less error frame fits")
}

#[derive(Debug)]
pub enum FrameError {
    Empty,
    TooLarge(u32),
    Io(std::io::Error),
}

/// Reads one frame; `Ok(None)` when the browser closed the stream. Never allocates more than [`MAX_FRAME_BYTES`].
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Vec<u8>>, FrameError> {
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(FrameError::Io(error)),
    }
    let len = u32::from_le_bytes(header);
    if len == 0 {
        return Err(FrameError::Empty);
    }
    if len as usize > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(len));
    }
    let mut payload = vec![0u8; len as usize];
    match reader.read_exact(&mut payload).await {
        Ok(_) => Ok(Some(payload)),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(FrameError::Io(error)),
    }
}

impl FrameError {
    pub fn to_protocol(&self) -> Option<ProtocolError> {
        match self {
            Self::Empty => Some(bad_json("empty frame")),
            Self::TooLarge(len) => Some(ProtocolError::new(
                ErrorCode::FrameTooLarge,
                format!("frame of {len} bytes exceeds {MAX_FRAME_BYTES} bytes"),
            )),
            Self::Io(_) => None,
        }
    }
}

#[cfg(test)]
mod tests;
