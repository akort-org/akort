//! Command palette search.

use akort_client::Rpc;
use gpui::Context;

use super::DesktopSession;
use crate::v1;

impl DesktopSession {
    pub fn search_query(&self, raw_query: &str, page: v1::PageRequest) -> Rpc<v1::SearchResponse> {
        self.store.search(raw_query, page)
    }

    #[doc(hidden)]
    pub fn reset_palette_search_state(&mut self) {
        self.palette_search_gen = self.palette_search_gen.wrapping_add(1);
        self.palette_search_pending = None;
        self.palette_search_loading = false;
        self.palette_search_error = None;
        self.palette_search_last_query = None;
        self.palette_search_hits.clear();
        self.palette_doc_hits.clear();
    }

    /// Single-flight SearchService (+ DocsService) query tracker for the ⌘K Command Palette.
    pub fn schedule_palette_search(&mut self, cx: &mut Context<Self>) {
        if !self.command_palette_open {
            self.reset_palette_search_state();
            return;
        }
        let query = self.command_palette_query.trim().to_owned();
        if self.palette_search_in_flight {
            self.palette_search_gen = self.palette_search_gen.wrapping_add(1);
            self.palette_search_pending = Some(query);
            self.palette_search_loading = true;
            return;
        }
        if self.palette_search_last_query.as_deref() == Some(query.as_str())
            && self.palette_search_error.is_none()
        {
            return;
        }
        self.dispatch_palette_search(query, cx);
    }

    fn dispatch_palette_search(&mut self, query: String, cx: &mut Context<Self>) {
        self.palette_search_gen = self.palette_search_gen.wrapping_add(1);
        let search_gen = self.palette_search_gen;
        self.palette_search_in_flight = true;
        self.palette_search_loading = true;
        self.palette_search_error = None;
        self.palette_search_pending = None;

        let trimmed = query.trim();
        let (doc_only, doc_needle) = if let Some(rest) = trimmed
            .strip_prefix("d:")
            .or_else(|| trimmed.strip_prefix("D:"))
        {
            (true, rest.trim().to_owned())
        } else if trimmed.starts_with(['>', '@', '#', '~'])
            || trimmed.starts_with("t:")
            || trimmed.starts_with("T:")
        {
            (false, String::new())
        } else {
            (false, trimmed.to_owned())
        };

        let search_rpc = (!doc_only).then(|| {
            self.search_query(
                trimmed,
                v1::PageRequest {
                    page_size: 20,
                    page_token: String::new(),
                },
            )
        });
        let docs_rpc = (!doc_needle.is_empty())
            .then(|| crate::project_index::active_docs_project_id(self))
            .flatten()
            .map(|pid| {
                self.docs_search(
                    &pid,
                    &doc_needle,
                    None,
                    v1::PageRequest {
                        page_size: 10,
                        page_token: String::new(),
                    },
                )
            });

        let handle = self.rt.spawn(async move {
            let search_res = match search_rpc {
                Some(rpc) => Some(rpc.await),
                None => None,
            };
            let docs_res = match docs_rpc {
                Some(rpc) => Some(rpc.await),
                None => None,
            };
            (search_res, docs_res)
        });

        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                session.palette_search_in_flight = false;
                if !session.command_palette_open {
                    session.reset_palette_search_state();
                    return;
                }
                if let Some(pending) = session.palette_search_pending.take() {
                    session.dispatch_palette_search(pending, cx);
                    return;
                }
                if search_gen != session.palette_search_gen {
                    return;
                }
                session.palette_search_loading = false;
                session.palette_search_last_query = Some(query);
                match outcome {
                    Ok((search_res, docs_res)) => {
                        match search_res {
                            Some(Ok(resp)) => {
                                session.palette_search_hits = resp.rows;
                                session.palette_search_error = None;
                            }
                            Some(Err(error)) => {
                                session.palette_search_hits.clear();
                                session.palette_search_error = Some(error.to_string());
                            }
                            None => {
                                session.palette_search_hits.clear();
                                session.palette_search_error = None;
                            }
                        }
                        match docs_res {
                            Some(Ok(resp)) => {
                                session.palette_doc_hits = resp.rows;
                            }
                            Some(Err(_)) | None => {
                                session.palette_doc_hits.clear();
                            }
                        }
                    }
                    Err(join) => {
                        session.palette_search_hits.clear();
                        session.palette_doc_hits.clear();
                        session.palette_search_error = Some(join.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn toggle_command_palette(&mut self, cx: &mut Context<Self>) {
        self.command_palette_open = !self.command_palette_open;
        if !self.command_palette_open {
            self.command_palette_query.clear();
            self.reset_palette_search_state();
        } else {
            self.schedule_palette_search(cx);
        }
        cx.notify();
    }
}
