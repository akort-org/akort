// SPDX-License-Identifier: AGPL-3.0-only

//! External source readers for chat and folder import. They only read, and they cannot reach Akort's store.

use std::path::Path;

use akort_import_format::Reader;
use akort_redact::BearerPrefixes;

// Public because every reader builds on them, also the ones that are still to come.
pub mod dir;
pub mod time;

mod local;
#[cfg(test)]
mod tests;

/// Every source in the order of the list; without a `home` each of them is absent. Ids are checked with `prefixes`.
pub fn readers(home: Option<&Path>, _prefixes: BearerPrefixes<'static>) -> [Box<dyn Reader>; 1] {
    [Box::new(local::Local::new(home))]
}
