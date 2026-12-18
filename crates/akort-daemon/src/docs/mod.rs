//! Project docs under `<repo>/.akort/docs/`: atomic upsert, SQLite/FTS5 index, staleness, disk-wins reconcile.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::Digest;
use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::error::{Rejection, gate_blocked, invalid, issue, not_found, revision_conflict};
use crate::mcp::preamble::{DocHint, DocHintSource, DocKind};
use crate::state::DaemonState;
use crate::storage::{Accepted, Decision, Tx};

pub mod index;
pub mod stale;

pub use index::{for_files, index, list_stale, read, search};

pub(crate) const MAX_BODY_BYTES: usize = 64 * 1024;
pub(crate) const LEAF_TOKEN_CAP: u64 = 1_500;
pub(crate) const FOR_FILES_CAP: usize = 32;
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
pub(crate) const DOCS_DIR: [&str; 2] = [".akort", "docs"];
const TMP_MAX_AGE: chrono::Duration = chrono::Duration::hours(1);
const MAX_PATH_DEPTH: usize = 16;
const INVALID_META_PREFIX: &str = "docs_invalid:";

/// Token estimate used everywhere in docs: bytes / 4.
pub(crate) fn token_estimate(bytes: usize) -> u64 {
    (bytes / 4) as u64
}

/// Storage id `<project_id>:<frontmatter id>`; the wire `DocMeta.id` is the unqualified part.
pub(crate) fn qualify(project_id: &str, id: &str) -> String {
    format!("{project_id}:{id}")
}

pub(crate) fn unqualify<'a>(project_id: &str, doc_id: &'a str) -> &'a str {
    doc_id
        .strip_prefix(project_id)
        .and_then(|rest| rest.strip_prefix(':'))
        .unwrap_or(doc_id)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

fn sql_failed(error: rusqlite::Error) -> Rejection {
    tracing::warn!(%error, "docs sql failed");
    issue(IssueCode::Unsupported)
}

/// Project of a command/read target: `project_id`, else the mission's project.
pub(crate) fn project_for_target(
    state: &DaemonState,
    target: Option<&v1::Target>,
) -> Option<String> {
    let target = target?;
    if let Some(project) = target.project_id.as_deref().filter(|p| !p.is_empty()) {
        return Some(project.to_owned());
    }
    let mission = target.mission_id.as_deref()?;
    state
        .get::<v1::Mission>(mission)
        .map(|m| m.project_id.clone())
        .filter(|p| !p.is_empty())
}

/// The project an agent works in, via its mission.
pub(crate) fn project_for_agent(state: &DaemonState, agent_id: &str) -> Option<String> {
    let mission = &state.internal.agents.get(agent_id)?.mission_id;
    state
        .get::<v1::Mission>(mission)
        .map(|m| m.project_id.clone())
        .filter(|p| !p.is_empty())
}

pub(crate) fn bound_root(
    sql: &Connection,
    project_id: &str,
) -> Result<Option<PathBuf>, rusqlite::Error> {
    sql.query_row(
        "SELECT repo_root FROM project_repo_bindings WHERE project_id = ?1",
        params![project_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map(|root| root.map(PathBuf::from))
}

/// `GATE_BLOCKED` whose blocker ref carries the next step when the project has no repo binding.
pub(crate) fn require_root(sql: &Connection, project_id: &str) -> Result<PathBuf, Rejection> {
    bound_root(sql, project_id)
        .map_err(sql_failed)?
        .ok_or_else(|| {
            gate_blocked(
                v1::Ref {
                    kind: "next_step".into(),
                    id: "owner must bind repo".into(),
                    ..Default::default()
                },
                1,
            )
        })
}

// ---------------------------------------------------------------- validation

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DocError {
    Invalid(String),
    TooLarge(String),
}

impl DocError {
    fn reason(&self) -> &str {
        match self {
            Self::Invalid(r) | Self::TooLarge(r) => r,
        }
    }

    fn rejection(&self) -> Rejection {
        match self {
            Self::Invalid(_) => invalid(),
            Self::TooLarge(_) => issue(IssueCode::SliceTooLarge),
        }
    }
}

fn bad(reason: impl Into<String>) -> DocError {
    DocError::Invalid(reason.into())
}

/// Where a doc file lives: writable `.akort/docs/` or the read-only external `docs/architecture/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DocBase {
    Local,
    External,
}

/// Stored `rel_path` prefix of external docs; `DocPath::parse` rejects a leading `/`, so upsert can never name one.
pub(crate) const EXTERNAL_PREFIX: &str = "/docs/architecture/";
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
const EXTERNAL_DIR: [&str; 2] = ["docs", "architecture"];
const MAX_EXTERNAL_BYTES: usize = 1024 * 1024;

impl DocBase {
    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    fn components(self) -> [&'static str; 2] {
        match self {
            Self::Local => DOCS_DIR,
            Self::External => EXTERNAL_DIR,
        }
    }

    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    fn max_bytes(self) -> usize {
        match self {
            Self::Local => MAX_BODY_BYTES,
            Self::External => MAX_EXTERNAL_BYTES,
        }
    }

    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    fn stored_prefix(self) -> &'static str {
        match self {
            Self::Local => "",
            Self::External => EXTERNAL_PREFIX,
        }
    }
}

/// A validated doc path; `rel` is the stored `rel_path` (relative to `.akort/docs/`, or `EXTERNAL_PREFIX` + path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DocPath {
    pub rel: String,
    pub parents: Vec<String>,
    pub name: String,
    pub base: DocBase,
}

impl DocPath {
    /// A stored `rel_path` of either base.
    pub(crate) fn from_stored(stored: &str) -> Result<Self, DocError> {
        match stored.strip_prefix(EXTERNAL_PREFIX) {
            Some(rest) => {
                let mut path = Self::parse(rest)?;
                path.base = DocBase::External;
                path.rel = stored.to_owned();
                Ok(path)
            }
            None => Self::parse(stored),
        }
    }

    /// A client `rel_path` under `.akort/docs/`.
    pub(crate) fn parse(raw: &str) -> Result<Self, DocError> {
        if raw.is_empty() || raw.len() > 512 {
            return Err(bad("rel_path must be 1..=512 bytes"));
        }
        let mut parts: Vec<String> = Vec::new();
        for part in raw.split('/') {
            if part.is_empty() || part.starts_with('.') || part.contains(['\0', '\\', ':']) {
                return Err(bad(format!("rel_path component {part:?} is not allowed")));
            }
            parts.push(part.to_owned());
        }
        if parts.len() > MAX_PATH_DEPTH {
            return Err(bad("rel_path is too deep"));
        }
        let name = parts.pop().unwrap_or_default();
        if name.len() <= 3 || !name.ends_with(".md") {
            return Err(bad("rel_path must name a .md file"));
        }
        Ok(Self {
            rel: raw.to_owned(),
            parents: parts,
            name,
            base: DocBase::Local,
        })
    }
}

fn kind_from_str(raw: &str) -> Option<v1::DocKind> {
    Some(match raw {
        "overview" => v1::DocKind::Overview,
        "domain" => v1::DocKind::Domain,
        "invariant" => v1::DocKind::Invariant,
        "decision" => v1::DocKind::Decision,
        "runbook" => v1::DocKind::Runbook,
        "external" => v1::DocKind::External,
        _ => return None,
    })
}

pub(crate) fn kind_str(kind: v1::DocKind) -> &'static str {
    match kind {
        v1::DocKind::Overview => "overview",
        v1::DocKind::Domain => "domain",
        v1::DocKind::Invariant => "invariant",
        v1::DocKind::Decision => "decision",
        v1::DocKind::Runbook => "runbook",
        v1::DocKind::External => "external",
    }
}

fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) fn valid_commit(commit: &str) -> bool {
    (4..=64).contains(&commit.len()) && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Normalizes an owned repo path: trailing `/` and `/**` are dropped; globs, `..` and absolute paths are rejected.
pub(crate) fn normalize_owned_path(raw: &str) -> Result<String, DocError> {
    let trimmed = raw.strip_suffix("/**").unwrap_or(raw).trim_end_matches('/');
    let ok = !trimmed.is_empty()
        && !trimmed.starts_with('/')
        && !trimmed.contains(['*', '?', '[', '\0', '\\'])
        && trimmed
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if ok {
        Ok(trimmed.to_owned())
    } else {
        Err(bad(format!(
            "owns_paths entry {raw:?} is not a relative repo path"
        )))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Section {
    pub slug: String,
    pub heading: String,
    pub level: u8,
    pub byte_start: usize,
    pub byte_len: usize,
}

/// A doc that passed validation: frontmatter, Markdown body (after frontmatter) and its sections.
#[derive(Debug, Clone)]
pub(crate) struct ValidDoc {
    pub id: String,
    pub kind: v1::DocKind,
    pub title: String,
    pub summary: String,
    pub owns_paths: Vec<String>,
    pub tags: Vec<String>,
    pub last_verified_commit: Option<String>,
    pub body: String,
    pub sections: Vec<Section>,
    pub sha256: String,
}

impl ValidDoc {
    pub(crate) fn token_estimate(&self) -> u64 {
        token_estimate(self.body.len())
    }
}

const FRONTMATTER_KEYS: [&str; 7] = [
    "id",
    "kind",
    "title",
    "summary",
    "owns_paths",
    "tags",
    "last_verified_commit",
];

fn parse_list(raw: &str) -> Result<Vec<String>, DocError> {
    let inner = raw
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .ok_or_else(|| bad("lists must use [a, b] form"))?;
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    inner
        .split(',')
        .map(|item| {
            let item = item.trim();
            if item.is_empty() || item.contains(['[', ']', '"', '\'']) {
                Err(bad(format!("list item {item:?} is not allowed")))
            } else {
                Ok(item.to_owned())
            }
        })
        .collect()
}

/// Strict hand parser: `---\n` + exactly the seven `key: value` lines (any order) + `---\n`, LF only.
pub(crate) fn validate_doc(bytes: &[u8]) -> Result<ValidDoc, DocError> {
    if bytes.len() > MAX_BODY_BYTES {
        return Err(DocError::TooLarge(format!(
            "body is {} bytes; max {MAX_BODY_BYTES}",
            bytes.len()
        )));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| bad("body is not UTF-8"))?;
    let rest = text
        .strip_prefix("---\n")
        .ok_or_else(|| bad("missing frontmatter opener"))?;
    let close = rest
        .find("\n---\n")
        .map(|at| (at, at + 5))
        .or_else(|| {
            rest.strip_suffix("\n---")
                .map(|head| (head.len(), rest.len()))
        })
        .ok_or_else(|| bad("missing frontmatter closer"))?;
    let (front, body) = (&rest[..close.0], &rest[close.1..]);
    let mut fields: HashMap<&str, &str> = HashMap::new();
    for line in front.split('\n') {
        if line.contains('\r') {
            return Err(bad("frontmatter must use LF line endings"));
        }
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| bad(format!("frontmatter line {line:?} is not key: value")))?;
        let key = key.trim();
        if !FRONTMATTER_KEYS.contains(&key) {
            return Err(bad(format!("unknown frontmatter key {key:?}")));
        }
        if fields.insert(key, value.trim()).is_some() {
            return Err(bad(format!("duplicate frontmatter key {key:?}")));
        }
    }
    if let Some(missing) = FRONTMATTER_KEYS.iter().find(|k| !fields.contains_key(*k)) {
        return Err(bad(format!("missing frontmatter key {missing:?}")));
    }
    let id = fields["id"];
    if !valid_id(id) {
        return Err(bad("id must be 1..=128 of [A-Za-z0-9._-]"));
    }
    let kind = kind_from_str(fields["kind"]).ok_or_else(|| bad("unknown kind"))?;
    if kind == v1::DocKind::External {
        return Err(bad(
            "kind external is reserved for read-only external roots",
        ));
    }
    let (title, summary) = (fields["title"], fields["summary"]);
    if title.is_empty() || summary.is_empty() {
        return Err(bad("title and summary are required"));
    }
    let owns_paths = parse_list(fields["owns_paths"])?
        .iter()
        .map(|p| normalize_owned_path(p))
        .collect::<Result<Vec<_>, _>>()?;
    let tags = parse_list(fields["tags"])?;
    let last_verified_commit = match fields["last_verified_commit"] {
        "" => None,
        commit if valid_commit(commit) => Some(commit.to_ascii_lowercase()),
        _ => return Err(bad("last_verified_commit must be a hex sha")),
    };
    let tokens = token_estimate(body.len());
    // Overview is the hub that links leaves; it is bounded by the 64 KiB body cap, and reads above 1,200 tokens serve its TOC.
    if kind != v1::DocKind::Overview && tokens > LEAF_TOKEN_CAP {
        return Err(DocError::TooLarge(format!(
            "leaf doc is {tokens} tokens; max {LEAF_TOKEN_CAP}"
        )));
    }
    let mut owns_paths = owns_paths;
    owns_paths.sort();
    owns_paths.dedup();
    Ok(ValidDoc {
        id: id.to_owned(),
        kind,
        title: title.to_owned(),
        summary: summary.to_owned(),
        owns_paths,
        tags,
        last_verified_commit,
        sections: parse_sections(body, title, 1),
        body: body.to_owned(),
        sha256: sha256_hex(bytes),
    })
}

/// `arch.<path under docs/architecture without .md, '/' → '.'>`, other bytes → `-`.
pub(crate) fn external_id(path: &DocPath) -> String {
    let inner = path.rel.strip_prefix(EXTERNAL_PREFIX).unwrap_or(&path.rel);
    let stem = inner.strip_suffix(".md").unwrap_or(inner);
    let mapped: String = stem
        .chars()
        .map(|c| match c {
            '/' => '.',
            c if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') => c,
            _ => '-',
        })
        .collect();
    format!("arch.{mapped}")
}

/// Read-only external Markdown: id from path, title from first H1 or stem, summary from first prose line, H2/H3, no token cap.
pub(crate) fn validate_external(bytes: &[u8], path: &DocPath) -> Result<ValidDoc, DocError> {
    if bytes.len() > MAX_EXTERNAL_BYTES {
        return Err(DocError::TooLarge(format!(
            "external doc is {} bytes; max {MAX_EXTERNAL_BYTES}",
            bytes.len()
        )));
    }
    let body = std::str::from_utf8(bytes).map_err(|_| bad("body is not UTF-8"))?;
    let id = external_id(path);
    if !valid_id(&id) {
        return Err(bad("external path does not map to a valid id"));
    }
    let stem = path.name.strip_suffix(".md").unwrap_or(&path.name);
    let title = parse_sections(body, stem, 1)
        .into_iter()
        .find(|s| {
            s.level == 1 && s.byte_start < body.len() && body[s.byte_start..].starts_with('#')
        })
        .map_or_else(|| stem.to_owned(), |s| s.heading);
    let summary = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with("```"))
        .map_or_else(|| title.clone(), |line| line.chars().take(200).collect());
    Ok(ValidDoc {
        id,
        kind: v1::DocKind::External,
        sections: parse_sections(body, &title, 2),
        title,
        summary,
        owns_paths: Vec::new(),
        tags: vec!["external".into()],
        last_verified_commit: None,
        body: body.to_owned(),
        sha256: sha256_hex(bytes),
    })
}

fn slugify(heading: &str) -> String {
    let mut slug = String::new();
    for ch in heading.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            slug.push(ch);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 64 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "section".into()
    } else {
        slug.into()
    }
}

