// SPDX-License-Identifier: AGPL-3.0-only
//! Pre-ship live eval runner: `AKORT_EVALS_LIVE=1 cargo run -p akort-evals --bin live -- [--dry-run] [--case <name>] [--model <key>] [--cert v1-cert [--report <path>]]`.

use std::process::ExitCode;

use akort_evals::behavioral::BehavioralDriver;
use akort_evals::cli::{Backends, run};
use akort_evals::mcp_driver::{ClaudeMcpAgent, McpDriver};
use akort_evals::provider::{ClaudeCliProvider, Provider};
use akort_evals::red_first::{ClaudeRedFirst, RedFirstRunner};

struct LiveBackends;

fn claude_binary() -> String {
    std::env::var("AKORT_EVALS_CLAUDE_BIN").unwrap_or_else(|_| "claude".to_owned())
}

impl Backends for LiveBackends {
    fn provider(&self) -> Box<dyn Provider + '_> {
        Box::new(ClaudeCliProvider::new(claude_binary()))
    }

    fn driver(&self) -> Box<dyn BehavioralDriver + '_> {
        Box::new(McpDriver::new(ClaudeMcpAgent::new(claude_binary())))
    }

    fn red_first(&self) -> Box<dyn RedFirstRunner + '_> {
        Box::new(ClaudeRedFirst::new(claude_binary()))
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    ExitCode::from(run(&args, &|k| std::env::var(k).ok(), &LiveBackends, now))
}
