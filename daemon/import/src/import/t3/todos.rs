// SPDX-License-Identifier: AGPL-3.0-only
//! Reads fork todos, with the native todo list as the fallback.
#![allow(dead_code)]

use super::reader::{ReadError, Reader};
use crate::import::umcode::{AgentSlot, LoadedTodo};

pub(super) fn read_todos(
    fork: Option<&Reader<'_>>,
    main: &Reader<'_>,
    thread_id: &str,
    agent: AgentSlot,
) -> Result<Vec<LoadedTodo>, ReadError> {
    let _ = (fork, main, thread_id, agent);
    unimplemented!("read_todos")
}