fn atx_heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if !(1..=3).contains(&hashes) {
        return None;
    }
    let rest = &line[hashes..];
    if !(rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')) {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim();
    (!text.is_empty()).then_some((hashes as u8, text))
}

/// ATX sections at `min_level..=3` outside code fences; text before the first is an `intro` section titled by the doc.
pub(crate) fn parse_sections(body: &str, title: &str, min_level: u8) -> Vec<Section> {
    let mut starts: Vec<(usize, u8, String)> = Vec::new();
    let mut fence: Option<&str> = None;
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        let indented = trimmed.len() - trimmed.trim_start_matches(' ').len();
        let lead = trimmed.trim_start_matches(' ');
        if indented <= 3 {
            let marker = ["```", "~~~"].into_iter().find(|m| lead.starts_with(m));
            match (fence, marker) {
                (None, Some(m)) => fence = Some(m),
                (Some(open), Some(m)) if open == m => fence = None,
                (None, None) if indented == 0 => {
                    if let Some((level, text)) = atx_heading(trimmed)
                        && level >= min_level
                    {
                        starts.push((offset, level, text.to_owned()));
                    }
                }
                _ => {}
            }
        }
        offset += line.len();
    }
    let first = starts.first().map_or(body.len(), |s| s.0);
    let has_intro = !body[..first].trim().is_empty();
    if has_intro {
        starts.insert(0, (0, 1, title.to_owned()));
    }
    let mut emitted: HashSet<String> = HashSet::new();
    let mut sections = Vec::with_capacity(starts.len());
    for (i, (start, level, heading)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(body.len(), |next| next.0);
        let base = if i == 0 && has_intro {
            "intro".to_owned()
        } else {
            slugify(heading)
        };
        let slug = (1..)
            .map(|n| {
                if n == 1 {
                    base.clone()
                } else {
                    format!("{base}-{n}")
                }
            })
            .find(|candidate| !emitted.contains(candidate))
            .unwrap_or_default();
        emitted.insert(slug.clone());
        sections.push(Section {
            slug,
            heading: heading.clone(),
            level: *level,
            byte_start: *start,
            byte_len: end - start,
        });
    }
    sections
}

// ---------------------------------------------------------------- index writes

/// Indexed row identity of one doc file.
#[derive(Debug, Clone)]
pub(crate) struct IndexedRow {
    pub doc_id: String,
    pub revision: u64,
    pub sha256: String,
}

pub(crate) fn row_by_path(
    sql: &Connection,
    project_id: &str,
    rel: &str,
) -> Result<Option<IndexedRow>, rusqlite::Error> {
    sql.query_row(
        "SELECT doc_id, revision, content_sha256 FROM project_docs WHERE project_id = ?1 AND rel_path = ?2",
        params![project_id, rel],
        |row| {
            Ok(IndexedRow {
                doc_id: row.get(0)?,
                revision: row.get::<_, i64>(1)? as u64,
                sha256: row.get(2)?,
            })
        },
    )
    .optional()
}

fn rel_of_doc(sql: &Connection, doc_id: &str) -> Result<Option<String>, rusqlite::Error> {
    sql.query_row(
        "SELECT rel_path FROM project_docs WHERE doc_id = ?1",
        params![doc_id],
        |row| row.get(0),
    )
    .optional()
}

pub(crate) fn remove_doc(sql: &Connection, doc_id: &str) -> Result<(), rusqlite::Error> {
    // FTS rows share their section's rowid, so this delete uses the sections PK instead of scanning the UNINDEXED doc_id.
    sql.execute(
        "DELETE FROM project_docs_fts WHERE rowid IN (SELECT rowid FROM project_doc_sections WHERE doc_id = ?1)",
        params![doc_id],
    )?;
    for table in [
        "project_docs",
        "project_doc_bodies",
        "project_doc_sections",
        "project_doc_paths",
    ] {
        sql.execute(
            &format!("DELETE FROM {table} WHERE doc_id = ?1"),
            params![doc_id],
        )?;
    }
    Ok(())
}

/// Replaces every index row of the doc at `rel` (metadata, body, sections, paths, FTS) with `doc` at `revision`.
pub(crate) fn write_index(
    sql: &Connection,
    project_id: &str,
    rel: &str,
    doc: &ValidDoc,
    revision: u64,
) -> Result<(), rusqlite::Error> {
    let doc_id = qualify(project_id, &doc.id);
    if let Some(previous) = row_by_path(sql, project_id, rel)? {
        remove_doc(sql, &previous.doc_id)?;
    }
    remove_doc(sql, &doc_id)?;
    sql.execute(
        "INSERT INTO project_docs (doc_id, project_id, rel_path, kind, title, summary, tags_json, content_sha256,
           token_estimate, last_verified_commit, stale, stale_files_json, revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, '[]', ?11)",
        params![
            doc_id,
            project_id,
            rel,
            kind_str(doc.kind),
            doc.title,
            doc.summary,
            serde_json::to_string(&doc.tags).unwrap_or_else(|_| "[]".into()),
            doc.sha256,
            doc.token_estimate() as i64,
            doc.last_verified_commit,
            revision as i64,
        ],
    )?;
    sql.execute(
        "INSERT INTO project_doc_bodies (doc_id, body) VALUES (?1, ?2)",
        params![doc_id, doc.body.as_bytes()],
    )?;
    let mut path_stmt =
        sql.prepare_cached("INSERT INTO project_doc_paths (doc_id, path_prefix) VALUES (?1, ?2)")?;
    for prefix in &doc.owns_paths {
        path_stmt.execute(params![doc_id, prefix])?;
    }
    let mut section_stmt = sql.prepare_cached(
        "INSERT INTO project_doc_sections (doc_id, section_slug, ordinal, heading, level, byte_start, byte_len, token_estimate)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    let mut fts_stmt = sql.prepare_cached(
        "INSERT INTO project_docs_fts (rowid, doc_id, section_slug, heading, body) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for (ordinal, section) in doc.sections.iter().enumerate() {
        let text = &doc.body[section.byte_start..section.byte_start + section.byte_len];
        section_stmt.execute(params![
            doc_id,
            section.slug,
            ordinal as i64,
            section.heading,
            section.level,
            section.byte_start as i64,
            section.byte_len as i64,
            token_estimate(section.byte_len) as i64,
        ])?;
        let rowid = sql.last_insert_rowid();
        fts_stmt.execute(params![rowid, doc_id, section.slug, section.heading, text])?;
    }
    Ok(())
}

fn invalid_key(project_id: &str, rel: &str) -> String {
    format!("{INVALID_META_PREFIX}{project_id}:{rel}")
}

/// Invalid disk docs are dropped from the index and recorded in `meta` as `docs_invalid:<project>:<rel>` → `{sha256, reason}`.
fn mark_invalid(
    sql: &Connection,
    project_id: &str,
    rel: &str,
    sha256: &str,
    reason: &str,
) -> Result<(), rusqlite::Error> {
    let value = serde_json::json!({ "sha256": sha256, "reason": reason }).to_string();
    sql.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![invalid_key(project_id, rel), value],
    )?;
    Ok(())
}

fn clear_invalid(sql: &Connection, project_id: &str, rel: &str) -> Result<(), rusqlite::Error> {
    sql.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![invalid_key(project_id, rel)],
    )?;
    Ok(())
}

/// `rel → reason` for the project's docs that failed validation on disk.
pub(crate) fn invalid_docs(
    sql: &Connection,
    project_id: &str,
) -> Result<BTreeMap<String, (String, String)>, rusqlite::Error> {
    let prefix = format!("{INVALID_META_PREFIX}{project_id}:");
    let mut stmt = sql.prepare("SELECT key, value FROM meta WHERE key >= ?1 AND key < ?2")?;
    let upper = format!("{INVALID_META_PREFIX}{project_id};");
    let rows = stmt.query_map(params![prefix, upper], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (key, value) = row?;
        let parsed: serde_json::Value = serde_json::from_str(&value).unwrap_or_default();
        let field = |name: &str| parsed[name].as_str().unwrap_or_default().to_owned();
        out.insert(
            key[prefix.len()..].to_owned(),
            (field("sha256"), field("reason")),
        );
    }
    Ok(out)
}

const REVISION_META_PREFIX: &str = "docs_rev:";
const ID_CLASH: &str = "id-clash: ";

fn tombstone_key(project_id: &str, rel: &str) -> String {
    format!("{REVISION_META_PREFIX}{project_id}:{rel}")
}

/// Last revision of a `rel` whose row was dropped; keeps CAS monotonic across delete → recreate.
fn tombstone(sql: &Connection, project_id: &str, rel: &str) -> Result<u64, rusqlite::Error> {
    let value: Option<String> = sql
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![tombstone_key(project_id, rel)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.and_then(|v| v.parse().ok()).unwrap_or(0))
}

/// The CAS revision of `rel`: its row's, else the tombstone left when the row was dropped.
pub(crate) fn current_revision(
    sql: &Connection,
    project_id: &str,
    rel: &str,
    existing: Option<&IndexedRow>,
) -> Result<u64, rusqlite::Error> {
    match existing {
        Some(row) => Ok(row.revision),
        None => tombstone(sql, project_id, rel),
    }
}

/// Removes the indexed doc at `rel` and records its revision as the tombstone for `rel`.
fn drop_row(
    sql: &Connection,
    project_id: &str,
    rel: &str,
    row: &IndexedRow,
) -> Result<(), rusqlite::Error> {
    remove_doc(sql, &row.doc_id)?;
    let floor = tombstone(sql, project_id, rel)?.max(row.revision + 1);
    sql.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![tombstone_key(project_id, rel), floor.to_string()],
    )?;
    Ok(())
}

/// Indexes `doc` at `rel` with `revision`; the live row now carries the lineage, so the tombstone goes.
fn index_at(
    sql: &Connection,
    project_id: &str,
    rel: &str,
    doc: &ValidDoc,
    revision: u64,
) -> Result<(), rusqlite::Error> {
    write_index(sql, project_id, rel, doc, revision)?;
    clear_invalid(sql, project_id, rel)?;
    sql.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![tombstone_key(project_id, rel)],
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reindexed {
    Unchanged,
    Indexed { revision: u64 },
    Removed,
    Invalid(String),
}

/// Disk wins: reindex, drop + mark invalid, or remove; an id held by a rel whose file is gone is a move (lineage carried).
pub(crate) fn reindex_path(
    sql: &Connection,
    project_id: &str,
    root: &Path,
    rel: &DocPath,
) -> Result<Reindexed, rusqlite::Error> {
    let existing = row_by_path(sql, project_id, &rel.rel)?;
    let bytes = match disk::read_doc(root, rel) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            if let Some(row) = &existing {
                drop_row(sql, project_id, &rel.rel, row)?;
            }
            clear_invalid(sql, project_id, &rel.rel)?;
            return Ok(Reindexed::Removed);
        }
        Err(error) => {
            let reason = error.reason();
            if let Some(row) = &existing {
                drop_row(sql, project_id, &rel.rel, row)?;
            }
            mark_invalid(sql, project_id, &rel.rel, "", &reason)?;
            return Ok(Reindexed::Invalid(reason));
        }
    };
    let sha = sha256_hex(&bytes);
    if existing.as_ref().is_some_and(|row| row.sha256 == sha) {
        clear_invalid(sql, project_id, &rel.rel)?;
        return Ok(Reindexed::Unchanged);
    }
    let validated = match rel.base {
        DocBase::Local => validate_doc(&bytes),
        DocBase::External => validate_external(&bytes, rel),
    };
    let mut revision = current_revision(sql, project_id, &rel.rel, existing.as_ref())?;
    let checked = match validated {
        Ok(doc) => match rel_of_doc(sql, &qualify(project_id, &doc.id))? {
            Some(other) if other != rel.rel => {
                let source_gone = DocPath::from_stored(&other)
                    .is_ok_and(|path| matches!(disk::read_doc(root, &path), Ok(None)));
                match row_by_path(sql, project_id, &other)? {
                    Some(source) if source_gone => {
                        revision = revision.max(source.revision);
                        drop_row(sql, project_id, &other, &source)?;
                        clear_invalid(sql, project_id, &other)?;
                        Ok(doc)
                    }
                    _ => Err(bad(format!(
                        "{ID_CLASH}id {:?} is already used by {other}",
                        doc.id
                    ))),
                }
            }
            _ => Ok(doc),
        },
        Err(error) => Err(error),
    };
    match checked {
        Ok(mut doc) => {
            if rel.base == DocBase::External
                && let Some(row) = &existing
            {
                // External files carry no frontmatter, so their verified commit lives only in the index.
                doc.last_verified_commit = sql.query_row(
                    "SELECT last_verified_commit FROM project_docs WHERE doc_id = ?1",
                    params![row.doc_id],
                    |r| r.get(0),
                )?;
            }
            index_at(sql, project_id, &rel.rel, &doc, revision + 1)?;
            Ok(Reindexed::Indexed {
                revision: revision + 1,
            })
        }
        Err(error) => {
            if let Some(row) = &existing {
                drop_row(sql, project_id, &rel.rel, row)?;
            }
            mark_invalid(sql, project_id, &rel.rel, &sha, error.reason())?;
            tracing::warn!(project_id, rel = %rel.rel, reason = error.reason(), "doc dropped from index");
            Ok(Reindexed::Invalid(error.reason().to_owned()))
        }
    }
}

/// `reindex_path` in a savepoint: a SQL failure rolls back only this doc, which is dropped and marked invalid for retry.
pub(crate) fn reindex_isolated(
    sql: &Connection,
    project_id: &str,
    root: &Path,
    rel: &DocPath,
) -> Reindexed {
    let attempt = sql
        .execute_batch("SAVEPOINT docs_one")
        .and_then(|()| reindex_path(sql, project_id, root, rel));
    match attempt {
        Ok(outcome) => match sql.execute_batch("RELEASE docs_one") {
            Ok(()) => outcome,
            Err(error) => Reindexed::Invalid(format!("sql: {error}")),
        },
        Err(error) => {
            let reason = format!("sql: {error}");
            tracing::warn!(project_id, rel = %rel.rel, %reason, "doc reindex failed; marked invalid");
            let _ = sql.execute_batch("ROLLBACK TO docs_one; RELEASE docs_one");
            // The rolled-back row stays (keeping DB-only state like an external verified commit); its sha mismatch retries.
            if let Err(error) = mark_invalid(sql, project_id, &rel.rel, "", &reason) {
                tracing::warn!(project_id, rel = %rel.rel, %error, "doc could not be marked invalid");
            }
            Reindexed::Invalid(reason)
        }
    }
}

