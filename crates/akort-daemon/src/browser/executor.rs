//! Test seam: an executor registered per daemon state dir runs cleared calls instead of the connected host.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use akort_proto::v1;
use serde_json::{Map, Value};

use crate::daemon::AkortDaemon;

/// A call that passed the binding recheck and the external-origin gate; `binding` is the stored row.
#[derive(Debug, Clone)]
pub struct BrowserToolCall {
    pub call_id: String,
    pub tool: v1::BrowserTool,
    pub binding: v1::BrowserTabBinding,
    pub arguments: Map<String, Value>,
}

pub type BrowserToolFuture =
    Pin<Box<dyn Future<Output = Result<Value, v1::BrowserToolError>> + Send>>;

pub trait BrowserToolExecutor: Send + Sync {
    fn execute(&self, call: BrowserToolCall) -> BrowserToolFuture;
}

type Registry = parking_lot::Mutex<HashMap<PathBuf, (u64, Arc<dyn BrowserToolExecutor>)>>;

static EXECUTORS: LazyLock<Registry> = LazyLock::new(Default::default);
static GENERATION: AtomicU64 = AtomicU64::new(1);

/// Unregisters its executor on drop unless a later registration for the same daemon replaced it.
#[must_use = "dropping the guard unregisters the executor"]
pub struct BrowserExecutorGuard {
    key: PathBuf,
    generation: u64,
}

impl Drop for BrowserExecutorGuard {
    fn drop(&mut self) {
        let mut executors = EXECUTORS.lock();
        if executors
            .get(&self.key)
            .is_some_and(|(generation, _)| *generation == self.generation)
        {
            executors.remove(&self.key);
        }
    }
}

pub fn register_browser_executor(
    daemon: &AkortDaemon,
    executor: Arc<dyn BrowserToolExecutor>,
) -> BrowserExecutorGuard {
    let key = daemon.state_dir().to_path_buf();
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
    EXECUTORS.lock().insert(key.clone(), (generation, executor));
    BrowserExecutorGuard { key, generation }
}

/// The test executor registered for this daemon, if any; production calls go to the connected host.
pub(super) fn executor_for(daemon: &AkortDaemon) -> Option<Arc<dyn BrowserToolExecutor>> {
    EXECUTORS
        .lock()
        .get(daemon.state_dir())
        .map(|(_, executor)| executor.clone())
}
