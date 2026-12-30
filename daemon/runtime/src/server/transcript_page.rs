//! `ListTranscript` and `ListMarkers` pages: threads resolved under the projection, rows read after it is released.

use std::borrow::Cow;

use akort_proto::v1;
use tonic::Status;

use super::{thread_in_project, window_target, with_project_scope};
use crate::authz::{self, ReadScope, UnknownBridge, Viewer};
use crate::daemon::{Actor, AkortDaemon};
use crate::error::DaemonError;
use crate::paging::{self, ReadCut, ResolvedPage};
use crate::state::{DaemonState, ref_id};
use crate::transcript::{Listed, Order, ThreadKey, Transcripts};

type Page<T> = (Vec<T>, v1::PageInfo);

/// Zero-padded width of an ordinal in the label a window's filter and anchor match.
const ORDINAL_DIGITS: usize = 12;
/// Rows read per step while a filter or an anchor passes over some of them.
const WALK_STEP: usize = 1_024;

/// Single-thread pages carry no total: counting the thread would cost more than the page.
pub(super) async fn transcript(
    daemon: &AkortDaemon,
    actor: &Actor,
    cut: ReadCut,
    window: Option<v1::Window>,
) -> Result<Page<v1::TranscriptItem>, Status> {
    read(daemon, actor, Listed::Rows, cut, window, Query::rows).await
}

pub(super) async fn markers(
    daemon: &AkortDaemon,
    actor: &Actor,
    cut: ReadCut,
    window: Option<v1::Window>,
) -> Result<Page<v1::Marker>, Status> {
    read(daemon, actor, Listed::Markers, cut, window, Query::markers).await
}

async fn read<T: Send + 'static>(
    daemon: &AkortDaemon,
    actor: &Actor,
    listed: Listed,
    cut: ReadCut,
    window: Option<v1::Window>,
    page: fn(&Query, Transcripts<'_>) -> Result<Page<T>, Status>,
) -> Result<Page<T>, Status> {
    let scope = ReadScope::Thread {
        thread_id: window_target(&window).thread_id,
    };
    daemon
        .read_pinned(
            actor,
            scope,
            UnknownBridge::Unauthenticated,
            move |state, viewer, _| Query::resolve(state, viewer, listed, cut, window),
            move |query, sql| page(&query, Transcripts::new(sql)),
        )
        .await
}

/// A row's place in page order: threads by id, then rows by `(ordinal, id)`.
struct Position {
    thread_id: String,
    key: ThreadKey,
}

impl Position {
    /// The length prefix keeps a thread id that holds a separator unambiguous.
    fn encode(&self) -> String {
        let (thread, (ordinal, id)) = (&self.thread_id, &self.key);
        format!("{}/{thread}/{ordinal}/{id}", thread.len())
    }

    fn decode(token: &str) -> Option<Self> {
        let (len, rest) = token.split_once('/')?;
        let (thread, rest) = rest.split_at_checked(len.parse().ok()?)?;
        let (ordinal, id) = rest.strip_prefix('/')?.split_once('/')?;
        let ordinal: i64 = ordinal.parse().ok()?;
        Some(Self {
            thread_id: thread.to_owned(),
            key: (u64::try_from(ordinal).ok()?, id.to_owned()),
        })
    }
}

/// Where a walk past `after` enters `thread`: its start unless `after` lies in it.
fn edge_in(after: Option<&Position>, thread: &str) -> Option<ThreadKey> {
    let after = after.filter(|after| after.thread_id == thread)?;
    Some(after.key.clone())
}

/// A validated window and the threads it may read, owned so that the projection can be released.
struct Query {
    listed: Listed,
    cut: ReadCut,
    window: Option<v1::Window>,
    page: ResolvedPage,
    after: Option<Position>,
    /// The window names one thread, whether or not the caller may see it.
    single: bool,
    /// Visible threads by id; for the all-threads shape only those that hold a listed row.
    threads: Vec<String>,
}

/// One listed row as a walk reads it.
trait Entry: Sized {
    fn step(
        transcripts: Transcripts<'_>,
        thread_id: &str,
        after: Option<&ThreadKey>,
        order: Order,
        limit: usize,
    ) -> Result<Vec<Self>, DaemonError>;

    fn key(&self) -> ThreadKey;

    /// What a window's filter and anchor are compared with.
    fn label(&self, thread_id: &str) -> String;
}

fn label(thread_id: &str, ordinal: u64, id: &str) -> String {
    format!("{thread_id}/{ordinal:0ORDINAL_DIGITS$}/{id}")
}

impl Entry for ThreadKey {
    fn step(
        transcripts: Transcripts<'_>,
        thread_id: &str,
        after: Option<&ThreadKey>,
        order: Order,
        limit: usize,
    ) -> Result<Vec<Self>, DaemonError> {
        transcripts.positions(thread_id, after, order, limit)
    }

