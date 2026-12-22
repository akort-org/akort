use crate::client::{
    AkortClient, Rpc, list_changes_request, list_hunks_request, list_markers_request,
    list_pr_checks_request, list_review_guide_request, list_threads_request,
};
use crate::command::Command;
use crate::store::bounded::{BoundedRow, admit_rows, check_row, install_rows, rrev};
use crate::store::listing::{MAX_LIST_PAGES, SplitPage, collect_pages, list_all_pages, with_page};
use crate::store::scoped_rows::ScopedRow;
use crate::store::{AkortStore, PagedList};
use crate::{ClientError, v1};

impl AkortStore {
    pub fn watch_pr(&self, pr_id: &str, enabled: bool) -> Rpc<v1::Receipt> {
        let revision = self
            .snapshot()
            .prs
            .get(pr_id)
            .map_or(0, |pr| rrev(&pr.r#ref));
        let target = v1::Target {
            entity_id: Some(pr_id.to_owned()),
            ..self.target()
        };
        let request = v1::WatchPrRequest {
            meta: self.meta(target, revision),
            enabled,
        };
        self.submit(Command::WatchPr(request))
    }

    pub fn approve_pr(&self, pr_id: &str, head_sha: &str) -> Rpc<v1::Receipt> {
        let revision = self
            .snapshot()
            .prs
            .get(pr_id)
            .map_or(0, |pr| rrev(&pr.r#ref));
        let target = v1::Target {
            entity_id: Some(pr_id.to_owned()),
            ..self.target()
        };
        let request = v1::ApprovePrRequest {
            meta: self.meta(target, revision),
            head_sha: head_sha.to_owned(),
        };
        self.submit(Command::ApprovePr(request))
    }

    /// Lists a PR's review guide; only a complete first-page listing replaces that PR's entries and clears its stale mark.
    pub fn review_guide(&self, pr_id: &str) -> Rpc<PagedList<v1::GuideEntry>> {
        self.list_review_guide_page(pr_id, None)
    }

    pub fn review_guide_from(
        &self,
        pr_id: &str,
        page_token: &str,
    ) -> Rpc<PagedList<v1::GuideEntry>> {
        self.list_review_guide_page(pr_id, Some(page_token.to_owned()))
    }

    fn list_review_guide_page(
        &self,
        pr_id: &str,
        start: Option<String>,
    ) -> Rpc<PagedList<v1::GuideEntry>> {
        let inner = self.inner.clone();
        let window = v1::Window {
            target: Some(v1::Target {
                entity_id: Some(pr_id.to_owned()),
                ..self.target()
            }),
            ..Default::default()
        };
        let request = list_review_guide_request(window, pr_id);
        let pr_id = pr_id.to_owned();
        Box::pin(async move {
            let request = request?;
            let generation = inner.state.lock().begin_refresh();
            let client = inner.client.clone();
            let mut listed = collect_pages(
                MAX_LIST_PAGES,
                v1::GuideEntry::MAX_ROWS,
                start.as_deref(),
                |token, size| {
                    let call = client.list_review_guide(v1::ListReviewGuideRequest {
                        window: with_page(request.window.clone(), token, size),
                        ..request.clone()
                    });
                    async move { call.await.map(|r| (r.rows, r.page)) }
                },
            )
            .await?;
            let mut state = inner.state.lock();
            if !state.accept_guide_generation(&pr_id, generation) {
                listed
                    .rows
                    .retain(|e| e.pr_id == pr_id && check_row(e).is_ok());
                return Ok(listed);
            }
            let view = &mut state.view;
            let mut rows = admit_rows(
                std::mem::take(&mut listed.rows),
                &mut view.rejected_malformed_events,
            );
            let before = rows.len();
            rows.retain(|entry| entry.pr_id == pr_id);
            view.rejected_malformed_events = view
                .rejected_malformed_events
                .saturating_add((before - rows.len()) as u64);
            if start.is_none() && listed.complete {
                view.replace_pr_guide(&pr_id, rows.clone())?;
            } else {
                install_rows(&mut view.pr_guides, rows.clone(), false);
            }
            inner.publish(&mut state);
            listed.rows = rows;
            Ok(listed)
        })
    }

    pub fn generate_guide(&self, pr_id: &str, head_sha: &str) -> Rpc<v1::Receipt> {
        let target = v1::Target {
            entity_id: Some(pr_id.to_owned()),
            ..self.target()
        };
        self.submit_built(Command::generate_guide(self.meta(target, 0), head_sha))
    }

    /// Lists a PR's checks; only a complete first-page listing replaces that PR's cached checks.
    pub fn pr_checks(&self, pr_id: &str) -> Rpc<PagedList<v1::PrCheck>> {
        self.list_pr_checks_page(pr_id, None)
    }

    pub fn pr_checks_from(&self, pr_id: &str, page_token: &str) -> Rpc<PagedList<v1::PrCheck>> {
        self.list_pr_checks_page(pr_id, Some(page_token.to_owned()))
    }

    fn list_pr_checks_page(
        &self,
        pr_id: &str,
        start: Option<String>,
    ) -> Rpc<PagedList<v1::PrCheck>> {
        let request = list_pr_checks_request(self.entity_window(pr_id), pr_id);
        self.list_scoped_page(
            "pr_checks",
            pr_id,
            start,
            request,
            |client, request, token, size| {
                client.list_pr_checks(v1::ListPrChecksRequest {
                    window: with_page(request.window.clone(), token, size),
                    ..request.clone()
                })
            },
            |r: v1::ListPrChecksResponse| (r.rows, r.page, r.at),
        )
    }

    /// Lists a PR's review threads; only a complete first-page listing replaces that PR's cached threads.
    pub fn pr_threads(&self, pr_id: &str) -> Rpc<PagedList<v1::ReviewThread>> {
        self.list_pr_threads_page(pr_id, None)
    }

    pub fn pr_threads_from(
        &self,
        pr_id: &str,
        page_token: &str,
    ) -> Rpc<PagedList<v1::ReviewThread>> {
        self.list_pr_threads_page(pr_id, Some(page_token.to_owned()))
    }

    fn list_pr_threads_page(
        &self,
        pr_id: &str,
        start: Option<String>,
    ) -> Rpc<PagedList<v1::ReviewThread>> {
        let request = list_threads_request(self.entity_window(pr_id), pr_id);
        self.list_scoped_page(
            "pr_threads",
            pr_id,
            start,
            request,
            |client, request, token, size| {
                client.list_threads(v1::ListThreadsRequest {
                    window: with_page(request.window.clone(), token, size),
                    ..request.clone()
                })
            },
            |r: v1::ListThreadsResponse| (r.rows, r.page, r.at),
        )
    }

    /// Lists a PR's changed files; only a complete first-page listing replaces that PR's cached files.
    pub fn pr_changes(&self, pr_id: &str) -> Rpc<PagedList<v1::ChangedFile>> {
        self.list_pr_changes_page(pr_id, None)
    }

    pub fn pr_changes_from(
        &self,
        pr_id: &str,
        page_token: &str,
    ) -> Rpc<PagedList<v1::ChangedFile>> {
        self.list_pr_changes_page(pr_id, Some(page_token.to_owned()))
    }

    fn list_pr_changes_page(
        &self,
        pr_id: &str,
        start: Option<String>,
    ) -> Rpc<PagedList<v1::ChangedFile>> {
        let request = list_changes_request(self.entity_window(pr_id), pr_id);
        self.list_scoped_page(
            "pr_changes",
            pr_id,
            start,
            request,
            |client, request, token, size| {
                client.list_changes(v1::ListChangesRequest {
                    window: with_page(request.window.clone(), token, size),
                    ..request.clone()
                })
            },
            |r: v1::ListChangesResponse| (r.rows, r.page, r.at),
        )
    }

    /// Lists a changed file's hunks; only a complete first-page listing replaces that file's cached hunks.
    pub fn pr_hunks(&self, file_id: &str) -> Rpc<PagedList<v1::Hunk>> {
        self.list_pr_hunks_page(file_id, None)
    }

    pub fn pr_hunks_from(&self, file_id: &str, page_token: &str) -> Rpc<PagedList<v1::Hunk>> {
        self.list_pr_hunks_page(file_id, Some(page_token.to_owned()))
    }

    fn list_pr_hunks_page(&self, file_id: &str, start: Option<String>) -> Rpc<PagedList<v1::Hunk>> {
        let request = list_hunks_request(self.entity_window(file_id), file_id);
        self.list_scoped_page(
            "pr_hunks",
            file_id,
            start,
            request,
            |client, request, token, size| {
                client.list_hunks(v1::ListHunksRequest {
                    window: with_page(request.window.clone(), token, size),
                    ..request.clone()
                })
            },
            |r: v1::ListHunksResponse| (r.rows, r.page, r.at),
        )
    }

    /// Lists a thread's markers; only a complete first-page listing replaces that thread's cached markers.
    pub fn markers(&self, thread_id: &str) -> Rpc<PagedList<v1::Marker>> {
        self.list_markers_page(thread_id, None)
    }

    pub fn markers_from(&self, thread_id: &str, page_token: &str) -> Rpc<PagedList<v1::Marker>> {
        self.list_markers_page(thread_id, Some(page_token.to_owned()))
    }

    fn list_markers_page(
        &self,
        thread_id: &str,
        start: Option<String>,
    ) -> Rpc<PagedList<v1::Marker>> {
        let window = v1::Window {
            target: Some(v1::Target {
                thread_id: Some(thread_id.to_owned()),
                ..self.target()
            }),
            ..Default::default()
        };
        let request = crate::command::require_nonempty("thread_id", thread_id)
            .map(|_| list_markers_request(window));
        self.list_scoped_page(
            "markers",
            thread_id,
            start,
            request,
            |client, request, token, size| {
                client.list_markers(v1::ListMarkersRequest {
                    window: with_page(request.window.clone(), token, size),
                })
            },
            |r: v1::ListMarkersResponse| (r.rows, r.page, r.at),
        )
    }

    fn entity_window(&self, entity_id: &str) -> v1::Window {
        v1::Window {
            target: Some(v1::Target {
                entity_id: Some(entity_id.to_owned()),
                ..self.target()
            }),
            ..Default::default()
        }
    }

    /// Follows one scoped listing and installs it unless a later-issued read of the same scope already landed.
    fn list_scoped_page<T, Req, Resp>(
        &self,
        base: &'static str,
        scope: &str,
        start: Option<String>,
        request: Result<Req, ClientError>,
        call: fn(&dyn AkortClient, &Req, String, u32) -> Rpc<Resp>,
        split: fn(Resp) -> SplitPage<T>,
    ) -> Rpc<PagedList<T>>
    where
        T: ScopedRow + Send + 'static,
        Req: Send + Sync + 'static,
        Resp: Send + 'static,
    {
        let inner = self.inner.clone();
        let scope = scope.to_owned();
        Box::pin(async move {
            let request = request?;
            let generation = inner.state.lock().begin_refresh();
            let (mut listed, _) = list_all_pages(
                start.as_deref(),
                |token, size| call(inner.client.as_ref(), &request, token, size),
                split,
            )
            .await?;
            let mut state = inner.state.lock();
            if !state.accept_scope(base, &scope, generation) {
                listed
                    .rows
                    .retain(|row| row.scope_id() == scope && check_row(row).is_ok());
                return Ok(listed);
            }
            let replace = start.is_none() && listed.complete;
            let rows =
                state
                    .view
                    .install_scoped(Some(&scope), std::mem::take(&mut listed.rows), replace);
            inner.publish(&mut state);
            listed.rows = rows;
            Ok(listed)
        })
    }
}
