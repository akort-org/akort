// SPDX-License-Identifier: AGPL-3.0-only
//! Wire and storage bounds for the host activity journal.

pub const MAX_ACTIVITY_ROWS: usize = 1_000;
pub const MAX_ACTIVITY_ROW_BYTES: usize = 1_024;
pub const MAX_ACTIVITY_TITLE_BYTES: usize = 96;
pub const MAX_ACTIVITY_PROJECT_NAME_BYTES: usize = 96;
pub const MAX_ACTIVITY_DETAIL_BYTES: usize = 64;
pub const MAX_ACTIVITY_DRAFTS_PER_TX: usize = 63;
pub const MAX_ACTIVITY_ROWS_PER_TX: usize = 64;
pub const MAX_ACTIVITY_DRAFTS_PER_BUCKET: usize = 8;

const _: () = assert!(MAX_ACTIVITY_DRAFTS_PER_TX + 1 == MAX_ACTIVITY_ROWS_PER_TX);
const _: () = assert!(MAX_ACTIVITY_DRAFTS_PER_BUCKET <= MAX_ACTIVITY_DRAFTS_PER_TX);
