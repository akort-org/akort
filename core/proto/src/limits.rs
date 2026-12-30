// SPDX-License-Identifier: AGPL-3.0-only
//! Wave 4 wire limits; where a value is persisted, each rule mirrors the 0012 migration CHECK so wire and DB reject alike.

use std::collections::HashSet;

use prost::Message;

use crate::{ConversionError, require_enum, v1};

pub const MAX_ATTACHMENTS_PER_ITEM: usize = 16;
/// Encoded size cap for one `Attachment`; bytes always travel through `ArtifactService.FetchArtifact`.
pub const MAX_ATTACHMENT_METADATA_BYTES: usize = 1_024;
pub const MAX_ARTIFACT_CHUNK_BYTES: usize = 256 * 1024;
pub const MAX_TRANSCRIPT_READ_TOKENS: u32 = 2_000;
pub const MAX_TRANSCRIPT_READ_ITEMS: u32 = 64;
/// Refusal for a direct `ListTranscript` that sets `bounds`, shared by the daemon and its shadow.
pub const LIST_TRANSCRIPT_BOUNDS_NOT_SERVED: &str = "ListTranscript bounds are not served yet";
pub const MAX_TEST_EXCERPT_BYTES: usize = 4_096;
pub const MAX_TEST_COMMAND_BYTES: usize = 4_096;
/// Cap on `test_ids` as the compact JSON array the witness row stores.
pub const MAX_TEST_IDS_JSON_BYTES: usize = 65_536;
pub const MAX_DIFFSTAT_BYTES: usize = 16_384;
pub const MAX_WITNESS_DIGEST_BYTES: usize = 128;
pub const MAX_SECRET_REF_BYTES: usize = 512;
pub const MAX_ACCOUNT_BASE_URL_BYTES: usize = 2_048;
/// A pasted sign-in code, or the whole landing URL that carries it.
pub const MAX_ACCOUNT_LOGIN_CODE_BYTES: usize = 2_048;
pub const MAX_ACCOUNT_HOME_PATH_BYTES: usize = 4_096;
pub const MAX_PROVIDER_ACCOUNT_ID_BYTES: usize = 256;
/// The `account_sources.provider` values; `AccountSource.harness_key` names one of them.
pub const ACCOUNT_PROVIDERS: [&str; 5] = ["claude", "codex", "antigravity", "opencode", "local_v1"];
pub const SECRET_REF_SCHEMES: [&str; 2] = ["keychain:", "vault:"];
pub const MAX_QUOTA_PCT: u32 = 100;
pub const MAX_DESIGN_WAIVER_REASON_BYTES: usize = 1_024;
pub const DESIGN_FILE_SUFFIX: &str = ".akort.design.json";
pub const DESIGN_FILE_SUFFIXES: [&str; 3] = [".akd", ".akdesign", ".fig"];
pub const MAX_STAGE_IMPORT_SELECTED_ITEMS: usize = 500;
pub const MIN_SCHEDULE_INTERVAL_MS: u64 = 60_000;
pub const MAX_SCHEDULE_TITLE_BYTES: usize = 200;
pub const MAX_SCHEDULE_PROMPT_BYTES: usize = 32 * 1024;
pub const MAX_SCHEDULE_CRON_BYTES: usize = 128;
pub const MAX_SCHEDULE_TIMEZONE_BYTES: usize = 64;
pub const MAX_SCHEDULE_ERROR_BYTES: usize = 2048;
pub const MAX_SCHEDULE_WEEKDAYS: usize = 7;
/// Wire/store budget covering a maximum-size `ScheduledTask` record (title, prompt,
/// trigger fields, error text, IDs, and fixed scalar fields).
pub const MAX_SCHEDULE_TASK_RECORD_BYTES: usize = MAX_SCHEDULE_TITLE_BYTES
    + MAX_SCHEDULE_PROMPT_BYTES
    + MAX_SCHEDULE_CRON_BYTES
    + MAX_SCHEDULE_TIMEZONE_BYTES
    + MAX_SCHEDULE_ERROR_BYTES
    + 2_048;

pub const MAX_ACTION_PROMPT_REQUEST_ROW_BYTES: usize = 8 * 1024;
pub const MAX_ACTION_PROMPT_RESOLUTION_BYTES: usize = 4 * 1024;
/// Headroom an open prompt leaves for `ref.revision` varint growth when resolved.
pub const ACTION_PROMPT_REVISION_RESERVE_BYTES: usize = 16;
pub const MAX_ACTION_PROMPT_UNRESOLVED_ROW_BYTES: usize =
    MAX_ACTION_PROMPT_REQUEST_ROW_BYTES - ACTION_PROMPT_REVISION_RESERVE_BYTES;
