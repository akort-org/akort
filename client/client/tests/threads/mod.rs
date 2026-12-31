//! Transcripts and long lists: paging, prefetch, live tails, sends, cursors and the Shadow backend.

mod busy_host_load;
#[path = "publishing/client.rs"]
pub(crate) mod client;
mod cursors;
mod drafts;
#[path = "hot_tail/events.rs"]
pub(crate) mod events;
mod history;
mod history_no_total;
mod history_paging;
mod history_races;
#[path = "history/host.rs"]
pub(crate) mod host;
mod hot_tail;
mod late_pages;
mod listing;
mod prefetch;
mod publishing;
mod reconnect_tail;
mod shadow;
pub(crate) mod storage;
mod submit;
mod transcript_scale;
mod transcripts;
