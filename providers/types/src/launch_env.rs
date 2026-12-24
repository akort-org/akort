use std::collections::BTreeMap;

pub const ENV_TARGET_FOLDERS: &str = "AKORT_TARGET_FOLDERS";
pub const ENV_TRACKED_FOLDERS: &str = "AKORT_TRACKED_FOLDERS";
pub const ENV_FOLDERS_MANIFEST: &str = "AKORT_FOLDERS_MANIFEST";
pub const MAX_LAUNCH_FOLDERS_ENV_BYTES: usize = 16 * 1024;

pub fn launch_folder_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    [
        ENV_TARGET_FOLDERS,
        ENV_TRACKED_FOLDERS,
        ENV_FOLDERS_MANIFEST,
    ]
    .into_iter()
    .filter_map(|key| env.get(key).map(|value| (key.to_owned(), value.clone())))
    .collect()
}
