// SPDX-License-Identifier: AGPL-3.0-only
//! Maps Umcode role slugs to Akort role keys.
#![allow(dead_code)]

use super::fork_db::ForkShape;
use super::reader::Reader;

/// Role lookup over the fork database; without one every child gets the fallback role.
pub(super) struct Roles<'f> {
    pub fork: Option<(&'f Reader<'f>, &'f ForkShape)>,
}
