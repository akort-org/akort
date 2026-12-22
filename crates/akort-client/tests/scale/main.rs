//! Lists longer than a page, sends that wait for storage, and coalesced cursor writes.

#[path = "../common/mod.rs"]
mod common;
mod cursors;
mod listing;
mod storage;
mod submit;
