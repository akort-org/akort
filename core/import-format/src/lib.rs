// SPDX-License-Identifier: AGPL-3.0-only

//! What every import source gives: folders, chats and their content, and the [`Reader`] that reads them.
//!
//! Texts are as the source holds them, so they may contain secrets until the import cleans them. An [`Opaque`] may not.

mod opaque;
mod thread;
mod work;

pub use opaque::{Opaque, Refused};
pub use thread::{
    Content, Detected, Folder, Found, Limits, Message, Millis, ReadError, Reader, Skipped,
    SourceId, Thread, ThreadKey,
};
pub use work::{Finding, Node, Plan, Todo};

#[cfg(test)]
mod tests;
