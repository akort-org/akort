//! Points of a design attach that a test can count, or hold the attach at.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_proto::v1;
use parking_lot::Mutex;

use crate::daemon::{Actor, AkortDaemon};
use crate::design::gate::AdmittedDesignAttachment;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Point {
    /// On the design thread, right before the workspace is opened.
    Capture,
    /// In the caller's task, which queues the command without another pause if the writer has a place.
    Admitted,
}

type Hook = Arc<dyn Fn() + Send + Sync>;

/// By state folder, because every daemon of a test has its own.
static HOOKS: Mutex<BTreeMap<(PathBuf, Point), Hook>> = Mutex::new(BTreeMap::new());

pub(super) fn reached(state_dir: &Path, point: Point) {
    let hook = HOOKS.lock().get(&(state_dir.to_owned(), point)).cloned();
    if let Some(hook) = hook {
        hook();
    }
}

impl AkortDaemon {
    /// Runs `hook` each time an attach is about to open the workspace.
    #[doc(hidden)]
    pub fn on_design_capture(&self, hook: impl Fn() + Send + Sync + 'static) {
        self.set_design_hook(Point::Capture, Arc::new(hook));
    }

    /// Runs `hook` each time the admission of an attach has ended, whatever its result.
    #[doc(hidden)]
    pub fn on_design_admitted(&self, hook: impl Fn() + Send + Sync + 'static) {
        self.set_design_hook(Point::Admitted, Arc::new(hook));
    }

    fn set_design_hook(&self, point: Point, hook: Hook) {
        let key = (self.state_dir().to_owned(), point);
        HOOKS.lock().insert(key, hook);
    }

    /// Admission alone, for agents, whom authorization refuses before it.
    #[doc(hidden)]
    pub async fn admit_design_attachment(
        &self,
        actor: &Actor,
        request: &v1::AttachDesignRequest,
    ) -> AdmittedDesignAttachment {
        super::admit_attach_design(self, actor, request).await
    }
}
