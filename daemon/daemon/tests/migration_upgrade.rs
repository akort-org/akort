//! Upgrades of real older databases through every shipped migration, grouped by migration.

mod common;

#[path = "migration_upgrade/credential_scrub.rs"]
mod credential_scrub;
#[path = "migration_upgrade/deferred_outbox.rs"]
mod deferred_outbox;
#[path = "migration_upgrade/fences_0010.rs"]
mod fences_0010;
#[path = "migration_upgrade/later_upgrades.rs"]
mod later_upgrades;
#[path = "migration_upgrade/legacy_settlement.rs"]
mod legacy_settlement;
#[path = "migration_upgrade/mesh_0009.rs"]
mod mesh_0009;
#[path = "migration_upgrade/peer_lane_0011.rs"]
mod peer_lane_0011;
#[path = "migration_upgrade/peer_lane_support.rs"]
mod peer_lane_support;
#[path = "migration_upgrade/pipelining_0019.rs"]
mod pipelining_0019;
#[path = "migration_upgrade/project_settings.rs"]
mod project_settings;
#[path = "migration_upgrade/query_plans.rs"]
mod query_plans;
#[path = "migration_upgrade/receipts_0007.rs"]
mod receipts_0007;
#[path = "migration_upgrade/receipts_0008.rs"]
mod receipts_0008;
#[path = "migration_upgrade/receipts_seed.rs"]
mod receipts_seed;
#[path = "migration_upgrade/released.rs"]
mod released;
#[path = "migration_upgrade/rollbacks.rs"]
mod rollbacks;
#[path = "migration_upgrade/rowid_0014.rs"]
mod rowid_0014;
#[path = "migration_upgrade/support.rs"]
mod support;
#[path = "migration_upgrade/transcript_0020.rs"]
mod transcript_0020;
#[path = "migration_upgrade/wave4_0013_cases.rs"]
mod wave4_0013_cases;
#[path = "migration_upgrade/wave4_0013_rows.rs"]
mod wave4_0013_rows;
#[path = "migration_upgrade/wave4_case_rows.rs"]
mod wave4_case_rows;
#[path = "migration_upgrade/wave4_cases.rs"]
mod wave4_cases;
#[path = "migration_upgrade/wave4_fresh.rs"]
mod wave4_fresh;
#[path = "migration_upgrade/wave4_schema.rs"]
mod wave4_schema;
#[path = "migration_upgrade/wave4_support.rs"]
mod wave4_support;
#[path = "migration_upgrade/wave4_upgrade.rs"]
mod wave4_upgrade;
