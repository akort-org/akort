use akort_client::v1;

use crate::records::{MobileError, MobileReceipt, project_receipt};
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

impl From<MobileDocKind> for v1::DocKind {
    fn from(value: MobileDocKind) -> Self {
        match value {
            MobileDocKind::Overview => Self::Overview,
            MobileDocKind::Domain => Self::Domain,
            MobileDocKind::Invariant => Self::Invariant,
            MobileDocKind::Decision => Self::Decision,
            MobileDocKind::Runbook => Self::Runbook,
            MobileDocKind::External => Self::External,
        }
    }
}

impl From<v1::DocKind> for MobileDocKind {
    fn from(value: v1::DocKind) -> Self {
        match value {
            v1::DocKind::Overview => Self::Overview,
            v1::DocKind::Domain => Self::Domain,
            v1::DocKind::Invariant => Self::Invariant,
            v1::DocKind::Decision => Self::Decision,
            v1::DocKind::Runbook => Self::Runbook,
            v1::DocKind::External => Self::External,
        }
    }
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

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDocsForFilesResult {
    pub rows: Vec<MobileDocMeta>,
    pub truncated: bool,
}

fn require_project_id(project_id: &str) -> Result<(), MobileError> {
    if project_id.trim().is_empty() {
        return Err(MobileError::InvalidArgument {
            message: "project_id must not be empty".to_owned(),
        });
    }
    Ok(())
}

fn project_doc_kind(raw: Option<i32>) -> MobileDocKind {
    raw.and_then(|value| v1::DocKind::try_from(value).ok())
        .map_or(MobileDocKind::Overview, Into::into)
}

fn project_doc_meta(meta: &v1::DocMeta) -> MobileDocMeta {
    MobileDocMeta {
        id: meta.id.clone(),
        kind: project_doc_kind(meta.kind),
        title: meta.title.clone(),
        summary: meta.summary.clone(),
        owns_paths: meta.owns_paths.clone(),
        tags: meta.tags.clone(),
        last_verified_commit: meta.last_verified_commit.clone(),
        stale: meta.stale,
        stale_files: meta.stale_files.clone(),
        token_estimate: meta.token_estimate,
        revision: meta.revision,
        rel_path: meta.rel_path.clone(),
    }
}

fn project_doc_hit(hit: &v1::DocSectionHit) -> MobileDocSectionHit {
    MobileDocSectionHit {
        doc_id: hit.doc_id.clone(),
        rel_path: hit.rel_path.clone(),
        heading: hit.heading.clone(),
        snippet: hit.snippet.clone(),
        score: hit.score,
        section_slug: hit.section_slug.clone(),
        token_estimate: hit.token_estimate,
    }
}

fn project_toc_entry(entry: &v1::DocTocEntry) -> MobileDocTocEntry {
    MobileDocTocEntry {
        heading: entry.heading.clone(),
        level: entry.level,
        token_estimate: entry.token_estimate,
    }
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
        self.ensure_online("list_docs")?;
        require_project_id(&project_id)?;
        let resp = self
            .runtime
            .block_on(self.store.docs_index(
                &project_id,
                kind.map(Into::into),
                v1::PageRequest {
                    page_size,
                    page_token,
                },
            ))
            .map_err(MobileError::from)?;
        let page = resp.page.unwrap_or_default();
        Ok(MobileDocsIndexPage {
            rows: resp.rows.iter().map(project_doc_meta).collect(),
            next_page_token: page.next_page_token,
            has_more: page.has_more,
        })
    }

    pub fn search_docs(
        &self,
        project_id: String,
        query: String,
        kind: Option<MobileDocKind>,
        page_size: u32,
        page_token: String,
    ) -> Result<MobileDocsSearchPage, MobileError> {
        self.ensure_online("search_docs")?;
        require_project_id(&project_id)?;
        let resp = self
            .runtime
            .block_on(self.store.docs_search(
                &project_id,
                &query,
                kind.map(Into::into),
                v1::PageRequest {
                    page_size,
                    page_token,
                },
            ))
            .map_err(MobileError::from)?;
        let page = resp.page.unwrap_or_default();
        Ok(MobileDocsSearchPage {
            rows: resp.rows.iter().map(project_doc_hit).collect(),
            next_page_token: page.next_page_token,
            has_more: page.has_more,
        })
    }

