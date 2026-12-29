// SPDX-License-Identifier: AGPL-3.0-only
//! Reads the thread and subagent rows of one root group.
#![allow(dead_code)]

use super::raw::RawGroup;
use super::reader::Reader;
use super::schema::Schema;

pub(super) fn read_group(
    main: &Reader<'_>,
    schema: &Schema,
    group_root: &str,
    top: &str,
) -> RawGroup {
    let _ = (main, schema, group_root, top);
    unimplemented!("read_group")
}
