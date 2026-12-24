//! Maintenance passes of the supervisor crate.

pub use akort_daemon_supervisor::maintenance::{
    DEFAULT_MAINTENANCE_INTERVAL, MIN_MAINTENANCE_INTERVAL, boot_pass, run_maintenance,
    spawn_maintenance,
};
