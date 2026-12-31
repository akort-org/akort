//! Project memory limits on a real systemd user manager and kernel. Without them a test prints a skip line, or fails
//! with `AKORT_REQUIRE_CGROUPS=1`. What fakes can show is tested in `akort-daemon-containment` and the verify worker.

mod daemon;
mod launches;
mod limits;
mod neighbours;
mod proofs;
mod rig;
mod slices;
mod worker;
