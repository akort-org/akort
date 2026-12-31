use std::time::Duration;

use super::ledger::SETTLE;
use super::*;

mod changes;
pub(in crate::resources) mod fakes;
mod permits;
mod stops;

use fakes::{GIB, Rig};