    fn key(&self) -> ThreadKey {
        self.clone()
    }

    fn label(&self, thread_id: &str) -> String {
        label(thread_id, self.0, &self.1)
    }
}

fn item_key(item: &v1::TranscriptItem) -> ThreadKey {
    (item.ordinal, ref_id(&item.r#ref))
}

struct MarkerRow {
    item: v1::TranscriptItem,
    notice: v1::MarkerNotice,
}

impl Entry for MarkerRow {
    fn step(
        transcripts: Transcripts<'_>,
        thread_id: &str,
        after: Option<&ThreadKey>,
        order: Order,
        limit: usize,
    ) -> Result<Vec<Self>, DaemonError> {
        let rows = transcripts.page(Listed::Markers, thread_id, after, order, limit)?;
        rows.into_iter()
            .map(|mut item| match item.body.take() {
                Some(v1::transcript_item::Body::Marker(notice)) => Ok(Self { item, notice }),
                _ => Err(DaemonError::Corrupt(format!(
                    "transcript {}: indexed as a marker without being one",
                    ref_id(&item.r#ref)
                ))),
            })
            .collect()
    }

    fn key(&self) -> ThreadKey {
        item_key(&self.item)
    }

    fn label(&self, thread_id: &str) -> String {
        label(thread_id, self.item.ordinal, &self.notice.marker_id)
    }
}

impl MarkerRow {
    fn into_marker(self, env: &str) -> v1::Marker {
        v1::Marker {
            r#ref: Some(v1::Ref {
                kind: "markers".to_owned(),
                id: self.notice.marker_id,
                revision: self.item.r#ref.as_ref().map_or(0, |r| r.revision),
                environment_id: env.to_owned(),
            }),
            thread_id: self.item.thread_id,
            turn_id: self.item.turn_id,
            ordinal: self.item.ordinal,
            label: self.notice.label,
            occurred_at: self.item.occurred_at,
        }
    }
}

impl Query {
    /// Everything that needs the projection; the all-threads shape seeks once per thread here and reads no row.
    fn resolve(
        state: &DaemonState,
        viewer: &Viewer<'_>,
        listed: Listed,
        cut: ReadCut,
        window: Option<v1::Window>,
    ) -> Result<Self, Status> {
        let target = window_target(&window);
        let thread = target.thread_id.unwrap_or_default();
        let project = target.project_id.unwrap_or_default();
        // Tokens under the former `transcript:` and `markers:` scopes hold text keys, so these names must differ.
        let list = match listed {
            Listed::Rows => "transcript-rows",
            Listed::Markers => "marker-rows",
        };
        let scope = with_project_scope(format!("{list}:{thread}"), &project);
        let page = paging::resolve_window(&cut, window.as_ref(), &scope)?;
        let single = !thread.is_empty();
        let after = page
            .after()
            .map(|token| {
                Position::decode(token)
                    .filter(|after| !single || after.thread_id == thread)
                    .ok_or_else(|| Status::invalid_argument("malformed page_token"))
            })
            .transpose()?;
        let mut visible = |thread_id: &str| {
            thread_in_project(state, thread_id, &project)
                && authz::agent_can_see_thread(state, viewer, thread_id)
        };
        let threads = if !single {
            viewer.transcripts()?.threads(listed, &mut visible)?
        } else if visible(&thread) {
            vec![thread]
        } else {
            Vec::new()
        };
        Ok(Self {
            listed,
            cut,
            window,
            page,
            after,
            single,
            threads,
        })
    }

    fn rows(&self, transcripts: Transcripts<'_>) -> Result<Page<v1::TranscriptItem>, Status> {
        let total = if self.single {
            None
        } else {
            Some(self.total::<ThreadKey>(transcripts)?)
        };
        if !self.narrowed() {
            let mut unreadable = None;
            let bodies = self.bodies(transcripts);
            let bodies = bodies.map_while(|row| row.map_err(|error| unreadable = Some(error)).ok());
            let page = self.fill(total, bodies, Ok);
            return match unreadable {
                Some(error) => Err(error.into()),
                None => page,
            };
        }
        self.fill(total, self.next::<ThreadKey>(transcripts)?, |(_, id)| {
            let item = transcripts.get(&id)?;
            item.ok_or_else(|| Status::internal(format!("transcript row {id} has no body")))
        })
    }

    fn markers(&self, transcripts: Transcripts<'_>) -> Result<Page<v1::Marker>, Status> {
        let total = self.total::<MarkerRow>(transcripts)?;
        self.fill(Some(total), self.next(transcripts)?, |row: MarkerRow| {
            Ok(row.into_marker(&self.cut.env))
        })
    }

    fn filter_and_anchor(&self) -> (&str, &str) {
        paging::filter_and_anchor(self.window.as_ref())
    }

    fn narrowed(&self) -> bool {
        let (filter, anchor) = self.filter_and_anchor();
        !filter.is_empty() || (self.after.is_none() && !anchor.is_empty())
    }

    /// Every row past the token, in page order; each is read and decoded only when it is asked for.
    fn bodies<'q>(
        &'q self,
        transcripts: Transcripts<'q>,
    ) -> impl Iterator<Item = Result<(Position, v1::TranscriptItem), DaemonError>> + 'q {
        let order = self.order();
        let after = self.after.as_ref();
        self.threads_from(after, order).flat_map(move |thread| {
            let mut edge = edge_in(after, thread);
            std::iter::from_fn(move || {
                let read = transcripts.page(Listed::Rows, thread, edge.as_ref(), order, 1);
                let item = read.map(|mut rows| rows.pop()).transpose()?;
                Some(item.map(|item| {
                    let key = item_key(&item);
                    edge = Some(key.clone());
                    let thread_id = thread.clone();
                    (Position { thread_id, key }, item)
                }))
            })
        })
    }

    fn order(&self) -> Order {
        if self.page.backward() {
            Order::Descending
        } else {
            Order::Ascending
        }
    }

    /// The page's rows and the one that proves another follows.
    fn next<E: Entry>(&self, transcripts: Transcripts<'_>) -> Result<Vec<(Position, E)>, Status> {
        let (filter, anchor) = self.filter_and_anchor();
        let narrowed = self.narrowed();
        let mut anchored = self.after.is_some() || anchor.is_empty();
        let keep = |thread_id: &str, entry: &E| {
            if !narrowed {
                return true;
            }
            let label = entry.label(thread_id);
            label.contains(filter) && {
                anchored |= label.as_str() >= anchor;
                anchored
            }
        };
        self.walk(transcripts, self.after.as_ref(), self.page.reach(), keep)
    }

    /// Every row the filter admits, whatever the page; without a filter it only counts index entries.
    fn total<E: Entry>(&self, transcripts: Transcripts<'_>) -> Result<u64, Status> {
        let (filter, _) = self.filter_and_anchor();
        let mut total = 0;
        if filter.is_empty() {
            for thread in &self.threads {
                total += transcripts.len(self.listed, thread)?;
            }
            return Ok(total);
        }
        self.walk(transcripts, None, usize::MAX, |thread_id, entry: &E| {
            total += u64::from(entry.label(thread_id).contains(filter));
            false
        })?;
        Ok(total)
    }

    /// The first `limit` rows past `after` that `keep` admits, in page order.
    fn walk<E: Entry>(
        &self,
        transcripts: Transcripts<'_>,
        after: Option<&Position>,
        limit: usize,
        mut keep: impl FnMut(&str, &E) -> bool,
    ) -> Result<Vec<(Position, E)>, Status> {
        let order = self.order();
        let mut kept = Vec::new();
        for thread in self.threads_from(after, order) {
            let mut edge = edge_in(after, thread);
            loop {
                let want = if self.narrowed() {
                    WALK_STEP
                } else {
                    limit - kept.len()
                };
                let step = E::step(transcripts, thread, edge.as_ref(), order, want)?;
                let more = step.len() == want;
                edge = step.last().map(E::key);
                for entry in step.into_iter() {
                    if !keep(thread, &entry) {
                        continue;
                    }
                    let position = Position {
                        thread_id: thread.clone(),
                        key: entry.key(),
                    };
                    kept.push((position, entry));
                    if kept.len() == limit {
                        return Ok(kept);
                    }
                }
                if !more {
                    break;
                }
            }
        }
        Ok(kept)
    }

    fn threads_from<'q>(
        &'q self,
        after: Option<&'q Position>,
        order: Order,
    ) -> Box<dyn Iterator<Item = &'q String> + 'q> {
        let edge = after.map(|after| after.thread_id.as_str());
        let threads = self.threads.iter();
        match order {
            Order::Ascending => Box::new(
                threads.skip_while(move |thread| edge.is_some_and(|edge| thread.as_str() < edge)),
            ),
            Order::Descending => Box::new(
                threads
                    .rev()
                    .skip_while(move |thread| edge.is_some_and(|edge| thread.as_str() > edge)),
            ),
        }
    }

    fn fill<E, T: prost::Message + Clone>(
        &self,
        total: Option<u64>,
        rows: impl IntoIterator<Item = (Position, E)>,
        mut load: impl FnMut(E) -> Result<T, Status>,
    ) -> Result<Page<T>, Status> {
        let rows = rows.into_iter().map(|(at, row)| (at.encode(), row));
        paging::fill(&self.cut, &self.page, total, rows, |row| {
            load(row).map(Cow::Owned)
        })
    }
}

#[cfg(test)]
mod tests;
