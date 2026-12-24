# 00 · Workspace and seams

**Target for review.** Akort is one Rust workspace with a replaceable client transport. In Atlas → Live courier tracking, Map view loses its provider connection while a sibling finishes on Studio. Desktop and phone must see the same child result, the same account pin and exactly one wave wake. Closing either client has no effect on execution. This scenario is the acceptance boundary for all four layers.

[Wire contracts](01-proto-contracts.md) own names and compatibility. [Daemon](02-backend-daemon.md) owns transactions and policy. [Client and Shadow](03-client-sdk-and-shadow-seam.md) owns the reducer, fixture and executable parity specification. [GPUI](04-frontend-gpui.md), [native mobile](05-mobile-apps.md) and [landing](06-landing-site.md) define the consuming surfaces. [Agent tooling and MCP](07-agent-tooling-and-mcp.md) and [Coordination server and mesh](08-coordination-server-and-mesh.md) specify model-facing tooling, verification gates, remote lane dispatch and opt-in mesh peering. These are requirements for implementation after spec review. No runtime or tests are implied by this document.

## Workspace contract

Use one `Cargo.toml` with resolver 3, inherited edition `2024`, workspace dependencies and a checked-in `Cargo.lock`. Pin `rust-toolchain.toml` to `1.100.1`. Official GPUI uses `trim_prefix` and requires Rust 1.100+. On this host the crew/mbx wrapper ignores the file. Prefix **every** Cargo command with `RUSTUP_TOOLCHAIN=1.100.1`. Use `protoc 36.1` for generation.

