//! The state's side of a load of older messages: where it starts, and what each page does to the window.

use crate::outbox::DeviceScope;
use crate::store::State;
use crate::transcripts::{LoadOlder, PageToken, ReadId};
use crate::{ClientError, v1};

const OLDER_PAGE_ROWS: usize = 50;
/// The largest page a host serves.
const MAX_PAGE_ROWS: usize = 500;
/// Pages a load may read beyond those its loaded rows fill, for a host that cuts pages short by size.
const SPARE_PAGES: usize = 64;

/// The next page to ask the host for: after `token`, or the newest one.
#[derive(Debug)]
pub(in crate::store) struct Ask {
    pub(in crate::store) token: Option<PageToken>,
    pub(in crate::store) rows: usize,
}

impl Ask {
    pub(in crate::store) fn newest(rows: usize) -> Self {
        Self { token: None, rows }
    }

    pub(in crate::store) fn request(
        &self,
        scope: &DeviceScope,
        thread_id: &str,
    ) -> v1::ListTranscriptRequest {
        v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: scope.environment_id.clone(),
                    thread_id: Some(thread_id.to_owned()),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: u32::try_from(self.rows).unwrap_or(u32::MAX),
                    page_token: self
                        .token
                        .as_ref()
                        .map_or_else(String::new, |t| t.0.clone()),
                }),
                direction: Some(v1::Direction::Backward as i32),
                ..Default::default()
            }),
            bounds: None,
        }
    }

    /// Asks for `loaded` rows that the window has and one page more.
    fn past(loaded: usize, token: Option<PageToken>) -> Self {
        Self {
            token,
            rows: (loaded + OLDER_PAGE_ROWS).min(MAX_PAGE_ROWS),
        }
    }
}

#[derive(Debug)]
pub(in crate::store) struct Walk {
    pub(in crate::store) ask: Ask,
    pub(in crate::store) max_pages: usize,
}

pub(in crate::store) enum Step {
    Done(LoadOlder),
    /// The page held only loaded rows, so the next one is due.
    Next(Ask),
}

impl State {
    /// Starts after the window's token; without one, at the newest message, which also checks what is loaded.
    pub(in crate::store) fn begin_older(
        &mut self,
        thread_id: &str,
        load: ReadId,
    ) -> Result<Walk, LoadOlder> {
        self.view.begin_older(thread_id, load)?;
        self.page_reads.begin(thread_id, load);
        let window = self.view.transcript.thread(thread_id);
        let window = window.ok_or(LoadOlder::NotResident)?;
        let token = window.older().page_token.clone();
        let covered = if token.is_some() { 0 } else { window.len() };
        Ok(Walk {
            ask: Ask::past(covered, token),
            max_pages: SPARE_PAGES + covered / MAX_PAGE_ROWS,
        })
    }

    /// Returns whether the window was still loading for this call.
    pub(in crate::store) fn end_older(&mut self, thread_id: &str, load: ReadId) -> bool {
        self.page_reads.end(thread_id, load);
        self.view.end_older(thread_id, load)
    }

    /// Takes in one page; the load is over unless the answer is `Next` or an error.
    pub(in crate::store) fn install_older(
        &mut self,
        thread_id: &str,
        load: ReadId,
        response: v1::ListTranscriptResponse,
        ask: &Ask,
    ) -> Result<Step, ClientError> {
        let is_taken = self.takes_page(thread_id, load, response.at.as_ref());
        let is_awaited = self.view.is_loading_older(thread_id, load);
        if is_taken && !is_awaited {
            tracing::debug!(%thread_id, "older page dropped: the window is another one");
        }
        if !is_taken || !is_awaited {
            self.end_older(thread_id, load);
            return Ok(Step::Done(LoadOlder::Superseded));
        }

        let info = response.page.unwrap_or_default();
        let next = Some(info.next_page_token.clone()).filter(|token| !token.is_empty());
        let first = response.rows.iter().map(|row| row.ordinal).min();
        let added = if ask.token.is_none() {
            let is_broken = self.is_broken_read(thread_id, load);
            self.install_newest_page(thread_id, response.rows, Some(info), is_broken)
        } else {
            self.install_older_page(thread_id, response.rows, info)
        };

        let window = self.view.transcript.thread(thread_id);
        let is_unfinished = added == 0
            && window.is_some_and(|window| window.older().has_more)
            && self.view.is_loading_older(thread_id, load);
        if is_unfinished {
            let token = next.map(PageToken).ok_or_else(|| {
                ClientError::IncompatibleProtocol("older page without a token for the next".into())
            })?;
            let covered = first
                .zip(window)
                .map_or(0, |(first, window)| window.rows_before((first, "")));
            return Ok(Step::Next(Ask::past(covered, Some(token))));
        }
        self.end_older(thread_id, load);
        Ok(Step::Done(match added {
            0 => LoadOlder::NothingOlder,
            rows => LoadOlder::Loaded { rows },
        }))
    }

    fn install_older_page(
        &mut self,
        thread_id: &str,
        rows: Vec<v1::TranscriptItem>,
        info: v1::PageInfo,
    ) -> usize {
        let changes = self.page_reads.changes(thread_id);
        let page = self.view.admit_page(thread_id, rows, Some(info), changes);
        let merged = self.view.merge_older_page(thread_id, page);
        if merged.removed > 0 {
            tracing::info!(%thread_id, removed = merged.removed, "loaded messages are gone from the host's older page");
        }
        merged.added_before
    }

    /// Shows the failure and returns `true` if the window still waits for this load.
    pub(in crate::store) fn fail_older(
        &mut self,
        thread_id: &str,
        load: ReadId,
        error: &ClientError,
    ) -> bool {
        if !self.end_older(thread_id, load) {
            return false;
        }
        // A refused token never works again; without one the next attempt starts at the newest message.
        let is_refused = matches!(
            error,
            ClientError::InvalidArgument(_) | ClientError::InvalidPageCut(_)
        );
        self.view.change_older(thread_id, |older| {
            older.error = Some(error.to_string());
            if is_refused && older.page_token.take().is_some() {
                tracing::warn!(%thread_id, "the host refused the position of the next older page; the next attempt starts at the newest message");
            }
        });
        if is_refused {
            let generation = self.begin_refresh();
            self.view.supersede_window(thread_id, generation);
        }
        true
    }
}
