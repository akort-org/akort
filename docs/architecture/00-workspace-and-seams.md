# 00 · Workspace and seams

**Target for review.** Akort is one Rust workspace with a replaceable client transport. In Atlas → Live courier tracking, Map view loses its provider connection while a sibling finishes on Studio. Desktop and phone must see the same child result, the same account pin and exactly one wave wake. Closing either client has no effect on execution. This scenario is the acceptance boundary for all four layers.

[Wire contracts](01-proto-contracts.md) own names and compatibility. [Daemon](02-backend-daemon.md) owns transactions and policy. [Client and Shadow](03-client-sdk-and-shadow-seam.md) owns the reducer, fixture and executable parity specification. [GPUI](04-frontend-gpui.md), [native mobile](05-mobile-apps.md) and [landing](06-landing-site.md) define the consuming surfaces. [Agent tooling and MCP](07-agent-tooling-and-mcp.md) and [Coordination server and mesh](08-coordination-server-and-mesh.md) specify model-facing tooling, verification gates, remote lane dispatch and opt-in mesh peering. These are requirements for implementation after spec review. No runtime or tests are implied by this document.

## Workspace contract

Use one `Cargo.toml` with resolver 3, inherited edition `2024`, workspace dependencies and a checked-in `Cargo.lock`. Pin `rust-toolchain.toml` to `1.100.1`. Official GPUI uses `trim_prefix` and requires Rust 1.100+. On this host the crew/mbx wrapper ignores the file. Prefix **every** Cargo command with `RUSTUP_TOOLCHAIN=1.100.1`. Use `protoc 36.1` for generation.

