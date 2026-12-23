//! Read side of the docs index; runs under `read_sql` after authz.

use akort_proto::v1;
use rusqlite::{Connection, OptionalExtension, params};

use super::{
    FOR_FILES_CAP, META_COLUMNS, docs_for_paths, kind_str, meta_from_row, qualify, token_estimate,
};
use crate::error::{DaemonError, invalid, not_found};

pub(crate) const READ_BODY_TOKEN_CAP: u64 = 1_200;
pub(crate) const SEARCH_LIMIT: u32 = 10;
const DEFAULT_PAGE: u32 = 50;
const MAX_PAGE: u32 = 200;
const MAX_QUERY_TERMS: usize = 16;

fn target_project(target: Option<&v1::Target>) -> Result<String, DaemonError> {
    target
        .and_then(|t| t.project_id.clone())
        .filter(|p| !p.is_empty())
        .ok_or_else(|| invalid().into())
}

fn window_project(window: Option<&v1::Window>) -> Result<String, DaemonError> {
    target_project(window.and_then(|w| w.target.as_ref()))
}

/// `(limit, offset)` from the window's page request; tokens are decimal offsets.
fn page(window: Option<&v1::Window>, max: u32, default: u32) -> Result<(u32, u64), DaemonError> {
    let request = window.and_then(|w| w.page.as_ref());
    let size = request.map_or(0, |p| p.page_size);
    let limit = if size == 0 { default } else { size.min(max) };
    let offset = match request.map(|p| p.page_token.as_str()).unwrap_or_default() {
        "" => 0,
        token => token.parse().map_err(|_| DaemonError::from(invalid()))?,
    };
    Ok((limit, offset))
}

fn page_info(offset: u64, returned: usize, has_more: bool) -> v1::PageInfo {
    v1::PageInfo {
        next_page_token: if has_more {
            (offset + returned as u64).to_string()
        } else {
            String::new()
        },
        has_more,
        total_count_hint: None,
    }
}

fn kind_filter(kind: Option<i32>) -> Result<Option<&'static str>, DaemonError> {
    kind.map(|raw| {
        v1::DocKind::try_from(raw)
            .map(kind_str)
            .map_err(|_| invalid().into())
    })
    .transpose()
}

fn paged_meta(
    sql: &Connection,
    project: &str,
    filter: &str,
    kind: Option<&str>,
    limit: u32,
    offset: u64,
) -> Result<(Vec<v1::DocMeta>, bool), DaemonError> {
    let mut stmt = sql.prepare_cached(&format!(
        "SELECT {META_COLUMNS} FROM project_docs
         WHERE project_id = ?1 AND (?2 IS NULL OR kind = ?2) AND {filter}
         ORDER BY rel_path LIMIT ?3 OFFSET ?4"
    ))?;
    let mut query = stmt.query(params![project, kind, i64::from(limit) + 1, offset as i64])?;
    let mut rows = Vec::new();
    while let Some(row) = query.next()? {
        rows.push(meta_from_row(sql, project, row)?);
    }
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    Ok((rows, has_more))
}

/// `DocsService.Index`: doc metadata, paged.
pub fn index(
    sql: &Connection,
    request: &v1::DocsIndexRequest,
) -> Result<v1::DocsIndexResponse, DaemonError> {
    let window = request.window.as_ref();
    let project = window_project(window)?;
    let (limit, offset) = page(window, MAX_PAGE, DEFAULT_PAGE)?;
    let (rows, has_more) = paged_meta(
        sql,
        &project,
        "1",
        kind_filter(request.kind)?,
        limit,
        offset,
    )?;
    Ok(v1::DocsIndexResponse {
        page: Some(page_info(offset, rows.len(), has_more)),
        rows,
        at: None,
    })
}

/// `DocsService.ForFiles`: prefix-matched metadata, at most 32 rows plus `truncated`.
pub fn for_files(
    sql: &Connection,
    request: &v1::DocsForFilesRequest,
) -> Result<v1::DocsForFilesResponse, DaemonError> {
    let project = target_project(request.target.as_ref())?;
    let (rows, truncated) = docs_for_paths(sql, &project, &request.paths, FOR_FILES_CAP)?;
    Ok(v1::DocsForFilesResponse { rows, truncated })
}

/// Quotes each word so FTS5 operators, quotes and column filters in user input are inert; words are ANDed.
pub(crate) fn fts_query(raw: &str) -> Option<String> {
    let terms: Vec<String> = raw
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|term| !term.is_empty())
        .take(MAX_QUERY_TERMS)
        .map(|term| format!("\"{}\"", term.chars().take(64).collect::<String>()))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// `DocsService.Search`: FTS5 bm25 section hits, at most 10 per page.
