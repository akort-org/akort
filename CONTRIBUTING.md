# Contributing to Akort

Thank you for your interest in contributing to Akort!

## Development Principles

- **Fix root causes, not symptoms:** When a bug points to a broken invariant or duplicated boundary, fix the underlying model instead of bolting on point patches.
- **Contracts first:** Wire changes belong in `proto/akort/v1/` so `akort-daemon`, `akort-client`, `akort-gpui`, and `akort-mobile-ffi` stay in lockstep.
- **Append-only migrations:** From 0.1.0 on, never edit a shipped SQLite migration in `daemon/kernel/migrations/`. Append a new numbered file (`0002_…`): the daemon refuses a database whose recorded checksum differs.
- **Zero `unsafe` in workspace Rust:** `#![forbid(unsafe_code)]` is enforced at the workspace level.
- **Keep PRs focused:** One problem or feature per pull request with regression tests that fail before the fix and pass after.

## Required Checks Before Opening a PR

### Core Rust workspace
```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
scripts/test.sh
```
`scripts/test.sh` needs `cargo install --locked cargo-nextest --version 0.9.146`. Pass it nextest arguments to run some of the tests, such as `scripts/test.sh -E 'test(coord_tunnel)'`. `cargo test --workspace` runs the same tests, needs nothing installed and is much slower.

Declare every dependency in `[workspace.dependencies]` of the root `Cargo.toml` and use `workspace = true` in the crates; `scripts/check_workspace_deps.py` enforces this in CI and in `scripts/test.sh`.

The same script checks the layers. Every crate names its layer in its own `Cargo.toml`, and `LAYERS` in the script says what each layer may use (0 is a program, which wires the others). Only normal dependencies count, not those for tests and build scripts.
```toml
[package.metadata.akort]
layer = 4
layer-exceptions.akort-provider-types = "why this crate still needs a dependency its layer forbids"
tonic-exception = "why this crate still uses tonic; only doors (7), akort-rpc and akort-client-grpc may"
```
Do not add an exception for new code: move the code to the layer that may do it. An exception that is no longer needed fails the check, so delete it with the dependency.

### Standalone Coordination Server (`apps/coordination-server`)
```bash
cd apps/coordination-server
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

### TypeScript apps (`apps/coordination-portal`, `apps/landing`)
```bash
npm run typecheck && npm test && npm run build
```

## Architecture & Design Docs

Please read the relevant specification under `docs/architecture/` before changing daemon state machines, MCP tooling, containment, or E2EE mesh protocols.

## License

By contributing to Akort, you agree that your contributions will be licensed under the **GNU Affero General Public License v3.0 only (`AGPL-3.0-only`)** (see [LICENSE](LICENSE)).
