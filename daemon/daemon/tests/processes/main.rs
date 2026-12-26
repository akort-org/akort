#[path = "../common/mod.rs"]
mod common;

mod akort_design_bridge;
mod akort_design_bridge_security;
mod akort_design_mcp;
mod akort_design_mcp_containment;
mod browser_extension_bridge;
mod contained_lane_launch;
mod containment_exec;
mod local_ipc;
mod mcp_gateway;
mod pipelining_shutdown;
mod platform_compat;
#[cfg(unix)]
mod route_endpoint;
mod sandbox_bwrap_e2e;
mod shim_restart_e2e;
mod tray;
