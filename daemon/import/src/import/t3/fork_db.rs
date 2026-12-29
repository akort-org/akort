// SPDX-License-Identifier: AGPL-3.0-only
//! Opener and shape probe for the fork orchestration database.
#![allow(dead_code)]

use std::path::Path;

use super::sqlite::OpenedSqlite;
use crate::error::Rejection;
use crate::import::snapshots::Dir;

/// Tables and columns the opened fork database really has.
pub(super) struct ForkShape;

pub(super) struct OpenedFork {
    pub sqlite: OpenedSqlite,
    pub shape: ForkShape,
}

pub(super) enum ForkDb {
    Absent,
    Unreadable,
    Ready(Box<OpenedFork>),
}

/// Fails only for the WAL size limit; every other fault is `Unreadable`.
pub(super) fn open_fork(main: &Dir, state_dir: &Path) -> Result<ForkDb, Rejection> {
    let _ = (main, state_dir);
    unimplemented!("open_fork")
}
