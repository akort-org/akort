//! The pipelining command, beside the plan modules of the plan-engine crate.

pub mod pipelining;

pub(crate) use crate::bound::adopt_evidence::collect_adopt_evidence;
pub(crate) use akort_daemon_plan_engine::plan_engine::*;
