//! Update markers this process failed to delete and therefore ignores until the next update or restart.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;

use super::registry_key;

static VOID_MARKERS: Mutex<Option<HashMap<PathBuf, String>>> = Mutex::new(None);

pub(super) fn is_void_marker(state_dir: &Path, update_id: &str) -> bool {
    VOID_MARKERS.lock().as_ref().is_some_and(|void| {
        !void.is_empty()
            && void
                .get(&registry_key(state_dir))
                .is_some_and(|id| id == update_id)
    })
}

pub(super) fn remember_void_marker(state_dir: &Path, update_id: &str) {
    VOID_MARKERS
        .lock()
        .get_or_insert_default()
        .insert(registry_key(state_dir), update_id.to_owned());
}

pub(super) fn forget_void_marker(state_dir: &Path) {
    if let Some(void) = VOID_MARKERS.lock().as_mut() {
        void.remove(&registry_key(state_dir));
    }
}
