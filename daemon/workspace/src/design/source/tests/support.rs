// SPDX-License-Identifier: AGPL-3.0-only
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use akort_design::{DesignError, DesignResult};

use super::super::{RootedFs, SourceError, Step};

pub(super) struct TempDir(PathBuf);

impl TempDir {
    pub(super) fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "akort-design-source-{name}-{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        // Unix temp dirs can sit behind symlinks (macOS `/var`); Windows keeps the non-verbatim form.
        #[cfg(unix)]
        let path = std::fs::canonicalize(&path).expect("canonicalize temp dir");
        Self(path)
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn write(root: &Path, relative: &str, content: &[u8]) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    std::fs::write(path, content).expect("write file");
}

pub(super) fn open(root: &Path) -> RootedFs {
    RootedFs::open(root).expect("open root")
}

/// `expect_err` without needing `Debug` on the success value.
pub(super) fn refusal<T>(result: DesignResult<T>) -> DesignError {
    result.err().expect("must be refused")
}

pub(super) fn assert_refused<T>(result: DesignResult<T>, expected: &SourceError, path: &str) {
    assert_eq!(
        refusal(result).to_string(),
        expected.clone().at(path).to_string(),
        "{path:?}"
    );
}

/// Whether a hook's action ran to its end.
#[derive(Clone, Default)]
pub(super) struct Ran(Arc<AtomicBool>);

impl Ran {
    pub(super) fn get(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// A hook that runs `action` the first time `at` is reached.
pub(super) fn once_at(
    at: Step,
    action: impl FnOnce() + Send + 'static,
) -> (impl Fn(Step) + Send + Sync + 'static, Ran) {
    let ran = Ran::default();
    let done = ran.clone();
    let action = Mutex::new(Some(action));
    let hook = move |step| {
        if step == at
            && let Some(action) = action.lock().expect("hook lock").take()
        {
            action();
            done.0.store(true, Ordering::SeqCst);
        }
    };
    (hook, ran)
}
