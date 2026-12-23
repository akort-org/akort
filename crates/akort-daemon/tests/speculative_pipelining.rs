//! End-to-end acceptance of speculative stacked-branch pipelining: real repositories, real worktrees, public surface.
#![cfg(target_os = "linux")]

mod common;

#[path = "speculative_pipelining/baselines.rs"]
mod baselines;
#[path = "speculative_pipelining/contracts.rs"]
mod contracts;
#[path = "speculative_pipelining/durability.rs"]
mod durability;
#[path = "speculative_pipelining/forge.rs"]
mod forge;
#[path = "speculative_pipelining/landing.rs"]
mod landing;
#[path = "speculative_pipelining/launch.rs"]
mod launch;
#[path = "speculative_pipelining/legacy_prs.rs"]
mod legacy_prs;
#[path = "speculative_pipelining/mcp.rs"]
mod mcp;
#[path = "speculative_pipelining/merge_bases.rs"]
mod merge_bases;
#[path = "speculative_pipelining/overtaken.rs"]
mod overtaken;
#[path = "speculative_pipelining/reconcile.rs"]
mod reconcile;
#[path = "speculative_pipelining/refusals.rs"]
mod refusals;
#[path = "speculative_pipelining/repo.rs"]
mod repo;
#[path = "speculative_pipelining/roles.rs"]
mod roles;
#[path = "speculative_pipelining/rpc.rs"]
mod rpc;
#[path = "speculative_pipelining/support.rs"]
mod support;
