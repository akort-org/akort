//! The verify worker, beside the lane verification of the plan-engine crate.

mod evaluate;
mod recover;
mod run_command;
mod snapshot;
mod spool;

#[doc(hidden)]
pub mod worker;

pub(crate) use akort_daemon_plan_engine::plan_engine::verify::*;
pub(crate) use worker::sweep_orphans;
#[cfg(test)]
pub(crate) use worker::{AttemptOutcome, StopAt, run_one};
