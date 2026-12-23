//! Loads whole lists page by page and keeps track of every list that stopped early.

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;

use super::bounded::BoundedRow;
use super::load::Loaded;
use super::publish::dispatch;
use super::validate::non_empty;
use super::{Inner, PagedList, State};
use crate::client::Rpc;
use crate::{ClientError, v1};

/// The host's largest page (`akort-daemon` `paging::MAX_PAGE_SIZE`); it may return fewer rows to stay under 1 MiB.
pub(super) const LIST_PAGE_SIZE: usize = 500;
pub(super) const MAX_LIST_PAGES: usize = 128;
/// Only stops a continuation that never ends; `FullList::max_rows` is the real ceiling.
const MAX_LOAD_PAGES: usize = 2048;

/// A list that an interest loads completely, up to `max_rows`.
#[derive(Debug, Clone, Copy)]
pub(super) struct FullList {
    name: &'static str,
    max_rows: usize,
}

const fn up_to(max_rows: usize, name: &'static str) -> FullList {
    FullList { name, max_rows }
}

pub(super) const MISSIONS: FullList = up_to(20_000, "missions");
pub(super) const AGENTS: FullList = up_to(50_000, "agents");
pub(super) const WAVES: FullList = up_to(20_000, "waves");
pub(super) const REQUESTS: FullList = up_to(20_000, "requests");
pub(super) const PLAN_NODES: FullList = up_to(50_000, "plan_nodes");
pub(super) const PLAN_EDGES: FullList = up_to(100_000, "plan_edges");
pub(super) const FINDINGS: FullList = up_to(50_000, "findings");
pub(super) const FILE_LOCKS: FullList = up_to(20_000, "file_locks");
pub(super) const PRS: FullList = up_to(20_000, "prs");
pub(super) const ACCOUNTS: FullList = up_to(5_000, "accounts");
pub(super) const PINS: FullList = up_to(50_000, "pins");
pub(super) const POLICIES: FullList = up_to(5_000, "policies");
pub(super) const QUOTAS: FullList = up_to(20_000, "quotas");
pub(super) const HARNESSES: FullList = up_to(5_000, "harnesses");
pub(super) const MODELS: FullList = up_to(20_000, "models");
pub(super) const POOLS: FullList = up_to(5_000, "pools");
pub(super) const ENVIRONMENTS: FullList = up_to(5_000, "environments");
pub(super) const CONNECTION_ROUTES: FullList = up_to(20_000, "connection_routes");
pub(super) const RECOVERY_BATCHES: FullList = up_to(20_000, "recovery_batches");

/// Sets the continuation token and caps the page size at `page_size`, keeping any smaller size the caller asked for.
pub(super) fn with_page(
    window: Option<v1::Window>,
    page_token: String,
    page_size: u32,
) -> Option<v1::Window> {
    let mut window = window.unwrap_or_default();
    let page = window.page.get_or_insert_with(Default::default);
    page.page_token = page_token;
    page.page_size = match page.page_size {
        0 => page_size,
        asked => asked.min(page_size),
    };
    Some(window)
}

/// Follows continuation tokens from `start_token`, asking for at most the rows still allowed, so `rows.len() <= max_rows` always holds.
pub(super) async fn collect_pages<T, Fut>(
    max_pages: usize,
    max_rows: usize,
    start_token: Option<&str>,
    mut fetch: impl FnMut(String, u32) -> Fut,
) -> Result<PagedList<T>, ClientError>
where
    Fut: std::future::Future<Output = Result<(Vec<T>, Option<v1::PageInfo>), ClientError>>,
{
    let mut rows = Vec::new();
    let mut token = start_token.unwrap_or_default().to_owned();
    let partial = |rows, token: String| PagedList {
        rows,
        complete: false,
        next_page_token: non_empty(&token).map(str::to_owned),
    };
    for _ in 0..max_pages {
        let remaining = max_rows.saturating_sub(rows.len());
        if remaining == 0 {
            return Ok(partial(rows, token));
        }
        let page_size = u32::try_from(remaining.min(LIST_PAGE_SIZE)).unwrap_or(u32::MAX);
        let (mut page_rows, page) = fetch(token.clone(), page_size).await?;
        if page_rows.len() > remaining {
            page_rows.truncate(remaining);
            rows.extend(page_rows);
            // The peer ignored `page_size`; no token resumes after the dropped rows.
            return Ok(partial(rows, String::new()));
        }
        rows.extend(page_rows);
        let Some(info) = page.filter(|p| p.has_more) else {
            return Ok(PagedList {
                rows,
                complete: true,
                next_page_token: None,
            });
        };
        if info.next_page_token.is_empty() || info.next_page_token == token {
            return Ok(partial(rows, String::new()));
        }
        token = info.next_page_token;
    }
    Ok(partial(rows, token))
}