pub const MAX_ACTION_PROMPT_DEDUP_KEY_BYTES: usize = 160;
pub const MAX_ACTION_PROMPT_CATEGORY_BYTES: usize = 64;
pub const MAX_ACTION_PROMPT_TITLE_BYTES: usize = 160;
pub const MAX_ACTION_PROMPT_BODY_BYTES: usize = 2048;
pub const MAX_ACTION_PROMPT_DETAILS: usize = 8;
pub const MAX_ACTION_PROMPT_DETAIL_LABEL_BYTES: usize = 64;
pub const MAX_ACTION_PROMPT_DETAIL_VALUE_BYTES: usize = 512;
pub const MAX_ACTION_PROMPT_ACTIONS: usize = 5;
pub const MAX_ACTION_PROMPT_ACTION_ID_BYTES: usize = 64;
pub const MAX_ACTION_PROMPT_ACTION_LABEL_BYTES: usize = 64;
pub const MAX_ACTION_PROMPT_DOC_URL_BYTES: usize = 1024;
pub const ALLOWED_ACTION_PROMPT_ROUTES: &[&str] = &[
    "needs_you",
    "settings:accounts",
    "settings:models",
    "settings:app",
    "settings:keyboard",
    "settings:tools",
    "settings:tools#browser",
    "settings:tools#mcp",
    "settings:tools#github",
    "settings:machines",
];

pub(crate) fn invalid(field: &'static str, reason: &'static str) -> ConversionError {
    ConversionError::Invalid { field, reason }
}

pub(crate) fn above(field: &'static str, value: usize, max: usize) -> Result<(), ConversionError> {
    if value > max {
        return Err(ConversionError::AboveMaximum {
            field,
            value: value as u64,
            max: max as u64,
        });
    }
    Ok(())
}

fn required(field: &'static str, value: &str) -> Result<(), ConversionError> {
    crate::require_id(field, value).map(|_| ())
}

fn bounded_text(field: &'static str, value: &str, max: usize) -> Result<(), ConversionError> {
    required(field, value)?;
    above(field, value.len(), max)
}