| Path | Public boundary and allowed local dependencies |
| --- | --- |
| `proto/akort/v1/` | The 17 files listed in `core/proto/protos.rs`: `common.proto`, one file per domain and `events.proto`. One package, `akort.v1`. |
| `core/proto` | `build.rs` compiles the 17 inputs listed in `protos.rs` into OUT_DIR with prost-build. `src/lib.rs` exports the `v1` messages, the descriptor, checked ID/time conversions, limits and citation checks. No tonic stubs, persistence, policy, hand-maintained DTOs or UI. |
| `core/rpc` | `akort-rpc`: the generated tonic clients and servers under `v1`. `build.rs` reads the same `core/proto/protos.rs` and takes every message from akort-proto. Depends on akort-proto. |
| `core/host-fs` | `akort-host-fs`: git worktrees, workspace discovery and the desktop state files. Depends on akort-proto. |
| `core/accounts` | `akort-accounts`: account names and slugs, upstream identity keys, account health, endpoint addresses, the one name of each provider (`provider_name`) and the default model rank. Depends on akort-proto. |
| `core/import-format` | `akort-import-format`: what every import source gives (folders, chats, messages, plans and todos), the `Reader` trait and `Opaque`, an id in which no secret was found. Depends on akort-proto and akort-redact. |
| `core/chat-ux` | `akort-chat-ux`: mission title rules, the context-cleared marker and the citation block. Depends on akort-proto. |
| `core/design` | `akort-design-host`: runs the `akort-design` crate in-process. Canonical design bundles, workspace capture with its source witness, bounded design jobs and the private folder the engine works in. Depends on akort-proto. |
| `daemon/kernel` | SQLite store, writer and `migrations/`, projected state, local IPC, clock, transcripts and telemetry rows, the mesh connection registry, and the plain provider data (`provider_catalog.rs`, `login_files.rs`). Depends on akort-proto, akort-accounts and akort-redact. |
| `daemon/containment` | Worker sandbox, egress proxy, process identity, leases and cgroup scopes. Depends on akort-proto and daemon/kernel. |
| `daemon/authz` | Service-layer authorization, read scopes, agent tokens and the MCP server config types. Depends on akort-proto and daemon/kernel. |
| `daemon/updater` | Signed update manifest, staging, activation and rollback. Depends on akort-proto and daemon/kernel. |
| `daemon/routing` | Account pool, model governance, credential import and login scan, and the `AccountProviders` port. Depends on akort-proto, akort-accounts and daemon/{kernel,containment,authz}, never on providers/core. |
| `daemon/lanes` | Lane processes, contained git, bundles, quarantine, worktree pool and the credential vault. Depends on akort-proto, akort-mesh and daemon/{kernel,containment}. |
| `providers/types` | Plain adapter data: harness descriptors, launch specs and launch environment. Depends on akort-proto and daemon/{kernel,containment,authz}. |
| `providers/core` | `akort-providers`: the `Provider` trait and its hooks, `ProviderRegistry`, the `RuntimeAdapter` trait, session pool, shared host and shim launch. Depends on providers/types, akort-accounts, akort-shim and daemon/{kernel,containment,authz}. |
| `providers/claude` | Claude Code provider. Depends on providers/core, akort-proto, akort-accounts, akort-shim and daemon/{kernel,containment,authz,routing}. |
| `providers/codex` | Codex provider. Depends on providers/core, akort-proto, akort-accounts and daemon/{kernel,containment,authz,routing}. |
| `providers/antigravity` | Antigravity ACP provider and its keyring isolation. Depends on providers/core, akort-proto, akort-accounts and daemon/{kernel,containment,routing}. |
| `providers/local-v1` | Local /v1 provider. Depends on providers/core, akort-proto, akort-accounts and daemon/{kernel,containment}. |
| `providers/opencode` | OpenCode provider. Depends on providers/core, akort-proto, akort-accounts and daemon/{kernel,containment,authz}. |
| `daemon/workspace` | Projects, project docs index, artifacts, the symlink-safe reader of workspace designs, the `DesignGate` and the `akortd design-mcp` server. Depends on akort-proto, core/design, providers/types and daemon/{kernel,containment,authz}. |
| `daemon/import-readers` | `akort-import-readers`: one `Reader` per import source, and the folder access they share, which follows no links. Depends on akort-import-format and akort-redact, never on daemon/kernel. |
| `daemon/import` | Import of existing repos and sessions. Depends on akort-proto, akort-host-fs and daemon/{kernel,authz,workspace}. |
| `daemon/mission` | Mission, scheduler, handoff, session-handle and scheduled-task decisions. Depends on akort-proto, akort-accounts, akort-chat-ux, providers/types and daemon/{kernel,containment,authz,routing,workspace}. |
| `daemon/plan-engine` | Plan gates, scope, commit DAG, lane verification and PR sync decisions. Depends on akort-proto and daemon/{kernel,containment,authz,routing,lanes,workspace,mission}. |
| `daemon/mesh` | `akort-daemon-mesh`: `DaemonCore` (the ledger, its clock, the mesh host and the state-dir lock), mesh transport and policy, peer sessions, pairing, dispatch, remote lanes, credential leases and the coordination tunnel. It names no command: the caller passes the served router, the account fence and the receipts. Depends on akort-proto, akort-rpc, akort-mesh and daemon/{kernel,containment,lanes}, never on another daemon crate. |
| `daemon/runtime` | `AkortDaemon`, its command table and reads, the tonic server, event streams, the mesh handlers that need a command (`mesh_rpc/`), design previews and the Atlas fixture. Depends on akort-proto, akort-rpc, akort-accounts, akort-chat-ux, akort-mesh, core/design and every daemon crate above except daemon/lanes, which it reaches through daemon/mesh. |
| `daemon/mcp` | MCP gateway, tool catalog, preamble and external server pool. Depends on akort-proto, providers/types and daemon/{kernel,containment,authz,workspace,mission,plan-engine,runtime}. |
| `daemon/harness` | `akort-daemon-harness`: `provider_wiring.rs`, the only list of the installed providers, plus the dispatch runner, settlement, hibernation, discovery and outage recovery. Depends on akort-proto, akort-accounts, all `providers/` crates and daemon/{kernel,containment,authz,routing,workspace,mission,runtime,mcp}. |
| `daemon/supervisor` | The background workers: watchers, schedules, PR poller, docs watch, maintenance, update check, and plan verification and pipelining. Depends on akort-proto and daemon/{kernel,containment,authz,routing,workspace,updater,mission,plan-engine,runtime,mcp}, never on daemon/harness or a provider crate. |
| `daemon/daemon` | Binary only: `src/bin/akortd.rs` owns boot and shutdown, and `src/bin/akortd/tray_host.rs` the tray icon. Holds the integration tests, which import from the crates above directly. Depends on akort-proto, akort-host-fs, akort-mesh, akort-shim, providers/core and every daemon crate above. Adapter logs use the targets `akort_provider*`, so `RUST_LOG=akortd=debug,akort_daemon=debug,akort_provider=debug` covers the binary, the daemon crates and their adapters. |
| `daemon/evals` | Model-facing evals. Depends on akort-proto and daemon/{kernel,containment,authz,workspace,mission,plan-engine,runtime,mcp,harness}. |
| `client/core` | The `AkortClient` trait, `Command`, the `AkortStore` reducer, sync, outbox, device identity and pure pairing. Depends on akort-proto, akort-accounts, akort-chat-ux and akort-mesh. No transport. |
| `client/shadow` | `ShadowBackend`, the deterministic in-memory backend and its Atlas fixture. Depends on client/core, akort-proto, akort-accounts, akort-chat-ux and akort-mesh. |
| `client/grpc` | `GrpcTransport`, mesh and relay dialing, `connect` and `BackendMode`. Depends on client/core, client/shadow, akort-proto, akort-rpc and akort-mesh. |
| `client/client` | Facade: `src/lib.rs` re-exports the public API of the three crates above and `v1`, and holds the backend parity tests. Consumers depend on this crate alone. No daemon linkage in shipped clients. |
| `ui/kit` | Theme, assets, layout, text input, shortcuts and primitive components. Depends on akort-proto. No session or store. |
| `ui/session` | `DesktopSession` observes the store and owns drafts, navigation and the window registry. Depends on client/client, ui/kit, akort-host-fs, akort-accounts and akort-chat-ux. |
| `ui/design`, `ui/settings`, `ui/work`, `ui/plan`, `ui/chat`, `ui/onboarding`, `ui/docs` | One view crate per surface, above client/client, ui/kit and ui/session. Plan and chat also use design, onboarding uses settings, docs uses chat. No other edges between them. From `core/`, design uses core/design, settings akort-accounts, onboarding akort-accounts and akort-host-fs, and chat akort-chat-ux. |
| `ui/gpui` | Shell, sidebar, home, overlays and pop-out windows, and the facade that re-exports the crates above. Depends on all of them, akort-accounts and akort-chat-ux. `apps/desktop` uses this crate, client/client and akort-host-fs. |
| `apps/desktop` | `akort-desktop` composes the store and GPUI library once. Accept `--backend shadow\|grpc://...`, `--mode guided\|dense`, `--size WxH`, `--view <name>` and `--screenshot <path>`. |
| `client/mobile-ffi` | UniFFI facade owns a client/store handle, projects bounded records, accepts typed actions and cancels subscriptions on release. No second scheduler or reducer. |
| `apps/mobile-ios`, `apps/mobile-android` | SwiftUI and Jetpack Compose M3 respectively consume that bridge. Native build roots sit outside Cargo members. |
| `apps/landing` | Independent Vite + React/TS OLED site for akort.dev. No daemon transport, provider sessions or access to client data. |