/// One listing response split into its rows, continuation and `at` cursor.
pub(super) type SplitPage<T> = (Vec<T>, Option<v1::PageInfo>, Option<v1::Cursor>);

/// Pages one scoped listing, also returning the first page's `at` cursor.
pub(super) async fn list_all_pages<T: BoundedRow, Resp>(
    start_token: Option<&str>,
    call: impl Fn(String, u32) -> Rpc<Resp>,
    split: fn(Resp) -> SplitPage<T>,
) -> Result<(PagedList<T>, Option<v1::Cursor>), ClientError> {
    let first_at = Mutex::new(None);
    let listed = collect_pages(MAX_LIST_PAGES, T::MAX_ROWS, start_token, |token, size| {
        let call = call(token, size);
        let first_at = &first_at;
        async move {
            call.await.map(|response| {
                let (rows, page, at) = split(response);
                if let Some(at) = at {
                    first_at.lock().get_or_insert(at);
                }
                (rows, page)
            })
        }
    })
    .await?;
    Ok((listed, first_at.into_inner()))
}

/// The load of one interest generation; its paging stops as soon as a newer one takes over.
pub(super) struct ListLoad<'a> {
    pub(super) inner: &'a Inner,
    pub(super) interest_id: &'a str,
    pub(super) generation: u64,
    pub(super) window: v1::Window,
}

impl ListLoad<'_> {
    fn check_current(&self) -> Result<(), ClientError> {
        let state = self.inner.state.lock();
        if state.table.is_current(self.interest_id, self.generation) {
            Ok(())
        } else {
            Err(ClientError::Conflict(
                "a newer load of this interest took over".into(),
            ))
        }
    }

    /// Appends a report on `list` and its rows, read page by page at one cut.
    pub(super) async fn list<T, Resp: Send + 'static>(
        &self,
        list: FullList,
        call: impl Fn(Option<v1::Window>) -> Rpc<Resp>,
        split: fn(Resp) -> SplitPage<T>,
        wrap: impl Fn(T) -> Loaded,
        (rows, at): (&mut Vec<Loaded>, &mut Option<v1::Cursor>),
    ) -> Result<(), ClientError> {
        let first_at = Mutex::new(None);
        let listed = collect_pages(MAX_LOAD_PAGES, list.max_rows, None, |token, size| {
            let request = self
                .check_current()
                .map(|()| with_page(Some(self.window.clone()), token, size));
            let response = dispatch(request, &call);
            let first_at = &first_at;
            async move {
                let (rows, page, at) = split(response.await?);
                if let Some(at) = at {
                    join_stream(&mut first_at.lock(), at)?;
                }
                Ok((rows, page))
            }
        })
        .await?;
        if let Some(first_at) = first_at.into_inner() {
            *at = Some(first_at);
        }
        rows.push(Loaded::List(ListReport::new(list.name, &listed)));
        rows.extend(listed.rows.into_iter().map(wrap));
        Ok(())
    }
}

/// Keeps the first page's cursor and refuses a page of another stream epoch.
fn join_stream(first: &mut Option<v1::Cursor>, at: v1::Cursor) -> Result<(), ClientError> {
    match first {
        None => *first = Some(at),
        Some(first) => {
            let (was, now) = (&first.stream_epoch, &at.stream_epoch);
            if !was.is_empty() && !now.is_empty() && was != now {
                return Err(ClientError::InvalidPageCut(format!(
                    "the stream restarted between pages ({was} to {now})"
                )));
            }
        }
    }
    Ok(())
}

/// How much of one list a load got.
#[derive(Debug, Clone, Copy)]
pub(super) struct ListReport {
    name: &'static str,
    rows: usize,
    complete: bool,
}

impl ListReport {
    pub(super) fn new<T>(name: &'static str, listed: &PagedList<T>) -> Self {
        Self {
            name,
            rows: listed.rows.len(),
            complete: listed.complete,
        }
    }
}

/// Which load a `ListReport` comes from.
#[derive(Debug, Clone, Copy)]
pub(super) struct ListSource<'a> {
    interest_id: &'a str,
    /// The load covered the whole environment, not one mission, thread or filter.
    unscoped: bool,
    /// From `State::begin_refresh`, taken before the first page was requested.
    generation: u64,
}

