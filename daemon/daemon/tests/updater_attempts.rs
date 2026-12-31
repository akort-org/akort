// SPDX-License-Identifier: AGPL-3.0-only
//! Background downloads that fail, are cancelled, replaced or overtaken: each attempt ends at most once, on its own.

#[path = "support/updater_host.rs"]
mod updater_host;

#[path = "updater_attempts/slot.rs"]
mod slot;
