# Akort

**Orchestration-first coding agent platform** — a sovereign Rust daemon (`akortd`), a 120fps native [GPUI](https://www.gpui.rs/) desktop client, thin native mobile clients, and an optional zero-knowledge coordination server.

Website: [akort.dev](https://akort.dev)

---

## Core Architecture

- **Sovereign Rust Daemon (`crates/akort-daemon`)**: Single-writer SQLite WAL event store, durable receipts, outbox reconciliation, streaming `PlanVerifyLane`, airtight cross-family review & triage gates, and an authenticated owner Unix socket (`$STATE_DIR/akortd.sock`).
- **Role-Scoped Typed MCP Gateway (`akort.*`)**: 11 built-in roles (`root`, `sub_coordinator`, `lead`, `implementer`, `high_reasoning_implementer`, `fanout`, `researcher`, `reviewer`, `spec_reviewer`, `tester`, `watcher`) served over one shared Streamable-HTTP / UDS gateway (`$STATE_DIR/mcp.sock`) with deterministic `next_step` guidance, dual-cursor delta preambles, and zero force-fed documentation bloat.
- **OS Process & Network Containment**: Local workers run inside Linux `bwrap --unshare-user --unshare-pid --unshare-ipc --unshare-net` + seccomp-bpf + IP-pinned outbound `egress.sock` proxy (blocking host loopback, link-local, DNS rebinding, and host abstract Unix sockets).
- **Multiplexed Harness Pool & Fenced Hibernation**: Unified `RuntimeAdapter` trait across Claude Code CLI, Codex (`codex app-server`), OpenCode (`opencode serve`), Antigravity (`agy acp`), and in-process `Local /v1` OpenAI-compatible SSE endpoints, with fenced 75% → 65% RAM-watermark LRU hibernation and attempt-bound crash recovery.
- **Durable Scope & Atomic Project Docs**: SQLite `LeadScope` ledger (`akort.scope_manage`) plus git-tracked atomic Markdown docs under `.akort/docs/` indexed into SQLite FTS5 (`akort.docs`) with path-based commit staleness tracking.
- **Native 120fps GPUI Desktop (`crates/akort-gpui`, `apps/desktop`)**: OLED dark interface, Agent Tree & Plan DAG canvases, mid-thread Context Handoff, empirical ROI Usage cards, and 3-mode remote connection controls (Tailscale default, opt-in Akort Coordination Server, or explicit Direct Public IP).
- **Optional Zero-Knowledge Coordination Server (`apps/coordination-server`, `apps/coordination-portal`)**: Standalone self-hostable Rust `actix-web` ciphertext relay & push wakeup broker plus a `Vite + React` operator portal. Never sees plaintext code, prompts, paths, or credentials.

---

## Workspace Layout

| Path | Role |
| --- | --- |
| `proto/akort/v1/` | Canonical Protobuf wire contracts (`Mission`, `Tree`, `Plan`, `Pr`, `Routing`, `Environment`, `Search`, `EventStream`, `PeerMesh`, `Docs`) |
| `crates/akort-proto` | Generated Rust protobuf types and contract smoke tests |
| `crates/akort-daemon` | `akortd` daemon, SQLite migrations (`0001`–`0008`), MCP gateway, containment, harness pool, verification engine, docs index |
| `crates/akort-client` | Shared Rust client SDK, `AkortStore`, reconnect/rebase logic, and `ShadowBackend` parity harness |
| `crates/akort-gpui` | Native GPUI desktop UI library and views |
| `crates/akort-mobile-ffi` | UniFFI Rust bridge for iOS and Android thin clients |
| `crates/akort-evals` | Deterministic structural contract evals across all 11 roles |
| `apps/desktop` | Native GPUI desktop binary |
| `apps/mobile-ios` / `apps/mobile-android` | Thin SwiftUI / Jetpack Compose shells backed by `akort-mobile-ffi` |
| `apps/coordination-server` | Standalone Rust `actix-web` zero-knowledge relay & push wakeup broker |
| `apps/coordination-portal` | Standalone `Vite + React` operator dashboard for the coordination server |
| `apps/landing` | Public landing site and empirical delegation ROI calculator (`akort.dev`) |
| `docs/architecture/` | Full numbered architecture specifications (`00`–`08`) |

---

## Building & Testing

Akort targets Rust **1.100+** (edition 2024) and Node **22+**.

### Core Rust Workspace
```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

### Windows desktop with the local daemon

Build both native binaries from PowerShell with the MSVC build tools and `protoc` available.

```powershell
cargo build --locked -p akort-daemon -p akort-desktop
$state = Join-Path $env:LOCALAPPDATA 'Akort\state'
$workspace = Join-Path $env:LOCALAPPDATA 'Akort\workspace'
New-Item -ItemType Directory -Path $workspace -Force | Out-Null
& .\target\debug\akortd.exe --state-dir $state --listen 127.0.0.1:50051 --local-chat-workspace $workspace
```

Keep this daemon running. In a second PowerShell window, connect the desktop using its owner token file.

```powershell
$state = Join-Path $env:LOCALAPPDATA 'Akort\state'
.\scripts\Launch-AkortWindows.cmd .\target\debug\akort-desktop.exe $state
```

Open **Routing & Accounts → Local /v1**. Save the HTTP loopback address with its port (for example, `http://127.0.0.1:8000`) and the model ID served by your OpenAI-compatible endpoint. Open **New thread**, choose the **Local Chat** project and your model, open the thread without a draft, then send from the Coordinator composer. Configuration applies to new sessions. Existing running conversations keep their original endpoint. If the daemon loses a configured session and cannot verify the endpoint for replay, its transcript remains available and a new thread can start with the current configuration.

For an endpoint that requires authentication, provision `AKORT_LOCAL_V1_API_KEY` and `AKORT_LOCAL_V1_API_KEY_ENDPOINT` in the daemon environment before starting it. Set the endpoint reference to the exact saved origin and enable **Reference AKORT_LOCAL_V1_API_KEY** in the desktop. The desktop stores the reference choice and the daemon supplies the key only to the approved loopback endpoint.

The Windows daemon uses authenticated loopback TCP. Codex app-server, ACP FIFO hosts, and Claude's per-agent MCP socket transport currently require Unix. Windows worker containment remains fail-closed by default. To open the simulated demo explicitly, run `akort-desktop.exe --backend shadow`.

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

## License

Akort is licensed under the **GNU Affero General Public License v3.0 only (`AGPL-3.0-only`)**. See [LICENSE](LICENSE) for the full text.