Central dependency versions are `tonic = "0.14.10"`, `tonic-prost = "0.14.10"`, `tonic-prost-build = "0.14.10"` and `prost-build = "0.14.6"` (build only), `prost = "0.14.6"`, `prost-types = "0.14.6"`, `tokio = "1.54"`, `tokio-stream = "0.1"`, `rusqlite = { version = "0.44", features = ["bundled"] }`, `serde`, `serde_json`, `thiserror`, `tracing`, `uuid` with v7, `chrono` and `parking_lot = "0.12"`. Resolve the specified patches in the lockfile. Use official `gpui = "0.3.0"` and `gpui_platform = { version = "0.3.0", features = ["wayland", "x11"] }` on Linux. Exclude `gpui-component` because it brings an incompatible fork. `uniffi = "0.33.0"` uses proc macros. Cargo tests require no external binding CLI.

## Providers

A provider is one crate that implements `Provider` (`providers/core/src/provider.rs`). The provider describes; the account engine in `daemon/routing` does all credential file work. No provider crate copies or deletes a login.

`Provider` has these methods. None has a default body, so a new provider does not compile until it answers all of them.

| Method | Answers |
| --- | --- |
| `meta` | Keys, labels, badge, turn support and notes, as `ProviderMeta`. |
| `home` | How a runtime is pointed at an account home: an environment variable, an argument, or not at all. |
| `runtime` | Builds the `RuntimeAdapter`, once the daemon runs. |
| `auth_import` | Which login files can be copied, where they are found and how they are checked. |
| `identity` | Whose login it is, as stored keys. |
| `browser_login` | The CLI command that signs in, and whether the owner has to paste a code. |
| `endpoint` | Whether the owner can add an endpoint, and whether it takes a stored key. |
| `lifecycle` | Retires an old session binding on the owner's order. |
| `held` | Why this machine cannot use the provider's accounts, or `None`. |