fn indexed_paths(
    sql: &Connection,
    project_id: &str,
) -> Result<HashMap<String, String>, rusqlite::Error> {
    let mut stmt = sql.prepare_cached(
        "SELECT rel_path, content_sha256 FROM project_docs WHERE project_id = ?1",
    )?;
    let rows = stmt.query_map(params![project_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

/// Both bases' doc files (stored rel paths); local temp files older than `gc_before` are removed on the way.
pub(crate) fn walk_all(root: &Path, gc_before: Option<i64>) -> Walk {
    let mut walk = disk::walk(root, DocBase::Local, gc_before);
    walk.docs
        .extend(disk::walk(root, DocBase::External, None).docs);
    walk.docs.sort();
    walk
}

/// Reindexes `.akort/docs/**` and read-only `docs/architecture/**`, dropping rows whose file is gone; returns indexed count.
pub(crate) fn reindex_project(
    sql: &Connection,
    project_id: &str,
    root: &Path,
) -> Result<u64, rusqlite::Error> {
    let walk = walk_all(root, None);
    let mut seen = HashSet::new();
    let mut indexed = 0u64;
    let gone: Vec<String> = indexed_paths(sql, project_id)?
        .into_keys()
        .filter(|rel| walk.docs.binary_search(rel).is_err())
        .collect();
    for rel in walk.docs.iter().chain(&gone) {
        let Ok(path) = DocPath::from_stored(rel) else {
            continue;
        };
        seen.insert(rel.clone());
        if matches!(
            reindex_isolated(sql, project_id, root, &path),
            Reindexed::Indexed { .. } | Reindexed::Unchanged
        ) {
            indexed += 1;
        }
    }
    for rel in invalid_docs(sql, project_id)?.into_keys() {
        if !seen.contains(&rel) {
            clear_invalid(sql, project_id, &rel)?;
        }
    }
    Ok(indexed)
}

// ---------------------------------------------------------------- commands

fn command_project(tx: &Tx, meta: Option<&v1::CommandMeta>) -> Result<String, Rejection> {
    project_for_target(tx.state(), meta.and_then(|m| m.target.as_ref())).ok_or_else(invalid)
}

fn doc_ref(tx: &Tx, id: &str, revision: u64) -> v1::Ref {
    tx.make_ref("project_doc", id, revision)
}

/// `DocsService.Upsert`: validate, index in the tx, then atomically write the Markdown file last.
pub fn upsert(tx: &mut Tx, request: &v1::DocsUpsertRequest) -> Decision {
    let project = command_project(tx, request.meta.as_ref())?;
    let root = require_root(tx.sql, &project)?;
    let rel = DocPath::parse(&request.rel_path).map_err(|e| e.rejection())?;
    let doc = validate_doc(&request.body).map_err(|e| e.rejection())?;
    let on_disk = disk::read_doc(&root, &rel).map_err(|e| e.rejection())?;
    let existing = row_by_path(tx.sql, &project, &rel.rel).map_err(sql_failed)?;
    // Disk wins: a live row whose file is gone is already a deletion, at the revision reconcile will tombstone.
    let deleted = match &existing {
        Some(row) if on_disk.is_none() => Some(row.revision + 1),
        Some(_) => None,
        None => Some(tombstone(tx.sql, &project, &rel.rel).map_err(sql_failed)?).filter(|t| *t > 0),
    };
    let current = deleted
        .or(existing.as_ref().map(|row| row.revision))
        .unwrap_or(0);
    if request.expected_revision != current {
        let conflict = revision_conflict(current);
        return Err(match deleted {
            Some(_) => conflict.with_blockers(v1::Ref {
                kind: "next_step".into(),
                id: "doc was deleted; re-read, then recreate with expected_revision = current_revision".into(),
                ..Default::default()
            }),
            None => conflict,
        });
    }
    // A file the index does not reflect is an unreconciled disk edit; the new body itself is a retried commit.
    if let Some(bytes) = &on_disk {
        let disk_sha = sha256_hex(bytes);
        if disk_sha != doc.sha256 && existing.as_ref().is_none_or(|row| row.sha256 != disk_sha) {
            return Err(revision_conflict(current));
        }
    }
    let doc_id = qualify(&project, &doc.id);
    if let Some(other) = rel_of_doc(tx.sql, &doc_id).map_err(sql_failed)?
        && other != rel.rel
    {
        return Err(invalid().with_winner(doc_ref(tx, &doc.id, 0)));
    }
    if existing
        .as_ref()
        .is_some_and(|row| row.sha256 == doc.sha256 && row.doc_id == doc_id)
        && on_disk.is_some()
    {
        return Ok(Accepted::completed(
            current,
            Some(doc_ref(tx, &doc.id, current)),
        ));
    }
    let revision = current + 1;
    index_at(tx.sql, &project, &rel.rel, &doc, revision).map_err(sql_failed)?;
    disk::atomic_write(&root, &rel, &request.body).map_err(|error| error.rejection())?;
    Ok(Accepted::completed(
        revision,
        Some(doc_ref(tx, &doc.id, revision)),
    ))
}

/// `DocsService.MarkVerified`: re-validates sha256 and records `last_verified_commit`.
pub fn mark_verified(tx: &mut Tx, request: &v1::DocsMarkVerifiedRequest) -> Decision {
    let project = command_project(tx, request.meta.as_ref())?;
    if !valid_id(&request.doc_id) || !valid_commit(&request.commit) {
        return Err(invalid());
    }
    let root = require_root(tx.sql, &project)?;
    let doc_id = qualify(&project, &request.doc_id);
    let rel = rel_of_doc(tx.sql, &doc_id)
        .map_err(sql_failed)?
        .ok_or_else(not_found)?;
    let path = DocPath::from_stored(&rel).map_err(|e| e.rejection())?;
    match reindex_path(tx.sql, &project, &root, &path).map_err(sql_failed)? {
        Reindexed::Unchanged | Reindexed::Indexed { .. } => {}
        Reindexed::Removed => return Err(not_found()),
        Reindexed::Invalid(_) => return Err(invalid()),
    }
    let row = row_by_path(tx.sql, &project, &rel)
        .map_err(sql_failed)?
        .filter(|row| row.doc_id == doc_id)
        .ok_or_else(not_found)?;
    tx.sql
        .execute(
            "UPDATE project_docs SET last_verified_commit = ?2, stale = 0, stale_files_json = '[]' WHERE doc_id = ?1",
            params![doc_id, request.commit.to_ascii_lowercase()],
        )
        .map_err(sql_failed)?;
    Ok(Accepted::completed(
        row.revision,
        Some(doc_ref(tx, &request.doc_id, row.revision)),
    ))
}

/// `DocsService.RebuildIndex`: re-indexes `.akort/docs/**` and configured external roots.
pub fn rebuild_index(tx: &mut Tx, request: &v1::DocsRebuildIndexRequest) -> Decision {
    let project = command_project(tx, request.meta.as_ref())?;
    let root = require_root(tx.sql, &project)?;
    let indexed = reindex_project(tx.sql, &project, &root).map_err(sql_failed)?;
    Ok(Accepted::completed(
        indexed,
        Some(tx.make_ref("docs_index", &project, indexed)),
    ))
}

/// `DocsService.SetProjectRepo` (OwnerOnly): resolves the Owner's absolute root once and stores that canonical git root; walks below it never follow symlinks.
pub fn set_project_repo(tx: &mut Tx, request: &v1::SetProjectRepoRequest) -> Decision {
    if request.project_id.is_empty() {
        return Err(invalid());
    }
    if tx.get::<v1::Project>(&request.project_id).is_none() {
        return Err(not_found());
    }
    let requested = Path::new(&request.repo_root);
    if !requested.is_absolute() {
        return Err(invalid());
    }
    let root = std::fs::canonicalize(requested).map_err(|_| invalid())?;
    match disk::is_repo(&root) {
        Ok(true) => {}
        Ok(false) | Err(_) => return Err(invalid()),
    }
    let canonical = root.to_str().ok_or_else(invalid)?.to_owned();
    bind_repo(tx, &request.project_id, &canonical)?;
    Ok(Accepted::completed(
        0,
        Some(tx.make_ref("project_repo_binding", &request.project_id, 0)),
    ))
}

#[cfg(unix)]
pub(crate) use disk::open_root;

/// `workspace_ref.kind` of a project whose workspace is its repo binding; only import creates it.
pub const REPO_BINDING_KIND: &str = "repo_binding";

/// The one writer of `project_repo_bindings`; a `repo_binding` workspace mirror moves with it in the same tx.
pub(crate) fn bind_repo(tx: &mut Tx, project_id: &str, root: &str) -> Result<(), Rejection> {
    tx.sql
        .execute(
            "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (project_id) DO UPDATE SET repo_root = excluded.repo_root, updated_at = excluded.updated_at",
            params![project_id, root, tx.now.to_rfc3339()],
        )
        .map_err(sql_failed)?;
    let Some(mut project) = tx.get::<v1::Project>(project_id).cloned() else {
        return Ok(());
    };
    if let Some(workspace) = project
        .workspace_ref
        .as_mut()
        .filter(|w| w.kind == REPO_BINDING_KIND && w.id != root)
    {
        workspace.id = root.to_owned();
        if let Some(r) = project.r#ref.as_mut() {
            r.revision += 1;
        }
        tx.put(project);
    }
    Ok(())
}

pub(crate) fn unbind_repo(tx: &Tx, project_id: &str) -> Result<(), Rejection> {
    tx.sql
        .execute(
            "DELETE FROM project_repo_bindings WHERE project_id = ?1",
            params![project_id],
        )
        .map_err(sql_failed)?;
    Ok(())
}

/// Any project already bound to `root`.
pub(crate) fn project_bound_to(sql: &Connection, root: &str) -> Result<Option<String>, Rejection> {
    sql.query_row(
        "SELECT project_id FROM project_repo_bindings WHERE repo_root = ?1 ORDER BY project_id LIMIT 1",
        params![root],
        |row| row.get(0),
    )
    .optional()
    .map_err(sql_failed)
}

// ---------------------------------------------------------------- reconcile

struct ProjectScan {
    project_id: String,
    root: PathBuf,
    dirty: Vec<String>,
}

/// Hashes disk against the index outside the writer (GCing old temps); id clashes always retry since the holder may move.
fn scan_project(
    project_id: String,
    root: PathBuf,
    indexed: HashMap<String, String>,
    invalid: BTreeMap<String, (String, String)>,
    now: chrono::DateTime<chrono::Utc>,
) -> ProjectScan {
    let walk = walk_all(&root, Some((now - TMP_MAX_AGE).timestamp()));
    let mut dirty = Vec::new();
    let mut seen = HashSet::new();
    for rel in walk.docs {
        let Ok(path) = DocPath::from_stored(&rel) else {
            continue;
        };
        let sha = match disk::read_doc(&root, &path) {
            Ok(Some(bytes)) => sha256_hex(&bytes),
            Ok(None) => continue,
            Err(_) => String::new(),
        };
        // A stale invalid marker beside matching indexed bytes still needs a pass to clear it.
        let known = (indexed.get(&rel) == Some(&sha) && !invalid.contains_key(&rel))
            || invalid.get(&rel).is_some_and(|(recorded, reason)| {
                *recorded == sha && !sha.is_empty() && !reason.starts_with(ID_CLASH)
            });
        if !known {
            dirty.push(rel.clone());
        }
        seen.insert(rel);
    }
    dirty.extend(
        indexed
            .keys()
            .chain(invalid.keys())
            .filter(|rel| !seen.contains(*rel))
            .cloned(),
    );
    // Present files go first so a move finds its source row and carries its revision before the source is dropped.
    dirty.sort_by_key(|rel| (!seen.contains(rel), rel.clone()));
    dirty.dedup();
    ProjectScan {
        project_id,
        root,
        dirty,
    }
}

/// Reconciles one project; every doc is isolated, so only infrastructure failures surface.
async fn reconcile_project(
    daemon: &AkortDaemon,
    project_id: String,
    root: PathBuf,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), Status> {
    if !disk::is_repo(&root).unwrap_or(false) {
        tracing::warn!(project_id, root = %root.display(), "docs reconcile skipped: repo root unavailable");
        return Ok(());
    }
    let lookup = project_id.clone();
    let (indexed, invalid) = daemon
        .query_ledger(move |sql| Ok((indexed_paths(sql, &lookup)?, invalid_docs(sql, &lookup)?)))
        .await?;
    let scan =
        tokio::task::spawn_blocking(move || scan_project(project_id, root, indexed, invalid, now))
            .await
            .map_err(|error| Status::internal(format!("docs reconcile scan failed: {error}")))?;
    if scan.dirty.is_empty() {
        return Ok(());
    }
    daemon
        .host(move |tx| {
            for rel in &scan.dirty {
                if let Ok(path) = DocPath::from_stored(rel) {
                    reindex_isolated(tx.sql, &scan.project_id, &scan.root, &path);
                }
            }
            Ok(())
        })
        .await?
        .map_err(crate::error::issue_status)
}

/// Boot/maintenance, disk wins: reindex mismatched files and drop old temp files; one project's failure never aborts the pass.
pub async fn reconcile(daemon: &AkortDaemon) -> Result<(), Status> {
    let bindings: Vec<(String, String)> = daemon
        .query_ledger(|sql| {
            let mut stmt =
                sql.prepare("SELECT project_id, repo_root FROM project_repo_bindings")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
    let now = daemon.now();
    for (project_id, root) in bindings {
        let label = project_id.clone();
        if let Err(status) = reconcile_project(daemon, project_id, PathBuf::from(root), now).await {
            tracing::warn!(project_id = label, %status, "docs reconcile failed for project");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- meta rows (shared by reads and hints)

pub(crate) const META_COLUMNS: &str = "doc_id, rel_path, kind, title, summary, tags_json, token_estimate, \
     last_verified_commit, stale, stale_files_json, revision";

/// Builds a wire `DocMeta` from a `META_COLUMNS` row; `owns_paths` comes from `project_doc_paths`.
pub(crate) fn meta_from_row(
    sql: &Connection,
    project_id: &str,
    row: &rusqlite::Row<'_>,
) -> Result<v1::DocMeta, rusqlite::Error> {
    let doc_id: String = row.get(0)?;
    let json_list = |raw: String| serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default();
    let kind = kind_from_str(&row.get::<_, String>(2)?);
    let mut paths = sql.prepare_cached(
        "SELECT path_prefix FROM project_doc_paths WHERE doc_id = ?1 ORDER BY path_prefix",
    )?;
    let owns_paths = paths
        .query_map(params![doc_id], |r| r.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    Ok(v1::DocMeta {
        id: unqualify(project_id, &doc_id).to_owned(),
        kind: kind.map(|k| k as i32),
        title: row.get(3)?,
        summary: row.get(4)?,
        owns_paths,
        tags: json_list(row.get(5)?),
        last_verified_commit: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
        stale: row.get::<_, i64>(8)? != 0,
        stale_files: json_list(row.get(9)?),
        token_estimate: row.get::<_, i64>(6)? as u64,
        revision: row.get::<_, i64>(10)? as u64,
        rel_path: row.get(1)?,
    })
}

/// Every ancestor prefix of each repo path (the path itself included), for exact lookups on the prefix index.
pub(crate) const MAX_QUERY_PATHS: usize = 64;
pub(crate) const MAX_QUERY_PATH_BYTES: usize = 1024;
pub(crate) const MAX_QUERY_PATH_SEGMENTS: usize = 32;

/// Every ancestor prefix of each path, for exact prefix-index lookups; input is bounded first (≤ 64 × 1 KiB × 32 segments).
pub(crate) fn candidate_prefixes(paths: &[String]) -> Result<Vec<String>, DocError> {
    if paths.len() > MAX_QUERY_PATHS {
        return Err(bad(format!("at most {MAX_QUERY_PATHS} paths")));
    }
    if let Some(path) = paths
        .iter()
        .find(|p| p.len() > MAX_QUERY_PATH_BYTES || p.split('/').count() > MAX_QUERY_PATH_SEGMENTS)
    {
        return Err(bad(format!(
            "path {:?}… exceeds {MAX_QUERY_PATH_BYTES} bytes or {MAX_QUERY_PATH_SEGMENTS} segments",
            path.chars().take(64).collect::<String>()
        )));
    }
    let mut out = HashSet::new();
    for path in paths {
        let path = path.trim_start_matches("./").trim_end_matches('/');
        if path.is_empty() {
            continue;
        }
        let mut end = path.len();
        loop {
            out.insert(path[..end].to_owned());
            match path[..end].rfind('/') {
                Some(cut) => end = cut,
                None => break,
            }
        }
    }
    let mut out: Vec<String> = out.into_iter().collect();
    out.sort();
    Ok(out)
}

/// Deterministic work totals for one [`docs_for_paths_counted`] call: prefix probes and SQLite VM steps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct QueryWork {
    pub prefixes: usize,
    pub vm_steps: i64,
}

/// Docs whose `owns_paths` prefix-match any path (or the project's invariants when `paths` is empty), invariants first.
pub(crate) fn docs_for_paths(
    sql: &Connection,
    project_id: &str,
    paths: &[String],
    limit: usize,
) -> Result<(Vec<v1::DocMeta>, bool), crate::error::DaemonError> {
    let (rows, truncated, _) = docs_for_paths_counted(sql, project_id, paths, limit)?;
    Ok((rows, truncated))
}

/// [`docs_for_paths`], also reporting deterministic work (`StatementStatus::VmStep`) for budget tests.
pub(crate) fn docs_for_paths_counted(
    sql: &Connection,
    project_id: &str,
    paths: &[String],
    limit: usize,
) -> Result<(Vec<v1::DocMeta>, bool, QueryWork), crate::error::DaemonError> {
    let fetch = (limit + 1) as i64;
    let mut rows = Vec::new();
    let mut work = QueryWork::default();
    if paths.is_empty() {
        let mut stmt = sql.prepare_cached(&format!(
            "SELECT {META_COLUMNS} FROM project_docs WHERE project_id = ?1 AND kind = 'invariant'
             ORDER BY doc_id LIMIT ?2"
        ))?;
        stmt.reset_status(rusqlite::StatementStatus::VmStep);
        {
            let mut query = stmt.query(params![project_id, fetch])?;
            while let Some(row) = query.next()? {
                rows.push(meta_from_row(sql, project_id, row)?);
            }
        }
        work.vm_steps = i64::from(stmt.get_status(rusqlite::StatementStatus::VmStep));
    } else {
        let prefixes = candidate_prefixes(paths).map_err(|e| e.rejection())?;
        work.prefixes = prefixes.len();
        if prefixes.is_empty() {
            return Ok((Vec::new(), false, work));
        }
        let holders = vec!["?"; prefixes.len()].join(",");
        let mut stmt = sql.prepare(&format!(
            "SELECT {META_COLUMNS} FROM project_docs WHERE project_id = ? AND doc_id IN
               (SELECT doc_id FROM project_doc_paths WHERE path_prefix IN ({holders}))
             ORDER BY kind <> 'invariant', doc_id LIMIT ?"
        ))?;
        stmt.reset_status(rusqlite::StatementStatus::VmStep);
        {
            let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(prefixes.len() + 2);
            values.push(&project_id);
            for prefix in &prefixes {
                values.push(prefix);
            }
            values.push(&fetch);
            let mut query = stmt.query(values.as_slice())?;
            while let Some(row) = query.next()? {
                rows.push(meta_from_row(sql, project_id, row)?);
            }
        }
        work.vm_steps = i64::from(stmt.get_status(rusqlite::StatementStatus::VmStep));
    }
    let truncated = rows.len() > limit;
    rows.truncate(limit);
    Ok((rows, truncated, work))
}

// ---------------------------------------------------------------- hints

/// Turn-1 doc hints from the docs index.
pub struct DocHints {
    daemon: Arc<AkortDaemon>,
    reader: parking_lot::Mutex<Option<Connection>>,
}

impl DocHints {
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        Self {
            daemon,
            reader: parking_lot::Mutex::new(None),
        }
    }

    fn query(
        &self,
        project_id: &str,
        files: &[String],
    ) -> Result<Vec<DocHint>, crate::error::DaemonError> {
        let mut reader = self.reader.lock();
        if reader.is_none() {
            let conn = Connection::open_with_flags(
                self.daemon.database_path(),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.busy_timeout(std::time::Duration::from_millis(250))?;
            *reader = Some(conn);
        }
        let Some(conn) = reader.as_ref() else {
            return Ok(Vec::new());
        };
        let (rows, _) = docs_for_paths(conn, project_id, files, FOR_FILES_CAP)?;
        Ok(rows
            .into_iter()
            .map(|meta| DocHint {
                kind: if meta.kind == Some(v1::DocKind::Invariant as i32) {
                    DocKind::Invariant
                } else {
                    DocKind::Background
                },
                id: meta.id,
                summary: meta.summary,
            })
            .collect())
    }
}

impl DocHintSource for DocHints {
    /// Metadata only: prefix matches on `files`, or the project's invariant docs when `files` is empty.
    fn matching_doc_ids(&self, agent_id: &str, files: &[String]) -> Vec<DocHint> {
        let Some(project) = self.daemon.read(|state| project_for_agent(state, agent_id)) else {
            return Vec::new();
        };
        self.query(&project, files).unwrap_or_else(|error| {
            tracing::warn!(%error, agent_id, "doc hints unavailable");
            Vec::new()
        })
    }
}

// ---------------------------------------------------------------- disk

#[derive(Debug)]
pub(crate) enum DiskError {
    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    Escape(String),
    Io(std::io::Error),
}

impl DiskError {
    fn reason(&self) -> String {
        match self {
            Self::Escape(reason) => reason.clone(),
            Self::Io(error) => format!("io: {error}"),
        }
    }

    fn rejection(&self) -> Rejection {
        match self {
            Self::Escape(_) => invalid(),
            Self::Io(error) => {
                tracing::warn!(%error, "doc write failed");
                gate_blocked(
                    v1::Ref {
                        kind: "docs_io".into(),
                        id: error.kind().to_string(),
                        ..Default::default()
                    },
                    1,
                )
            }
        }
    }
}

pub(crate) struct Walk {
    pub docs: Vec<String>,
    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    pub removed_temps: usize,
}

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
pub(crate) fn is_temp_name(name: &str) -> bool {
    name.starts_with('.') && name.contains(".tmp-")
}

#[cfg(unix)]
mod disk {
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, OwnedFd};
    use std::path::{Component, Path};

    use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags};
    use rustix::io::Errno;

    use super::{DiskError, DocBase, DocPath, MAX_PATH_DEPTH, Walk, is_temp_name};

    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    fn io(errno: Errno) -> DiskError {
        DiskError::Io(errno.into())
    }

    fn escape_or_io(what: &str, errno: Errno) -> DiskError {
        match errno {
            Errno::LOOP | Errno::NOTDIR => {
                DiskError::Escape(format!("{what} is a symlink or not a directory"))
            }
            other => io(other),
        }
    }

    /// Opens `root` from `/` one component at a time with `O_NOFOLLOW|O_DIRECTORY`: no symlinked ancestor is traversed.
    pub(crate) fn open_root(root: &Path) -> Result<OwnedFd, DiskError> {
        if !root.is_absolute() {
            return Err(DiskError::Escape("repo root must be absolute".into()));
        }
        let mut dir = rustix::fs::openat(CWD, "/", DIR_FLAGS, Mode::empty()).map_err(io)?;
        for component in root.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => {
                    dir = rustix::fs::openat(&dir, name, DIR_FLAGS, Mode::empty())
                        .map_err(|errno| escape_or_io(&format!("{name:?}"), errno))?;
                }
                _ => return Err(DiskError::Escape("repo root must be normalized".into())),
            }
        }
        Ok(dir)
    }

    fn stat_kind(dir: impl AsFd, name: &str) -> Result<Option<(FileType, i64)>, Errno> {
        match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some((FileType::from_raw_mode(stat.st_mode), stat.st_mtime))),
            Err(Errno::NOENT) => Ok(None),
            Err(other) => Err(other),
        }
    }

    /// A real directory (reached without symlinks) that holds a `.git` directory or file.
    pub(crate) fn is_repo(root: &Path) -> Result<bool, DiskError> {
        let dir = open_root(root)?;
        Ok(matches!(
            stat_kind(&dir, ".git").map_err(io)?,
            Some((FileType::Directory | FileType::RegularFile, _))
        ))
    }

    /// Opens `<root>/<base>/<parents>`; with `create`, missing directories are made and their parent fsynced.
    fn open_parent(root: &Path, rel: &DocPath, create: bool) -> Result<Option<OwnedFd>, DiskError> {
        let mut dir = open_root(root)?;
        let components = rel
            .base
            .components()
            .into_iter()
            .chain(rel.parents.iter().map(String::as_str));
        for component in components {
            let next = match rustix::fs::openat(&dir, component, DIR_FLAGS, Mode::empty()) {
                Err(Errno::NOENT) if create => {
                    match rustix::fs::mkdirat(&dir, component, Mode::from_raw_mode(0o755)) {
                        Ok(()) => rustix::fs::fsync(&dir).map_err(io)?,
                        Err(Errno::EXIST) => {}
                        Err(other) => return Err(io(other)),
                    }
                    rustix::fs::openat(&dir, component, DIR_FLAGS, Mode::empty())
                }
                other => other,
            };
            dir = match next {
                Ok(fd) => fd,
                Err(Errno::NOENT) => return Ok(None),
                Err(errno) => return Err(escape_or_io(&format!("{component:?}"), errno)),
            };
        }
        Ok(Some(dir))
    }

    /// The doc's bytes (at most the base's cap + 1), `None` when absent; symlinked or non-regular files are escapes.
    pub(crate) fn read_doc(root: &Path, rel: &DocPath) -> Result<Option<Vec<u8>>, DiskError> {
        let Some(dir) = open_parent(root, rel, false)? else {
            return Ok(None);
        };
        let fd = match rustix::fs::openat(
            &dir,
            rel.name.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => return Err(DiskError::Escape("doc file is a symlink".into())),
            Err(other) => return Err(io(other)),
        };
        let stat = rustix::fs::fstat(&fd).map_err(io)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(DiskError::Escape("doc path is not a regular file".into()));
        }
        let mut bytes = Vec::new();
        std::fs::File::from(fd)
            .take(rel.base.max_bytes() as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(DiskError::Io)?;
        Ok(Some(bytes))
    }

    /// `.<name>.tmp-<uuid>` → fsync → `renameat` over `<name>` → fsync the directory, all on one held dir fd.
    pub(crate) fn atomic_write(root: &Path, rel: &DocPath, body: &[u8]) -> Result<(), DiskError> {
        if rel.base != DocBase::Local {
            return Err(DiskError::Escape("external docs are read-only".into()));
        }
        let dir = open_parent(root, rel, true)?
            .ok_or_else(|| DiskError::Io(std::io::ErrorKind::NotFound.into()))?;
        let temp = format!(".{}.tmp-{}", rel.name, uuid::Uuid::now_v7());
        let fd = rustix::fs::openat(
            &dir,
            temp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o644),
        )
        .map_err(io)?;
        let mut file = std::fs::File::from(fd);
        let written = file.write_all(body).and_then(|()| file.sync_all());
        drop(file);
        let renamed = written.map_err(DiskError::Io).and_then(|()| {
            rustix::fs::renameat(&dir, temp.as_str(), &dir, rel.name.as_str()).map_err(io)
        });
        if let Err(error) = renamed {
            let _ = rustix::fs::unlinkat(&dir, temp.as_str(), AtFlags::empty());
            return Err(error);
        }
        rustix::fs::fsync(&dir).map_err(io)
    }

    /// Stored rel paths of `base`'s docs via held no-follow dir fds; temps older than `gc_before` are `unlinkat`-ed there.
    pub(crate) fn walk(root: &Path, base: DocBase, gc_before: Option<i64>) -> Walk {
        let mut walk = Walk {
            docs: Vec::new(),
            removed_temps: 0,
        };
        let start = DocPath {
            rel: String::new(),
            parents: Vec::new(),
            name: String::new(),
            base,
        };
        let Ok(Some(top)) = open_parent(root, &start, false) else {
            return walk;
        };
        let stored = base.stored_prefix();
        let mut stack = vec![(top, String::new(), 0usize)];
        while let Some((dir, prefix, depth)) = stack.pop() {
            let Ok(entries) = rustix::fs::Dir::read_from(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if name == "." || name == ".." {
                    continue;
                }
                let Ok(Some((kind, mtime))) = stat_kind(&dir, &name) else {
                    continue;
                };
                let rel = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                if is_temp_name(&name) && kind == FileType::RegularFile {
                    if gc_before.is_some_and(|cutoff| mtime < cutoff) {
                        match rustix::fs::unlinkat(&dir, name.as_str(), AtFlags::empty()) {
                            Ok(()) => walk.removed_temps += 1,
                            Err(error) => {
                                tracing::warn!(%error, rel, "stale doc temp file not removed")
                            }
                        }
                    }
                } else if name.starts_with('.') {
                    continue;
                } else if kind == FileType::Directory && depth + 1 < MAX_PATH_DEPTH {
                    if let Ok(child) =
                        rustix::fs::openat(&dir, name.as_str(), DIR_FLAGS, Mode::empty())
                    {
                        stack.push((child, rel, depth + 1));
                    }
                } else if kind == FileType::RegularFile && name.ends_with(".md") {
                    walk.docs.push(format!("{stored}{rel}"));
                }
            }
        }
        walk.docs.sort();
        walk
    }
}

