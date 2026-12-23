//! Lists longer than a page, sends that wait for storage, coalesced cursor writes and loading older messages.

#[path = "../common/mod.rs"]
mod common;
mod cursors;
mod history;
mod listing;
mod storage;
mod submit;
mod transcripts;
