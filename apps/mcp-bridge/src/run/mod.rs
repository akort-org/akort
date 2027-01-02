//! `akort-run`: runs a heavy command once there is a place and memory for it. All decisions are akort-jobs' own.

mod args;
mod launch;
mod list;
mod say;
mod signals;

pub(crate) use launch::main;