fn bounded(field: &'static str, value: Option<u32>, max: u32) -> Result<(), ConversionError> {
    match value {
        Some(0) => Err(ConversionError::BelowMinimum {
            field,
            value: 0,
            min: 1,
        }),
        Some(value) => above(field, value as usize, max as usize),
        None => Ok(()),
    }
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Lowercase hex SHA-256, the only content digest attachments and designs accept.
pub fn validate_sha256(field: &'static str, value: &str) -> Result<(), ConversionError> {
    if value.len() == 64 && is_lower_hex(value) {
        Ok(())
    } else {
        Err(invalid(field, "expected 64 lowercase hex characters"))
    }
}

/// A SHA-1 or SHA-256 git object id in lowercase hex.
pub fn validate_git_sha(field: &'static str, value: &str) -> Result<(), ConversionError> {
    if matches!(value.len(), 40 | 64) && is_lower_hex(value) {
        Ok(())
    } else {
        Err(invalid(
            field,
            "expected a 40 or 64 character lowercase hex sha",
        ))
    }
}

pub fn validate_attachments(attachments: &[v1::Attachment]) -> Result<(), ConversionError> {
    above("attachments", attachments.len(), MAX_ATTACHMENTS_PER_ITEM)?;
    let mut ids = HashSet::with_capacity(attachments.len());
    for attachment in attachments {
        above(
            "attachments.metadata_bytes",
            attachment.encoded_len(),
            MAX_ATTACHMENT_METADATA_BYTES,
        )?;
        required("attachments.id", &attachment.id)?;
        required("attachments.media_type", &attachment.media_type)?;
        validate_sha256("attachments.sha256", &attachment.sha256)?;
        if attachment.artifact.as_ref().is_none_or(|r| r.id.is_empty()) {
            return Err(ConversionError::Missing {
                field: "attachments.artifact",
            });
        }
        if !ids.insert(attachment.id.as_str()) {
            return Err(invalid("attachments.id", "duplicate attachment id"));
        }
    }
    Ok(())
}

pub fn validate_transcript_read(bounds: &v1::TranscriptReadBounds) -> Result<(), ConversionError> {
    use v1::transcript_read_bounds::Start;
    if let Some(Start::Tail(tail)) = bounds.start {
        bounded("tail", Some(tail), MAX_TRANSCRIPT_READ_ITEMS)?;
    }
    bounded("max_tokens", bounds.max_tokens, MAX_TRANSCRIPT_READ_TOKENS)?;
    bounded("max_items", bounds.max_items, MAX_TRANSCRIPT_READ_ITEMS)
}

/// Length of `ids` serialized as a compact JSON array of strings.
fn json_string_array_len(ids: &[String]) -> usize {
    let escaped = |id: &String| -> usize {
        id.chars()
            .map(|c| match c {
                '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
                c if (c as u32) < 0x20 => 6,
                c => c.len_utf8(),
            })
            .sum::<usize>()
            + 2
    };
    2 + ids.iter().map(escaped).sum::<usize>() + ids.len().saturating_sub(1)
}

/// The record must show the named tests failing before the fix and passing after it.
pub fn validate_red_before_green(record: &v1::RedBeforeGreen) -> Result<(), ConversionError> {
    bounded_text("test_command", &record.test_command, MAX_TEST_COMMAND_BYTES)?;
    above(
        "test_ids",
        json_string_array_len(&record.test_ids),
        MAX_TEST_IDS_JSON_BYTES,
    )?;
    validate_git_sha("red_at_sha", &record.red_at_sha)?;
    validate_git_sha("green_at_sha", &record.green_at_sha)?;
    bounded_text(
        "red_output_digest",
        &record.red_output_digest,
        MAX_WITNESS_DIGEST_BYTES,
    )?;
    bounded_text(
        "green_output_digest",
        &record.green_output_digest,
        MAX_WITNESS_DIGEST_BYTES,
    )?;
    above(
        "red_excerpt",
        record.red_excerpt.len(),
        MAX_TEST_EXCERPT_BYTES,
    )?;
    above(
        "green_excerpt",
        record.green_excerpt.len(),
        MAX_TEST_EXCERPT_BYTES,
    )?;
    if record.red_exit_code == 0 {
        return Err(invalid("red_exit_code", "the red run must fail"));
    }
    if record.green_exit_code != 0 {
        return Err(invalid("green_exit_code", "the green run must pass"));
    }
    Ok(())
}

pub fn validate_lane_attestation(attestation: &v1::LaneAttestation) -> Result<(), ConversionError> {
    validate_git_sha("head_sha", &attestation.head_sha)?;
    above("diffstat", attestation.diffstat.len(), MAX_DIFFSTAT_BYTES)?;
    attestation
        .red_before_green
        .as_ref()
        .map_or(Ok(()), validate_red_before_green)
}

fn validate_secret_ref(secret_ref: &str) -> Result<(), ConversionError> {
    above("secret_ref", secret_ref.len(), MAX_SECRET_REF_BYTES)
        .map_err(|_| invalid("secret_ref", "longer than 512 bytes"))?;
    let named = SECRET_REF_SCHEMES.iter().any(|scheme| {
        secret_ref
            .strip_prefix(scheme)
            .is_some_and(|name| !name.is_empty() && !name.chars().any(char::is_control))
    });
    if named {
        Ok(())
    } else {
        Err(invalid(
            "secret_ref",
            "must be a keychain: or vault: reference",
        ))
    }
}

fn valid_port(port: &str) -> bool {
    (1..=5).contains(&port.len())
        && !port.starts_with('0')
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn valid_host_name(host: &str) -> bool {
    let dns = host.strip_suffix('.').unwrap_or(host);
    !dns.is_empty()
        && dns.len() <= 253
        && dns.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn validate_authority(field: &'static str, authority: &str) -> Result<(), ConversionError> {
    let valid = match authority.strip_prefix('[') {
        Some(bracketed) => {
            let (host, after) = bracketed
                .split_once(']')
                .ok_or(invalid(field, "the authority must be a plain host[:port]"))?;
            let ipv6 = host.bytes().all(|b| b.is_ascii_hexdigit() || b == b':')
                && host.parse::<std::net::Ipv6Addr>().is_ok();
            let port_ok = match after {
                "" => true,
                _ => after.strip_prefix(':').is_some_and(valid_port),
            };
            ipv6 && port_ok
        }
        None => {
            let (host, port) = match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            };
            valid_host_name(host) && port.is_none_or(valid_port)
        }
    };
    if valid {
        Ok(())
    } else {
        Err(invalid(field, "the authority must be a plain host[:port]"))
    }
}

/// An http(s) endpoint with a plain `host[:port]` authority and no userinfo, query or fragment, so a pasted credential cannot ride in userinfo or the port.
fn validate_base_url(url: &str) -> Result<(), ConversionError> {
    let host = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .filter(|rest| !rest.is_empty())
        .ok_or(invalid("base_url", "must be an http:// or https:// URL"))?;
    if host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(invalid(
            "base_url",
            "must not contain whitespace or control characters",
        ));
    }
    if host.contains(['@', '?', '#']) {
        return Err(invalid(
            "base_url",
            "must not carry userinfo, a query or a fragment",
        ));
    }
    if url.len() > MAX_ACCOUNT_BASE_URL_BYTES {
        return Err(invalid("base_url", "longer than 2048 bytes"));
    }
    let authority = host.split('/').next().unwrap_or_default();
    validate_authority("base_url", authority)
}

/// A bare `http(s)://host[:port]` origin with no path, query, fragment, backslash or userinfo, so a credential-bearing URL cannot be stored as a binding origin.
pub fn validate_browser_origin(field: &'static str, origin: &str) -> Result<(), ConversionError> {
    if origin.is_empty() {
        return Err(invalid(
            field,
            "must be a non-empty http:// or https:// origin",
        ));
    }
    if origin.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(invalid(
            field,
            "must not contain whitespace or control characters",
        ));
    }
    let rest = if origin
        .as_bytes()
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"https://"))
    {
        &origin[8..]
    } else if origin
        .as_bytes()
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"http://"))
    {
        &origin[7..]
    } else {
        return Err(invalid(field, "must be an http:// or https:// origin"));
    };
    if rest.is_empty() {
        return Err(invalid(field, "must be an http:// or https:// origin"));
    }
    if rest.contains(['/', '?', '#', '@', '\\']) {
        return Err(invalid(
            field,
            "must be a bare origin without userinfo, path, query or fragment",
        ));
    }
    validate_authority(field, rest)
}

