// SPDX-License-Identifier: AGPL-3.0-only

//! Account names, identities, health, endpoints, provider names and the default model order, shared by the daemon and its clients.

pub mod account_name;
pub mod account_slug;
pub mod endpoint_uri;
pub mod upstream_identity;

mod account_health;
pub use account_health::account_health_admits;
mod cliproxy;
pub use cliproxy::runs_through_cliproxy;
mod model_rank;
pub use model_rank::{DefaultModelRank, default_model_rank};
mod provider_name;
pub use provider_name::provider_name;
