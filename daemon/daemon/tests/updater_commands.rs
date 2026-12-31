//! Update commands on a real host: the status signal, and an Install and a download that meet.

#[path = "updater_commands/install.rs"]
mod install;
#[path = "updater_commands/signal.rs"]
mod signal;
#[path = "updater_commands/starting.rs"]
mod starting;
#[path = "support/updater_host.rs"]
mod updater_host;
