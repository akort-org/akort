//! Tests of the storage internals, grouped by subject.

use std::path::PathBuf;
use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::event::Change;
use chrono::Utc;
use rusqlite::{Connection, params};
use tokio::sync::{Notify, oneshot};

use super::meta::*;
use super::migrations::*;
use super::store::*;
use super::tx::*;
use super::writer::*;
use super::*;
use crate::error::DaemonError;
use crate::state::DaemonState;

mod account_fences;
mod account_rows;
mod bindings;
mod body_codec;
mod caps;
mod event_reads;
mod event_usage;
mod grants;
mod guardrail_rows;
mod interlock;
mod internal_rows;
mod model_approval;
mod raw_rows;
mod readers;
mod receipts;
mod refusals;
mod repo_roots;
mod rowids;
mod savepoints;
mod snapshot_keys;
mod transcript_rows;
mod update_resume;
mod wal;
mod wave4_history;
mod wave4_rows;
mod writer_failure;
mod writer_panic;