| Path | Public boundary and allowed local dependencies |
| --- | --- |
| `proto/akort/v1/` | `common.proto` plus `mission.proto`, `tree.proto`, `plan.proto`, `pr.proto`, `routing.proto`, `environment.proto`, `search.proto`, `events.proto`. One package, `akort.v1`. |
| `core/proto` | `build.rs` compiles the nine inputs into OUT_DIR. `src/lib.rs` exports `v1`, descriptors, checked ID/time conversions and generated tonic stubs. No persistence, policy, hand-maintained DTOs or UI. |
| `daemon/kernel` | SQLite store, writer and `migrations/`, projected state, local IPC, clock, transcripts and telemetry rows, and the mesh connection registry. Depends on akort-proto. |
| `daemon/containment` | Worker sandbox, egress proxy, process identity, leases and cgroup scopes. Depends on akort-proto and daemon/kernel. |
| `daemon/authz` | Service-layer authorization, read scopes, agent tokens and the MCP server config types. Depends on akort-proto and daemon/kernel. |
| `daemon/updater` | Signed update manifest, staging, activation and rollback. Depends on akort-proto and daemon/kernel. |
| `daemon/routing` | Account pool, model governance and credential import. Depends on akort-proto and daemon/{kernel,containment,authz}. |
| `daemon/lanes` | Lane processes, contained git, bundles, quarantine, worktree pool and the credential vault. Depends on akort-proto, akort-mesh and daemon/{kernel,containment}. |
| `providers/types` | Plain adapter data: descriptors, launch specs and launch environment. Depends on akort-proto and daemon/{kernel,containment,authz}. |
| `providers/core` | `akort-providers`: the `RuntimeAdapter` trait, session pool, shared host and shim launch. Depends on providers/types, akort-proto, akort-shim and daemon/{kernel,containment,authz}. |
| `providers/claude` | Claude Code adapter. Depends on providers/core, akort-shim and daemon/{kernel,containment,authz,routing}. |
| `providers/codex` | Codex adapter. Depends on providers/core and daemon/{kernel,containment,authz,routing}. |
| `providers/antigravity`, `providers/local-v1` | Antigravity ACP and Local /v1 adapters. Each depends on providers/core and daemon/{kernel,containment}. |
| `providers/opencode` | OpenCode adapter. Depends on providers/core and daemon/{kernel,containment,authz}. |
| `daemon/workspace` | Projects, project docs index, artifacts and the design engine. Depends on akort-proto, providers/types and daemon/{kernel,containment,authz}. |
| `daemon/import` | Import of existing repos and sessions. Depends on akort-proto and daemon/{kernel,authz,workspace}. |
| `daemon/mission` | Mission, scheduler, handoff, session-handle and scheduled-task decisions. Depends on akort-proto, akort-mesh, providers/types and daemon/{kernel,containment,authz,routing,workspace}. |
| `daemon/plan-engine` | Plan gates, scope, commit DAG, lane verification and PR sync decisions. Depends on akort-proto and daemon/{kernel,containment,authz,routing,lanes,workspace,mission}. |
| `daemon/runtime` | `AkortDaemon`, its command table and reads, the tonic server, event streams, the mesh host and the Atlas fixture. Depends on akort-proto, akort-mesh and every daemon crate above. |
| `daemon/mcp` | MCP gateway, tool catalog, preamble and external server pool. Depends on akort-proto, providers/types and daemon/{kernel,containment,authz,workspace,mission,plan-engine,runtime}. |
| `daemon/supervisor` | Adapter registry, dispatch runner, hibernation, outage recovery and the background workers. Depends on akort-proto, all `providers/` crates and every daemon crate above except daemon/lanes and daemon/import. |
| `daemon/daemon` | Facade: `src/lib.rs` re-exports the public API of the crates above item by item. `src/bin/akortd.rs` owns boot and shutdown. Holds the integration tests. Depends on akort-proto, akort-mesh, akort-shim, providers/core and every daemon crate above. Adapter logs use the targets `akort_provider*`, so `RUST_LOG=akort_daemon=debug,akort_provider=debug` covers the daemon and its adapters. |
| `daemon/evals` | Model-facing evals. Depends on daemon/daemon alone. |
| `client/core` | The `AkortClient` trait, `Command`, the `AkortStore` reducer, sync, outbox, device identity and pure pairing. Depends on akort-proto and akort-mesh. No transport. |
| `client/shadow` | `ShadowBackend`, the deterministic in-memory backend and its Atlas fixture. Depends on client/core, akort-proto and akort-mesh. |
| `client/grpc` | `GrpcTransport`, mesh and relay dialing, `connect` and `BackendMode`. Depends on client/core, client/shadow, akort-proto and akort-mesh. |
| `client/client` | Facade: `src/lib.rs` re-exports the public API of the three crates above and `v1`, and holds the backend parity tests. Consumers depend on this crate alone. No daemon linkage in shipped clients. |
| `ui/kit` | Theme, assets, layout, text input, shortcuts and primitive components. Depends on akort-proto. No session or store. |
| `ui/session` | `DesktopSession` observes the store and owns drafts, navigation and the window registry. Depends on client/client and ui/kit. |
| `ui/design`, `ui/settings`, `ui/work`, `ui/plan`, `ui/chat`, `ui/onboarding`, `ui/docs` | One view crate per surface, above client/client, ui/kit and ui/session. Plan and chat also use design, onboarding uses settings, docs uses chat. No other edges between them. |
| `ui/gpui` | Shell, sidebar, home, overlays and pop-out windows, and the facade that re-exports the crates above. Depends on all of them. `apps/desktop` uses this crate and client/client. |
| `apps/desktop` | `akort-desktop` composes the store and GPUI library once. Accept `--backend shadow\|grpc://...`, `--mode guided\|dense`, `--size WxH`, `--view <name>` and `--screenshot <path>`. |
| `client/mobile-ffi` | UniFFI facade owns a client/store handle, projects bounded records, accepts typed actions and cancels subscriptions on release. No second scheduler or reducer. |
| `apps/mobile-ios`, `apps/mobile-android` | SwiftUI and Jetpack Compose M3 respectively consume that bridge. Native build roots sit outside Cargo members. |
| `apps/landing` | Independent Vite + React/TS OLED site for akort.dev. No daemon transport, provider sessions or access to client data. |

Central dependency versions are `tonic = "0.14.10"`, `tonic-prost = "0.14.10"`, `tonic-prost-build = "0.14.10"` (build only), `prost = "0.14.6"`, `prost-types = "0.14.6"`, `tokio = "1.54"`, `tokio-stream = "0.1"`, `rusqlite = { version = "0.44", features = ["bundled"] }`, `serde`, `serde_json`, `thiserror`, `tracing`, `uuid` with v7, `chrono` and `parking_lot = "0.12"`. Resolve the specified patches in the lockfile. Use official `gpui = "0.3.0"` and `gpui_platform = { version = "0.3.0", features = ["wayland", "x11"] }` on Linux. Exclude `gpui-component` because it brings an incompatible fork. `uniffi = "0.33.0"` uses proc macros. Cargo tests require no external binding CLI.

## One execution path

