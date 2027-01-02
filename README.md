# Akort

**Orchestration-first coding agent platform** — a sovereign Rust daemon (`akortd`), a 120fps native [GPUI](https://www.gpui.rs/) desktop client, thin native mobile clients, and an optional zero-knowledge coordination server.

Website: [akort.dev](https://akort.dev)

---

## Core Architecture

- **Sovereign Rust Daemon (`daemon/`)**: Single-writer SQLite WAL event store, durable receipts, outbox reconciliation, streaming `PlanVerifyLane`, airtight cross-family review & triage gates, and an authenticated owner Unix socket (`$STATE_DIR/akortd.sock`).
- **Role-Scoped Typed MCP Gateway (`akort.*`)**: 11 built-in roles (`root`, `sub_coordinator`, `lead`, `implementer`, `high_reasoning_implementer`, `fanout`, `researcher`, `reviewer`, `spec_reviewer`, `tester`, `watcher`) served over one shared Streamable-HTTP / UDS gateway (`$STATE_DIR/mcp.sock`) with deterministic `next_step` guidance, dual-cursor delta preambles, and zero force-fed documentation bloat.
- **OS Process & Network Containment**: Local workers run inside Linux `bwrap --unshare-user --unshare-pid --unshare-ipc --unshare-net` + seccomp-bpf + IP-pinned outbound `egress.sock` proxy (blocking host loopback, link-local, DNS rebinding, and host abstract Unix sockets).
- **Multiplexed Harness Pool & Fenced Hibernation**: One `Provider` trait and one `RuntimeAdapter` trait across Claude Code CLI, Codex (`codex app-server`), OpenCode (`opencode serve`), Antigravity (`antigravity acp` or `agy acp`; Linux with bubblewrap only), and in-process `Local /v1` OpenAI-compatible SSE endpoints, with fenced 75% → 65% RAM-watermark LRU hibernation and attempt-bound crash recovery.
- **Durable Scope & Atomic Project Docs**: SQLite `LeadScope` ledger (`akort.scope_manage`) plus git-tracked atomic Markdown docs under `.akort/docs/` indexed into SQLite FTS5 (`akort.docs`) with path-based commit staleness tracking.
- **Native 120fps GPUI Desktop (`ui/`, `apps/desktop`)**: OLED dark interface (with Graphite, Midnight and Ember themes), Agent Tree & Plan DAG canvases, mid-thread Context Handoff, empirical ROI Usage cards, and 3-mode remote connection controls (Tailscale default, opt-in Akort Coordination Server, or explicit Direct Public IP).
- **Optional Zero-Knowledge Coordination Server (`apps/coordination-server`, `apps/coordination-portal`)**: Standalone self-hostable Rust `actix-web` ciphertext relay & push wakeup broker plus a `Vite + React` operator portal. Never sees plaintext code, prompts, paths, or credentials.

---

## Workspace Layout

| Path | Role |
| --- | --- |
| `proto/akort/v1/` | Canonical Protobuf wire contracts (`Mission`, `Tree`, `Plan`, `Pr`, `Routing`, `Environment`, `Search`, `EventStream`, `PeerMesh`, `Docs`) |
| `core/proto` | Generated Rust protobuf messages, descriptor, conversions and limits, plus the contract smoke tests |
| `core/rpc` | Generated tonic clients and servers for those messages |
| `core/{host-fs,accounts,chat-ux}` | Worktrees, workspace discovery and desktop state files / account names, identity and endpoints / mission titles and chat text rules |
| `core/design` | Design bundles, workspace capture and the bounded in-process `akort-design` engine, shared by the daemon and the desktop |
| `daemon/daemon` | `akortd` binary and the daemon integration tests |
| `daemon/kernel` / `daemon/containment` / `daemon/authz` | SQLite store and migrations, state and IPC / worker sandbox, processes and leases / service-layer authorization |
| `daemon/{routing,workspace,lanes,import,updater}` | Accounts and model policy, projects and docs index, git lanes and quarantine, session import, signed updates |
| `daemon/{mission,plan-engine,mesh,runtime,mcp}` | Mission rules, plan gates and lane verification, the peer mesh, the running daemon with gRPC, the MCP gateway |
| `daemon/harness` / `daemon/supervisor` | Agent sessions, dispatch, hibernation and the provider list / background workers: watchers, schedules, PR sync, plan verification |
| `providers/{types,core}` | Shared adapter data / the `Provider` and `RuntimeAdapter` traits, `ProviderRegistry` and session pool |
| `providers/{claude,codex,antigravity,opencode,local-v1}` | One crate per provider: its description, login rules and runtime ([how to add one](docs/architecture/00-workspace-and-seams.md#adding-a-provider)) |
| `client/client` | Client SDK facade over the three crates below, plus the backend parity tests |
| `client/core` | `AkortClient` trait, `AkortStore`, reconnect/rebase logic, device identity and pairing |
| `client/shadow` | `ShadowBackend`, the deterministic in-memory backend |
| `client/grpc` | gRPC, mesh and relay transports |
| `ui/kit` / `ui/session` | GPUI theme, layout and primitive components / the shared `DesktopSession` state |
| `ui/{design,settings,work,plan,chat,onboarding,docs}` | One GPUI view crate per desktop surface |
| `ui/gpui` | Native GPUI desktop shell and the facade over the other `ui/` crates |
| `client/mobile-ffi` | UniFFI Rust bridge for iOS and Android thin clients |
| `daemon/evals` | Deterministic structural contract evals across all 11 roles |
| `apps/desktop` | Native GPUI desktop binary |
| `apps/mobile-ios` / `apps/mobile-android` | Thin SwiftUI / Jetpack Compose shells backed by `akort-mobile-ffi` |
| `apps/coordination-server` | Standalone Rust `actix-web` zero-knowledge relay & push wakeup broker |
| `apps/coordination-portal` | Standalone `Vite + React` operator dashboard for the coordination server |
| `apps/landing` | Public landing site and empirical delegation ROI calculator (`akort.dev`) |
| `docs/architecture/` | Full numbered architecture specifications (`00`–`08`) |

---

## Installation

Download prebuilt `0.1.0` binaries from [akort.dev/#install](https://akort.dev/#install) or [GitHub Releases](https://github.com/akort-org/akort/releases) for Linux (`x86_64`/`aarch64`) and macOS (`arm64`/`x86_64`), plus browser extension packages (Chrome MV3 `.zip` and Firefox `.xpi`). Native Windows (`x86_64`) installers/binaries are coming soon (code-signed via SignPath Foundation); until then, build from source inside WSL2.

Akort works with the agent programs on your computer: Claude Code, Codex, OpenCode. Install the ones you want to use and sign in to them as usual. Claude Code must be 2.1.265 or newer and Codex 0.145.0 or newer; `claude --version` and `codex --version` show which ones you have.

**OpenCode must be 2.3.0 or newer.** Install it with `npm i -g @opencode/cli@latest`. The older npm package `opencode-ai` stays at 1.x, which Akort can't use, and updating it doesn't lead to 2.x. `opencode --version` shows which one you have.

Free Windows code signing provided by [SignPath.io](https://signpath.io/?utm_source=foundation&utm_medium=github&utm_campaign=akort), certificate by [SignPath Foundation](https://signpath.org/?utm_source=foundation&utm_medium=github&utm_campaign=akort).

---

## Building & Testing

Akort targets Rust **1.100+** (edition 2024) and Node **22+**.

### Core Rust Workspace
```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
scripts/test.sh
```
`scripts/test.sh` runs the tests in parallel with [cargo-nextest](https://nexte.st) and keeps their temp files in memory; `scripts/test.sh --help` lists its limits. `cargo test --workspace` runs the same tests, needs nothing installed and is much slower.

### Standalone Coordination Server (`apps/coordination-server`)
```bash
cd apps/coordination-server
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

### Coordination Portal & Landing Site
```bash
# Operator Portal
cd apps/coordination-portal && npm ci && npm run typecheck && npm test && npm run build

# Landing Site (akort.dev)
cd apps/landing && npm ci && npm run typecheck && npm test && npm run build
```

---

## Architecture Docs

Start with [docs/architecture/00-workspace-and-seams.md](docs/architecture/00-workspace-and-seams.md):

- [00 · Workspace & Seams](docs/architecture/00-workspace-and-seams.md)
- [01 · Proto Contracts](docs/architecture/01-proto-contracts.md)
- [02 · Backend Daemon](docs/architecture/02-backend-daemon.md)
- [03 · Client SDK & Shadow Seam](docs/architecture/03-client-sdk-and-shadow-seam.md)
- [04 · Frontend GPUI](docs/architecture/04-frontend-gpui.md)
- [05 · Mobile Apps](docs/architecture/05-mobile-apps.md)
- [06 · Landing Site](docs/architecture/06-landing-site.md)
- [07 · Agent Tooling, MCP Gateway & Verification Gates](docs/architecture/07-agent-tooling-and-mcp.md)
- [08 · Coordination Server & Sovereign Mesh](docs/architecture/08-coordination-server-and-mesh.md)
- [09 · Wave 4 Runtime Completions, Strict Model Governance, Unified Account Pools & Zero-Disruption Updates](docs/architecture/09-wave4-runtime-updater-and-integrations.md)

---

## Contributing & Security

- See [CONTRIBUTING.md](CONTRIBUTING.md) for development guidelines and verification gates.
- See [SECURITY.md](SECURITY.md) for vulnerability reporting and security boundaries.

## Code Signing Policy

Free code signing provided by [SignPath.io](https://signpath.io/?utm_source=foundation&utm_medium=github&utm_campaign=akort), certificate by [SignPath Foundation](https://signpath.org/?utm_source=foundation&utm_medium=github&utm_campaign=akort).

### Team Roles

- **Committers and reviewers**: Akort core maintainers in [`akort-org`](https://github.com/akort-org)
- **Approvers**: Akort core maintainers in [`akort-org`](https://github.com/akort-org)

### Privacy Policy

Akort is local-first and collects no off-device telemetry, analytics, or personal user data (local usage/ROI records stay strictly in your on-device SQLite state directory). Network requests go only to external AI providers you configure, an opt-in self-hosted coordination server, or signed release update checks (on demand or on a background schedule when enabled). See [PRIVACY.md](PRIVACY.md) for the full privacy policy.

## License

Akort is licensed under the **GNU Affero General Public License v3.0 only (`AGPL-3.0-only`)**. See [LICENSE](LICENSE) for the full text.
