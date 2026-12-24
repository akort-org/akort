// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::BTreeMap;
use std::path::Path;
use std::time::UNIX_EPOCH;

use akort_proto::v1;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::exec::SubprocessOutput;
use super::workspace::SourceKind;
use crate::design::engine::MAX_TOKENS_PER_GROUP;

#[doc(hidden)]
pub const MAX_DIAGNOSTICS: usize = 256;

pub(super) type CheckOutcome = (bool, u32, u32, u32, Vec<v1::DesignDiagnosticItem>);

#[doc(hidden)]
pub fn summarize_failure(subcmd: &str, out: &SubprocessOutput) -> String {
    let err = String::from_utf8_lossy(&out.stderr);
    let trimmed = err.trim();
    let suffix = if out.stderr_truncated {
        " [truncated]"
    } else {
        ""
    };
    if trimmed.is_empty() {
        format!(
            "akort-design {subcmd} failed (exit {:?})",
            out.status.code()
        )
    } else {
        let excerpt: String = trimmed.chars().take(400).collect();
        format!("akort-design {subcmd} failed: {excerpt}{suffix}")
    }
}

#[doc(hidden)]
pub fn compute_content_hash(
    kind: &SourceKind,
    bytes: &[u8],
    node_id: &str,
    scale: f32,
    max_edge: u32,
    bin: &Path,
) -> String {
    let mut h = Sha256::new();
    h.update(b"akd-preview-v2\0");
    match kind {
        SourceKind::Inline => h.update(b"inline\0"),
        SourceKind::WorkspaceAkDesign {
            canon_root,
            rel_path,
            dep_digest,
            ..
        } => {
            h.update(b"ws-akd\0");
            h.update(canon_root.to_string_lossy().as_bytes());
            h.update(b"\0");
            h.update(rel_path.as_bytes());
            h.update(b"\0");
            h.update(dep_digest.as_deref().unwrap_or("overflow").as_bytes());
            h.update(b"\0");
        }
        SourceKind::WorkspaceFig {
            canon_root,
            rel_path,
        } => {
            h.update(b"ws-fig\0");
            h.update(canon_root.to_string_lossy().as_bytes());
            h.update(b"\0");
            h.update(rel_path.as_bytes());
            h.update(b"\0");
        }
    }
    h.update((bytes.len() as u64).to_le_bytes());
    h.update(bytes);
    h.update(node_id.as_bytes());
    h.update(b"\0");
    h.update(scale.to_bits().to_le_bytes());
    h.update(max_edge.to_le_bytes());
    h.update(bin.to_string_lossy().as_bytes());
    if let Ok(meta) = std::fs::metadata(bin) {
        h.update(meta.len().to_le_bytes());
        if let Ok(Ok(d)) = meta.modified().map(|m| m.duration_since(UNIX_EPOCH)) {
            h.update(d.as_secs().to_le_bytes());
            h.update(d.subsec_nanos().to_le_bytes());
        }
    }
    hex::encode(h.finalize())
}

fn parse_diag(item: &Value) -> Option<v1::DesignDiagnosticItem> {
    let message = item.get("message").and_then(Value::as_str)?.to_owned();
    let rule = item
        .get("rule")
        .or_else(|| item.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("diagnostic")
        .to_owned();
    let severity = item
        .get("severity")
        .and_then(Value::as_str)
        .unwrap_or("info")
        .to_ascii_lowercase();
    let node_id = item
        .get("node_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Some(v1::DesignDiagnosticItem {
        rule,
        severity,
        message,
        node_id,
    })
}

#[doc(hidden)]
pub fn parse_render_json(stdout: &[u8]) -> (u32, u32, Vec<v1::DesignDiagnosticItem>) {
    let Ok(val) = serde_json::from_slice::<Value>(stdout) else {
        return (0, 0, Vec::new());
    };
    let width = val.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
    let height = val.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
    let diags = val
        .get("diagnostics")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(MAX_DIAGNOSTICS)
        .filter_map(|i| {
            i.as_str()
                .map(|m| v1::DesignDiagnosticItem {
                    rule: "render".into(),
                    severity: "info".into(),
                    message: m.into(),
                    node_id: String::new(),
                })
                .or_else(|| parse_diag(i))
        })
        .collect();
    (width, height, diags)
}

#[doc(hidden)]
pub fn check_unavailable(message: impl Into<String>) -> CheckOutcome {
    (
        false,
        0,
        1,
        0,
        vec![v1::DesignDiagnosticItem {
            rule: "check-unavailable".into(),
            severity: "warning".into(),
            message: message.into(),
            node_id: String::new(),
        }],
    )
}

