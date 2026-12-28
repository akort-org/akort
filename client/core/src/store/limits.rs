pub const MAX_ACCOUNT_SOURCES: usize = 256;
pub const MAX_ACCOUNT_SOURCE_ROW_BYTES: usize = 8 * 1024;
pub const MAX_MODEL_APPROVAL_POLICIES: usize = 256;
pub const MAX_MODEL_APPROVAL_POLICY_ROW_BYTES: usize = 1024;
pub const MAX_TAB_BINDINGS: usize = 256;
pub const MAX_TAB_BINDING_ROW_BYTES: usize = 2 * 1024;
pub const MAX_THREAD_READ_GRANTS: usize = 1024;
pub const MAX_THREAD_READ_GRANT_ROW_BYTES: usize = 2 * 1024;
pub const MAX_PLAN_ADOPTIONS: usize = 512;
pub const MAX_PLAN_ADOPTION_ROW_BYTES: usize = 1024;
pub const MAX_DESIGN_GATES: usize = 512;
pub const MAX_DESIGN_GATE_ROW_BYTES: usize = 4 * 1024;
pub const MAX_DESIGN_ARTIFACTS: usize = 512;
pub const MAX_DESIGN_ARTIFACT_ROW_BYTES: usize = 2 * 1024;
pub const MAX_UPDATE_STATUS_ROW_BYTES: usize = 16 * 1024;
pub const MAX_IMPORT_MANIFESTS: usize = 256;
pub const MAX_IMPORT_MANIFEST_ROW_BYTES: usize = 1024;
pub const MAX_IMPORT_ITEMS: usize = 4096;
/// Covers up to a 4,096-byte canonical `workspace_root` plus `source_path`, `title`, and `detail`.
pub const MAX_IMPORT_ITEM_ROW_BYTES: usize = 8 * 1024;
pub const MAX_PR_GUIDE_ENTRIES: usize = 2048;
/// Covers a full `RedBeforeGreen` witness plus its `Vec<String>` headers, title, summary and quote; refuses header spam.
pub const MAX_PR_GUIDE_ENTRY_ROW_BYTES: usize = 96 * 1024;
pub const MAX_PROJECTS: usize = 4096;
pub const MAX_PROJECT_ROW_BYTES: usize = 256 * 1024;
pub(super) const MAX_PR_CHECKS: usize = 4096;
pub(super) const MAX_PR_CHECK_ROW_BYTES: usize = 4 * 1024;
pub(super) const MAX_PR_THREADS: usize = 2048;
pub(super) const MAX_PR_THREAD_ROW_BYTES: usize = 16 * 1024;
pub(super) const MAX_PR_CHANGES: usize = 8192;
pub(super) const MAX_PR_CHANGE_ROW_BYTES: usize = 4 * 1024;
pub(super) const MAX_PR_HUNKS: usize = 16384;
pub(super) const MAX_PR_HUNK_ROW_BYTES: usize = 2 * 1024;
pub(super) const MAX_MARKERS: usize = 8192;
pub(super) const MAX_MARKER_ROW_BYTES: usize = 2 * 1024;
pub const MAX_SCHEDULED_TASKS: usize = 1024;
pub const MAX_SCHEDULED_TASK_ROW_BYTES: usize = akort_proto::MAX_SCHEDULE_TASK_RECORD_BYTES;
pub const MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES: usize = 4 * 1024;
pub const MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES: usize = 4 * 1024;
pub const MAX_ACTION_PROMPT_REQUEST_ROW_BYTES: usize =
    akort_proto::MAX_ACTION_PROMPT_REQUEST_ROW_BYTES;
/// Total owner requests above which resolved ones are evicted; unanswered requests are never evicted and may exceed it.
pub const MAX_REQUESTS_RESIDENCY: usize = 1024;
/// Rows an unpinned thread keeps loaded; pinned ones have no limit.
pub(super) const MAX_TAIL_ROWS: usize = 200;
/// Protobuf bytes an unpinned thread keeps loaded; its newest row stays even when it alone is larger.
pub(super) const MAX_TAIL_BYTES: usize = 512 * 1024;
/// Unpinned threads with loaded rows.
pub(super) const MAX_TAILS: usize = 64;
/// Protobuf bytes of all unpinned threads together.
pub(super) const MAX_TAILS_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_USAGE_SAMPLES: usize = 12_800;