/// The one account-home rule: an absolute path on the serving host, 1..=4096 bytes with no NUL.
pub fn validate_account_home_path(home: &str) -> Result<(), ConversionError> {
    if home.is_empty()
        || home.len() > MAX_ACCOUNT_HOME_PATH_BYTES
        || home.contains('\0')
        || !std::path::Path::new(home).is_absolute()
    {
        return Err(invalid(
            "home_path",
            "must be an absolute path of 1..=4096 bytes with no NUL",
        ));
    }
    Ok(())
}

/// No error quotes the code.
pub fn validate_continue_account_login(
    request: &v1::ContinueAccountLoginRequest,
) -> Result<(), ConversionError> {
    crate::parse_request_id("client_request_id", &request.client_request_id)?;
    let Some(code) = &request.code else {
        return Ok(());
    };
    bounded_text("code", code, MAX_ACCOUNT_LOGIN_CODE_BYTES)?;
    if !code.bytes().all(|byte| matches!(byte, b' '..=b'~')) {
        return Err(invalid("code", "must be one line of printable ASCII"));
    }
    if code.trim().is_empty() {
        return Err(invalid("code", "must not be blank"));
    }
    Ok(())
}

/// Mirrors the `account_sources` CHECKs: kind fixes the refresh owner, only Local sources have a home, and every other kind has a URL.
pub fn validate_account_source(source: &v1::AccountSource) -> Result<(), ConversionError> {
    use v1::{AccountRefreshOwner as Owner, AccountSourceKind as Kind};
    let kind: Kind = require_enum("kind", source.kind)?;
    let owner: Owner = require_enum("refresh_owner", source.refresh_owner)?;
    required("harness_key", &source.harness_key)?;
    if !ACCOUNT_PROVIDERS.contains(&source.harness_key.as_str()) {
        return Err(invalid("harness_key", "not a supported account provider"));
    }
    bounded_text(
        "upstream_identity",
        &source.upstream_identity,
        MAX_PROVIDER_ACCOUNT_ID_BYTES,
    )?;
    at_least_one("generation", source.generation)?;
    let expected_owner = match kind {
        Kind::Local => Owner::LocalHarness,
        Kind::Cliproxy => Owner::Cliproxy,
        Kind::Custom => Owner::None,
    };
    if owner != expected_owner {
        return Err(invalid("refresh_owner", "does not match the source kind"));
    }
    let local = kind == Kind::Local;
    if local
        != source
            .home_path
            .as_deref()
            .is_some_and(|home| !home.is_empty())
    {
        return Err(invalid(
            "home_path",
            "required for Local sources and only for them",
        ));
    }
    if let Some(home) = source.home_path.as_deref() {
        validate_account_home_path(home)?;
    }
    match source.base_url.as_deref() {
        Some(_) if local => {
            return Err(invalid(
                "base_url",
                "Local sources talk to the provider directly",
            ));
        }
        Some(url) => validate_base_url(url)?,
        None if !local => return Err(ConversionError::Missing { field: "base_url" }),
        None => {}
    }
    match source.secret_ref.as_deref() {
        Some(secret_ref) => validate_secret_ref(secret_ref),
        None if kind == Kind::Cliproxy => Err(ConversionError::Missing {
            field: "secret_ref",
        }),
        None => Ok(()),
    }
}

