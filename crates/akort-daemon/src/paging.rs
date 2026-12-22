//! Keyset paging over sorted projection rows with opaque, scope-bound continuation tokens.

use std::borrow::Cow;

use akort_proto::v1;
use prost::Message;
use tonic::Status;

use crate::clock::fnv64;

pub const DEFAULT_PAGE_SIZE: usize = 50;
pub const MAX_PAGE_SIZE: usize = 500;
pub const MAX_PAGE_BYTES: usize = 1 << 20;

/// Read context echoed on every page: environment, stream epoch and the committed head.
#[derive(Debug, Clone)]
pub struct ReadCut {
    pub env: String,
    pub epoch: String,
    pub head: u64,
}

impl ReadCut {
    pub fn cursor(&self) -> v1::Cursor {
        v1::Cursor {
            environment_id: self.env.clone(),
            stream_epoch: self.epoch.clone(),
            cursor: self.head,
        }
    }

    /// Validates a window's environment and requested cut against this host.
    pub fn check_window(&self, window: Option<&v1::Window>) -> Result<(), Status> {
        let Some(window) = window else {
            return Ok(());
        };
        if let Some(target) = &window.target
            && !target.environment_id.is_empty()
            && target.environment_id != self.env
        {
            return Err(Status::not_found(format!(
                "environment {} is not served by this host",
                target.environment_id
            )));
        }
        if let Some(at) = &window.at
            && !at.stream_epoch.is_empty()
            && (at.stream_epoch != self.epoch || at.cursor > self.head)
        {
            return Err(Status::failed_precondition("SNAPSHOT_EXPIRED"));
        }
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

fn backward(window: Option<&v1::Window>) -> Result<bool, Status> {
    let direction = window
        .and_then(|w| w.direction)
        .map(|raw| {
            v1::Direction::try_from(raw)
                .map_err(|_| Status::invalid_argument("window.direction is unknown"))
        })
        .transpose()?;
    match direction {
        None | Some(v1::Direction::Forward) => Ok(false),
        Some(v1::Direction::Backward) => Ok(true),
        Some(v1::Direction::Around) => Err(Status::unimplemented(
            "DIRECTION_AROUND windows are not served yet; page forward from the anchor",
        )),
    }
}

/// Pages `rows` (sorted ascending by their unique key) for `window`, binding the token to `scope`.
pub fn page<T: Message + Clone>(
    cut: &ReadCut,
    window: Option<&v1::Window>,
    scope: &str,
    rows: Vec<(String, &T)>,
) -> Result<(Vec<T>, v1::PageInfo), Status> {
    page_with(cut, window, scope, rows, |row| Ok(Cow::Borrowed(row)))
}

/// [`page`] over rows named by a handle; `load` is called only for the rows the page considers.
pub(crate) fn page_with<'a, T: Message + Clone + 'a, R>(
    cut: &ReadCut,
    window: Option<&v1::Window>,
    scope: &str,
    rows: Vec<(String, R)>,
    load: impl FnMut(R) -> Result<Cow<'a, T>, Status>,
) -> Result<(Vec<T>, v1::PageInfo), Status> {
    let request = resolve_window(cut, window, scope)?;
    page_rows(cut, &request, window, rows, load)
}

/// Pages rows addressed by an explicit `PageRequest` (recovery envelopes have no Window).
pub fn page_plain<T: Message + Clone>(
    cut: &ReadCut,
    page: Option<&v1::PageRequest>,
    scope: &str,
    rows: Vec<(String, &T)>,
) -> Result<(Vec<T>, v1::PageInfo), Status> {
    let request = resolve(cut, page, scope, false, None)?;
    page_rows(cut, &request, None, rows, |row| Ok(Cow::Borrowed(row)))
}

/// A validated page request: its token scope, size, direction and the key it resumes after.
pub(crate) struct ResolvedPage {
    scope_hash: u64,
    size: usize,
    backward: bool,
    after: Option<String>,
}

impl ResolvedPage {
    pub(crate) fn backward(&self) -> bool {
        self.backward
    }

    pub(crate) fn after(&self) -> Option<&str> {
        self.after.as_deref()
    }

    /// The most rows [`fill`] looks at: a full page and the row that proves another follows.
    pub(crate) fn reach(&self) -> usize {
        self.size + 1
    }
}

/// Validates `window` and its token against `cut` and `scope`, before any row is read.
pub(crate) fn resolve_window(
    cut: &ReadCut,
    window: Option<&v1::Window>,
    scope: &str,
) -> Result<ResolvedPage, Status> {
    cut.check_window(window)?;
    let backward = backward(window)?;
    let page = window.and_then(|w| w.page.as_ref());
    resolve(cut, page, scope, backward, window)
}

fn filter_and_anchor(window: Option<&v1::Window>) -> (&str, &str) {
    let filter = window.map(|w| w.filter.as_str()).unwrap_or_default();
    let anchor = window
        .and_then(|w| w.anchor_id.as_deref())
        .unwrap_or_default();
    (filter, anchor)
}

fn resolve(
    cut: &ReadCut,
    page: Option<&v1::PageRequest>,
    scope: &str,
    backward: bool,
    window: Option<&v1::Window>,
) -> Result<ResolvedPage, Status> {
    let (filter, anchor) = filter_and_anchor(window);
    let scope_hash = fnv64(&[
        cut.env.as_bytes(),
        scope.as_bytes(),
        filter.as_bytes(),
        anchor.as_bytes(),
        &[u8::from(backward)],
    ]);
    let size = page
        .map(|p| p.page_size as usize)
        .filter(|size| *size > 0)
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .min(MAX_PAGE_SIZE);
    let token = page.map(|p| p.page_token.as_str()).unwrap_or_default();
    let after = if token.is_empty() {
        None
    } else {
        let mut parts = token.splitn(3, '.');
        let (Some(hash), Some(watermark), Some(last)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(Status::invalid_argument("malformed page_token"));
        };
        if hash != format!("{scope_hash:016x}") {
            return Err(Status::invalid_argument(
                "page_token belongs to another query",
            ));
        }
        let watermark: u64 = watermark
            .parse()
            .map_err(|_| Status::invalid_argument("malformed page_token"))?;
        if watermark > cut.head {
            return Err(Status::invalid_argument("page_token is from the future"));
        }
        let last = unhex(last)
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or_else(|| Status::invalid_argument("malformed page_token"))?;
        Some(last)
    };
    Ok(ResolvedPage {
        scope_hash,
        size,
        backward,
        after,
    })
}

fn page_rows<'a, T: Message + Clone + 'a, R>(
    cut: &ReadCut,
    request: &ResolvedPage,
    window: Option<&v1::Window>,
    mut rows: Vec<(String, R)>,
    load: impl FnMut(R) -> Result<Cow<'a, T>, Status>,
) -> Result<(Vec<T>, v1::PageInfo), Status> {
    let (filter, anchor) = filter_and_anchor(window);
    let backward = request.backward;
    if !filter.is_empty() {
        rows.retain(|(key, _)| key.contains(filter));
    }
    if backward {
        rows.reverse();
    }
    let total = rows.len() as u64;
    let start = match &request.after {
        None if !anchor.is_empty() => rows
            .iter()
            .position(|(key, _)| key.as_str() >= anchor)
            .unwrap_or(rows.len()),
        None => 0,
        Some(last) => rows
            .iter()
            .position(|(key, _)| {
                if backward {
                    key.as_str() < last.as_str()
                } else {
                    key.as_str() > last.as_str()
                }
            })
            .unwrap_or(rows.len()),
    };
    let rows = rows.into_iter().skip(start);
    fill(cut, request, total, rows, load)
}

/// Takes one page from `rows`, already in page order and starting after the token's key; loads at most one row past it.
pub(crate) fn fill<'a, T: Message + Clone + 'a, R>(
    cut: &ReadCut,
    request: &ResolvedPage,
    total: u64,
    rows: impl Iterator<Item = (String, R)>,
    mut load: impl FnMut(R) -> Result<Cow<'a, T>, Status>,
) -> Result<(Vec<T>, v1::PageInfo), Status> {
    let mut out = Vec::new();
    let mut bytes = 0usize;
    let mut last = None;
    let mut has_more = false;
    for (key, row) in rows {
        if out.len() == request.size {
            has_more = true;
            break;
        }
        let row = load(row)?;
        let len = row.encoded_len();
        if len > MAX_PAGE_BYTES {
            if out.is_empty() {
                return Err(Status::resource_exhausted(format!(
                    "row exceeds page byte budget ({len} > {MAX_PAGE_BYTES} bytes)"
                )));
            }
            has_more = true;
            break;
        }
        if bytes + len > MAX_PAGE_BYTES {
            has_more = true;
            break;
        }
        bytes += len;
        out.push(row.into_owned());
        last = Some(key);
    }
    let next_page_token = match (has_more, last) {
        (true, Some(last)) => format!(
            "{:016x}.{}.{}",
            request.scope_hash,
            cut.head,
            hex(last.as_bytes())
        ),
        _ => String::new(),
    };
    Ok((
        out,
        v1::PageInfo {
            next_page_token,
            has_more,
            total_count_hint: Some(total),
        },
    ))
}