#[doc(hidden)]
pub fn parse_check_output(out: &SubprocessOutput) -> CheckOutcome {
    let parsed = (!out.stdout_truncated)
        .then(|| serde_json::from_slice::<Value>(&out.stdout).ok())
        .flatten()
        .filter(Value::is_object)
        .or_else(|| {
            (!out.status.success() && !out.stderr_truncated)
                .then(|| serde_json::from_slice::<Value>(&out.stderr).ok())
                .flatten()
                .filter(Value::is_object)
        });
    let Some(val) = parsed else {
        return if out.status.success() {
            check_unavailable("akort-design check returned empty or unparseable JSON output")
        } else {
            (
                false,
                1,
                0,
                0,
                vec![v1::DesignDiagnosticItem {
                    rule: "check-failed".into(),
                    severity: "error".into(),
                    message: summarize_failure("check", out),
                    node_id: String::new(),
                }],
            )
        };
    };
    let (mut diags, mut err_n, mut warn_n, mut info_n) = (Vec::new(), 0u32, 0u32, 0u32);
    let mut collect = |arr: Option<&Vec<Value>>, count_into: bool| -> (u32, u32, u32) {
        let (mut e, mut w, mut i) = (0u32, 0u32, 0u32);
        for item in arr.into_iter().flatten() {
            if let Some(d) = parse_diag(item) {
                match d.severity.as_str() {
                    "error" => e += 1,
                    "warning" => w += 1,
                    _ => i += 1,
                }
                if diags.len() < MAX_DIAGNOSTICS {
                    diags.push(d);
                }
            }
        }
        if count_into {
            err_n += e;
            warn_n += w;
            info_n += i;
        }
        (e, w, i)
    };
    collect(val.get("validation_issues").and_then(Value::as_array), true);
    if let Some(lint) = val.get("lint") {
        let (le, lw, li) = collect(lint.get("issues").and_then(Value::as_array), false);
        err_n += lint
            .get("error_count")
            .and_then(Value::as_u64)
            .map_or(le, |v| v as u32);
        warn_n += lint
            .get("warning_count")
            .and_then(Value::as_u64)
            .map_or(lw, |v| v as u32);
        info_n += lint
            .get("info_count")
            .and_then(Value::as_u64)
            .map_or(li, |v| v as u32);
    }
    if let Some(e) = val.get("error")
        && let Some(msg) = e.get("message").and_then(Value::as_str)
    {
        err_n = err_n.max(1);
        if diags.len() < MAX_DIAGNOSTICS {
            diags.push(v1::DesignDiagnosticItem {
                rule: e
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("validation")
                    .into(),
                severity: "error".into(),
                message: msg.into(),
                node_id: String::new(),
            });
        }
    }
    let passed = match val.get("passed").and_then(Value::as_bool) {
        Some(p) => p,
        None if out.status.success() => {
            return check_unavailable(
                "akort-design check returned incomplete JSON (missing `passed` field)",
            );
        }
        None => false,
    };
    (passed, err_n, warn_n, info_n, diags)
}

pub(super) fn sanitize_id(raw: &str, fallback: &str) -> String {
    let s: String = raw
        .chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = s.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn is_hex_color(s: &str) -> bool {
    let b = s.as_bytes();
    b.first() == Some(&b'#')
        && matches!(b.len(), 4 | 7 | 9)
        && b[1..].iter().all(u8::is_ascii_hexdigit)
}

pub(super) fn extract_tokens_json(tokens_val: Option<&Value>) -> Value {
    let (mut colors, mut spacing, mut font_sizes) =
        (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    if let Some(root) = tokens_val.and_then(Value::as_object) {
        let mut insert_num = |k: &str, n: f64, force_font: Option<bool>| {
            let key = sanitize_id(k, "");
            if key.is_empty() || !n.is_finite() {
                return;
            }
            let is_font = force_font.unwrap_or_else(|| {
                let l = k.to_ascii_lowercase();
                ["font", "text", "type", "size"]
                    .iter()
                    .any(|p| l.contains(p))
            });
            if is_font && n > 0.0 && n <= 1000.0 && font_sizes.len() < MAX_TOKENS_PER_GROUP {
                font_sizes.insert(key, n);
            } else if !is_font
                && (0.0..=1_000_000.0).contains(&n)
                && spacing.len() < MAX_TOKENS_PER_GROUP
            {
                spacing.insert(key, n);
            }
        };
        if let Some(values) = root.get("values").and_then(Value::as_object) {
            for (k, v) in values {
                if let Some(s) = v.as_str()
                    && is_hex_color(s)
                    && colors.len() < MAX_TOKENS_PER_GROUP
                {
                    let key = sanitize_id(k, "");
                    if !key.is_empty() {
                        colors.insert(key, s.to_owned());
                    }
                } else if let Some(n) = v.as_f64() {
                    insert_num(k, n, None);
                }
            }
        } else {
            let get_map = |name: &str| {
                root.get(name)
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
            };
            for (k, v) in get_map("colors") {
                let key = sanitize_id(k, "");
                if !key.is_empty()
                    && let Some(s) = v.as_str()
                    && is_hex_color(s)
                    && colors.len() < MAX_TOKENS_PER_GROUP
                {
                    colors.insert(key, s.to_owned());
                }
            }
            for (k, v) in get_map("spacing") {
                if let Some(n) = v.as_f64() {
                    insert_num(k, n, Some(false));
                }
            }
            for (k, v) in get_map("font_sizes") {
                if let Some(n) = v.as_f64() {
                    insert_num(k, n, Some(true));
                }
            }
        }
    }
    json!({ "colors": colors, "spacing": spacing, "font_sizes": font_sizes })
}
