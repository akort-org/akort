//! One program with two names: called as `akort-run` it queues a heavy command, otherwise it is the bridge.

use std::path::Path;
use std::process::ExitCode;

#[path = "main.rs"]
mod bridge;
#[cfg(target_os = "linux")]
mod run;
#[cfg(not(target_os = "linux"))]
mod run {
    pub(crate) fn main() -> std::process::ExitCode {
        eprintln!("akort-run: NOT RUN, missing here: Linux with a systemd user session");
        std::process::ExitCode::from(125)
    }
}

fn main() -> ExitCode {
    let name = std::env::args_os().next().unwrap_or_default();
    if Path::new(&name).file_stem() == Some("akort-run".as_ref()) {
        run::main()
    } else {
        bridge::main()
    }
}
