//! Which attachments are designs, and what a design is called.

use akort_proto::{DesignFileKind, design_file_kind};

use super::akdesign::AkDesignSource;
use super::state::canonical_expected_sha256;
use crate::v1;

const MAX_TITLE_CHARS: usize = 64;

/// The suffix of designs of this kind, with its dot.
pub fn suffix_of(kind: DesignFileKind) -> &'static str {
    match kind {
        DesignFileKind::Akd => ".akd",
        DesignFileKind::Akdesign => ".akdesign",
        DesignFileKind::Fig => ".fig",
    }
}

/// By file name, else by media type without its parameters.
pub fn attachment_design_kind(attachment: &v1::Attachment) -> Option<DesignFileKind> {
    design_file_kind(attachment.name.trim()).or_else(|| {
        let media_type = attachment.media_type.split(';').next()?.trim();
        [
            ("application/vnd.akort.akd", DesignFileKind::Akd),
            ("text/x-akd", DesignFileKind::Akd),
            ("application/vnd.akort.akdesign", DesignFileKind::Akdesign),
            ("text/x-akdesign", DesignFileKind::Akdesign),
        ]
        .into_iter()
        .find_map(|(known, kind)| media_type.eq_ignore_ascii_case(known).then_some(kind))
    })
}

/// The design of this kind in `attachment`, which the host reads through the message that carries it.
pub fn attached_design(
    item: &v1::TranscriptItem,
    attachment: &v1::Attachment,
    kind: DesignFileKind,
) -> Result<AkDesignSource, &'static str> {
    let item_id = item.r#ref.as_ref().map_or("", |item| item.id.trim());
    if item_id.is_empty() {
        return Err("The message of this attachment has no ID");
    }
    let artifact = attachment.artifact.as_ref();
    let artifact_id = artifact.map_or("", |artifact| artifact.id.trim());
    if artifact_id.is_empty() {
        return Err("The attachment does not say where its file is");
    }
    let name = attachment.name.trim();
    Ok(AkDesignSource::Attachment {
        title: name.to_owned(),
        item_id: item_id.to_owned(),
        artifact_id: artifact_id.to_owned(),
        sha256: canonical_expected_sha256(attachment.sha256.trim()).to_owned(),
        file_name: name.to_owned(),
        pill: suffix_of(kind),
    })
}

/// The first name that the source gives to the design or to a part of it.
pub fn infer_inline_design_title(source: &str) -> String {
    fn quoted(s: &str) -> Option<&str> {
        let a = s.find('"')? + 1;
        let b = s[a..].find('"')? + a;
        Some(s[a..b].trim()).filter(|c| !c.is_empty())
    }
    let clip = |raw: &str| {
        let mut out: String = raw.chars().take(MAX_TITLE_CHARS).collect();
        if raw.chars().count() > MAX_TITLE_CHARS {
            out.push('…');
        }
        out
    };
    const NAMED: [&str; 7] = [
        "design",
        "artboard",
        "screen",
        "page",
        "frame",
        "doc",
        "component",
    ];
    for line in source.lines().take(32).map(str::trim) {
        if let Some(rest) = line
            .strip_prefix("// @title")
            .or_else(|| line.strip_prefix("# @title"))
        {
            let t = rest.trim().trim_matches('"');
            if !t.is_empty() {
                return clip(t);
            }
        }
        if let Some(q) = NAMED
            .iter()
            .find_map(|kw| {
                line.strip_prefix(kw)
                    .filter(|r| r.starts_with(char::is_whitespace))
                    .and_then(quoted)
            })
            .or_else(|| {
                line.strip_prefix("\"name\"")
                    .and_then(|r| r.split_once(':'))
                    .and_then(|(_, rhs)| quoted(rhs))
            })
        {
            return clip(q);
        }
    }
    "Inline design".to_owned()
}

#[cfg(test)]
#[path = "design_files_tests.rs"]
mod tests;