**Capabilities are derived.** The five hooks from `auth_import` to `lifecycle` return `Option`. `ProviderRegistry` reads the account capabilities from the hooks and `home`; a provider cannot state them. The registry refuses to start with a login hook that has no isolated home or no `identity`, with a held provider that still offers a login, and with a repeated key.

**Two phases.** `akortd` builds the registry before it opens the daemon, because the daemon needs the account rules at boot. It builds the runtimes afterwards.

**Two views for the crates below.** `daemon/{routing,workspace,mission,plan-engine,lanes,mesh,runtime,mcp}` must not depend on `providers/core`. The provider crates use the account ledger in routing, so the edge would be a cycle for routing, and a change to a provider trait would rebuild the whole daemon. These crates read two things instead:

- `ProviderCatalog` in `daemon/kernel` holds the plain facts, in display order.
- `AccountProviders` in `daemon/routing` is the port the account engine asks about login files, identities and sign-in commands. `AccountPort` in `daemon/harness` answers it from the registry. Without a registry, `NoAccountProviders` refuses every call and logs `provider_registry_missing`.

This check must print nothing:

```sh
for c in routing workspace mission plan-engine lanes mesh runtime mcp; do cargo tree -p akort-daemon-$c --offline --prefix none | grep -E '^akort-providers ' && echo "BAD $c"; done
```

### Pasted-code sign-in

`BrowserLogin::style` is `OpensBrowser` or `PasteCode`. With `PasteCode` the CLI prints a link and reads one line. The daemon takes the first link whose host the provider allows. The UI shows the link and a code field.

- `EnvironmentService.ContinueAccountLogin` reports the state and the link, and hands over the code. Only the owner's device that started the sign-in can use it.
- Each sign-in takes one code. If it fails, the owner starts again.
- The code, the link and the CLI's output are never logged or stored. The call is not a command, so it leaves no receipt and no digest.
- A sign-in succeeds only if the CLI also saved a usable login in the account home.

### Antigravity isolation

The Antigravity CLI looks for a login in the desktop keyring first, so an account home alone does not separate accounts. Every Antigravity host and sign-in therefore runs through bubblewrap:

- `/run/user`, `$XDG_RUNTIME_DIR` and the live login folders (`~/.gemini`, `~/.antigravity`, `~/.config/antigravity`, T3 profiles, `~/.dbus`) are covered by empty folders. A safe SSH agent socket is put back.
- The session bus address points to a path that does not exist. The variables that lead to the desktop session are removed.
- A launch is refused when a cover would hide the state folder, the account home, the worktree or the CLI. It is also refused when the account home has no usable `antigravity-oauth-token`. `--allow-uncontained-local-workers` does not change this.

Limits:

- It works only on Linux with a working bubblewrap. Elsewhere the provider is held: no import, no sign-in and no launch, and the owner sees the reason.
- Abstract sockets and the kernel keyring stay reachable for a process that looks for them.
- A live login folder created after a launch is not covered in that launch. A `/run/user` that did not exist at launch is not covered either; the launch logs `antigravity_no_run_user`.
- This keeps logins apart. It is not a sandbox: the CLI still sees the rest of the disk and the network.

### Adding a provider

1. Create `providers/<name>` and implement `Provider`. Return `None` for every hook that does not work end to end.
2. Add its factory to `daemon/harness/src/provider_wiring.rs`.
3. Add its account key to `ACCOUNT_PROVIDERS` in `core/proto/src/limits.rs`, and add a migration that extends the `account_sources.provider` CHECK. If the harness key is spelled differently, extend the two key mappings in `daemon/routing/src/routing/accounts.rs` and the one in `client/core/src/store/snapshot/selectors.rs`.
4. With an `identity` hook, add its key kinds to `KINDS` in `core/accounts/src/upstream_identity.rs`. Keys are stored, so a kind never changes afterwards. Test them against literal keys.
5. With an `auth_import` hook, add its live folders to `LIVE_CLI_DIRS` in `daemon/routing/src/routing/live_homes.rs`. Startup fails without this.
6. Add its model family to `daemon/routing/src/families.rs` if cross-family review should know it.
7. Add its demo descriptor to `client/shadow/src/providers.rs`. The parity tests compare it with the daemon's.
8. Run the edge check above. The UI needs no change: it draws providers from their descriptors.

## One execution path