#[cfg(windows)]
mod disk {
    use std::fs::File;
    use std::io::Read;
    use std::path::{Component, Path, PathBuf};
    use std::time::UNIX_EPOCH;

    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

    use super::{DiskError, DocBase, DocPath, MAX_PATH_DEPTH, Walk, is_temp_name};
    use crate::artifacts::win_fs::{self, WinFsError};

    fn disk_error(error: WinFsError) -> DiskError {
        match error {
            WinFsError::NotFound => DiskError::Io(std::io::ErrorKind::NotFound.into()),
            WinFsError::NotFile => DiskError::Escape("target path is not a regular file".into()),
            WinFsError::Io(error) => DiskError::Io(error),
            other => DiskError::Escape(format!("repo path refused: {other:?}")),
        }
    }

    /// Pins `root` from its volume or share root down, holding every ancestor open (no `FILE_SHARE_DELETE`).
    fn open_root_strict(root: &Path) -> Result<(PathBuf, Vec<File>), DiskError> {
        if !root.is_absolute() {
            return Err(DiskError::Escape("repo root must be absolute".into()));
        }
        if root
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
        {
            return Err(DiskError::Escape("repo root must be normalized".into()));
        }
        win_fs::open_root_chain(root).map_err(disk_error)
    }

    /// The pinned chain from the volume root to `path`; `held[root_index]` is the repo root.
    struct Pinned {
        path: PathBuf,
        held: Vec<File>,
        root_index: usize,
    }