pub fn validate_model_approval_policy(
    policy: &v1::ModelApprovalPolicy,
) -> Result<(), ConversionError> {
    required("role_key", &policy.role_key)?;
    required("model_key", &policy.model_key)?;
    at_least_one("policy_revision", policy.policy_revision)?;
    if let Some(pct) = policy.min_remaining_quota_pct {
        above(
            "min_remaining_quota_pct",
            pct as usize,
            MAX_QUOTA_PCT as usize,
        )?;
    }
    Ok(())
}

fn at_least_one(field: &'static str, value: u64) -> Result<(), ConversionError> {
    if value == 0 {
        return Err(ConversionError::BelowMinimum {
            field,
            value: 0,
            min: 1,
        });
    }
    Ok(())
}

/// Mirrors `model_approval_bindings`: every tuple column is set and both epochs start at 1.
pub fn validate_model_approval_binding(
    binding: &v1::ModelApprovalBinding,
) -> Result<(), ConversionError> {
    required("binding.role_key", &binding.role_key)?;
    required("binding.route_spec", &binding.route_spec)?;
    required("binding.selected_model", &binding.selected_model)?;
    required("binding.reasoning_effort", &binding.reasoning_effort)?;
    required("binding.account_id", &binding.account_id)?;
    at_least_one("binding.account_generation", binding.account_generation)?;
    at_least_one("binding.policy_revision", binding.policy_revision)
}

pub fn validate_approve_model(request: &v1::ApproveModelRequest) -> Result<(), ConversionError> {
    required("request_id", &request.request_id)?;
    request
        .binding
        .as_ref()
        .ok_or(ConversionError::Missing { field: "binding" })
        .and_then(validate_model_approval_binding)
}

pub fn validate_attach_design(request: &v1::AttachDesignRequest) -> Result<(), ConversionError> {
    use v1::attach_design_request::Source;
    match &request.source {
        None => return Err(ConversionError::Missing { field: "source" }),
        Some(Source::ExternalRef(external)) => required("external_ref", external)?,
        Some(Source::Path(path)) => validate_design_path(path)?,
    }
    validate_sha256("content_digest", &request.content_digest)
}

pub fn validate_waive_design_gate(
    request: &v1::WaiveDesignGateRequest,
) -> Result<(), ConversionError> {
    bounded_text("reason", &request.reason, MAX_DESIGN_WAIVER_REASON_BYTES)
}

/// The file name without its design suffix; `None` for another suffix or an empty stem.
pub fn design_path_stem(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next()?;
    DESIGN_FILE_SUFFIXES
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .filter(|stem| !stem.is_empty())
}

fn validate_design_path(path: &str) -> Result<(), ConversionError> {
    design_path_stem(path).ok_or(invalid(
        "path",
        "must be a named .akd, .akdesign or .fig file",
    ))?;
    if path.starts_with('/') || path.split('/').any(|part| part.is_empty() || part == "..") {
        return Err(invalid("path", "must be a normalized repo-relative path"));
    }
    Ok(())
}

pub fn validate_create_thread_read_grant(
    request: &v1::CreateThreadReadGrantRequest,
) -> Result<(), ConversionError> {
    required("thread_id", &request.thread_id)?;
    required("grantee_id", &request.grantee_id)?;
    require_enum::<v1::ThreadReadGranteeKind>("grantee_kind", request.grantee_kind).map(|_| ())
}

/// Mirrors `browser_tab_policies` rows: canonical origin plus both closed states required and known.
pub fn validate_tab_binding(binding: &v1::BrowserTabBinding) -> Result<(), ConversionError> {
    validate_browser_origin("binding.origin", &binding.origin)?;
    require_enum::<v1::BrowserTabAttachment>("binding.attachment", binding.attachment)?;
    require_enum::<v1::ExternalOriginApproval>(
        "binding.external_origin_approval",
        binding.external_origin_approval,
    )?;
    Ok(())
}