pub fn search(
    sql: &Connection,
    request: &v1::DocsSearchRequest,
) -> Result<v1::DocsSearchResponse, DaemonError> {
    let window = request.window.as_ref();
    let project = window_project(window)?;
    let (limit, offset) = page(window, SEARCH_LIMIT, SEARCH_LIMIT)?;
    let kind = kind_filter(request.kind)?;
    let Some(query) = fts_query(&request.query) else {
        return Ok(v1::DocsSearchResponse {
            rows: Vec::new(),
            page: Some(page_info(offset, 0, false)),
            at: None,
        });
    };
    // Headings weigh 4x body text; bm25 is lower-is-better, so `score` is its negation.
    let mut stmt = sql.prepare_cached(
        "SELECT f.doc_id, d.rel_path, f.heading, snippet(project_docs_fts, 3, '', '', '…', 16),
                bm25(project_docs_fts, 0.0, 0.0, 4.0, 1.0) AS rank, f.section_slug, s.token_estimate
         FROM project_docs_fts f
         JOIN project_docs d ON d.doc_id = f.doc_id
         LEFT JOIN project_doc_sections s ON s.doc_id = f.doc_id AND s.section_slug = f.section_slug
         WHERE project_docs_fts MATCH ?1 AND d.project_id = ?2 AND (?3 IS NULL OR d.kind = ?3)
         ORDER BY rank, f.doc_id, f.section_slug LIMIT ?4 OFFSET ?5",
    )?;
    let mut query = stmt.query(params![
        query,
        project,
        kind,
        i64::from(limit) + 1,
        offset as i64
    ])?;
    let mut rows = Vec::new();
    while let Some(row) = query.next()? {
        let doc_id: String = row.get(0)?;
        rows.push(v1::DocSectionHit {
            doc_id: super::unqualify(&project, &doc_id).to_owned(),
            rel_path: row.get(1)?,
            heading: row.get(2)?,
            snippet: row.get(3)?,
            score: -row.get::<_, f64>(4)?,
            section_slug: row.get(5)?,
            token_estimate: row.get::<_, Option<i64>>(6)?.unwrap_or_default() as u64,
        });
    }
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    Ok(v1::DocsSearchResponse {
        page: Some(page_info(offset, rows.len(), has_more)),
        rows,
        at: None,
    })
}

struct TocRow {
    slug: String,
    heading: String,
    level: u32,
    start: usize,
    len: usize,
}

fn toc(rows: &[TocRow]) -> v1::DocToc {
    v1::DocToc {
        entries: rows
            .iter()
            .map(|row| v1::DocTocEntry {
                heading: row.heading.clone(),
                level: row.level,
                token_estimate: token_estimate(row.len),
            })
            .collect(),
    }
}

/// `DocsService.Read`: body up to 1,200 tokens, otherwise the TOC.
pub fn read(
    sql: &Connection,
    request: &v1::DocsReadRequest,
) -> Result<v1::DocsReadResponse, DaemonError> {
    let project = target_project(request.target.as_ref())?;
    let doc_id = qualify(&project, &request.doc_id);
    let meta = sql
        .query_row(
            &format!(
                "SELECT {META_COLUMNS} FROM project_docs WHERE doc_id = ?1 AND project_id = ?2"
            ),
            params![doc_id, project],
            |row| meta_from_row(sql, &project, row),
        )
        .optional()?
        .ok_or_else(not_found)?;
    let mut stmt = sql.prepare_cached(
        "SELECT section_slug, heading, level, byte_start, byte_len FROM project_doc_sections
         WHERE doc_id = ?1 ORDER BY ordinal",
    )?;
    let sections = stmt
        .query_map(params![doc_id], |row| {
            Ok(TocRow {
                slug: row.get(0)?,
                heading: row.get(1)?,
                level: row.get(2)?,
                start: row.get::<_, i64>(3)? as usize,
                len: row.get::<_, i64>(4)? as usize,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let as_toc = |meta| v1::DocsReadResponse {
        meta: Some(meta),
        content: Some(v1::docs_read_response::Content::Toc(toc(&sections))),
    };
    if request.toc_only {
        return Ok(as_toc(meta));
    }
    let body: Vec<u8> = sql.query_row(
        "SELECT body FROM project_doc_bodies WHERE doc_id = ?1",
        params![doc_id],
        |row| row.get(0),
    )?;
    // A section read spans its subsections: up to the next heading at the same or a shallower level.
    let range = match request.section.as_deref() {
        None => 0..body.len(),
        Some(wanted) => {
            let at = sections
                .iter()
                .position(|s| s.slug == wanted || s.heading.eq_ignore_ascii_case(wanted))
                .ok_or_else(not_found)?;
            let end = sections[at + 1..]
                .iter()
                .find(|s| s.level <= sections[at].level)
                .map_or(body.len(), |s| s.start);
            sections[at].start..end
        }
    };
    if token_estimate(range.len()) > READ_BODY_TOKEN_CAP {
        return Ok(as_toc(meta));
    }
    let text = String::from_utf8_lossy(&body[range]).into_owned();
    Ok(v1::DocsReadResponse {
        meta: Some(meta),
        content: Some(v1::docs_read_response::Content::Body(text)),
    })
}

/// `DocsService.ListStale`: docs whose owned paths changed since `last_verified_commit`.
pub fn list_stale(
    sql: &Connection,
    request: &v1::DocsListStaleRequest,
) -> Result<v1::DocsListStaleResponse, DaemonError> {
    let window = request.window.as_ref();
    let project = window_project(window)?;
    let (limit, offset) = page(window, MAX_PAGE, DEFAULT_PAGE)?;
    let (rows, has_more) = paged_meta(sql, &project, "stale = 1", None, limit, offset)?;
    Ok(v1::DocsListStaleResponse {
        page: Some(page_info(offset, rows.len(), has_more)),
        rows,
        at: None,
    })
}
