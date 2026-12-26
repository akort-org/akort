// SPDX-License-Identifier: AGPL-3.0-only
//! A real akortd on an empty state dir, driven only over its public gRPC API.
#![cfg(unix)]

#[path = "real_daemon_e2e/accounts.rs"]
mod accounts;
#[path = "real_daemon_e2e/api.rs"]
mod api;
#[path = "real_daemon_e2e/cli.rs"]
mod cli;
#[path = "real_daemon_e2e/harness.rs"]
mod harness;
#[path = "real_daemon_e2e/mock.rs"]
mod mock;
#[path = "real_daemon_e2e/restart.rs"]
mod restart;