impl<'a> ListSource<'a> {
    pub(super) fn interest(interest_id: &'a str, unscoped: bool, generation: u64) -> Self {
        Self {
            interest_id,
            unscoped,
            generation,
        }
    }

    /// An explicit refresh of a whole list, outside any interest.
    pub(super) fn refresh(generation: u64) -> Self {
        Self::interest("", true, generation)
    }
}

/// The lists that stopped early, per load, so that one mission's complete list cannot vouch for another's.
#[derive(Debug, Default)]
pub(super) struct ShortLists {
    rows: BTreeMap<&'static str, BTreeMap<String, usize>>,
    /// Generation of the newest load that got a whole list; older loads have nothing to add.
    complete_at: BTreeMap<&'static str, u64>,
}

impl ShortLists {
    fn note(&mut self, report: ListReport, source: ListSource<'_>) {
        let ListReport {
            name,
            rows,
            complete,
        } = report;
        let known = self.complete_at.get(name).copied().unwrap_or(0);
        if source.generation < known {
            return;
        }
        if !complete {
            tracing::warn!(
                list = name,
                rows,
                interest = source.interest_id,
                "list is incomplete; only the rows loaded so far are shown"
            );
            let loads = self.rows.entry(name).or_default();
            loads.insert(source.interest_id.to_owned(), rows);
        } else if source.unscoped {
            self.complete_at.insert(name, source.generation);
            self.rows.remove(name);
        } else if let Some(loads) = self.rows.get_mut(name) {
            loads.remove(source.interest_id);
        }
    }

    fn forget(&mut self, interest_id: &str) {
        for loads in self.rows.values_mut() {
            loads.remove(interest_id);
        }
    }

    fn published(&self) -> BTreeMap<String, usize> {
        self.rows
            .iter()
            .filter_map(|(name, loads)| Some(((*name).to_owned(), *loads.values().max()?)))
            .collect()
    }
}

impl State {
    pub(super) fn note_list(&mut self, report: ListReport, source: ListSource<'_>) {
        self.short_lists.note(report, source);
        self.publish_short_lists();
    }

    /// Drops what a closed interest reported; its rows are nobody's current view.
    pub(super) fn forget_lists_of(&mut self, interest_id: &str) {
        self.short_lists.forget(interest_id);
        self.publish_short_lists();
    }

