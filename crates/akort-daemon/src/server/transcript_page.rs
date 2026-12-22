//! `ListTranscript` pages, an index seek for one thread and a walk over every position for other shapes, and `ListMarkers` rows.

use std::borrow::Cow;

use akort_proto::v1;
use tonic::Status;

use super::{thread_in_project, window_target, with_project_scope};
use crate::authz::{self, Viewer};
use crate::paging::{self, ReadCut};
use crate::state::{DaemonState, ref_id};
use crate::transcript::{Order, RowPosition, Seek, ThreadKey};

type Page = (Vec<v1::TranscriptItem>, v1::PageInfo);

/// Zero-padded width of an ordinal in a page key; wider ordinals sort as text, not as numbers.
const ORDINAL_DIGITS: usize = 12;
const MAX_PADDED_ORDINAL: u64 = 999_999_999_999;
/// Rows asked of the transcript per step of a walk.
const WALK_STEP: usize = 1_024;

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

fn page_key(thread_id: &str, ordinal: u64, id: &str) -> String {
    format!("{thread_id}/{ordinal:0ORDINAL_DIGITS$}/{id}")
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
    let transcripts = viewer.transcripts()?;
    if transcripts.max_ordinal(&thread)? > MAX_PADDED_ORDINAL {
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
    let (total, rows) = if visible(state, viewer, &thread, &project) {
        let order = if request.backward() {
            Order::Descending
        } else {
            Order::Ascending
        };
        let rows = transcripts.page(&thread, after.as_ref(), order, request.reach())?;
        (transcripts.thread_len(&thread)?, rows)
    } else {
        (0, Vec::new())
    };
    let rows = rows.into_iter().map(|item| {
        let key = page_key(&item.thread_id, item.ordinal, &ref_id(&item.r#ref));
        (key, item)
    });
    paging::fill(cut, &request, total, rows, |item| Ok(Cow::Owned(item))).map(Some)
}

fn scan(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    cut: &ReadCut,
    window: Option<&v1::Window>,
) -> Result<Page, Status> {
    let (thread, project, scope) = target(window);
    let transcripts = viewer.transcripts()?;
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut after: Option<RowPosition> = None;
    loop {
        let step = transcripts.positions(&step(&thread, after.as_ref()), &mut |thread_id| {
            visible(state, viewer, thread_id, &project)
        })?;
        let more = step.len() == WALK_STEP;
        after = step.last().cloned();
        rows.extend(step.into_iter().map(|at| {
            let key = page_key(&at.thread_id, at.ordinal, &at.id);
            (key, at.id)
        }));
        if !more {
            break;
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    paging::page_with(cut, window, &scope, rows, |id| {
        let item = transcripts.get(&id)?;
        item.map(Cow::Owned)
            .ok_or_else(|| Status::internal(format!("transcript row {id} has no body")))
    })
}

/// The next ascending step of a walk over `thread_id`, or over every thread when it is empty.
fn step<'q>(thread_id: &'q str, after: Option<&'q RowPosition>) -> Seek<'q> {
    Seek {
        thread_id: (!thread_id.is_empty()).then_some(thread_id),
        after,
        order: Order::Ascending,
        limit: WALK_STEP,
    }
}

/// Every marker of the window's target the viewer may see, by page key.
pub(super) fn markers(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    window: Option<&v1::Window>,
    env: &str,
) -> Result<Vec<(String, v1::Marker)>, Status> {
    let (thread, project, _) = target(window);
    let transcripts = viewer.transcripts()?;
    let mut markers = Vec::new();
    let mut after: Option<RowPosition> = None;
    loop {
        let rows = transcripts.markers(&step(&thread, after.as_ref()), &mut |thread_id| {
            visible(state, viewer, thread_id, &project)
        })?;
        let more = rows.len() == WALK_STEP;
        after = rows.last().map(|row| RowPosition {
            thread_id: row.thread_id.clone(),
            ordinal: row.ordinal,
            id: ref_id(&row.r#ref),
        });
        markers.extend(rows.into_iter().filter_map(|row| marker(row, env)));
        if !more {
            break;
        }
    }
    markers.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(markers)
}

fn marker(row: v1::TranscriptItem, env: &str) -> Option<(String, v1::Marker)> {
    let Some(v1::transcript_item::Body::Marker(notice)) = row.body else {
        return None;
    };
    let marker = v1::Marker {
        r#ref: Some(v1::Ref {
            kind: "markers".to_owned(),
            id: notice.marker_id.clone(),
            revision: row.r#ref.as_ref().map_or(0, |r| r.revision),
            environment_id: env.to_owned(),
        }),
        thread_id: row.thread_id,
        turn_id: row.turn_id,
        ordinal: row.ordinal,
        label: notice.label,
        occurred_at: row.occurred_at,
    };
    let key = page_key(&marker.thread_id, marker.ordinal, &notice.marker_id);
    Some((key, marker))
}

#[cfg(test)]
mod tests;
