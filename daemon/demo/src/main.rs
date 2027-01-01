//! `akort-demo serve`: the seeded demo daemon as a program, for captures. Development only.

use std::error::Error;
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use akort_daemon_runtime::daemon::SESSION_TOKEN_FILE;
use akort_demo::DemoHost;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;

const USAGE: &str = "usage: akort-demo serve --state-dir <folder> --listen <address:port>

Serves the Atlas demo scene at 10:50 of its day, with a clock that stands still.
The folder must be new, empty or from an earlier demo; the address must be on loopback.
Prints {\"endpoint\": .., \"token_file\": ..} as one line and runs until its standard input ends.";

fn main() -> ExitCode {
    let (state_dir, listen) = match parse(std::env::args().skip(1)) {
        Ok(parsed) => parsed,
        Err(problem) => {
            eprintln!("akort-demo: {problem}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match serve(state_dir, listen) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("akort-demo: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<(PathBuf, SocketAddr), String> {
    match args.next().as_deref() {
        Some("serve") => {}
        Some(other) => return Err(format!("unknown command {other}")),
        None => return Err("no command".to_owned()),
    }
    let (mut state_dir, mut listen) = (None, None);
    while let Some(name) = args.next() {
        let value = args.next().ok_or_else(|| format!("{name} needs a value"))?;
        match name.as_str() {
            "--state-dir" => state_dir = Some(PathBuf::from(value)),
            "--listen" => {
                let address = value.parse::<SocketAddr>();
                listen = Some(address.map_err(|error| format!("--listen {value}: {error}"))?);
            }
            _ => return Err(format!("unknown option {name}")),
        }
    }
    Ok((
        state_dir.ok_or("--state-dir is missing")?,
        listen.ok_or("--listen is missing")?,
    ))
}

fn serve(state_dir: PathBuf, listen: SocketAddr) -> Result<(), Box<dyn Error>> {
    let filter = EnvFilter::builder().with_default_directive(LevelFilter::WARN.into());
    tracing_subscriber::fmt()
        .with_env_filter(filter.from_env()?)
        .with_writer(std::io::stderr)
        .init();
    let host = DemoHost::open(&state_dir, listen)?;
    let line = serde_json::json!({
        "endpoint": host.endpoint,
        "token_file": host.daemon.state_dir().join(SESSION_TOKEN_FILE),
    });
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{line}")?;
    stdout.flush()?;
    std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink())?;
    host.stop();
    Ok(())
}
