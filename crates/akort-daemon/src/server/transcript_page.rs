//! `ListTranscript` pages: an index seek for one thread, a full scan for every other window shape.

use std::ops::Bound;

use akort_proto::v1;
use tonic::Status;

use super::{sorted, thread_in_project, window_target, with_project_scope};
use crate::authz::{self, Viewer};
use crate::paging::{self, ReadCut};
use crate::state::transcript_index::ThreadKey;
use crate::state::{DaemonState, ref_id};

type Page = (Vec<v1::TranscriptItem>, v1::PageInfo);

/// Zero-padded width of an ordinal in a page key; wider ordinals sort as text, not as numbers.
const ORDINAL_DIGITS: usize = 12;
const MAX_PADDED_ORDINAL: u64 = 999_999_999_999;

pub(super) fn list(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    cut: &ReadCut,
    window: Option<&v1::Window>,
) -> Result<Page, Status> {
    match seek(state, viewer, cut, window)? {
        Some(page) => Ok(page),
        None => scan(state, viewer, cut, window),
    }
}

fn visible(state: &DaemonState, viewer: &Viewer<'_>, thread_id: &str, project_id: &str) -> bool {
    thread_in_project(state, thread_id, project_id)
        && authz::agent_can_see_thread(state, viewer, thread_id)
}

/// `(thread_id, project_id, token scope)` of the window's target.
fn target(window: Option<&v1::Window>) -> (String, String, String) {
    let target = window_target(&window.cloned());
    let thread = target.thread_id.unwrap_or_default();
    let project = target.project_id.unwrap_or_default();
    let scope = with_project_scope(format!("transcript:{thread}"), &project);
    (thread, project, scope)
}

fn page_key(item: &v1::TranscriptItem) -> String {
    format!(
        "{}/{:0width$}/{}",
        item.thread_id,
        item.ordinal,
        ref_id(&item.r#ref),
        width = ORDINAL_DIGITS
    )
}

/// The index position a token's last page key names, if it has the canonical `thread/ordinal/id` shape.
fn parse_page_key(thread_id: &str, key: &str) -> Option<ThreadKey> {
    let (digits, id) = key
        .strip_prefix(thread_id)?
        .strip_prefix('/')?
        .split_once('/')?;
    let padded = digits.len() == ORDINAL_DIGITS && digits.bytes().all(|b| b.is_ascii_digit());
    padded.then(|| Some((digits.parse().ok()?, id.to_owned())))?
}

/// Pages one thread from the index, touching only the page's rows; `None` when only a scan reproduces the page order.
fn seek(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    cut: &ReadCut,
    window: Option<&v1::Window>,
) -> Result<Option<Page>, Status> {
    let (thread, project, scope) = target(window);
    let narrowed = window.is_some_and(|w| {
        !w.filter.is_empty() || w.anchor_id.as_deref().is_some_and(|a| !a.is_empty())
    });
    if thread.is_empty() || narrowed {
        return Ok(None);
    }
    let table = &state.tables.transcript;
    if table.max_ordinal(&thread) > MAX_PADDED_ORDINAL {
        tracing::warn!(thread_id = %thread, "transcript ordinals exceed the page key width; scanning instead of seeking");
        return Ok(None);
    }
    let request = paging::resolve_window(cut, window, &scope)?;
    let after = match request.after() {
        None => None,
        Some(key) => match parse_page_key(&thread, key) {
            Some(position) => Some(position),
            None => {
                tracing::warn!(thread_id = %thread, "page_token names no index position; scanning instead of seeking");
                return Ok(None);
            }
        },
    };
    if !visible(state, viewer, &thread, &project) {
        return paging::fill(cut, &request, 0, std::iter::empty(), page_key).map(Some);
    }
    let total = table.thread_len(&thread) as u64;
    let edge = after.map_or(Bound::Unbounded, Bound::Excluded);
    let page = if request.backward() {
        let rows = table
            .thread_range(&thread, (Bound::Unbounded, edge))
            .rev()
            .map(|item| (item, item));
        paging::fill(cut, &request, total, rows, page_key)
    } else {
        let rows = table
            .thread_range(&thread, (edge, Bound::Unbounded))
            .map(|item| (item, item));
        paging::fill(cut, &request, total, rows, page_key)
    };
    page.map(Some)
}

fn scan(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    cut: &ReadCut,
    window: Option<&v1::Window>,
) -> Result<Page, Status> {
    let (thread, project, scope) = target(window);
    let rows = sorted(
        state
            .rows::<v1::TranscriptItem>()
            .values()
            .inspect(|_| crate::transcript_work::visited())
            .filter(|item| {
                (thread.is_empty() || item.thread_id == thread)
                    && visible(state, viewer, &item.thread_id, &project)
            })
            .map(|item| (page_key(item), item))
            .collect(),
    );
    paging::page(cut, window, &scope, rows)
}

#[cfg(test)]
mod tests;
