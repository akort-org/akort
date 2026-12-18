// SPDX-License-Identifier: AGPL-3.0-only

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use akort_browser_host::cli::parse_args;
use akort_browser_host::ipc::{
    BRIDGE_TOKEN_FILE_ENV, IpcBrowserClient, default_endpoint, parse_endpoint, resolve_state_dir,
    resolve_token_path,
};
use akort_browser_host::run_session;

fn fail(message: impl std::fmt::Display) -> ExitCode {
    eprintln!("akort-browser-host: {message}");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => return fail(message),
    };
    if args.version {
        println!("akort-browser-host {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let state_dir = args
        .state_dir
        .unwrap_or_else(|| resolve_state_dir(|key| std::env::var(key).ok()));
    let endpoint = match args.endpoint.as_deref() {
        Some(raw) => parse_endpoint(raw),
        None => default_endpoint(&state_dir),
    };
    let client = endpoint.and_then(|endpoint| {
        let token_path = resolve_token_path(
            args.bridge_token_file,
            std::env::var(BRIDGE_TOKEN_FILE_ENV).ok(),
            &state_dir,
        )?;
        IpcBrowserClient::new(&endpoint, token_path)
    });
    let client = match client {
        Ok(client) => Arc::new(client),
        Err(error) => return fail(error),
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return fail(format_args!("cannot start runtime: {error}")),
    };
    runtime.block_on(run_session(client, tokio::io::stdin(), tokio::io::stdout()));
    // A fatal close leaves the blocking stdin reader parked; don't wait on it.
    runtime.shutdown_timeout(Duration::from_millis(100));
    ExitCode::SUCCESS
}
