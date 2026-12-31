//! Work pages: plan, details, projects, pull requests, schedules, design inspector and Tree.

mod akdesign_inspector;
mod design_inspector;
mod details_live_data;
mod details_live_lane_missions;
mod details_live_ownership_contracts;
mod details_live_rows;
mod details_live_stages_watcher;
pub(crate) mod details_support;
mod live_data_parity;
mod plan_design_gates;
mod plan_pipelining;
pub(crate) mod plan_pipelining_support;
mod project_edge_cases;
mod project_management;
mod projects_prs;
mod schedules;
pub(crate) mod schedules_support;
mod schedules_ux;
mod tree;
