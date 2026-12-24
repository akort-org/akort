//! Transcripts and long lists: paging, prefetch, live tails, sends, cursors and the Shadow backend.

mod busy_host_load;
#[path = "publishing/client.rs"]
mod client;
#[path = "../common/mod.rs"]
mod common;
mod cursors;
#[path = "hot_tail/events.rs"]
mod events;
mod history;
mod history_no_total;
mod history_paging;
mod history_races;
#[path = "history/host.rs"]
mod host;
mod hot_tail;
mod late_pages;
mod listing;
mod prefetch;
mod publishing;
mod reconnect_tail;
mod shadow;
mod storage;
mod submit;
mod transcript_scale;
mod transcripts;
