use std::collections::BTreeMap;
use std::path::PathBuf;

pub const ENV_TARGET_FOLDERS: &str = "AKORT_TARGET_FOLDERS";
pub const ENV_TRACKED_FOLDERS: &str = "AKORT_TRACKED_FOLDERS";
pub const ENV_FOLDERS_MANIFEST: &str = "AKORT_FOLDERS_MANIFEST";
pub const ENV_CHECKOUT_RW_DIRS: &str = "AKORT_CHECKOUT_RW_DIRS";
pub const ENV_CHECKOUT_FENCE: &str = "AKORT_CHECKOUT_FENCE";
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

/// Parses `AKORT_CHECKOUT_RW_DIRS` as a JSON array of absolute paths; absent returns an empty list.
pub fn checkout_rw_dirs(env: &BTreeMap<String, String>) -> Result<Vec<PathBuf>, String> {
    let Some(raw) = env.get(ENV_CHECKOUT_RW_DIRS) else {
        return Ok(Vec::new());
    };
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|err| format!("{ENV_CHECKOUT_RW_DIRS} is not valid JSON: {err}"))?;
    let items = value
        .as_array()
        .ok_or_else(|| format!("{ENV_CHECKOUT_RW_DIRS} must be a JSON array of strings"))?;
    let mut dirs = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(entry) = item.as_str() else {
            return Err(format!(
                "{ENV_CHECKOUT_RW_DIRS}[{index}] must be a string path"
            ));
        };
        if entry.is_empty() {
            return Err(format!(
                "{ENV_CHECKOUT_RW_DIRS}[{index}] must not be an empty path"
            ));
        }
        if entry.contains('\0') {
            return Err(format!(
                "{ENV_CHECKOUT_RW_DIRS}[{index}] must not contain a NUL byte: {entry:?}"
            ));
        }
        let path = PathBuf::from(entry);
        if !path.is_absolute() {
            return Err(format!(
                "{ENV_CHECKOUT_RW_DIRS}[{index}] must be an absolute path: {entry:?}"
            ));
        }
        dirs.push(path);
    }
    Ok(dirs)
}

/// Returns `AKORT_CHECKOUT_FENCE` when set in the launch environment.
pub fn checkout_fence(env: &BTreeMap<String, String>) -> Option<String> {
    env.get(ENV_CHECKOUT_FENCE).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(key: &str, value: &str) -> BTreeMap<String, String> {
        BTreeMap::from([(key.to_owned(), value.to_owned())])
    }

    #[test]
    fn checkout_rw_dirs_absent_returns_empty() {
        assert_eq!(checkout_rw_dirs(&BTreeMap::new()), Ok(Vec::new()));
    }

    #[test]
    fn checkout_rw_dirs_good_parses_absolute_paths() {
        let first = std::env::temp_dir().join("akort-git");
        let second = std::env::temp_dir().join("akort-wt");
        let raw = serde_json::to_string(&[&first, &second]).expect("json");
        let env = env_with(ENV_CHECKOUT_RW_DIRS, &raw);
        assert_eq!(checkout_rw_dirs(&env), Ok(vec![first, second]));
    }

    #[test]
    fn checkout_rw_dirs_rejects_invalid_json() {
        let env = env_with(ENV_CHECKOUT_RW_DIRS, "not-json");
        let err = checkout_rw_dirs(&env).unwrap_err();
        assert!(err.contains(ENV_CHECKOUT_RW_DIRS), "{err}");
        assert!(err.contains("JSON"), "{err}");
    }

    #[test]
    fn checkout_rw_dirs_rejects_non_list_and_non_string_entries() {
        let not_list = env_with(ENV_CHECKOUT_RW_DIRS, r#"{"path":"/tmp"}"#);
        let err = checkout_rw_dirs(&not_list).unwrap_err();
        assert!(err.contains(ENV_CHECKOUT_RW_DIRS), "{err}");
        assert!(err.contains("array"), "{err}");

        let bad_item = env_with(ENV_CHECKOUT_RW_DIRS, r#"[123]"#);
        let err = checkout_rw_dirs(&bad_item).unwrap_err();
        assert!(err.contains(ENV_CHECKOUT_RW_DIRS), "{err}");
        assert!(err.contains("string"), "{err}");
    }

    #[test]
    fn checkout_rw_dirs_rejects_relative_empty_and_nul_paths() {
        let relative = env_with(ENV_CHECKOUT_RW_DIRS, r#"["relative/dir"]"#);
        let err = checkout_rw_dirs(&relative).unwrap_err();
        assert!(err.contains(ENV_CHECKOUT_RW_DIRS), "{err}");
        assert!(err.contains("absolute"), "{err}");

        let empty = env_with(ENV_CHECKOUT_RW_DIRS, r#"[""]"#);
        let err = checkout_rw_dirs(&empty).unwrap_err();
        assert!(err.contains(ENV_CHECKOUT_RW_DIRS), "{err}");
        assert!(err.contains("empty"), "{err}");

        let nul = env_with(ENV_CHECKOUT_RW_DIRS, r#"["/tmp/a\u0000b"]"#);
        let err = checkout_rw_dirs(&nul).unwrap_err();
        assert!(err.contains(ENV_CHECKOUT_RW_DIRS), "{err}");
        assert!(err.contains("NUL"), "{err}");
    }

    #[test]
    fn checkout_fence_absent_and_present() {
        assert_eq!(checkout_fence(&BTreeMap::new()), None);
        let env = env_with(ENV_CHECKOUT_FENCE, "agent-1:3");
        assert_eq!(checkout_fence(&env), Some("agent-1:3".to_owned()));
    }
}
