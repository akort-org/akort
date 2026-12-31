use std::time::Duration;

use super::ledger::SETTLE;
use super::*;

mod changes;
pub(in crate::resources) mod fakes;
mod permits;

use fakes::{GIB, Rig};
