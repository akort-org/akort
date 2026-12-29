// SPDX-License-Identifier: AGPL-3.0-only
//! Reads and deduplicates the pull request links of a thread tree.
#![allow(dead_code)]

use super::reader::{ReadError, Reader};
use crate::import::umcode::AgentSlot;

pub(super) struct PrLinks;

pub(super) fn read_prs(
    main: &Reader<'_>,
    threads: &[(String, AgentSlot)],
) -> Result<PrLinks, ReadError> {
    let _ = (main, threads);
    unimplemented!("read_prs")
}