/// Mirrors `browser_tab_policies_insert_initial`: the binding starts live, canonical and undecided.
pub fn validate_bind_tab(request: &v1::BindTabRequest) -> Result<(), ConversionError> {
    let binding = request
        .binding
        .as_ref()
        .ok_or(ConversionError::Missing { field: "binding" })?;
    validate_tab_binding(binding)?;
    match require_enum::<v1::ExternalOriginApproval>(
        "binding.external_origin_approval",
        binding.external_origin_approval,
    )? {
        v1::ExternalOriginApproval::NotRequired | v1::ExternalOriginApproval::Pending => Ok(()),
        v1::ExternalOriginApproval::Approved | v1::ExternalOriginApproval::Denied => Err(invalid(
            "binding.external_origin_approval",
            "must not be pre-decided on bind (expected not_required or pending)",
        )),
    }
}

pub fn validate_approve_design(request: &v1::ApproveDesignRequest) -> Result<(), ConversionError> {
    at_least_one("artifact_revision", request.artifact_revision)?;
    validate_sha256("content_digest", &request.content_digest)
}

pub fn validate_revise_design(request: &v1::ReviseDesignRequest) -> Result<(), ConversionError> {
    at_least_one("artifact_revision", request.artifact_revision)
}

pub fn validate_stage_import(request: &v1::StageImportRequest) -> Result<(), ConversionError> {
    above(
        "selected_item_ids",
        request.selected_item_ids.len(),
        MAX_STAGE_IMPORT_SELECTED_ITEMS,
    )?;
    for id in &request.selected_item_ids {
        required("selected_item_ids", id)?;
    }
    Ok(())
}

pub fn validate_transcript_item(item: &v1::TranscriptItem) -> Result<(), ConversionError> {
    validate_attachments(&item.attachments)?;
    crate::validate_citations(&item.citations)
}

pub fn validate_send_with_attachments_request(
    req: &v1::SendWithAttachmentsRequest,
) -> Result<(), ConversionError> {
    let send = req
        .send
        .as_ref()
        .ok_or(ConversionError::Missing { field: "send" })?;
    crate::validate_send_request(send)?;
    above(
        "attachment_refs",
        req.attachment_refs.len(),
        MAX_ATTACHMENTS_PER_ITEM,
    )?;
    let mut seen_ids = HashSet::with_capacity(req.attachment_refs.len());
    for reference in &req.attachment_refs {
        required("attachment_refs.id", &reference.id)?;
        if !seen_ids.insert(reference.id.as_str()) {
            return Err(invalid("attachment_refs.id", "duplicate attachment ref id"));
        }
    }
    Ok(())
}

fn is_prompt_ident_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
}

fn validate_prompt_text(
    field: &'static str,
    value: &str,
    max: usize,
    allow_multiline: bool,
) -> Result<(), ConversionError> {
    if value.trim().is_empty() {
        return Err(invalid(field, "must not be blank"));
    }
    above(field, value.len(), max)?;
    let has_forbidden_ctrl = value
        .chars()
        .any(|c| c.is_control() && !(allow_multiline && matches!(c, '\n' | '\t')));
    if has_forbidden_ctrl {
        return Err(invalid(field, "must not contain control characters"));
    }
    Ok(())
}

pub fn validate_action_prompt_route(
    field: &'static str,
    route: &str,
) -> Result<(), ConversionError> {
    if ALLOWED_ACTION_PROMPT_ROUTES.contains(&route) {
        Ok(())
    } else {
        Err(invalid(field, "not an allowed action prompt route"))
    }
}

pub fn validate_action_prompt_doc_url(
    field: &'static str,
    url: &str,
) -> Result<(), ConversionError> {
    required(field, url)?;
    above(field, url.len(), MAX_ACTION_PROMPT_DOC_URL_BYTES)?;
    let Some(after_scheme) = url.strip_prefix("https://") else {
        return Err(invalid(field, "must be an https:// URL"));
    };
    if !url.bytes().all(|b| b.is_ascii_graphic() && b != b'\\') {
        return Err(invalid(
            field,
            "must be printable non-whitespace ASCII without backslashes",
        ));
    }
    let (authority, rest) = match after_scheme.find(['/', '?', '#']) {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, ""),
    };
    if authority.is_empty() || authority.contains(['@', ':']) {
        return Err(invalid(
            field,
            "must not be empty or contain userinfo or a custom port",
        ));
    }
    let path = rest.split(['?', '#']).next().unwrap_or("");
    match authority.to_ascii_lowercase().as_str() {
        "akort.dev" => {
            if !path.is_empty() && !path.starts_with('/') {
                return Err(invalid(field, "path must be empty or start with /"));
            }
        }
        "github.com" => {
            if path != "/akort-org" && !path.starts_with("/akort-org/") {
                return Err(invalid(field, "github.com URLs must live under /akort-org"));
            }
        }
        _ => return Err(invalid(field, "host is not an allowed doc host")),
    }
    if path.split('/').any(|seg| matches!(seg, "." | "..")) {
        return Err(invalid(field, "path must not contain dot segments"));
    }
    let lower_path = path.to_ascii_lowercase();
    if lower_path.contains("%2e") || lower_path.contains("%2f") || lower_path.contains("%5c") {
        return Err(invalid(
            field,
            "path must not contain percent-encoded dots or slashes",
        ));
    }
    Ok(())
}