1. Desktop, iOS and Android submit a target, operation, `client_request_id` and target revision. Composer, card, inspector, Settings, ⌘K, shortcuts and accessibility actions share command availability. Agents and Root watchers use the same authorized service methods. Layout, Guided/Dense, drafts, back stack and translations stay device-local. Wire reason codes and quantities let each surface localize labels and pluralize blockers.
2. `BackendMode::{Shadow, Grpc { endpoint }}` selects one `Arc<dyn AkortClient>` at construction. Each unary method takes the generated request and asynchronously returns the generated response. `sync_events` exchanges streams of `ClientFrame` and `ServerFrame`. Only `GrpcTransport` knows tonic. Shadow runs the same commands against in-memory state. No view knows which implementation it received.
3. Serve `MissionService`, `ProjectService`, `TreeService`, `PlanService`, `PrService`, `RoutingService`, `EnvironmentService`, `SearchService` and `EventStreamService.SyncEvents` (bidirectional). The daemon validates actor, owner epoch, capability, revision and gates. Serialize one host writer, order affected keys by mission → node → path → resource → account, commit projection + event + receipt + outbox together in SQLite WAL, then notify and perform external work. No await under a lock or SQL transaction.
4. Reconcile by request ID before retry. Accepted means durable intent. Completion requires evidence. Persist tool outcomes, checkpoints, child completions and barrier wake keys across sleep and restart. An ambiguous external outcome holds for reconciliation. Never replay a committed tool, turn, merge or wake. Client snapshots advance atomically with their applied cursors.
5. Each sovereign `Environment` controls its own credentials, storage, slots, leases and process identities. Rotating OAuth refresh tokens stay strictly host-pinned; the sole cross-daemon exception is explicit per-peer, per-account opt-in E2EE sharing of static API keys and Single-Owner Refresh short-lived access-token leases specified in [08](08-coordination-server-and-mesh.md#opt-in-e2ee-credential-sharing-single-owner-refresh). The SQLite schema is `daemon/kernel/migrations/0001_init.sql`; from 0.1.0 on, later migrations are appended as `0002` and up ([02](02-backend-daemon.md#sqlite-durability-contract)). Local, LAN, Tailscale, SSH and self-hosted relay routes address that identity. No machine-count limit, hosted login, Clerk or mandatory relay. Fence a handoff before changing ownership. A detached host stays stale until reconciled. Pause Tree waits for every participating machine, Resume Tree validates pins and reacquires leases once. A disconnected client cannot cancel a job.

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
| 4. Run `RUSTUP_TOOLCHAIN=1.100.1 cargo test -p akort-client --test client seam_parity::` | Same reducer, real loopback tonic server, equivalent observations and receipts. Restore `--backend shadow` to reverse. |

Most integration tests of a package share a few programs, because each program is linked on its own. A program is a file `tests/<suite>.rs` or a folder `tests/<suite>/` with a `main.rs`; it names each file as a module, directly or through a folder's `mod.rs`, and a file that no module names never runs. Run one file with `cargo test -p <package> --test <suite> <file>::`, or `<folder>::<file>::` for a file in a module folder. A test that needs a process of its own stays a file directly in `tests/`.

| Package | Suites | Programs of their own |
| --- | --- | --- |
| `akort-gpui` | `gpui` (folders `settings`, `chat`, `shell`, `work`) | `design_token_parity` |
| `akort-client` | `client` (folders `state`, `threads`, `seam_parity`) | |
| `akort-proto` | `contracts` | |
| `akort-rpc` | `stubs` | |
| `akort-chat-ux` | `contracts` | |
| `akort-mobile-ffi` | `ffi` | |
| `akort-daemon` | `suite_core` (modules `cross_read_adopt` [folder `cross_read_adopt_design`], `plans`, `review_and_plan_gates`, `rpc`, `schema_invariants`), `suite_turns` (`hibernation`, `import_and_pr_sync`, `missions`, `turns`), `suite_processes` (`processes`, `provider_adapters_e2e`, `real_daemon_e2e`, `speculative_pipelining`), `accounts` | `contained_fd_hygiene`, `local_worker_owner_channel_denied`, `verify_streaming`, `updater_rollback`, `updater_stage`; plus `--features mesh-test-hooks`: `bundle_security_containment`, `remote_build_offload`, `remote_lane_bundle`, `orphan_git_runs`, `mesh_auth_and_e2ee`, `credential_single_owner`, `coordination_e2ee_wire` |
| `akort-evals` | `evals` | |

Review the wire and store signatures together before implementation. Check generated descriptors first, then independently exercise daemon durability, store replay, transport mapping and Shadow behavior before joining at parity. Reject any UI-only gate, provider enum, unbounded collection, duplicate effect or client-specific policy.