    fn publish_short_lists(&mut self) {
        let published = self.short_lists.published();
        if *self.view.truncated_lists != published {
            self.view.truncated_lists = Arc::new(published);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(rows: usize, complete: bool) -> ListReport {
        ListReport {
            name: "agents",
            rows,
            complete,
        }
    }

    fn shown(lists: &ShortLists) -> Option<usize> {
        lists.published().get("agents").copied()
    }

    #[test]
    fn a_complete_list_of_one_scope_does_not_vouch_for_another() {
        let mut lists = ShortLists::default();
        lists.note(report(10, false), ListSource::interest("tree-a", false, 1));
        lists.note(report(3, true), ListSource::interest("tree-b", false, 2));
        assert_eq!(shown(&lists), Some(10));
        lists.note(report(12, true), ListSource::interest("tree-a", false, 3));
        assert_eq!(shown(&lists), None);
    }

    #[test]
    fn a_whole_list_clears_every_scope_and_outranks_older_loads() {
        let mut lists = ShortLists::default();
        lists.note(report(10, false), ListSource::interest("tree-a", false, 1));
        lists.note(report(99, true), ListSource::refresh(5));
        assert_eq!(shown(&lists), None);
        lists.note(
            report(10, false),
            ListSource::interest("environment", true, 4),
        );
        assert_eq!(shown(&lists), None, "an older load finished late");
        lists.note(
            report(10, false),
            ListSource::interest("environment", true, 6),
        );
        assert_eq!(shown(&lists), Some(10));
        lists.forget("environment");
        assert_eq!(shown(&lists), None);
    }

    #[test]
    fn pages_of_two_stream_epochs_never_form_one_list() {
        let at = |epoch: &str| v1::Cursor {
            stream_epoch: epoch.into(),
            ..Default::default()
        };
        let mut first = None;
        join_stream(&mut first, at("e1")).unwrap();
        join_stream(&mut first, at("e1")).unwrap();
        join_stream(&mut first, at("")).unwrap();
        assert!(matches!(
            join_stream(&mut first, at("e2")),
            Err(ClientError::InvalidPageCut(_))
        ));
        assert_eq!(first, Some(at("e1")));
    }

    #[test]
    fn collect_pages_follows_tokens_and_stops_on_repeats_and_caps() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let page = |rows: Vec<u32>, next: &str, has_more: bool| {
            Ok((
                rows,
                Some(v1::PageInfo {
                    next_page_token: next.into(),
                    has_more,
                    total_count_hint: None,
                }),
            ))
        };
        let listed = rt
            .block_on(collect_pages(8, usize::MAX, None, |token, _| {
                let result = match token.as_str() {
                    "" => page(vec![1, 2], "a", true),
                    "a" => page(vec![3], "b", true),
                    _ => page(vec![4], "", false),
                };
                async move { result }
            }))
            .unwrap();
        assert_eq!(
            listed,
            PagedList {
                rows: vec![1, 2, 3, 4],
                complete: true,
                next_page_token: None
            }
        );
        let listed = rt
            .block_on(collect_pages(8, usize::MAX, None, |_, _| {
                let result = page(vec![1], "a", true);
                async move { result }
            }))
            .unwrap();
        assert_eq!(
            (listed.rows.len(), listed.complete, listed.next_page_token),
            (2, false, None),
            "a repeated token stops without a resumable token"
        );
        let listed = rt
            .block_on(collect_pages(3, usize::MAX, None, |token, _| {
                let result = page(vec![1], &format!("{token}x"), true);
                async move { result }
            }))
            .unwrap();
        assert_eq!((listed.rows.len(), listed.complete), (3, false), "page cap");
        assert_eq!(listed.next_page_token.as_deref(), Some("xxx"));
        let listed = rt
            .block_on(collect_pages(8, 2, None, |token, _| {
                let result = page(vec![1], &format!("{token}x"), true);
                async move { result }
            }))
            .unwrap();
        assert_eq!((listed.rows.len(), listed.complete), (2, false), "row cap");
        assert_eq!(listed.next_page_token.as_deref(), Some("xx"));
        let error = rt.block_on(collect_pages::<u32, _>(8, 8, None, |_, _| async {
            Err(ClientError::Transport("down".into()))
        }));
        assert!(matches!(error, Err(ClientError::Transport(_))));
    }

    #[test]
    fn collect_pages_bounds_page_size_and_never_exceeds_the_row_cap() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let sizes = std::sync::Mutex::new(Vec::new());
        let listed = rt
            .block_on(collect_pages(8, 1200, None, |token, size| {
                sizes.lock().unwrap().push(size);
                let n: u32 = token.parse().unwrap_or(0);
                let rows: Vec<u32> = (n..n + size).collect();
                let next = (n + size).to_string();
                async move {
                    Ok((
                        rows,
                        Some(v1::PageInfo {
                            next_page_token: next,
                            has_more: true,
                            total_count_hint: None,
                        }),
                    ))
                }
            }))
            .unwrap();
        assert_eq!(
            *sizes.lock().unwrap(),
            [500, 500, 200],
            "asks only for what fits"
        );
        assert_eq!(listed.rows.len(), 1200);
        assert!(!listed.complete);
        assert_eq!(listed.next_page_token.as_deref(), Some("1200"));

        let starts = std::sync::Mutex::new(Vec::new());
        let resumed = rt
            .block_on(collect_pages(8, 120, Some("120"), |token, _| {
                starts.lock().unwrap().push(token);
                async move { Ok((vec![7u32], None)) }
            }))
            .unwrap();
        assert_eq!(*starts.lock().unwrap(), ["120"]);
        assert!(resumed.complete && resumed.next_page_token.is_none());

        let overfull = rt
            .block_on(collect_pages(8, 3, None, |_, _| async {
                Ok((
                    (0..10u32).collect(),
                    Some(v1::PageInfo {
                        next_page_token: "n".into(),
                        has_more: true,
                        total_count_hint: None,
                    }),
                ))
            }))
            .unwrap();
        assert_eq!(
            overfull.rows,
            [0, 1, 2],
            "a peer ignoring page_size is truncated"
        );
        assert!(!overfull.complete);
        assert_eq!(overfull.next_page_token, None);

        let window = with_page(
            Some(v1::Window {
                page: Some(v1::PageRequest {
                    page_size: 10,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
            "t".into(),
            50,
        )
        .unwrap();
        assert_eq!(
            window.page.map(|p| (p.page_size, p.page_token)),
            Some((10, "t".into()))
        );
    }
}