    /// Opens `<root>/<segments>` without following reparse points; with `create`, missing directories are made.
    fn open_parent<'a>(
        root: &Path,
        segments: impl IntoIterator<Item = &'a str>,
        create: bool,
    ) -> Result<Option<Pinned>, DiskError> {
        let (mut path, mut held) = open_root_strict(root)?;
        let root_index = held.len() - 1;
        for segment in segments {
            if create {
                path = win_fs::ensure_pinned_child_dir(&mut held, root_index, &path, segment)
                    .map_err(disk_error)?;
                continue;
            }
            win_fs::validate_single_segment(segment).map_err(disk_error)?;
            let child = win_fs::verbatim_child(&path, segment.as_ref());
            match win_fs::open_pinned_dir(&child) {
                Ok(dir) => held.push(dir),
                Err(WinFsError::NotFound) => return Ok(None),
                Err(error) => return Err(disk_error(error)),
            }
            path = child;
        }
        Ok(Some(Pinned {
            path,
            held,
            root_index,
        }))
    }

    fn doc_segments(rel: &DocPath) -> impl Iterator<Item = &str> {
        rel.base
            .components()
            .into_iter()
            .chain(rel.parents.iter().map(String::as_str))
    }

    /// A real directory (reached without reparse points) that holds a `.git` directory or file.
    pub(crate) fn is_repo(root: &Path) -> Result<bool, DiskError> {
        let (root_path, held) = open_root_strict(root)?;
        let root_index = held.len() - 1;
        let git_path = win_fs::verbatim_child(&root_path, ".git".as_ref());
        let git = match win_fs::open_pinned(&git_path, FILE_READ_ATTRIBUTES) {
            Ok(git) => git,
            Err(WinFsError::NotFound) => return Ok(false),
            Err(error) => return Err(disk_error(error)),
        };
        if win_fs::is_reparse_point(&git).map_err(disk_error)? {
            return Ok(false);
        }
        match win_fs::verify_contained(&held, root_index, &git) {
            Ok(()) => {}
            Err(WinFsError::Symlink) => return Ok(false),
            Err(error) => return Err(disk_error(error)),
        }
        let meta = git.metadata().map_err(DiskError::Io)?;
        Ok(meta.is_dir() || meta.is_file())
    }

    /// The doc's bytes (at most the base's cap + 1), `None` when absent; links or non-regular files are escapes.
    pub(crate) fn read_doc(root: &Path, rel: &DocPath) -> Result<Option<Vec<u8>>, DiskError> {
        let Some(parent) = open_parent(root, doc_segments(rel), false)? else {
            return Ok(None);
        };
        win_fs::validate_single_segment(&rel.name).map_err(disk_error)?;
        let leaf = win_fs::verbatim_child(&parent.path, rel.name.as_ref());
        let file = match win_fs::open_pinned_file(&leaf) {
            Ok(file) => file,
            Err(WinFsError::NotFound) => return Ok(None),
            Err(error) => return Err(disk_error(error)),
        };
        if win_fs::is_reparse_point(&file).map_err(disk_error)? {
            return Err(DiskError::Escape("doc file is a symlink".into()));
        }
        if !file.metadata().map_err(DiskError::Io)?.is_file() {
            return Err(DiskError::Escape("doc path is not a regular file".into()));
        }
        win_fs::verify_contained(&parent.held, parent.root_index, &file).map_err(disk_error)?;
        let mut bytes = Vec::new();
        (&file)
            .take(rel.base.max_bytes() as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(DiskError::Io)?;
        Ok(Some(bytes))
    }

    /// `.<name>.tmp-<uuid>` → fsync → replace `<name>`, all under one pinned ancestor chain.
    pub(crate) fn atomic_write(root: &Path, rel: &DocPath, body: &[u8]) -> Result<(), DiskError> {
        if rel.base != DocBase::Local {
            return Err(DiskError::Escape("external docs are read-only".into()));
        }
        let parent = open_parent(root, doc_segments(rel), true)?
            .ok_or_else(|| DiskError::Io(std::io::ErrorKind::NotFound.into()))?;
        let temp = format!(".{}.tmp-{}", rel.name, uuid::Uuid::now_v7());
        win_fs::atomic_write_in_pinned_dir(
            &parent.held,
            parent.root_index,
            &parent.path,
            &temp,
            &rel.name,
            body,
        )
        .map_err(disk_error)
    }

    struct Lister<'a> {
        held: Vec<File>,
        root_index: usize,
        stored: &'static str,
        gc_before: Option<i64>,
        walk: &'a mut Walk,
    }

    impl Lister<'_> {
        fn list(&mut self, dir: &Path, prefix: &str, depth: usize) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if win_fs::validate_single_segment(&name).is_err() {
                    continue;
                }
                let child_path = win_fs::verbatim_child(dir, name.as_ref());
                let Ok(handle) = win_fs::open_pinned(&child_path, FILE_READ_ATTRIBUTES) else {
                    continue;
                };
                if !matches!(win_fs::is_reparse_point(&handle), Ok(false))
                    || win_fs::verify_contained(&self.held, self.root_index, &handle).is_err()
                {
                    continue;
                }
                let Ok(meta) = handle.metadata() else {
                    continue;
                };
                let rel = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                if is_temp_name(&name) && meta.is_file() {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .and_then(|age| i64::try_from(age.as_secs()).ok());
                    if let (Some(cutoff), Some(mtime)) = (self.gc_before, mtime)
                        && mtime < cutoff
                    {
                        drop(handle);
                        if self
                            .held
                            .iter()
                            .any(|held| !matches!(win_fs::is_reparse_point(held), Ok(false)))
                        {
                            continue;
                        }
                        match std::fs::remove_file(&child_path) {
                            Ok(()) => self.walk.removed_temps += 1,
                            Err(error) => {
                                tracing::warn!(%error, rel, "stale doc temp file not removed")
                            }
                        }
                    }
                } else if name.starts_with('.') {
                    continue;
                } else if meta.is_dir() && depth + 1 < MAX_PATH_DEPTH {
                    drop(handle);
                    let Ok(child) = win_fs::open_pinned_dir(&child_path) else {
                        continue;
                    };
                    if win_fs::verify_contained(&self.held, self.root_index, &child).is_err() {
                        continue;
                    }
                    self.held.push(child);
                    self.list(&child_path, &rel, depth + 1);
                    self.held.pop();
                } else if meta.is_file() && name.ends_with(".md") {
                    self.walk.docs.push(format!("{}{rel}", self.stored));
                }
            }
        }
    }

    /// Stored rel paths of `base`'s docs, each directory pinned while listed; temps older than `gc_before` are removed.
    pub(crate) fn walk(root: &Path, base: DocBase, gc_before: Option<i64>) -> Walk {
        let mut walk = Walk {
            docs: Vec::new(),
            removed_temps: 0,
        };
        let Ok(Some(top)) = open_parent(root, base.components(), false) else {
            return walk;
        };
        Lister {
            held: top.held,
            root_index: top.root_index,
            stored: base.stored_prefix(),
            gc_before,
            walk: &mut walk,
        }
        .list(&top.path, "", 0);
        walk.docs.sort();
        walk
    }
}

#[cfg(not(any(unix, windows)))]
mod disk {
    use std::path::Path;

    use super::{DiskError, DocBase, DocPath, Walk};

    fn unsupported() -> DiskError {
        DiskError::Io(std::io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn is_repo(_root: &Path) -> Result<bool, DiskError> {
        Err(unsupported())
    }

    pub(crate) fn read_doc(_root: &Path, _rel: &DocPath) -> Result<Option<Vec<u8>>, DiskError> {
        Err(unsupported())
    }

    pub(crate) fn atomic_write(
        _root: &Path,
        _rel: &DocPath,
        _body: &[u8],
    ) -> Result<(), DiskError> {
        Err(unsupported())
    }

    pub(crate) fn walk(_root: &Path, _base: DocBase, _gc_before: Option<i64>) -> Walk {
        Walk {
            docs: Vec::new(),
            removed_temps: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant, SystemTime};

    use super::index::fts_query;
    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::fixture::at;
    use crate::fixture::ids::{NODE_MAP_VIEW, PROJECT_ATLAS, PROJECT_BEACON};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("akort-docs-{label}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open(dir: &TempDir) -> Arc<AkortDaemon> {
        AkortDaemon::open(
            DaemonConfig::new(dir.0.join("state"))
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon")
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn repo(dir: &TempDir, name: &str) -> PathBuf {
        let root = dir.0.join(name);
        std::fs::create_dir_all(&root).expect("repo dir");
        git(&root, &["init", "-q"]);
        root
    }

    fn meta(project: &str) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            target: Some(target(project)),
            ..Default::default()
        })
    }

    fn target(project: &str) -> v1::Target {
        v1::Target {
            project_id: Some(project.into()),
            ..Default::default()
        }
    }

    fn doc_text(id: &str, kind: &str, owns: &str, body: &str) -> String {
        format!(
            "---\nid: {id}\nkind: {kind}\ntitle: Title {id}\nsummary: About {id}\nowns_paths: [{owns}]\ntags: [t]\nlast_verified_commit: \n---\n{body}"
        )
    }

    async fn host<R: Send + 'static>(
        daemon: &AkortDaemon,
        f: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> Result<R, Rejection> {
        daemon.host(f).await.expect("host")
    }

    async fn bind(daemon: &AkortDaemon, project: &str, root: &Path) -> Decision {
        let request = v1::SetProjectRepoRequest {
            meta: meta(project),
            project_id: project.into(),
            repo_root: root.to_string_lossy().into_owned(),
        };
        host(daemon, move |tx| set_project_repo(tx, &request)).await
    }

    async fn put(
        daemon: &AkortDaemon,
        project: &str,
        rel: &str,
        body: &str,
        expected: u64,
    ) -> Decision {
        let request = v1::DocsUpsertRequest {
            meta: meta(project),
            rel_path: rel.into(),
            body: body.as_bytes().to_vec(),
            expected_revision: expected,
        };
        host(daemon, move |tx| upsert(tx, &request)).await
    }

    async fn ledger<R: Send + 'static>(
        daemon: &AkortDaemon,
        f: impl FnOnce(&Connection) -> Result<R, crate::error::DaemonError> + Send + 'static,
    ) -> R {
        daemon.query_ledger(f).await.expect("ledger")
    }

    async fn row(daemon: &AkortDaemon, project: &str, rel: &str) -> Option<IndexedRow> {
        let (project, rel) = (project.to_owned(), rel.to_owned());
        ledger(daemon, move |sql| Ok(row_by_path(sql, &project, &rel)?)).await
    }

    async fn search_ids(daemon: &AkortDaemon, project: &str, query: &str) -> Vec<String> {
        let request = v1::DocsSearchRequest {
            window: Some(v1::Window {
                target: Some(target(project)),
                ..Default::default()
            }),
            query: query.into(),
            kind: None,
        };
        ledger(daemon, move |sql| index::search(sql, &request))
            .await
            .rows
            .into_iter()
            .map(|hit| format!("{}#{}", hit.doc_id, hit.section_slug))
            .collect()
    }

    fn code(result: Decision) -> Option<IssueCode> {
        result.err().and_then(|r| r.code())
    }

    fn docs_dir(root: &Path) -> PathBuf {
        root.join(".akort/docs")
    }

    #[cfg(unix)]
    fn symlink(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).expect("symlink");
    }

