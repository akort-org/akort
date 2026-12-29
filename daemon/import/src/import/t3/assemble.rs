// SPDX-License-Identifier: AGPL-3.0-only
//! Selection, budgets and assembly shared by preview and commit.
#![allow(dead_code)]

use super::fork_db::OpenedFork;
use super::reader::Reader;
use super::schema::Schema;
use crate::error::Rejection;
use crate::import::snapshots::{LoadedThreadTurns, MigrationThread};

pub(super) struct Source<'c> {
    pub main: &'c Reader<'c>,
    pub schema: &'c Schema,
    pub fork: Option<&'c OpenedFork>,
}

/// Preview: fills outlines, drops threads with nothing to import and stops at the thread limit.
pub(super) fn list(cx: &Source<'_>, candidates: Vec<MigrationThread>) -> Vec<MigrationThread> {
    let _ = (cx.main, cx.schema, cx.fork, candidates);
    unimplemented!("list")
}

pub(super) fn load_all(
    cx: &Source<'_>,
    ids: &[String],
    max_messages: usize,
) -> Result<Vec<LoadedThreadTurns>, Rejection> {
    let _ = (cx.main, cx.schema, cx.fork, ids, max_messages);
    unimplemented!("load_all")
}
