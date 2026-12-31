// SPDX-License-Identifier: AGPL-3.0-only
//! Integration tests for signed release manifest verification, resumable artifact staging,
//! post-commit intent dispatch, signed desktop handoff claims, and Owner-only `UpdateService` controls.

#[path = "updater_stage/activation.rs"]
mod activation;
#[path = "updater_stage/checks.rs"]
mod checks;
#[path = "updater_stage/commands.rs"]
mod commands;
#[path = "updater_stage/desktop_claim.rs"]
mod desktop_claim;
#[path = "updater_stage/desktop_receipts.rs"]
mod desktop_receipts;
#[path = "updater_stage/downloads.rs"]
mod downloads;
#[path = "updater_stage/support.rs"]
mod support;
