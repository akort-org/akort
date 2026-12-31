//! Desktop session state and the helpers views share.

pub(crate) use akort_client::v1;

mod chat_back;
pub mod command_center;
#[doc(hidden)]
pub mod composer;
#[doc(hidden)]
pub mod design_gates;
#[doc(hidden)]
pub mod effort;
pub mod favicon_cache;
#[doc(hidden)]
pub mod live_slot;
#[doc(hidden)]
pub mod mcp_servers;
#[doc(hidden)]
pub mod mission_lookup;
#[doc(hidden)]
pub mod open_chats;
#[doc(hidden)]
pub mod paste_code_form;
mod popout_targets;
#[doc(hidden)]
pub mod pr_summary;
#[doc(hidden)]
pub mod project_index;
#[doc(hidden)]
pub mod provider_mark;
#[doc(hidden)]
pub mod providers;
#[doc(hidden)]
pub mod request_text;
#[doc(hidden)]
pub mod schedule_form;
pub mod session;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[doc(hidden)]
pub mod thread_recency;
#[doc(hidden)]
pub mod workspace_links;
#[doc(hidden)]
pub mod worktree_offer;