    fn temp_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| is_temp_name(n))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn frontmatter_rejects_and_leaf_token_cap() {
        let ok = doc_text("a", "domain", "src", "# A\nbody\n");
        assert!(validate_doc(ok.as_bytes()).is_ok());
        let cases = [
            ("no opener", ok.replacen("---\n", "", 1)),
            ("no closer", ok.replace("\n---\n", "\n")),
            (
                "unknown key",
                ok.replace("tags: [t]", "tags: [t]\nowner: me"),
            ),
            ("missing key", ok.replace("tags: [t]\n", "")),
            (
                "duplicate key",
                ok.replace("tags: [t]", "tags: [t]\ntags: [u]"),
            ),
            ("bad kind", ok.replace("kind: domain", "kind: essay")),
            (
                "external kind",
                ok.replace("kind: domain", "kind: external"),
            ),
            ("bad id", ok.replace("id: a", "id: a:b")),
            ("crlf", ok.replace("tags: [t]\n", "tags: [t]\r\n")),
            (
                "bad commit",
                ok.replace("last_verified_commit: ", "last_verified_commit: HEAD~1"),
            ),
            ("glob path", ok.replace("[src]", "[src/*.rs]")),
            ("abs path", ok.replace("[src]", "[/etc]")),
            ("dotdot path", ok.replace("[src]", "[src/../x]")),
            ("list form", ok.replace("[src]", "src")),
        ];
        for (label, text) in cases {
            assert!(
                matches!(validate_doc(text.as_bytes()), Err(DocError::Invalid(_))),
                "{label} should be rejected"
            );
        }
        assert!(validate_doc(b"---\n\xff\n---\n").is_err());
        let at_cap = doc_text("a", "domain", "src", &"x".repeat(6003));
        assert_eq!(
            validate_doc(at_cap.as_bytes())
                .expect("1500 tokens")
                .token_estimate(),
            1500
        );
        let over = doc_text("a", "domain", "src", &"x".repeat(6004));
        assert!(matches!(
            validate_doc(over.as_bytes()),
            Err(DocError::TooLarge(_))
        ));
        let overview = doc_text("a", "overview", "src", &"x".repeat(20_000));
        assert!(validate_doc(overview.as_bytes()).is_ok());
        let huge = doc_text("a", "overview", "src", &"x".repeat(MAX_BODY_BYTES));
        assert!(matches!(
            validate_doc(huge.as_bytes()),
            Err(DocError::TooLarge(_))
        ));
    }

    #[test]
    fn sections_skip_fences_and_dedupe_slugs() {
        let body =
            "intro text\n# One\na\n```\n# not a heading\n```\n## Two\nb\n### Two\nc\n#### deep\n";
        let sections = parse_sections(body, "Doc", 1);
        let slugs: Vec<_> = sections
            .iter()
            .map(|s| (s.slug.as_str(), s.level))
            .collect();
        assert_eq!(slugs, [("intro", 1), ("one", 1), ("two", 2), ("two-2", 3)]);
        let total: usize = sections.iter().map(|s| s.byte_len).sum();
        assert_eq!(total, body.len());
    }

    #[tokio::test]
    async fn unbound_project_is_gate_blocked_and_bind_validates_root() {
        let dir = TempDir::new("bind");
        let daemon = open(&dir);
        let err = put(
            &daemon,
            PROJECT_ATLAS,
            "a.md",
            &doc_text("a", "domain", "src", "x"),
            0,
        )
        .await
        .expect_err("unbound");
        assert_eq!(err.code(), Some(IssueCode::GateBlocked));
        assert_eq!(
            err.issue().blockers.as_ref().map(|r| r.id.as_str()),
            Some("owner must bind repo")
        );

        let plain = dir.0.join("plain");
        std::fs::create_dir_all(&plain).expect("plain");
        assert_eq!(
            code(bind(&daemon, PROJECT_ATLAS, &plain).await),
            Some(IssueCode::InvalidArgument)
        );
        let root = repo(&dir, "repo");
        assert_eq!(
            code(bind(&daemon, PROJECT_ATLAS, Path::new("relative/repo")).await),
            Some(IssueCode::InvalidArgument)
        );
        assert_eq!(
            code(bind(&daemon, "proj-missing", &root).await),
            Some(IssueCode::NotFound)
        );
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
    }

    #[tokio::test]
    async fn path_escapes_are_rejected() {
        let dir = TempDir::new("escape");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let body = doc_text("a", "domain", "src", "x");
        for rel in [
            "../a.md",
            "/abs.md",
            "a/../b.md",
            "./a.md",
            "a.txt",
            ".hidden.md",
            "a//b.md",
            "",
        ] {
            assert_eq!(
                code(put(&daemon, PROJECT_ATLAS, rel, &body, 0).await),
                Some(IssueCode::InvalidArgument),
                "{rel:?}"
            );
        }
        #[cfg(unix)]
        {
            let outside = dir.0.join("outside");
            std::fs::create_dir_all(&outside).expect("outside");
            std::fs::create_dir_all(docs_dir(&root)).expect("docs dir");
            symlink(&outside, &docs_dir(&root).join("linkdir"));
            symlink(&outside.join("t.md"), &docs_dir(&root).join("file.md"));
            assert_eq!(
                code(put(&daemon, PROJECT_ATLAS, "linkdir/a.md", &body, 0).await),
                Some(IssueCode::InvalidArgument)
            );
            assert_eq!(
                code(put(&daemon, PROJECT_ATLAS, "file.md", &body, 0).await),
                Some(IssueCode::InvalidArgument)
            );
            assert_eq!(
                std::fs::read_dir(&outside).expect("outside").count(),
                0,
                "nothing written outside"
            );

            let root2 = repo(&dir, "repo2");
            symlink(&outside, &root2.join(".akort"));
            bind(&daemon, PROJECT_BEACON, &root2)
                .await
                .expect("bind beacon");
            assert_eq!(
                code(put(&daemon, PROJECT_BEACON, "a.md", &body, 0).await),
                Some(IssueCode::InvalidArgument)
            );
            assert_eq!(std::fs::read_dir(&outside).expect("outside").count(), 0);
            assert!(row(&daemon, PROJECT_ATLAS, "file.md").await.is_none());
        }
    }

    #[tokio::test]
    async fn upsert_writes_atomically_indexes_and_cas() {
        let dir = TempDir::new("upsert");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let v1_body = doc_text(
            "arch",
            "domain",
            "src/",
            "# Arch\nthe flux capacitor\n## Ports\nzebra ports\n",
        );
        let receipt = put(&daemon, PROJECT_ATLAS, "sub/arch.md", &v1_body, 0)
            .await
            .expect("create");
        assert_eq!(receipt.revision, 1);
        assert_eq!(receipt.result.as_ref().map(|r| r.id.as_str()), Some("arch"));
        let file = docs_dir(&root).join("sub/arch.md");
        assert_eq!(std::fs::read_to_string(&file).expect("file"), v1_body);
        assert!(temp_files(&docs_dir(&root).join("sub")).is_empty());
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "zebra").await,
            ["arch#ports"]
        );

        assert_eq!(
            code(put(&daemon, PROJECT_ATLAS, "sub/arch.md", &v1_body, 0).await),
            Some(IssueCode::RevisionConflict)
        );
        let v2_body = v1_body.replace("zebra", "okapi");
        assert_eq!(
            put(&daemon, PROJECT_ATLAS, "sub/arch.md", &v2_body, 1)
                .await
                .expect("update")
                .revision,
            2
        );
        assert!(search_ids(&daemon, PROJECT_ATLAS, "zebra").await.is_empty());
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "okapi").await,
            ["arch#ports"]
        );
        let dup = doc_text("arch", "domain", "src", "x");
        assert_eq!(
            code(put(&daemon, PROJECT_ATLAS, "other.md", &dup, 0).await),
            Some(IssueCode::InvalidArgument)
        );

        std::fs::write(&file, v1_body.replace("zebra", "hand edit")).expect("disk edit");
        assert_eq!(
            code(put(&daemon, PROJECT_ATLAS, "sub/arch.md", &v1_body, 2).await),
            Some(IssueCode::RevisionConflict),
            "an unreconciled disk edit is never clobbered"
        );

        let mut holds = Vec::new();
        for i in 0..20u64 {
            let fill = if i % 2 == 0 { "y" } else { "z" };
            let body = doc_text(
                "hold",
                "overview",
                "src",
                &format!("# H\n{}\n", fill.repeat(60_000)),
            );
            let request = v1::DocsUpsertRequest {
                meta: meta(PROJECT_ATLAS),
                rel_path: "hold.md".into(),
                body: body.into_bytes(),
                expected_revision: i,
            };
            let held = host(&daemon, move |tx| {
                let start = Instant::now();
                upsert(tx, &request).map(|_| start.elapsed())
            })
            .await
            .expect("hold upsert");
            holds.push(held);
        }
        holds.sort();
        eprintln!(
            "upsert writer hold (60 KiB + fsync): p50 {:?} max {:?}",
            holds[10], holds[19]
        );
    }

    #[tokio::test]
    async fn crash_after_rename_reconciles_disk_wins() {
        let dir = TempDir::new("crash");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let old = doc_text("a", "domain", "src", "# A\nwalrus\n");
        put(&daemon, PROJECT_ATLAS, "a.md", &old, 0)
            .await
            .expect("v1");
        put(
            &daemon,
            PROJECT_ATLAS,
            "b.md",
            &doc_text("b", "domain", "lib", "# B\nheron\n"),
            0,
        )
        .await
        .expect("b");

        // Window 1: the rename landed, then the commit failed (decide rolled back after the file write).
        let new = old.replace("walrus", "narwhal");
        let request = v1::DocsUpsertRequest {
            meta: meta(PROJECT_ATLAS),
            rel_path: "a.md".into(),
            body: new.clone().into_bytes(),
            expected_revision: 1,
        };
        let rolled = host(&daemon, move |tx| {
            upsert(tx, &request)?;
            Err::<(), _>(issue(IssueCode::Unsupported))
        })
        .await;
        assert!(rolled.is_err());
        assert_eq!(
            std::fs::read_to_string(docs_dir(&root).join("a.md")).expect("a"),
            new
        );
        assert_eq!(
            row(&daemon, PROJECT_ATLAS, "a.md")
                .await
                .expect("row")
                .revision,
            1
        );
        assert_eq!(search_ids(&daemon, PROJECT_ATLAS, "walrus").await, ["a#a"]);

        // Window 2: a crash between rename and commit, plus files added, broken and deleted behind the index.
        std::fs::write(docs_dir(&root).join("b.md"), "no frontmatter").expect("break b");
        std::fs::write(
            docs_dir(&root).join("c.md"),
            doc_text("c", "runbook", "ops", "# C\nibis\n"),
        )
        .expect("c");

        reconcile(&daemon).await.expect("reconcile");
        let a = row(&daemon, PROJECT_ATLAS, "a.md").await.expect("a row");
        assert_eq!(
            (a.revision, a.sha256.as_str()),
            (2, sha256_hex(new.as_bytes()).as_str())
        );
        assert!(
            search_ids(&daemon, PROJECT_ATLAS, "walrus")
                .await
                .is_empty()
        );
        assert_eq!(search_ids(&daemon, PROJECT_ATLAS, "narwhal").await, ["a#a"]);
        assert!(
            row(&daemon, PROJECT_ATLAS, "b.md").await.is_none(),
            "invalid disk doc is dropped"
        );
        assert!(search_ids(&daemon, PROJECT_ATLAS, "heron").await.is_empty());
        let invalid = ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?)).await;
        assert!(invalid["b.md"].1.contains("frontmatter"), "{invalid:?}");
        assert_eq!(
            row(&daemon, PROJECT_ATLAS, "c.md")
                .await
                .expect("c")
                .revision,
            1
        );

        reconcile(&daemon).await.expect("idempotent");
        assert_eq!(
            row(&daemon, PROJECT_ATLAS, "a.md")
                .await
                .expect("a")
                .revision,
            2
        );

        std::fs::remove_file(docs_dir(&root).join("c.md")).expect("rm c");
        std::fs::remove_file(docs_dir(&root).join("b.md")).expect("rm b");
        reconcile(&daemon).await.expect("removal");
        assert!(row(&daemon, PROJECT_ATLAS, "c.md").await.is_none());
        assert!(
            ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?))
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn retried_upsert_after_commit_failure_completes() {
        let dir = TempDir::new("retry");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let old = doc_text("a", "domain", "src", "# A\nwalrus\n");
        put(&daemon, PROJECT_ATLAS, "a.md", &old, 0)
            .await
            .expect("v1");
        let new = old.replace("walrus", "narwhal");
        let request = v1::DocsUpsertRequest {
            meta: meta(PROJECT_ATLAS),
            rel_path: "a.md".into(),
            body: new.clone().into_bytes(),
            expected_revision: 1,
        };
        let _ = host(&daemon, move |tx| {
            upsert(tx, &request)?;
            Err::<(), _>(issue(IssueCode::Unsupported))
        })
        .await;
        assert_eq!(
            put(&daemon, PROJECT_ATLAS, "a.md", &new, 1)
                .await
                .expect("retry")
                .revision,
            2
        );
        assert_eq!(search_ids(&daemon, PROJECT_ATLAS, "narwhal").await, ["a#a"]);
    }

    #[tokio::test]
    async fn reconcile_collects_temp_files_older_than_an_hour() {
        let dir = TempDir::new("gc");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let docs = docs_dir(&root).join("sub");
        std::fs::create_dir_all(&docs).expect("docs");
        let age = |name: &str, minutes: i64| {
            let file = std::fs::File::create(docs.join(name)).expect("temp");
            file.set_modified(SystemTime::from(
                daemon.now() - chrono::Duration::minutes(minutes),
            ))
            .expect("mtime");
        };
        age(".old.md.tmp-1", 61);
        age(".fresh.md.tmp-2", 59);
        reconcile(&daemon).await.expect("reconcile");
        assert_eq!(temp_files(&docs), [".fresh.md.tmp-2"]);
    }

    #[tokio::test]
    async fn doc_ids_are_project_qualified() {
        let dir = TempDir::new("qualify");
        let daemon = open(&dir);
        let (atlas, beacon) = (repo(&dir, "atlas"), repo(&dir, "beacon"));
        bind(&daemon, PROJECT_ATLAS, &atlas)
            .await
            .expect("bind atlas");
        bind(&daemon, PROJECT_BEACON, &beacon)
            .await
            .expect("bind beacon");
        put(
            &daemon,
            PROJECT_ATLAS,
            "arch.md",
            &doc_text("arch", "domain", "src", "# Arch\nalpaca\n"),
            0,
        )
        .await
        .expect("atlas");
        put(
            &daemon,
            PROJECT_BEACON,
            "arch.md",
            &doc_text("arch", "domain", "src", "# Arch\nbison\n"),
            0,
        )
        .await
        .expect("beacon");
        let ids = ledger(&daemon, |sql| {
            let mut stmt = sql.prepare("SELECT doc_id FROM project_docs ORDER BY doc_id")?;
            Ok(stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .await;
        assert_eq!(ids, ["proj-atlas:arch", "proj-beacon:arch"]);
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "bison").await,
            Vec::<String>::new()
        );
        assert_eq!(
            search_ids(&daemon, PROJECT_BEACON, "bison").await,
            ["arch#arch"]
        );
        let read = |project: &'static str| {
            let request = v1::DocsReadRequest {
                target: Some(target(project)),
                doc_id: "arch".into(),
                ..Default::default()
            };
            move |sql: &Connection| index::read(sql, &request)
        };
        let atlas_doc = ledger(&daemon, read(PROJECT_ATLAS)).await;
        assert_eq!(atlas_doc.meta.as_ref().map(|m| m.id.as_str()), Some("arch"));
        assert!(
            matches!(atlas_doc.content, Some(v1::docs_read_response::Content::Body(b)) if b.contains("alpaca"))
        );
        let index_rows = ledger(&daemon, |sql| {
            index::index(
                sql,
                &v1::DocsIndexRequest {
                    window: Some(v1::Window {
                        target: Some(target(PROJECT_BEACON)),
                        ..Default::default()
                    }),
                    kind: None,
                },
            )
        })
        .await
        .rows;
        assert_eq!(index_rows.len(), 1);
        assert_eq!(index_rows[0].owns_paths, ["src"]);
    }

    #[tokio::test]
    async fn for_files_truncates_at_32_with_invariants_first() {
        let dir = TempDir::new("for-files");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        for i in 0..40 {
            let kind = if i == 39 { "invariant" } else { "domain" };
            put(
                &daemon,
                PROJECT_ATLAS,
                &format!("d{i:02}.md"),
                &doc_text(&format!("d{i:02}"), kind, "crates/core", "x"),
                0,
            )
            .await
            .expect("doc");
        }
        put(
            &daemon,
            PROJECT_ATLAS,
            "other.md",
            &doc_text("other", "domain", "crates/core-extra", "x"),
            0,
        )
        .await
        .expect("sibling prefix");
        let request = |paths: Vec<&str>| v1::DocsForFilesRequest {
            target: Some(target(PROJECT_ATLAS)),
            paths: paths.into_iter().map(str::to_owned).collect(),
        };
        let wide = request(vec!["crates/core/src/lib.rs"]);
        let hits = ledger(&daemon, move |sql| index::for_files(sql, &wide)).await;
        assert_eq!(hits.rows.len(), 32);
        assert!(hits.truncated);
        assert_eq!(hits.rows[0].id, "d39");
        assert!(
            hits.rows.iter().all(|m| m.id != "other"),
            "crates/core must not match crates/core-extra"
        );
        let narrow = request(vec!["crates/core-extra/a.rs", "README.md"]);
        let hits = ledger(&daemon, move |sql| index::for_files(sql, &narrow)).await;
        assert_eq!((hits.rows.len(), hits.truncated), (1, false));
    }

    #[test]
    fn fts_query_quotes_every_term() {
        assert_eq!(
            fts_query("\"foo\" OR bar* NEAR( -baz:qux").as_deref(),
            Some("\"foo\" \"OR\" \"bar\" \"NEAR\" \"baz\" \"qux\"")
        );
        assert_eq!(fts_query("\"*:()^"), None);
    }

    #[tokio::test]
    async fn search_sanitizes_and_orders_by_bm25() {
        let dir = TempDir::new("search");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let filler = "lorem ipsum dolor sit amet ".repeat(40);
        put(
            &daemon,
            PROJECT_ATLAS,
            "weak.md",
            &doc_text(
                "weak",
                "domain",
                "a",
                &format!("# Misc\n{filler} lease {filler}\n"),
            ),
            0,
        )
        .await
        .expect("weak");
        put(
            &daemon,
            PROJECT_ATLAS,
            "strong.md",
            &doc_text("strong", "domain", "b", "# Lease renewal\nlease lease\n"),
            0,
        )
        .await
        .expect("strong");
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "lease").await,
            ["strong#lease-renewal", "weak#misc"]
        );
        for nasty in [
            "\"",
            "lease\"",
            "lease OR",
            "NOT lease",
            "heading:lease",
            "lease*",
            ")(",
            "NEAR(lease",
            "^lease",
            "",
        ] {
            let _ = search_ids(&daemon, PROJECT_ATLAS, nasty).await;
        }
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "renewal lease").await,
            ["strong#lease-renewal"]
        );
    }

    #[tokio::test]
    async fn read_returns_body_up_to_1200_tokens_then_toc() {
        let dir = TempDir::new("read");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let body_of = |len: usize| {
            let head = "# Top\n";
            format!(
                "{head}{}\n## Sub\nsmall\n",
                "x".repeat(len - head.len() - "\n## Sub\nsmall\n".len())
            )
        };
        put(
            &daemon,
            PROJECT_ATLAS,
            "at.md",
            &doc_text("at", "domain", "a", &body_of(4800)),
            0,
        )
        .await
        .expect("at");
        put(
            &daemon,
            PROJECT_ATLAS,
            "over.md",
            &doc_text("over", "domain", "a", &body_of(4804)),
            0,
        )
        .await
        .expect("over");
        let read = |id: &str, section: Option<&str>| {
            let request = v1::DocsReadRequest {
                target: Some(target(PROJECT_ATLAS)),
                doc_id: id.into(),
                toc_only: false,
                section: section.map(str::to_owned),
            };
            move |sql: &Connection| index::read(sql, &request)
        };
        let at_cap = ledger(&daemon, read("at", None)).await;
        assert_eq!(at_cap.meta.as_ref().map(|m| m.token_estimate), Some(1200));
        assert!(
            matches!(at_cap.content, Some(v1::docs_read_response::Content::Body(ref b)) if b.len() == 4800)
        );
        let over = ledger(&daemon, read("over", None)).await;
        let Some(v1::docs_read_response::Content::Toc(toc)) = over.content else {
            panic!("toc")
        };
        let outline: Vec<_> = toc
            .entries
            .iter()
            .map(|e| (e.heading.as_str(), e.level))
            .collect();
        assert_eq!(outline, [("Top", 1), ("Sub", 2)]);
        let sub = ledger(&daemon, read("over", Some("sub"))).await;
        assert!(
            matches!(sub.content, Some(v1::docs_read_response::Content::Body(ref b)) if b == "## Sub\nsmall\n")
        );
    }

    #[tokio::test]
    async fn staleness_diffs_owned_paths_against_verified_commit() {
        let dir = TempDir::new("stale");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        std::fs::create_dir_all(root.join("src")).expect("src");
        std::fs::create_dir_all(root.join("lib")).expect("lib");
        std::fs::write(root.join("src/a.rs"), "1").expect("a");
        std::fs::write(root.join("lib/b.rs"), "1").expect("b");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "c1"]);
        let c1 = git(&root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join("src/a.rs"), "2").expect("a2");
        git(&root, &["commit", "-qam", "c2"]);
        let c2 = git(&root, &["rev-parse", "HEAD"]);

        let project = daemon
            .read(|state| {
                let mission = &state.internal.nodes.get(NODE_MAP_VIEW)?.mission_id;
                state
                    .get::<v1::Mission>(mission)
                    .map(|m| m.project_id.clone())
            })
            .expect("lane project");
        bind(&daemon, &project, &root).await.expect("bind");
        let verified = |id: &str, owns: &str| {
            doc_text(id, "domain", owns, "# D\nx\n").replace(
                "last_verified_commit: ",
                &format!("last_verified_commit: {c1}"),
            )
        };
        put(&daemon, &project, "src.md", &verified("src-doc", "src"), 0)
            .await
            .expect("src doc");
        put(&daemon, &project, "lib.md", &verified("lib-doc", "lib"), 0)
            .await
            .expect("lib doc");

        let head = c2.clone();
        host(&daemon, move |tx| {
            stale::on_head_advanced(tx, NODE_MAP_VIEW, &head)
        })
        .await
        .expect("advance");
        let list = |p: String| {
            move |sql: &Connection| {
                index::list_stale(
                    sql,
                    &v1::DocsListStaleRequest {
                        window: Some(v1::Window {
                            target: Some(target(&p)),
                            ..Default::default()
                        }),
                    },
                )
            }
        };
        let stale_rows = ledger(&daemon, list(project.clone())).await.rows;
        assert_eq!(stale_rows.len(), 1);
        assert_eq!(
            (
                stale_rows[0].id.as_str(),
                stale_rows[0].stale_files.as_slice()
            ),
            ("src-doc", ["src/a.rs".to_owned()].as_slice())
        );

        let request = v1::DocsMarkVerifiedRequest {
            meta: meta(&project),
            doc_id: "src-doc".into(),
            commit: c2.clone(),
        };
        host(&daemon, move |tx| mark_verified(tx, &request))
            .await
            .expect("mark verified");
        assert!(ledger(&daemon, list(project.clone())).await.rows.is_empty());
        let head = c2.clone();
        host(&daemon, move |tx| {
            stale::on_head_advanced(tx, NODE_MAP_VIEW, &head)
        })
        .await
        .expect("advance again");
        assert!(ledger(&daemon, list(project.clone())).await.rows.is_empty());
    }

    #[tokio::test]
    async fn mark_verified_reindexes_disk_edits_first() {
        let dir = TempDir::new("verify");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let body = doc_text("a", "domain", "src", "# A\nwalrus\n");
        put(&daemon, PROJECT_ATLAS, "a.md", &body, 0)
            .await
            .expect("put");
        std::fs::write(
            docs_dir(&root).join("a.md"),
            body.replace("walrus", "narwhal"),
        )
        .expect("edit");
        let request = v1::DocsMarkVerifiedRequest {
            meta: meta(PROJECT_ATLAS),
            doc_id: "a".into(),
            commit: "abcdef1".into(),
        };
        let receipt = host(&daemon, move |tx| mark_verified(tx, &request))
            .await
            .expect("verify");
        assert_eq!(receipt.revision, 2);
        assert_eq!(search_ids(&daemon, PROJECT_ATLAS, "narwhal").await, ["a#a"]);
    }

    #[tokio::test]
    async fn external_architecture_docs_are_indexed_read_only() {
        let dir = TempDir::new("external");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let arch = root.join("docs/architecture");
        std::fs::create_dir_all(&arch).expect("arch dir");
        let text = format!(
            "# Storage Model\nHow state is kept.\n## Ledger\npelican {}\n## Projection\nmarmot\n### Undo\nquokka\n",
            "long ".repeat(2_000)
        );
        std::fs::write(arch.join("a.md"), &text).expect("a.md");
        let rebuild = v1::DocsRebuildIndexRequest {
            meta: meta(PROJECT_ATLAS),
        };
        host(&daemon, move |tx| rebuild_index(tx, &rebuild))
            .await
            .expect("rebuild");

        let rel = format!("{EXTERNAL_PREFIX}a.md");
        let row_id = row(&daemon, PROJECT_ATLAS, &rel)
            .await
            .expect("external row")
            .doc_id;
        assert_eq!(row_id, "proj-atlas:arch.a");
        let request = v1::DocsReadRequest {
            target: Some(target(PROJECT_ATLAS)),
            doc_id: "arch.a".into(),
            toc_only: true,
            section: None,
        };
        let read = ledger(&daemon, move |sql| index::read(sql, &request)).await;
        let meta_row = read.meta.expect("meta");
        assert_eq!(meta_row.kind, Some(v1::DocKind::External as i32));
        assert_eq!(
            (meta_row.title.as_str(), meta_row.summary.as_str()),
            ("Storage Model", "How state is kept.")
        );
        assert!(
            meta_row.token_estimate > LEAF_TOKEN_CAP,
            "no token cap on external docs"
        );
        let Some(v1::docs_read_response::Content::Toc(toc)) = read.content else {
            panic!("toc")
        };
        let outline: Vec<_> = toc
            .entries
            .iter()
            .map(|e| (e.heading.as_str(), e.level))
            .collect();
        assert_eq!(
            outline,
            [
                ("Storage Model", 1),
                ("Ledger", 2),
                ("Projection", 2),
                ("Undo", 3)
            ]
        );
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "quokka").await,
            ["arch.a#undo"]
        );
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "pelican").await,
            ["arch.a#ledger"]
        );

        let local = doc_text("arch.a", "domain", "src", "x");
        assert_eq!(
            code(put(&daemon, PROJECT_ATLAS, &rel, &local, 0).await),
            Some(IssueCode::InvalidArgument)
        );
        assert_eq!(
            code(
                put(
                    &daemon,
                    PROJECT_ATLAS,
                    "../../docs/architecture/a.md",
                    &local,
                    0
                )
                .await
            ),
            Some(IssueCode::InvalidArgument)
        );
        assert_eq!(
            code(put(&daemon, PROJECT_ATLAS, "clash.md", &local, 0).await),
            Some(IssueCode::InvalidArgument),
            "id clash"
        );
        let verify = v1::DocsMarkVerifiedRequest {
            meta: meta(PROJECT_ATLAS),
            doc_id: "arch.a".into(),
            commit: "abcdef1".into(),
        };
        host(&daemon, move |tx| mark_verified(tx, &verify))
            .await
            .expect("verify external");
        assert_eq!(
            std::fs::read(arch.join("a.md")).expect("bytes"),
            text.as_bytes(),
            "external file untouched"
        );
        assert!(temp_files(&arch).is_empty());

        std::fs::write(arch.join("a.md"), text.replace("quokka", "wombat")).expect("edit");
        reconcile(&daemon).await.expect("reconcile edit");
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "wombat").await,
            ["arch.a#undo"]
        );
        let commit = ledger(&daemon, |sql| {
            Ok(sql.query_row(
                "SELECT last_verified_commit FROM project_docs WHERE doc_id = 'proj-atlas:arch.a'",
                [],
                |r| r.get::<_, Option<String>>(0),
            )?)
        })
        .await;
        assert_eq!(
            commit.as_deref(),
            Some("abcdef1"),
            "DB-only verification survives a reindex"
        );
        std::fs::remove_file(arch.join("a.md")).expect("rm");
        reconcile(&daemon).await.expect("reconcile removal");
        assert!(row(&daemon, PROJECT_ATLAS, &rel).await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_parent_binds_canonical_root_and_later_ancestor_swap_is_refused() {
        let dir = TempDir::new("ancestor");
        let daemon = open(&dir);
        let real = dir.0.join("anc-real");
        std::fs::create_dir_all(&real).expect("anc");
        let link = dir.0.join("anc");
        symlink(&real, &link);
        let repo_in_real = real.join("repo");
        std::fs::create_dir_all(repo_in_real.join(".git")).expect("repo");
        let canonical = std::fs::canonicalize(&repo_in_real).expect("canonical");
        for requested in [link.join("repo"), link.join("repo/../repo/")] {
            bind(&daemon, PROJECT_ATLAS, &requested)
                .await
                .expect("a root under a symlinked parent binds");
            let stored = daemon
                .query_ledger(|sql| Ok(bound_root(sql, PROJECT_ATLAS)?))
                .await
                .expect("binding");
            assert_eq!(stored.as_deref(), Some(canonical.as_path()));
        }
        let plain = real.join("plain");
        std::fs::create_dir_all(&plain).expect("plain");
        assert_eq!(
            code(bind(&daemon, PROJECT_ATLAS, &link.join("plain")).await),
            Some(IssueCode::InvalidArgument),
            "the canonical target still needs .git"
        );

        let anc = dir.0.join("anc2");
        let root = anc.join("repo");
        std::fs::create_dir_all(root.join(".git")).expect("bound repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let evil_docs = dir.0.join("evil/repo/.akort/docs");
        std::fs::create_dir_all(&evil_docs).expect("evil docs");
        std::fs::create_dir_all(dir.0.join("evil/repo/.git")).expect("evil git");
        let victim = evil_docs.join(".victim.md.tmp-1");
        std::fs::File::create(&victim)
            .and_then(|f| {
                f.set_modified(SystemTime::from(daemon.now() - chrono::Duration::hours(3)))
            })
            .expect("victim");
        std::fs::rename(&anc, dir.0.join("anc2-real")).expect("move ancestor");
        symlink(&dir.0.join("evil"), &anc);
        reconcile(&daemon).await.expect("reconcile");
        assert!(
            victim.exists(),
            "GC never unlinks through a swapped ancestor"
        );
        let body = doc_text("a", "domain", "src", "x");
        assert_eq!(
            code(put(&daemon, PROJECT_ATLAS, "a.md", &body, 0).await),
            Some(IssueCode::InvalidArgument)
        );
        assert!(!evil_docs.join("a.md").exists());
    }

    #[test]
    fn colliding_slugs_allocate_against_emitted_set() {
        let sections = parse_sections("# Foo\na\n# Foo\nb\n# Foo-2\nc\n", "Doc", 1);
        let slugs: Vec<_> = sections.iter().map(|s| s.slug.as_str()).collect();
        assert_eq!(slugs, ["foo", "foo-2", "foo-2-2"]);
    }

    #[tokio::test]
    async fn reconcile_isolates_a_failing_doc_and_indexes_colliding_slugs() {
        let dir = TempDir::new("isolate");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let docs = docs_dir(&root);
        std::fs::create_dir_all(&docs).expect("docs");
        std::fs::write(
            docs.join("bad.md"),
            doc_text("bad", "domain", "a", "# B\nx\n"),
        )
        .expect("bad");
        std::fs::write(
            docs.join("slugs.md"),
            doc_text(
                "slugs",
                "domain",
                "b",
                "# Foo\na\n# Foo\nb\n# Foo-2\nhyrax\n",
            ),
        )
        .expect("slugs");
        host(&daemon, |tx| {
            tx.sql
                .execute_batch(
                    "CREATE TEMP TRIGGER docs_boom BEFORE INSERT ON project_doc_bodies
                     WHEN NEW.doc_id = 'proj-atlas:bad' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
                )
                .map_err(sql_failed)
        })
        .await
        .expect("trigger");
        reconcile(&daemon)
            .await
            .expect("reconcile never aborts on one doc");
        assert!(row(&daemon, PROJECT_ATLAS, "bad.md").await.is_none());
        let invalid = ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?)).await;
        assert!(invalid["bad.md"].1.contains("boom"), "{invalid:?}");
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "hyrax").await,
            ["slugs#foo-2-2"]
        );

        host(&daemon, |tx| {
            tx.sql
                .execute_batch("DROP TRIGGER temp.docs_boom")
                .map_err(sql_failed)
        })
        .await
        .expect("drop trigger");
        reconcile(&daemon).await.expect("retry");
        assert!(
            row(&daemon, PROJECT_ATLAS, "bad.md").await.is_some(),
            "a SQL failure is retried next pass"
        );
    }

    #[tokio::test]
    async fn reconcile_resolves_moves_with_their_revision() {
        let dir = TempDir::new("move");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let body = doc_text("moved", "domain", "src", "# M\nbeaver\n");
        put(&daemon, PROJECT_ATLAS, "z.md", &body, 0)
            .await
            .expect("z");
        put(
            &daemon,
            PROJECT_ATLAS,
            "z.md",
            &body.replace("beaver", "otter"),
            1,
        )
        .await
        .expect("z2");
        std::fs::rename(docs_dir(&root).join("z.md"), docs_dir(&root).join("a.md")).expect("move");
        reconcile(&daemon).await.expect("reconcile");
        assert!(row(&daemon, PROJECT_ATLAS, "z.md").await.is_none());
        let moved = row(&daemon, PROJECT_ATLAS, "a.md")
            .await
            .expect("destination indexed");
        assert_eq!(
            (moved.doc_id.as_str(), moved.revision),
            ("proj-atlas:moved", 3)
        );
        assert!(
            ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?))
                .await
                .is_empty()
        );
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "otter").await,
            ["moved#m"]
        );
    }

    #[tokio::test]
    async fn deletion_fences_stale_writes_with_and_without_reconcile() {
        let dir = TempDir::new("tombstone");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");

        for (rel, reconcile_first) in [("t.md", true), ("u.md", false)] {
            let body = doc_text(rel.trim_end_matches(".md"), "domain", "src", "# T\none\n");
            let fresh = body.replace("one", "three");
            put(&daemon, PROJECT_ATLAS, rel, &body, 0)
                .await
                .expect("v1");
            put(&daemon, PROJECT_ATLAS, rel, &body.replace("one", "two"), 1)
                .await
                .expect("v2");
            std::fs::remove_file(docs_dir(&root).join(rel)).expect("delete");
            if reconcile_first {
                reconcile(&daemon).await.expect("reconcile");
                assert!(row(&daemon, PROJECT_ATLAS, rel).await.is_none());
            }
            for stale in [0, 1, 2] {
                let err = put(&daemon, PROJECT_ATLAS, rel, &fresh, stale)
                    .await
                    .expect_err("stale write after delete");
                assert_eq!(
                    (err.code(), err.issue().current_revision),
                    (Some(IssueCode::RevisionConflict), Some(3)),
                    "{rel} @{stale}"
                );
                assert_eq!(
                    err.issue().blockers.as_ref().map(|r| r.kind.as_str()),
                    Some("next_step")
                );
            }
            assert!(
                !docs_dir(&root).join(rel).exists(),
                "a rejected write never recreates the file"
            );
            assert_eq!(
                put(&daemon, PROJECT_ATLAS, rel, &fresh, 3)
                    .await
                    .expect("deliberate recreate")
                    .revision,
                4
            );
            reconcile(&daemon).await.expect("settled");
            assert_eq!(
                row(&daemon, PROJECT_ATLAS, rel)
                    .await
                    .expect("row")
                    .revision,
                4
            );
        }
    }

    #[tokio::test]
    async fn rebuild_counts_each_doc_once_across_bases() {
        let dir = TempDir::new("rebuild-count");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        put(
            &daemon,
            PROJECT_ATLAS,
            "z.md",
            &doc_text("z", "domain", "src", "# Z\nx\n"),
            0,
        )
        .await
        .expect("local");
        std::fs::create_dir_all(root.join("docs/architecture")).expect("arch");
        std::fs::write(root.join("docs/architecture/a.md"), "# A\n## One\nx\n").expect("external");
        for _ in 0..2 {
            let rebuild = v1::DocsRebuildIndexRequest {
                meta: meta(PROJECT_ATLAS),
            };
            let receipt = host(&daemon, move |tx| rebuild_index(tx, &rebuild))
                .await
                .expect("rebuild");
            assert_eq!(receipt.revision, 2);
        }
    }

    #[tokio::test]
    async fn sql_failure_retry_keeps_external_verified_commit() {
        let dir = TempDir::new("retry-commit");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let arch = root.join("docs/architecture");
        std::fs::create_dir_all(&arch).expect("arch");
        std::fs::write(arch.join("a.md"), "# A\n## One\nlynx\n").expect("a");
        reconcile(&daemon).await.expect("index");
        let verify = v1::DocsMarkVerifiedRequest {
            meta: meta(PROJECT_ATLAS),
            doc_id: "arch.a".into(),
            commit: "abcdef1".into(),
        };
        host(&daemon, move |tx| mark_verified(tx, &verify))
            .await
            .expect("verify");
        std::fs::write(arch.join("a.md"), "# A\n## One\nmink\n").expect("edit");
        host(&daemon, |tx| {
            tx.sql
                .execute_batch(
                    "CREATE TEMP TRIGGER docs_boom BEFORE INSERT ON project_doc_bodies
                     WHEN NEW.doc_id = 'proj-atlas:arch.a' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
                )
                .map_err(sql_failed)
        })
        .await
        .expect("trigger");
        reconcile(&daemon).await.expect("failing pass");
        host(&daemon, |tx| {
            tx.sql
                .execute_batch("DROP TRIGGER temp.docs_boom")
                .map_err(sql_failed)
        })
        .await
        .expect("drop trigger");
        reconcile(&daemon).await.expect("retry");
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "mink").await,
            ["arch.a#one"]
        );
        let commit = ledger(&daemon, |sql| {
            Ok(sql.query_row(
                "SELECT last_verified_commit FROM project_docs WHERE doc_id = 'proj-atlas:arch.a'",
                [],
                |r| r.get::<_, Option<String>>(0),
            )?)
        })
        .await;
        assert_eq!(commit.as_deref(), Some("abcdef1"));
    }

    #[tokio::test]
    async fn reverting_to_indexed_bytes_clears_a_stale_invalid_marker() {
        let dir = TempDir::new("revert-invalid");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let arch = root.join("docs/architecture");
        std::fs::create_dir_all(&arch).expect("arch");
        std::fs::write(arch.join("a.md"), "# A\n## One\nlynx\n").expect("a");
        reconcile(&daemon).await.expect("index");
        std::fs::write(arch.join("a.md"), "# A\n## One\nmink\n").expect("edit");
        host(&daemon, |tx| {
            tx.sql
                .execute_batch(
                    "CREATE TEMP TRIGGER docs_boom BEFORE INSERT ON project_doc_bodies
                     WHEN NEW.doc_id = 'proj-atlas:arch.a' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
                )
                .map_err(sql_failed)
        })
        .await
        .expect("trigger");
        reconcile(&daemon).await.expect("failing pass");
        let marked = ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?)).await;
        assert_eq!(marked.len(), 1, "failed reindex leaves a marker");
        host(&daemon, |tx| {
            tx.sql
                .execute_batch("DROP TRIGGER temp.docs_boom")
                .map_err(sql_failed)
        })
        .await
        .expect("drop trigger");
        std::fs::write(arch.join("a.md"), "# A\n## One\nlynx\n").expect("revert");
        reconcile(&daemon).await.expect("retry");
        let marked = ledger(&daemon, |sql| Ok(invalid_docs(sql, PROJECT_ATLAS)?)).await;
        assert!(marked.is_empty(), "{marked:?}");
        assert_eq!(
            search_ids(&daemon, PROJECT_ATLAS, "lynx").await,
            ["arch.a#one"]
        );
    }

    #[test]
    fn for_files_input_is_bounded_before_materializing() {
        let deep = |segments: usize, width: usize| vec!["x".repeat(width); segments].join("/");
        assert!(candidate_prefixes(&vec![deep(32, 30); 64]).is_ok_and(|p| p.len() == 32));
        assert!(candidate_prefixes(&vec!["a".to_owned(); 65]).is_err());
        assert!(candidate_prefixes(&[deep(33, 1)]).is_err());
        assert!(candidate_prefixes(&["y".repeat(1025)]).is_err());
        let mixed: Vec<String> = (0..64).map(|i| format!("{}/{i}", deep(31, 30))).collect();
        assert!(candidate_prefixes(&mixed).is_ok_and(|p| p.len() <= 64 * 32));
    }

    #[tokio::test]
    async fn for_files_rejects_over_limit_input() {
        let dir = TempDir::new("limits");
        let daemon = open(&dir);
        let request = v1::DocsForFilesRequest {
            target: Some(target(PROJECT_ATLAS)),
            paths: vec!["a/".repeat(40)],
        };
        let err = daemon
            .query_ledger(move |sql| index::for_files(sql, &request))
            .await
            .expect_err("deep path");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        assert!(err.message().contains("INVALID_ARGUMENT"), "{err:?}");
    }

    #[tokio::test]
    async fn staleness_counts_renamed_owned_paths() {
        let dir = TempDir::new("rename");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        std::fs::create_dir_all(root.join("src")).expect("src");
        std::fs::write(
            root.join("src/a.rs"),
            "fn main() { println!(\"long enough to be a rename\"); }\n",
        )
        .expect("a");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "c1"]);
        let c1 = git(&root, &["rev-parse", "HEAD"]);
        std::fs::create_dir_all(root.join("moved")).expect("moved");
        git(&root, &["mv", "src/a.rs", "moved/a.rs"]);
        git(&root, &["commit", "-qm", "c2"]);
        let c2 = git(&root, &["rev-parse", "HEAD"]);
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        let body = doc_text("src-doc", "domain", "src", "# D\nx\n").replace(
            "last_verified_commit: ",
            &format!("last_verified_commit: {c1}"),
        );
        put(&daemon, PROJECT_ATLAS, "src.md", &body, 0)
            .await
            .expect("doc");
        let head = c2.clone();
        let stale = host(&daemon, move |tx| {
            let root = bound_root(tx.sql, PROJECT_ATLAS)
                .map_err(sql_failed)?
                .expect("root");
            stale::refresh_stale(tx.sql, PROJECT_ATLAS, &root, &head).map_err(sql_failed)
        })
        .await
        .expect("refresh");
        assert_eq!(stale, 1, "a rename out of an owned path marks it stale");
    }

    /// Deterministic work budget (no wall clock) for `ForFiles`: N=257 prefix probes over 300 docs at <=64 VM steps/item = 35,648 max (actual ~10k); an O(docs*prefixes) scan exceeds it.
    #[tokio::test]
    async fn budgets_at_target_scale() {
        let dir = TempDir::new("scale");
        let daemon = open(&dir);
        let root = repo(&dir, "repo");
        bind(&daemon, PROJECT_ATLAS, &root).await.expect("bind");
        host(&daemon, |tx| {
            for d in 0..300 {
                let mut body = String::new();
                for s in 0..8 {
                    body.push_str(&format!("## Section {s} of {d}\nword{d} topic{s} shared text about leases and locks {}\n", "filler ".repeat(60)));
                }
                let text = doc_text(&format!("d{d}"), "domain", &format!("crates/c{}/src", d % 50), &body);
                let doc = validate_doc(text.as_bytes()).expect("valid");
                write_index(tx.sql, PROJECT_ATLAS, &format!("d{d}.md"), &doc, 1).map_err(sql_failed)?;
            }
            Ok(())
        })
        .await
        .expect("seed");
        let sections = ledger(&daemon, |sql| {
            Ok(
                sql.query_row("SELECT COUNT(*) FROM project_docs_fts", [], |r| {
                    r.get::<_, i64>(0)
                })?,
            )
        })
        .await;
        assert_eq!(sections, 2400);
        let mut search_times = Vec::new();
        for i in 0..40 {
            let request = v1::DocsSearchRequest {
                window: Some(v1::Window {
                    target: Some(target(PROJECT_ATLAS)),
                    ..Default::default()
                }),
                query: format!("leases topic{} word{}", i % 8, i * 7 % 300),
                kind: None,
            };
            search_times.push(
                ledger(&daemon, move |sql| {
                    let start = Instant::now();
                    index::search(sql, &request)?;
                    Ok(start.elapsed())
                })
                .await,
            );
        }
        search_times.sort();
        let paths: Vec<String> = (0..64)
            .map(|i| format!("crates/c{i}/src/deep/mod{i}.rs"))
            .collect();
        let request = v1::DocsForFilesRequest {
            target: Some(target(PROJECT_ATLAS)),
            paths: paths.clone(),
        };
        let for_files_time = ledger(&daemon, move |sql| {
            let start = Instant::now();
            index::for_files(sql, &request)?;
            Ok(start.elapsed())
        })
        .await;
        const PREFIXES: usize = 64 * 4 + 1;
        const MAX_VM_STEPS_PER_ITEM: i64 = 64;
        const DOCS: i64 = 300;
        let work = ledger(&daemon, move |sql| {
            let (_, _, work) = docs_for_paths_counted(sql, PROJECT_ATLAS, &paths, FOR_FILES_CAP)?;
            Ok(work)
        })
        .await;
        let total_budget = (PREFIXES as i64 + DOCS) * MAX_VM_STEPS_PER_ITEM;
        eprintln!(
            "for_files work: N={} prefixes, item_cap={} vm steps, budget={} vm steps, actual={} vm steps",
            work.prefixes, MAX_VM_STEPS_PER_ITEM, total_budget, work.vm_steps
        );
        assert_eq!(work.prefixes, PREFIXES);
        assert!(work.vm_steps > 0, "VM step counter must be live: {work:?}");
        assert!(
            work.vm_steps <= total_budget,
            "for_files work {} vm steps exceeds budget {} (N={} prefixes, {} docs, cap {} steps/item): {work:?}",
            work.vm_steps,
            total_budget,
            work.prefixes,
            DOCS,
            MAX_VM_STEPS_PER_ITEM
        );
        let body = doc_text("leaf", "domain", "src", &"z".repeat(5_000));
        let request = v1::DocsUpsertRequest {
            meta: meta(PROJECT_ATLAS),
            rel_path: "leaf.md".into(),
            body: body.into_bytes(),
            expected_revision: 0,
        };
        let hold = host(&daemon, move |tx| {
            let start = Instant::now();
            upsert(tx, &request).map(|_| start.elapsed())
        })
        .await
        .expect("upsert at scale");
        let reindex = host(&daemon, |tx| {
            let text = doc_text("d7", "domain", "crates/c7/src", "# R\nreplaced\n");
            let doc = validate_doc(text.as_bytes()).expect("valid");
            let start = Instant::now();
            write_index(tx.sql, PROJECT_ATLAS, "d7.md", &doc, 2).map_err(sql_failed)?;
            Ok(start.elapsed())
        })
        .await
        .expect("reindex");
        eprintln!(
            "docs @2400 sections: search p95 {:?}, for_files(64) {:?}, upsert hold {:?}, index-only replace {:?}",
            search_times[37], for_files_time, hold, reindex
        );
        assert!(search_times[37] < Duration::from_millis(200));
    }
}
