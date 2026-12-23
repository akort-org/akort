// SPDX-License-Identifier: AGPL-3.0-only
//! Akort browser Native Messaging host: bridges the extension to `akortd` over local IPC only.

pub mod bridge;
pub mod cli;
pub mod ipc;
pub mod protocol;

pub use bridge::{BrowserDaemonClient, DaemonError, ToolCall, run_session};
pub use ipc::IpcBrowserClient;