1. Desktop, iOS and Android submit a target, operation, `client_request_id` and target revision. Composer, card, inspector, Settings, ⌘K, shortcuts and accessibility actions share command availability. Agents and Root watchers use the same authorized service methods. Layout, Guided/Dense, drafts, back stack and translations stay device-local. Wire reason codes and quantities let each surface localize labels and pluralize blockers.
2. `BackendMode::{Shadow, Grpc { endpoint }}` selects one `Arc<dyn AkortClient>` at construction. Each unary method takes the generated request and asynchronously returns the generated response. `sync_events` exchanges streams of `ClientFrame` and `ServerFrame`. Only `GrpcTransport` knows tonic. Shadow runs the same commands against in-memory state. No view knows which implementation it received.
3. Serve `MissionService`, `TreeService`, `PlanService`, `PrService`, `RoutingService`, `EnvironmentService`, `SearchService` and `EventStreamService.SyncEvents` (bidirectional). The daemon validates actor, owner epoch, capability, revision and gates. Serialize one host writer, order affected keys by mission → node → path → resource → account, commit projection + event + receipt + outbox together in SQLite WAL, then notify and perform external work. No await under a lock or SQL transaction.
4. Reconcile by request ID before retry. Accepted means durable intent. Completion requires evidence. Persist tool outcomes, checkpoints, child completions and barrier wake keys across sleep and restart. An ambiguous external outcome holds for reconciliation. Never replay a committed tool, turn, merge or wake. Client snapshots advance atomically with their applied cursors.
5. Each sovereign `Environment` controls its own credentials, storage, slots, leases and process identities. Rotating OAuth refresh tokens stay strictly host-pinned; the sole cross-daemon exception is explicit per-peer, per-account opt-in E2EE sharing of static API keys and Single-Owner Refresh short-lived access-token leases specified in [08](08-coordination-server-and-mesh.md#opt-in-e2ee-credential-sharing-single-owner-refresh). Append-only SQLite migrations follow the unified sequence `0001`–`0004` (shipped), `0005` ([07](07-agent-tooling-and-mcp.md)), `0006` ([08](08-coordination-server-and-mesh.md)) and `0007` (reserved for ROI telemetry). Local, LAN, Tailscale, SSH and self-hosted relay routes address that identity. No machine-count limit, hosted login, Clerk or mandatory relay. Fence a handoff before changing ownership. A detached host stays stale until reconciled. Pause Tree waits for every participating machine, Resume Tree validates pins and reacquires leases once. A disconnected client cannot cancel a job.

## Scale and domain invariants

All collections, including nested relationships, use `PageRequest { page_size, page_token }` and `PageInfo { next_page_token, has_more, total_count_hint }`. Bound bytes and rows per page and stream frame. Index transcripts, waves, subtree slices, folded milestones, DAG nodes, edges, findings, harnesses, models, pools, accounts, environments and ⌘K hits. Represent large evidence by reference. Limits govern a transfer, never the total cardinality. Keep live projections O(live), retain historical evidence separately and evict distant client windows. Atomic `plan_compact` replaces verified interiors with a boundary and evidence pointer. Preserve blockers and range reads.

The only agent states are Running, Waiting, NeedsYou, Queued, Done, Failed and Stopped. `ReconnectingOverlay` decorates Running, Waiting or Queued. Count unique agents including Root once. Count unresolved owner requests separately. Required stages, Root todos, review verdicts, queue holds, pause and wave generation are independent. A waiting parent cannot finish across an armed barrier.

Plan kinds are `seam`, `lane`, `build`, `review`, `decision` and `hotfix`. Compare `node.revision` per write, never a whole-plan expectedRevision. Structural approval pins the affected structural revision and review generation. File locks are atomic across canonical paths. Runtime leases cover `compile`, `cargo-build` and `gpu` per machine. `ReviewSubmit(follow_ups[])` materializes `correctness_edge`, `test_gap`, `invariant` and `cleanup` with SHA and evidence. Both `MarkDone` and `LandLane` reject `untriaged` until attributed `fix_now`, `bound_lane`, `deferred` or `hotfix_spawned`. Enforce resulting prerequisites, policy, checks and exact head independently. A stale head requires a fresh review. Retry only the unfinished landing stage.

## Recovery and routing contract

Harness, model, pool and account keys are strings. Claude, Antigravity, OpenCode and Codex are the four launch adapters. Each must pass the same capability, queue, session, error and ownership tests. Local /v1 discovers models on its host. Custom ACP requires handshake and permission review. Registry presence alone grants no capability.

| ErrorClass | Required reaction |
| --- | --- |
| `ERROR_CLASS_TRANSIENT_NETWORK` | Reconnecting, same pin and session, jittered retries and zero model tokens for recovery probes. |
| `ERROR_CLASS_PROVIDER_OUTAGE` | Same overlay and pin for 5xx or overload. Honor retry hints. Only sustained outage can open the configured rollover gate. |
| `ERROR_CLASS_MICRO_RATE_LIMIT` | Burst 429 retains the pin. Honor `retry_after_ms` and apply AIMD only to new launches on this account. |
| `ERROR_CLASS_MACRO_QUOTA_EXHAUSTED` | Confirmed five-hour or weekly exhaustion cools until `resets_at`. Immediately seek Tier 1, then eligible Tier 2. |
| `ERROR_CLASS_SESSION_LOST` | Reopen and reattach from a safe WAL checkpoint, preserving committed results. |
| `ERROR_CLASS_FATAL_CONFIG` | Actionable route failure. Only this class permits “not accepted”. |

No transient [failed] hand-up, todo churn, new Needs you item or consumed wake. The supervisor probes host, provider and account with jitter and wakes immediately on OS interface-up or reset. Green restores eligible interrupted turns to Running and drains queued child completions automatically. Waiting barriers and intentional holds survive. For paused leads show **Connection restored · N leads paused — [Resume all]** without stealing focus. A user pause requires explicit resume.

`FallbackPolicy` selects a paged `FallbackChain` of ordered `FallbackEntry` records with `FallbackTrigger` rules per role, mission or harness pool. Resolve mission override first, then role, then pool. Tier 1 keeps one sticky account per subagent until confirmed macro exhaustion or configured sustained outage. Tier 2 can move across models and harnesses after reconciliation. Support `on_macro_quota`, `on_provider_outage_after_secs`, `on_model_error` and `on_offline_use_local`. Example order is Claude Opus [Team] → Codex GPT-5 [North] → Antigravity Neon [Main] → Local /v1 Qwen4-35B-A3B [Studio GPU]. `FailbackPolicy` defaults to `FAILBACK_NEW_AGENTS_IMMEDIATELY` on the primary green edge, preserving active pins. `FAILBACK_NEXT_TURN` waits for a boundary. `FAILBACK_MANUAL` requires an explicit switch.

## Acceptance and substitution

The shared [fixture and parity test](03-client-sdk-and-shadow-seam.md) must include Atlas / Live courier tracking (126 agents), Search ranking, Address import, Beacon / Usage export, PRs #248, #193, #251 and #92, 17 harnesses with the launch four, Custom ACP and Local /v1 (vLLM · Studio) Qwen4-35B-A3B, Codex Atlas North/Team/Studio, the 10:42 rollover, two untriaged follow-ups and interactive Reconnecting → outage → fallback → failback.

| Five-minute swap with prebuilt binaries | Acceptance |
| --- | --- |
| 1. Run `akort-desktop --backend shadow` | Open Atlas and observe the triage gate. |
| 2. Start `akortd --listen 127.0.0.1:50051 --state-dir "$AKORT_TEST_DIR"` with AKORT_TEST_DIR set to an isolated test directory | The parity harness provides equivalent fixture data. Ordinary live stores show their own data. |
| 3. Relaunch the same binary with `--backend grpc://127.0.0.1:50051` | Only the constructor changes. No state migration, edit, rebuild or silent switch on failure. |
| 4. Run `RUSTUP_TOOLCHAIN=1.100.1 cargo test -p akort-client --test seam_parity` | Same reducer, real loopback tonic server, equivalent observations and receipts. Restore `--backend shadow` to reverse. |

Most integration tests of a package share a few programs, because each program is linked on its own. A program is a folder `tests/<suite>/` whose `main.rs` names each file as a module; a file that `main.rs` does not name never runs. Run one file with `cargo test -p <package> --test <suite> <file>::`. A test that needs a process of its own stays a file directly in `tests/`.

| Package | Suites | Programs of their own |
| --- | --- | --- |
| `akort-gpui` | `settings`, `chat`, `shell`, `work` | `design_token_parity` |
| `akort-client` | `state`, `threads` | `seam_parity`, `request_residency` |
| `akort-proto` | `contracts` | |
| `akort-mobile-ffi` | `ffi` | |
| `akort-daemon` | `plans`, `hibernation`, `turns`, `accounts`, `missions`, `rpc`, `processes` | `contained_fd_hygiene`, `local_worker_owner_channel_denied`, `verify_streaming`, `cross_read_adopt_design`, `updater_rollback`, `updater_stage`, `import_and_pr_sync`, `migration_upgrade`, `provider_adapters_e2e`, `review_and_plan_gates`, `speculative_pipelining`, `bundle_security_containment`, `remote_build_offload`, `remote_lane_bundle`, `orphan_git_runs`, `mesh_auth_and_e2ee`, `credential_single_owner`, `coordination_e2ee_wire` |
| `akort-evals` | `evals` | |

Review the wire and store signatures together before implementation. Check generated descriptors first, then independently exercise daemon durability, store replay, transport mapping and Shadow behavior before joining at parity. Reject any UI-only gate, provider enum, unbounded collection, duplicate effect or client-specific policy.