pub fn validate_action_prompt_body(body: &v1::ActionPromptBody) -> Result<(), ConversionError> {
    required("action_prompt.dedup_key", &body.dedup_key)?;
    above(
        "action_prompt.dedup_key",
        body.dedup_key.len(),
        MAX_ACTION_PROMPT_DEDUP_KEY_BYTES,
    )?;
    if !body.dedup_key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid(
            "action_prompt.dedup_key",
            "must contain only printable non-whitespace ASCII",
        ));
    }

    required("action_prompt.category", &body.category)?;
    above(
        "action_prompt.category",
        body.category.len(),
        MAX_ACTION_PROMPT_CATEGORY_BYTES,
    )?;
    if !body.category.bytes().all(is_prompt_ident_byte)
        || !body.category.contains('.')
        || body.category.starts_with('.')
        || body.category.ends_with('.')
        || body.category.contains("..")
    {
        return Err(invalid(
            "action_prompt.category",
            "must be a dotted lowercase ASCII identifier",
        ));
    }

    require_enum::<v1::PromptSeverity>("action_prompt.severity", body.severity)?;
    require_enum::<v1::PromptSurface>("action_prompt.surface", body.surface)?;
    validate_prompt_text(
        "action_prompt.title",
        &body.title,
        MAX_ACTION_PROMPT_TITLE_BYTES,
        false,
    )?;
    validate_prompt_text(
        "action_prompt.body",
        &body.body,
        MAX_ACTION_PROMPT_BODY_BYTES,
        true,
    )?;

    above(
        "action_prompt.details",
        body.details.len(),
        MAX_ACTION_PROMPT_DETAILS,
    )?;
    for detail in &body.details {
        validate_prompt_text(
            "detail.label",
            &detail.label,
            MAX_ACTION_PROMPT_DETAIL_LABEL_BYTES,
            false,
        )?;
        validate_prompt_text(
            "detail.value",
            &detail.value,
            MAX_ACTION_PROMPT_DETAIL_VALUE_BYTES,
            true,
        )?;
    }

    if body.actions.is_empty() {
        return Err(ConversionError::BelowMinimum {
            field: "action_prompt.actions",
            value: 0,
            min: 1,
        });
    }
    above(
        "action_prompt.actions",
        body.actions.len(),
        MAX_ACTION_PROMPT_ACTIONS,
    )?;
    let mut seen_action_ids = HashSet::with_capacity(body.actions.len());
    for action in &body.actions {
        required("action.action_id", &action.action_id)?;
        above(
            "action.action_id",
            action.action_id.len(),
            MAX_ACTION_PROMPT_ACTION_ID_BYTES,
        )?;
        if !action.action_id.bytes().all(is_prompt_ident_byte) {
            return Err(invalid(
                "action.action_id",
                "must contain only lowercase ASCII [a-z0-9._-]",
            ));
        }
        if !seen_action_ids.insert(action.action_id.as_str()) {
            return Err(invalid("action.action_id", "duplicate action id"));
        }
        validate_prompt_text(
            "action.label",
            &action.label,
            MAX_ACTION_PROMPT_ACTION_LABEL_BYTES,
            false,
        )?;
        require_enum::<v1::PromptActionStyle>("action.style", action.style)?;
        match action.behavior.as_ref() {
            Some(v1::prompt_action::Behavior::Resolve(true)) => {
                if action.keeps_open {
                    return Err(invalid(
                        "action.keeps_open",
                        "resolve actions cannot set keeps_open",
                    ));
                }
            }
            Some(v1::prompt_action::Behavior::Resolve(false)) => {
                return Err(invalid("action.resolve", "resolve behavior must be true"));
            }
            Some(v1::prompt_action::Behavior::NavigateRoute(route)) => {
                validate_action_prompt_route("action.navigate_route", route)?;
            }
            Some(v1::prompt_action::Behavior::OpenDocUrl(url)) => {
                validate_action_prompt_doc_url("action.open_doc_url", url)?;
            }
            None => {
                return Err(ConversionError::Missing {
                    field: "action.behavior",
                });
            }
        }
    }
    Ok(())
}

