//! Job admission rules, job folder and systemd scope runner; all but the rule needs Linux.

pub mod config;
pub mod job;
pub mod rule;

#[cfg(target_os = "linux")]
mod cgroup;
#[cfg(target_os = "linux")]
pub mod folder;
#[cfg(target_os = "linux")]
pub mod memory;
#[cfg(target_os = "linux")]
pub mod scope;

#[cfg(all(test, target_os = "linux"))]
mod budget;
#[cfg(all(test, target_os = "linux"))]
mod testing;
