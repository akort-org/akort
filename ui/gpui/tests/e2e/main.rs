//! The desktop against a real akortd: cases that only count when the daemon's own events and answers drive the views.
//!
//! A test acts on the host and on the window. It reads the client's snapshot, but never writes to it or to the store.
#![cfg(unix)]

mod chat_design;
mod design_review;
mod host;
mod plan;
mod restart;
mod tool_results;
mod window;