fn ref_text_bytes(r: Option<&v1::Ref>) -> usize {
    r.map_or(0, |r| r.kind.len() + r.id.len() + r.environment_id.len())
}

fn action_prompt_text_bytes(prompt: &v1::ActionPromptBody) -> usize {
    use v1::prompt_action::Behavior;
    let detail = |d: &v1::PromptDetail| {
        std::mem::size_of::<v1::PromptDetail>() + d.label.len() + d.value.len()
    };
    let action = |a: &v1::PromptAction| {
        let behavior = match &a.behavior {
            Some(Behavior::NavigateRoute(s) | Behavior::OpenDocUrl(s)) => s.len(),
            Some(Behavior::Resolve(_)) | None => 0,
        };
        std::mem::size_of::<v1::PromptAction>() + a.action_id.len() + a.label.len() + behavior
    };
    prompt.dedup_key.len()
        + prompt.category.len()
        + prompt.title.len()
        + prompt.body.len()
        + prompt.details.iter().map(detail).sum::<usize>()
        + prompt.actions.iter().map(action).sum::<usize>()
}

/// Resident size of an `ActionPrompt` request row, excluding `resolution` (matching other request kinds).
pub fn estimate_action_prompt_request_row_bytes(request: &v1::OwnerRequest) -> usize {
    let text = |s: &Option<String>| s.as_deref().map_or(0, str::len);
    let body = match &request.body {
        Some(v1::owner_request::Body::ActionPrompt(prompt)) => action_prompt_text_bytes(prompt),
        _ => 0,
    };
    std::mem::size_of::<v1::OwnerRequest>()
        + ref_text_bytes(request.r#ref.as_ref())
        + request.source_id.len()
        + ref_text_bytes(request.route_ref.as_ref())
        + text(&request.source_mission_id)
        + text(&request.source_mission_title)
        + text(&request.source_agent_title)
        + text(&request.source_agent_role)
        + body
}

/// The larger of the resident estimate and the wire size, excluding field 12 (`resolution`).
pub fn action_prompt_request_budget_bytes(request: &v1::OwnerRequest) -> usize {
    let resolution_wire_len = request
        .resolution
        .as_ref()
        .map_or(0, |r| prost::encoding::message::encoded_len(12, r));
    let payload_wire_len = request.encoded_len().saturating_sub(resolution_wire_len);
    estimate_action_prompt_request_row_bytes(request).max(payload_wire_len)
}

/// Open prompts must leave [`ACTION_PROMPT_REVISION_RESERVE_BYTES`] free; resolved ones may use the full cap.
pub fn validate_action_prompt_owner_request_budget(
    request: &v1::OwnerRequest,
) -> Result<(), ConversionError> {
    let max = if request.resolution.is_none() {
        MAX_ACTION_PROMPT_UNRESOLVED_ROW_BYTES
    } else {
        MAX_ACTION_PROMPT_REQUEST_ROW_BYTES
    };
    above(
        "owner_request.row_bytes",
        action_prompt_request_budget_bytes(request),
        max,
    )?;
    if let Some(resolution) = request.resolution.as_ref() {
        above(
            "owner_request.resolution_bytes",
            prost::encoding::message::encoded_len(12, resolution),
            MAX_ACTION_PROMPT_RESOLUTION_BYTES,
        )?;
    }
    Ok(())
}

pub fn validate_action_prompt_answer(
    prompt: &v1::ActionPromptBody,
    answer: &v1::RequestAnswer,
) -> Result<(), ConversionError> {
    match answer.answer.as_ref() {
        Some(v1::request_answer::Answer::OptionKey(key)) => {
            let ok = prompt.actions.iter().any(|action| {
                action.action_id == *key
                    && !action.keeps_open
                    && matches!(
                        action.behavior,
                        Some(v1::prompt_action::Behavior::Resolve(true))
                    )
            });
            if ok {
                Ok(())
            } else {
                Err(invalid(
                    "answer.option_key",
                    "must match a resolve action on the prompt",
                ))
            }
        }
        Some(_) => Err(invalid(
            "answer",
            "action prompts accept only an option_key answer",
        )),
        None => Err(ConversionError::Missing { field: "answer" }),
    }
}
