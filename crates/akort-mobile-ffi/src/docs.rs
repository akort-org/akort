use akort_client::shadow::atlas::PROJECT_ATLAS;

use crate::records::MobileError;
use crate::session::MobileSession;

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDocKind {
    Overview,
    Domain,
    Invariant,
    Decision,
    Runbook,
    External,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDocMeta {
    pub id: String,
    pub kind: MobileDocKind,
    pub title: String,
    pub summary: String,
    pub owns_paths: Vec<String>,
    pub tags: Vec<String>,
    pub last_verified_commit: String,
    pub stale: bool,
    pub stale_files: Vec<String>,
    pub token_estimate: u64,
    pub revision: u64,
    pub rel_path: String,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MobileDocSectionHit {
    pub doc_id: String,
    pub rel_path: String,
    pub heading: String,
    pub snippet: String,
    pub score: f64,
    pub section_slug: String,
    pub token_estimate: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDocTocEntry {
    pub heading: String,
    pub level: u32,
    pub token_estimate: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDocContent {
    Body { markdown: String },
    Toc { entries: Vec<MobileDocTocEntry> },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDocReadResult {
    pub meta: MobileDocMeta,
    pub content: MobileDocContent,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDocsIndexPage {
    pub rows: Vec<MobileDocMeta>,
    pub next_page_token: String,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MobileDocsSearchPage {
    pub rows: Vec<MobileDocSectionHit>,
    pub next_page_token: String,
    pub has_more: bool,
}

const DEFAULT_PAGE_SIZE: usize = 20;
const MAX_PAGE_SIZE: usize = 100;
const SNIPPET_CHARS: usize = 120;
const VERIFIED_COMMIT: &str = "4f1c9a2e7b3d5068a1c2e3f4a5b6c7d8e9f0a1b2";

struct AtlasDoc {
    id: &'static str,
    kind: MobileDocKind,
    title: &'static str,
    summary: &'static str,
    owns: &'static [&'static str],
    tags: &'static [&'static str],
    stale_files: &'static [&'static str],
    body: &'static str,
}

const ATLAS_DOCS: &[AtlasDoc] = &[
    AtlasDoc {
        id: "atlas-overview",
        kind: MobileDocKind::Overview,
        title: "Atlas overview",
        summary: "What the Atlas courier app does and how its crates fit together.",
        owns: &["README.md"],
        tags: &["overview"],
        stale_files: &[],
        body: "# Atlas overview\n\nAtlas tracks couriers on a live map.\n\n## Layout\n\nThe location crate streams positions; the map view renders them.\n\n## Release\n\nMobile bundles ship from the mobile-bundle lane.\n",
    },
    AtlasDoc {
        id: "atlas-location-stream",
        kind: MobileDocKind::Domain,
        title: "Location stream",
        summary: "How position events flow from devices to the map.",
        owns: &["src/location/**"],
        tags: &["location", "stream"],
        stale_files: &[],
        body: "# Location stream\n\nPosition events arrive over one stream per courier.\n\n## Reconnect\n\nThe stream holds the last known point while it reconnects.\n\n## Ordering\n\nEvents are applied in sequence order; late events are dropped.\n",
    },
    AtlasDoc {
        id: "atlas-offline-invariant",
        kind: MobileDocKind::Invariant,
        title: "Offline outbox invariant",
        summary: "Queued messages are delivered once after reconnect.",
        owns: &["src/outbox/**"],
        tags: &["offline", "outbox"],
        stale_files: &[],
        body: "# Offline outbox invariant\n\nA queued message is delivered exactly once.\n\n## Replay\n\nReplay checks the receipt before sending again.\n",
    },
    AtlasDoc {
        id: "atlas-route-replay-decision",
        kind: MobileDocKind::Decision,
        title: "Route replay decision",
        summary: "Why route replay keeps the fallback marker.",
        owns: &["src/route/replay.rs"],
        tags: &["route", "decision"],
        stale_files: &[],
        body: "# Route replay decision\n\nReplay keeps the fallback marker so couriers never vanish.\n",
    },
    AtlasDoc {
        id: "atlas-reconnect-runbook",
        kind: MobileDocKind::Runbook,
        title: "Reconnect runbook",
        summary: "Steps when couriers stop updating after a network drop.",
        owns: &["src/location/stream.rs"],
        tags: &["runbook", "reconnect"],
        stale_files: &["src/location/stream.rs"],
        body: "# Reconnect runbook\n\nFollow these steps when the map freezes.\n\n## Check the stream\n\nConfirm the location stream reconnects within the probe window.\n\n### Logs\n\nLook for reconnect probes in the stream log.\n\n## Escalate\n\nPage the owner when reconnect fails twice.\n",
    },
];

fn token_estimate(text: &str) -> u64 {
    text.len().div_ceil(4) as u64
}

fn meta(doc: &AtlasDoc) -> MobileDocMeta {
    MobileDocMeta {
        id: doc.id.to_owned(),
        kind: doc.kind,
        title: doc.title.to_owned(),
        summary: doc.summary.to_owned(),
        owns_paths: doc.owns.iter().map(|s| (*s).to_owned()).collect(),
        tags: doc.tags.iter().map(|s| (*s).to_owned()).collect(),
        last_verified_commit: VERIFIED_COMMIT.to_owned(),
        stale: !doc.stale_files.is_empty(),
        stale_files: doc.stale_files.iter().map(|s| (*s).to_owned()).collect(),
        token_estimate: token_estimate(doc.body),
        revision: 1,
        rel_path: format!("docs/atlas/{}.md", doc.id),
    }
}

struct Section<'a> {
    heading: &'a str,
    level: u32,
    slug: String,
    text: &'a str,
}

fn slug(heading: &str) -> String {
    let raw: String = heading
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    raw.split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Splits a body at its headings; each section runs until the next heading of the same or a higher level.
fn sections(body: &str) -> Vec<Section<'_>> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        let hashes = line.chars().take_while(|c| *c == '#').count();
        if hashes > 0 && line[hashes..].starts_with(' ') {
            starts.push((offset, hashes as u32, line[hashes..].trim()));
        }
        offset += line.len();
    }
    starts
        .iter()
        .enumerate()
        .map(|(idx, &(start, level, heading))| {
            let end = starts[idx + 1..]
                .iter()
                .find(|(_, next_level, _)| *next_level <= level)
                .map_or(body.len(), |(next_start, _, _)| *next_start);
            Section {
                heading,
                level,
                slug: slug(heading),
                text: &body[start..end],
            }
        })
        .collect()
}

fn snippet(text: &str, needle_lower: &str) -> String {
    let lower = text.to_lowercase();
    let at = lower.find(needle_lower).unwrap_or(0);
    let start = text
        .char_indices()
        .map(|(i, _)| i)
        .take_while(|i| *i <= at.saturating_sub(SNIPPET_CHARS / 4))
        .last()
        .unwrap_or(0);
    text[start..]
        .chars()
        .take(SNIPPET_CHARS)
        .collect::<String>()
        .replace('\n', " ")
        .trim()
        .to_owned()
}

fn page_window(page_size: u32, page_token: &str) -> Result<(usize, usize), MobileError> {
    let size = match page_size as usize {
        0 => DEFAULT_PAGE_SIZE,
        n => n.min(MAX_PAGE_SIZE),
    };
    let start = match page_token {
        "" => 0,
        token => token.parse().map_err(|_| MobileError::InvalidArgument {
            message: format!("invalid page_token `{token}`"),
        })?,
    };
    Ok((start, size))
}

fn paginate<T>(rows: Vec<T>, start: usize, size: usize) -> (Vec<T>, String, bool) {
    let end = start.saturating_add(size).min(rows.len());
    let has_more = end < rows.len();
    let page = rows.into_iter().skip(start).take(size).collect();
    (
        page,
        if has_more {
            end.to_string()
        } else {
            String::new()
        },
        has_more,
    )
}

fn atlas_docs(project_id: &str) -> Result<&'static [AtlasDoc], MobileError> {
    if project_id == PROJECT_ATLAS {
        Ok(ATLAS_DOCS)
    } else {
        Err(MobileError::NotFound {
            message: format!("project {project_id}"),
        })
    }
}

fn index_page(
    docs: impl Iterator<Item = &'static AtlasDoc>,
    page_size: u32,
    page_token: &str,
) -> Result<MobileDocsIndexPage, MobileError> {
    let (start, size) = page_window(page_size, page_token)?;
    let (rows, next_page_token, has_more) = paginate(docs.map(meta).collect(), start, size);
    Ok(MobileDocsIndexPage {
        rows,
        next_page_token,
        has_more,
    })
}

#[uniffi::export]
impl MobileSession {
    pub fn list_docs(
        &self,
        project_id: String,
        kind: Option<MobileDocKind>,
        page_size: u32,
        page_token: String,
    ) -> Result<MobileDocsIndexPage, MobileError> {
        let docs = self.docs_corpus("list_docs", &project_id)?;
        index_page(
            docs.iter().filter(|d| kind.is_none_or(|k| d.kind == k)),
            page_size,
            &page_token,
        )
    }

    pub fn search_docs(
        &self,
        project_id: String,
        query: String,
        kind: Option<MobileDocKind>,
        page_size: u32,
        page_token: String,
    ) -> Result<MobileDocsSearchPage, MobileError> {
        let docs = self.docs_corpus("search_docs", &project_id)?;
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Err(MobileError::InvalidArgument {
                message: "query must not be empty".to_owned(),
            });
        }
        let (start, size) = page_window(page_size, &page_token)?;
        let mut hits: Vec<MobileDocSectionHit> = docs
            .iter()
            .filter(|d| kind.is_none_or(|k| d.kind == k))
            .flat_map(|doc| {
                sections(doc.body).into_iter().filter_map(|section| {
                    let body_hits = section.text.to_lowercase().matches(&needle).count();
                    let heading_hit = section.heading.to_lowercase().contains(&needle);
                    (body_hits > 0).then(|| MobileDocSectionHit {
                        doc_id: doc.id.to_owned(),
                        rel_path: format!("docs/atlas/{}.md", doc.id),
                        heading: section.heading.to_owned(),
                        snippet: snippet(section.text, &needle),
                        score: body_hits as f64 + if heading_hit { 2.0 } else { 0.0 },
                        token_estimate: token_estimate(section.text),
                        section_slug: section.slug,
                    })
                })
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
                .then_with(|| a.section_slug.cmp(&b.section_slug))
        });
        let (rows, next_page_token, has_more) = paginate(hits, start, size);
        Ok(MobileDocsSearchPage {
            rows,
            next_page_token,
            has_more,
        })
    }

    pub fn read_doc(
        &self,
        project_id: String,
        doc_id: String,
        toc_only: bool,
        section: Option<String>,
    ) -> Result<MobileDocReadResult, MobileError> {
        let docs = self.docs_corpus("read_doc", &project_id)?;
        let doc = docs
            .iter()
            .find(|d| d.id == doc_id)
            .ok_or_else(|| MobileError::NotFound {
                message: format!("doc {doc_id}"),
            })?;
        let all = sections(doc.body);
        let content = match (toc_only, section) {
            (true, _) => MobileDocContent::Toc {
                entries: all
                    .iter()
                    .map(|s| MobileDocTocEntry {
                        heading: s.heading.to_owned(),
                        level: s.level,
                        token_estimate: token_estimate(s.text),
                    })
                    .collect(),
            },
            (false, Some(wanted)) => {
                let wanted_slug = slug(&wanted);
                let found = all.iter().find(|s| s.slug == wanted_slug).ok_or_else(|| {
                    MobileError::NotFound {
                        message: format!("section {wanted} in {doc_id}"),
                    }
                })?;
                MobileDocContent::Body {
                    markdown: found.text.to_owned(),
                }
            }
            (false, None) => MobileDocContent::Body {
                markdown: doc.body.to_owned(),
            },
        };
        Ok(MobileDocReadResult {
            meta: meta(doc),
            content,
        })
    }

    pub fn list_stale_docs(
        &self,
        project_id: String,
        page_size: u32,
        page_token: String,
    ) -> Result<MobileDocsIndexPage, MobileError> {
        let docs = self.docs_corpus("list_stale_docs", &project_id)?;
        index_page(
            docs.iter().filter(|d| !d.stale_files.is_empty()),
            page_size,
            &page_token,
        )
    }
}

impl MobileSession {
    fn docs_corpus(
        &self,
        action: &str,
        project_id: &str,
    ) -> Result<&'static [AtlasDoc], MobileError> {
        self.ensure_online(action)?;
        if self.shadow_controls().is_none() {
            return Err(MobileError::Unsupported {
                message: "DocsService RPCs are not yet exposed by akort-client".to_owned(),
            });
        }
        atlas_docs(project_id)
    }
}
