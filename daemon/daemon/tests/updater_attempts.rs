// SPDX-License-Identifier: AGPL-3.0-only
//! Background downloads that fail, are cancelled, replaced or overtaken: each attempt ends at most once, on its own.

#[path = "support/updater_host.rs"]
mod updater_host;

#[path = "updater_attempts/cancel.rs"]
mod cancel;
#[path = "updater_attempts/files.rs"]
mod files;
#[path = "updater_attempts/install.rs"]
mod install;
#[path = "updater_attempts/left_behind.rs"]
mod left_behind;
#[path = "updater_attempts/open_cancel.rs"]
mod open_cancel;
#[path = "updater_attempts/owners.rs"]
mod owners;
#[path = "updater_attempts/slot.rs"]
mod slot;