    pub fn read_doc(
        &self,
        project_id: String,
        doc_id: String,
        toc_only: bool,
        section: Option<String>,
    ) -> Result<MobileDocReadResult, MobileError> {
        self.ensure_online("read_doc")?;
        require_project_id(&project_id)?;
        let resp = self
            .runtime
            .block_on(
                self.store
                    .docs_read(&project_id, &doc_id, toc_only, section),
            )
            .map_err(MobileError::from)?;
        let meta = resp.meta.as_ref().ok_or_else(|| MobileError::Internal {
            message: format!("docs_read returned no metadata for `{doc_id}`"),
        })?;
        let content = match resp.content {
            Some(v1::docs_read_response::Content::Body(markdown)) => {
                MobileDocContent::Body { markdown }
            }
            Some(v1::docs_read_response::Content::Toc(toc)) => MobileDocContent::Toc {
                entries: toc.entries.iter().map(project_toc_entry).collect(),
            },
            None if toc_only => MobileDocContent::Toc {
                entries: Vec::new(),
            },
            None => MobileDocContent::Body {
                markdown: String::new(),
            },
        };
        Ok(MobileDocReadResult {
            meta: project_doc_meta(meta),
            content,
        })
    }

    pub fn list_stale_docs(
        &self,
        project_id: String,
        page_size: u32,
        page_token: String,
    ) -> Result<MobileDocsIndexPage, MobileError> {
        self.ensure_online("list_stale_docs")?;
        require_project_id(&project_id)?;
        let resp = self
            .runtime
            .block_on(self.store.docs_list_stale(
                &project_id,
                v1::PageRequest {
                    page_size,
                    page_token,
                },
            ))
            .map_err(MobileError::from)?;
        let page = resp.page.unwrap_or_default();
        Ok(MobileDocsIndexPage {
            rows: resp.rows.iter().map(project_doc_meta).collect(),
            next_page_token: page.next_page_token,
            has_more: page.has_more,
        })
    }

    pub fn docs_for_files(
        &self,
        project_id: String,
        paths: Vec<String>,
    ) -> Result<MobileDocsForFilesResult, MobileError> {
        self.ensure_online("docs_for_files")?;
        require_project_id(&project_id)?;
        let resp = self
            .runtime
            .block_on(self.store.docs_for_files(&project_id, paths))
            .map_err(MobileError::from)?;
        Ok(MobileDocsForFilesResult {
            rows: resp.rows.iter().map(project_doc_meta).collect(),
            truncated: resp.truncated,
        })
    }

    pub fn mark_doc_verified(
        &self,
        project_id: String,
        doc_id: String,
        commit: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("mark_doc_verified")?;
        require_project_id(&project_id)?;
        let receipt = self
            .runtime
            .block_on(self.store.docs_mark_verified(&project_id, &doc_id, &commit))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn upsert_doc(
        &self,
        project_id: String,
        rel_path: String,
        markdown: String,
        expected_revision: u64,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("upsert_doc")?;
        require_project_id(&project_id)?;
        let receipt = self
            .runtime
            .block_on(self.store.docs_upsert(
                &project_id,
                &rel_path,
                markdown.into_bytes(),
                expected_revision,
            ))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }

    pub fn rebuild_docs_index(&self, project_id: String) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("rebuild_docs_index")?;
        require_project_id(&project_id)?;
        let receipt = self
            .runtime
            .block_on(self.store.docs_rebuild_index(&project_id))
            .map_err(MobileError::from)?;
        Ok(project_receipt(&receipt))
    }
}
