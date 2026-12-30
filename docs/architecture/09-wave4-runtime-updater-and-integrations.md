# 09 · Wave 4 / Akort 1.0.0 completion plan — live execution, outage auto-resume, governance, unified accounts & zero-disruption updates

**1.0.0 Release Bar.** Double-clicking `akort-desktop` auto-starts local `akortd`, streams real turns from `claude` (inside `bwrap` + `akort-mcp-bridge`), `codex`, `opencode`, `agy acp`, and `Local /v1` live into SQLite and GPUI, supports mid-turn `Steer`, `Stop` cancel, and lossless Context Handoff across models, and pops right back in automatically when Wi-Fi or a provider outage recovers. Agents cannot bypass role model chains or spend scarce model quota without 1-click Owner approval. Settings unifies `Local`, `CLIProxy` (live 5h/7d bars & cooldowns), and `Custom` accounts in one pool. Clicking **Update & Restart** installs an Ed25519-signed release while live hosts stay attached and agents resume right where they left off. Zero `not_served` production RPCs and zero `NotWired` core controls remain.

This specifies Akort's 1.0.0 completion tracks (extending [01](01-proto-contracts.md), [02](02-backend-daemon.md), [04](04-frontend-gpui.md), [05](05-mobile-apps.md), [07](07-agent-tooling-and-mcp.md) and [08](08-coordination-server-and-mesh.md)).

---

## Track 4A · Daily-driver live execution & outage auto-resume (`akort-daemon`)

1. **Live transcript streaming persistence (`TranscriptBridge`):**
   - Implement a `TranscriptBridge` `TurnObserver` persisting streamed `on_text` and `on_tool_call` deltas from all 5 adapters into canonical `TranscriptItem` rows and `SyncEvents` frames in SQLite WAL (explicit bounded write-batch coalescing — max flush interval & byte/item cap — so high-token streams never saturate the writer), giving Desktop and Mobile live streaming output.
2. **Mid-turn `Steer`, `Stop` cancel & unified atomic `RestartAgent` / rotation (`H3b`):**
   - Wire `Steer` delivery into `RuntimeAdapter` (replacing `NotExecuted("steer delivery not wired")` in `runner.rs:310`).
   - Wire `Stop` to invoke `RuntimeAdapter::cancel_turn` on any in-flight provider turn.
   - Implement unified atomic rotation + restart delivery (`H3b`, per `/projects/.hz-tmp/akort-wave4-h3b-restart-handoff.md`): single state machine combining atomic in-settle over-cap arming (`TurnAttempt`-keyed `on_usage`), fenced apply, and runtime restart delivery across both per-session (`claude`) and shared-host (`codex`, `opencode`, `agy`) adapters.
3. **Real Context Handoff packet generation on `SetAgentRoute`:**
   - When switching models or harnesses mid-thread (`SetAgentRoute`, Tier-2 rollover, or failback), synthesize and persist the immutable `HandoffPacket` artifact (`≤ 1,500` tokens or `delta_since_target_last_seen` per [07](07-agent-tooling-and-mcp.md#mid-thread-context-handoff-protocol)), link `HandoffNotice.artifact_ref`, and inject it on the new provider's next turn so prior context carries over seamlessly with zero model lock-in.
   - **Same-route warm switch is a no-op (`L9b`):** `SetAgentRoute` to the route the agent already runs on leaves the warm session alone at the current `session_gen` and mints no new generation; a switch that changes nothing must not fence or restart a live session. The rule covers only the same-route case, and a real route change keeps the handoff path above. `akort-client` shadow routing (`shadow/routing.rs`) applies the rule to both immediate and deferred same-route switches: a pending switch that resolves to the current pin is a no-op at the current `session_gen` and skips failback, as in the daemon. Parity tests in `tests/seam_parity/mod.rs` pin both (`set_agent_route_immediate_and_next_turn_parity`, `pending_switch_resolving_to_the_current_pin_skips_failback_parity`), plus the daemon's sign-in order among eligible accounts (`sign_in_order_decides_the_pick_and_reordering_changes_it_parity`), so the client never predicts a generation the daemon will not create.
4. **Live outage recovery, auto-failback & auto-resume loop:**
   - Background health/connectivity supervisor inside `akortd` watching active `ReconnectingOverlay`s, transient network errors (`ERROR_CLASS_TRANSIENT_NETWORK`), and provider/account cooldown timers (`retry_after_ms` / CLIProxy `remaining_seconds`).
   - The instant internet or provider reachability returns (or cooldown expires): clears `ReconnectingOverlay`, transitions `AccountHealth` back to healthy, optionally triggers `HANDOFF_REASON_FAILBACK` back to the primary route if policy opts in, and **automatically resumes agents paused/held by the outage** right where they left off (zero manual babysitting).
5. **Claude sandbox production launch & route-scoped `LocalOpenAiV1`:**
   - Ship the `akort-mcp-bridge` binary (`stdio↔UDS` bridge inside the sandbox) and in-sandbox `HTTPS_PROXY` → `egress.sock` forwarder (with explicit single-endpoint operator allowlist for `CLIProxy` / `Local /v1` — never blanket `127.0.0.1/*`).
   - Mint per-spawn agent bearer tokens automatically at launch and place each contained child in its own process group (`PGID`) inside `launch_contained`.
   - Wire `LocalOpenAiV1` to read per-route endpoint URL, TLS (`https://`), and bearer `SecretRef` from the agent's active route instead of plain-HTTP daemon defaults.
6. **Cgroup v2 automatic group lease release (`H7`):**
   - Launch lease holders in per-lease Linux cgroup v2 scopes and implement atomic race-free `cgroup.kill` + `cgroup.events` `populated=0` automatic quiescence (lifting Wave 3C's interim Owner-confirm-only lease release) plus mid-spawn withdrawal fencing.

**Status and flags.** Items 1–6 are wired in `akortd`. Claude launches run the in-sandbox egress forwarder from the `akort-mcp-bridge` binary, which is `--mcp-bridge <path>` (an existing executable; a path alone runs it as the `stdio` MCP server) or, by default, the `akort-mcp-bridge` next to `akortd`. A Claude launch with no bridge path is refused rather than started without egress control. Three operator flags configure the rest; all are optional:
- `--route-endpoint <account_key>=<https-url>[;secret=env:NAME|file:/abs]` (repeatable) gives an account its own Local /v1 endpoint and bearer, which the outage supervisor also probes. The URL follows Local /v1's policy: https, or http on a loopback address, with no credentials, query or fragment; a rejected value is never echoed. An endpoint added in the app without a key routes by its own address under the same policy; a flag for that account wins but never overwrites its row. A Local /v1 account with neither is refused; there is no default address. Each start makes every account's stored endpoint match the flags and those rows, so a dropped flag is never probed.
- `--cgroup-delegated <dir>` names a delegated cgroup v2 subtree, checked at startup. Without it, or if the check fails, leases stay Undelegated and need Owner-confirm; see [07 · Phase-scoped runtime leases](07-agent-tooling-and-mcp.md#atomic-grant_files-safe-forcerelease-contract-board-waitgroups-and-watchers).
- `--egress-trusted <ip:port>` (repeatable) lets sandboxed workers dial exactly that address, even on loopback or a private range; neighbouring ports and every other private address stay denied.
Resuming a held *session* discards its native context and does a fresh launch; verified-live Warm release is a post-1.0 follow-up.

### Pre-`v1-cert` Owner-recovery hardening

Re-checking Owner recovery at `f3e5e93` found four gaps; all four and the two P2s from that pass landed in `w4b-int-recovery`. Each makes recovery prove what actually happened instead of trusting an absence of records:

1. **H-1 · `TEXT` cancel needs a verified exit (`daemon/mission/src/harness/session_store.rs`, `providers/local-v1/src/lib.rs`):** Owner recovery of a `TEXT` cancel requires verified exit of the stamped process, or termination by the adapter that owns that exact binding. A replacement Local `/v1` adapter reporting `NotRunning` only says it has no record of the process, so it never counts as proof.
2. **H-2 · Seed settlement needs an absence proof (`daemon/harness/src/hibernation.rs`):** Acknowledged seed recovery requires the exact attempt's absence proof inside the settlement transaction. Without it, rebuilding the hibernator in the original daemon could settle a seed that is still live.
3. **H-3 · Legacy Local `/v1` attempts need verifiable identities (`daemon/containment/src/daemon/instance.rs`, `daemon/mission/src/harness/mod.rs`):** Legacy UUID-stamped attempts, including stamps minted while procfs is unavailable, get verifiable process-lifetime identities and a verified handoff, failing closed where neither can be proven. Otherwise they could not be recovered after a real restart.
4. **H-4 · Owner Resume closes unstarted `TEXT` restarts (`daemon/mission/src/mission.rs`):** Owner Resume closes a provably unstarted `TEXT` restart row by key, while claimed rows keep requiring exit proof. A restart held before its first dispatch would otherwise fence route changes indefinitely.

The P2s: unreadable MCP drain rows have an explicit close path (`daemon/mcp/src/mcp/drain.rs`), and a corrupt verify row now fails only its own attempt (`daemon/supervisor/src/plan_engine/verify/worker.rs`). Two related fixes landed in `w4b-int-reap-flakes`: F162 reaps a cancelled, unledgered git cgroup this process created without touching foreign or live runs (`daemon/lanes/src/mesh/lane_process.rs`), and F163 replaces a wall-clock docs budget test with a deterministic SQLite work budget (`daemon/workspace/src/docs/mod.rs`).

---

## Track 4B · Strict model governance, unified account pools, cross-mission reads & zero `not_served` RPCs

1. **Strict daemon-enforced model & quota governance (zero bypass):**
   - **Zero `model`, `provider`, or `effort` override parameters on any agent MCP spawn tool** (`spawn_coordinator`, `spawn_lead`, `implement`, `fanout`, `research`, `spec`, `request_spec_review`, `request_review`, `run_tests`, `delegate_custom`) — no raw `delegate_task(model=...)` escape hatch anywhere in the agent MCP surface.
   - Every spawn resolves strictly server-side through the owner's configured `RoutingService` role chain (`Primary → Fallback 1 → Fallback 2`) with hard cross-family enforcement on `reviewer`/`spec_reviewer`.
   - **Owner-approval gate & quota floor for scarce / ultra-expensive models:** Models or custom roles marked `require_owner_approval = true` (default `true` for scarce tiers such as `gpt-6.3-astra`) or below `min_remaining_quota_pct` pause in `WaitingOwnerApproval` and pop a 1-click **`Needs you`** card (*"Allow `<model> (<effort>)`"* vs. *"Use standard `<role>` (`<primary_model>`)"*).
   - **Executed-model verification:** Verify provider-reported `executed_model` against the authorized chain entry; log discrepancies in `guardrail_events` and fail closed on strict roles.
2. **Cross-agent & cross-mission transcript reading (`akort.subtree_read`):**
   - Extend existing `akort.subtree_read` with **`action: "read_transcript"`** backed by `MissionService.ListTranscript` (`mission.proto:16`) — **0 extra built-in tools** (preserves exact 11-role counts `[19, 18, 23, 10, 10, 11, 7, 11, 9, 10, 7]`).
   - Bounded `(agent_id | thread_id, after_ordinal?, tail?, max_tokens <= 2_000, max_items <= 64)` with `next_after_ordinal` cursor.
   - **Explicit authorization contract:** Cross-mission reads MUST execute through the authenticated actor-scoped read path (`authorize_cross_mission_read` / actor-bound read handler — NEVER unauthenticated host-internal `AkortDaemon::read`), verifying an active owner `thread_read_grants` row against the canonical target thread ID and caller principal. Descendants (`root`/`sub_coordinator`/`lead`/`fanout`) and same-mission read-only roles (`reviewer`/`spec_reviewer`/`researcher`) retain same-mission visibility; ordinary RPCs (`GetThread`, `WatchStream`, direct `ListTranscript`) preserve existing visibility rules unchanged. Cross-mission grants are strictly read-only and never mutate a foreign mission.
3. **Unified provider account pool (`Local` + `CLIProxy` + `Custom / Local /v1`):**
   - Single priority-ordered pool per provider (`Claude`, `Codex`, `Antigravity`, `OpenCode`, `Local /v1`) discriminated by `AccountSource`, with strictly **one refresh owner** per account (eliminating OAuth `invalid_grant` races):
     - **`Local` (Native Multi-Account Isolated Homes — zero proxy):** Supports multiple direct official CLI accounts per provider (`+ Add Local Account` runs the real official CLI login into an isolated per-account home under `$STATE_DIR/accounts/<provider>/<account_id>/`, e.g. `CLAUDE_CONFIG_DIR` / `CODEX_HOME`, with tokens stored via OS Keychain / isolated home; local harness owns refresh). Official CLIs talk directly to Anthropic/OpenAI with authentic headers, TLS fingerprint, and native `rate_limit_info`; each agent stays pinned to one account for prompt caching and fails over cleanly to the next healthy `Local` account via a fresh session + `HandoffPacket` (never replaying another account's session IDs or thinking signatures).
     - **`CLIProxy` (Optional Managed Source — passive reads only):** Configured once with `base_url`, proxy `api_key`, and optional `management_key` (stored strictly in OS Keychain / encrypted vault, never SQLite). Reads `GET /v0/management/auth-files` **passively** for live `auth_index`, Anthropic `5h`/`7d` `quota.signals` (`Utilization`, `Reset`, `Status`, `Overage-Status`), and per-scope `cooldowns[]` (`scope`, `reason`, `retry_at`, `remaining_seconds`) — **never** fires synthetic upstream probes via `POST /v0/management/api-call` with spoofed `User-Agent` headers — plus `PATCH /v0/management/auth-files/status` enable/disable toggles. Official harnesses route via `ANTHROPIC_BASE_URL` / `OPENAI_BASE_URL` + proxy key through `egress.sock`'s explicit single-endpoint allowlist. Proactive 0-ms failover skips straight to `Local` (or Tier-2 fallback) when all CLIProxy accounts for a provider are in cooldown. Optional one-time import is strictly a **move** (disable remote first / fenced two-phase move so partial failure never leaves two active refresh owners).
     - **`Custom / Local /v1`**: vLLM, SGLang, Ollama, LiteLLM, or corporate gateway with TLS + `SecretRef`.
4. **Zero `not_served` RPCs left in `daemon.rs`:**
   - Wire the **Import pipeline** (`PreviewImport`, `StageImport`, `CommitImport`, `CancelImport`, `RemoveImport` at `daemon.rs:343-347`) for importing existing local repos & sessions.
   - Wire **`UnlinkPr`**, **`WithdrawMerge`**, **`GenerateGuide`**, and **PR Forge Sync (`H4`)** (GitHub/forge PR watcher updating `PullRequest.queue_state = MERGED` and settling `landings` intents).
   - Wire the **live model eval driver (`H8`)** in `daemon/evals` alongside the existing CI structural suite.
5. **SQLite tables (`daemon/kernel/migrations/0001_init.sql`):**
   - `thread_read_grants`, `account_sources`, `model_approval_policies`, `update_resume_list`, `rotation_attempts`, and `import_sessions`.
6. **Red-first TDD in the default role guidelines, with `red_before_green` evidence:**
   - The built-in guidelines for `lead`, `implementer`, `high-reasoning-implementer`, `tester` and `reviewer` make red-first the default, alongside the root-cause and review-convergence policy in [07](07-agent-tooling-and-mcp.md). The reproducing test is written and run **before** production code is edited, and it must fail for the exact target invariant. A test that is already green is caught at once instead of after the fix.
   - Test sensitivity is never proven afterwards by reverting or mutating production files or adding toggles. In a shared worktree that churn lands on sibling lanes, and locking the failing invariant first keeps the production fix minimal and scoped.
   - Lane completion and the `AI Review Narrative` can carry an optional structured `red_before_green` record (pre-fix failure, post-fix pass). A cross-family reviewer sees both results without mutating code to re-create the failure.

---

## Track 4C · Cross-platform compatibility, signed release CI, 1-click zero-disruption updater & desktop supervision

1. **Desktop auto-start & local daemon supervision:**
   - `akort-desktop` automatically spawns and supervises local `akortd` bound to `$STATE_DIR/akortd.sock` + `session.token` if no healthy local daemon is running, or attaches seamlessly to an already-running local `akortd` (keeping `akortd` alive across UI-only restarts).
2. **Per-target 1.0.0 platform compatibility & verified workload matrix:**
   - **`linux-{x86_64,aarch64}`:** Full native `akortd` with OS-level `bwrap` + delegated cgroup v2 worker containment, `akort-shim`, `akort-mcp-bridge`, `akort-desktop`, and multi-arch OCI images for `coordination-server` and `coordination-portal`.
   - **`macos-{aarch64,x86_64}`:** Native `akort-desktop` + `akortd` + `akort-shim` + `akort-mcp-bridge` running under explicit local-trust (non-`bwrap`) worker policy in `daemon/containment/src/containment/mod.rs` (OS-level worker sandboxing is Linux-only in 1.0.0; macOS does not silently bypass containment and requires explicit local-trust mode).
   - **Local control transport (no loopback TCP default):** a Unix domain socket at `$STATE_DIR/akortd.sock` (mode `0600` inside a `0700` state dir) on Unix, and on Windows a per-user, SID-scoped named pipe `\\.\pipe\akortd-<SID>` created with a current-user-only DACL, `FILE_FLAG_FIRST_PIPE_INSTANCE` and `PIPE_REJECT_REMOTE_CLIENTS`. Clients dial `unix://…` or `npipe://…`, refuse remote (`\\host\pipe\…`) pipes, and on every Windows dial verify the pipe server process runs as the current user before sending credentials.
   - **`unsafe_code = "deny"` exception:** the Unix transport, state dir and credential-file code is 100% safe Rust (`rustix`). The only `unsafe` is minimal `#[cfg(windows)]` Win32 FFI wrappers, each individually `#[allow(unsafe_code)]`: token/SID lookup, protected-DACL `SECURITY_ATTRIBUTES` for the pipe, state dir and credential files, state-dir owner/DACL verification, and the client's pipe-server owner check.
   - **`windows-x86_64`:** Native `akort-desktop` + `akortd` with the explicit `cfg(windows)` named-pipe control transport above (replacing unconditional `tokio::net::UnixStream` imports in `providers/codex/src/lib.rs` and any Unix-only adapter code) under the same explicit non-Linux local-trust containment policy in `daemon/containment/src/containment/mod.rs`.
3. **Signed release candidate pipeline (`.github/workflows/release.yml`):**
   - Builds signed candidate artifacts for every target above plus multi-arch OCI images (`coordination-server`, `coordination-portal`), and emits an **Ed25519-signed `release-manifest.json`** (`version`, `source_sha`, `min_schema_version`, per-target `url`, `sha256`, `size_bytes`, `changelog`, `ed25519_sig`) verified fail-closed against Akort's embedded release public key before staging.
   - Final public `v1.0.0` release publication is gated strictly on certifying that **exact `source_sha`** (which the `v1.0.0` tag must point to) and those **exact candidate artifact digests** (zero uncertified rebuilds at publish time).
4. **1-click zero-disruption in-app updater (post-migration rollback-safe):**
   - **Background stage:** downloads & verifies into `$STATE_DIR/updates/<version>/`, surfacing a quiet **`Update ready · vX.Y.Z`** pill in footer/Settings (opt-out supported).
   - **Desktop-only updates (`0 ms` agent disruption):** swaps `akort-desktop` and relaunches GPUI while `akortd` and all agents continue untouched.
   - **Daemon updates (`DrainingForUpdate` + write-fenced `akortd.sqlite3` snapshot + activation barrier + auto-resume + rollback):**
     - Clicking **Update & Restart** closes external work admission, holds new launches, and drains only non-reconnectable (`per_session`) active turns within a configurable grace window (`60s` default; *"Wait for active turns"* or *"Hibernate now"*), skipping shim-hosted reconnectable turns so `akortd` can restart immediately mid-turn.
     - On Unix, `akort-shim` provides zero-interruption daemon restart continuity by supervising `claude` (Pipe mode with ring-buffered stdio) and `codex app-server` / `opencode serve` (Inherit mode) in detached sessions while `akortd` persists a `0600` 32-byte MCP HMAC key in `$STATE_DIR` so surviving workers keep authenticating across restarts; `acp` (`agy acp`) and `local-v1` stay outside `akort-shim` (`agy acp` keeps its own persisted `control_channel_uri` + `session_bind_token`, and legacy non-shim per-session `claude` CLIs cleanly hibernate `warm → hibernated`). An explicit `SIGTERM`/`SIGINT` operator stop (with no update/restart pending) sweeps live shims via `AdminShutdown` within a `10s` budget, whereas an update restart leaves shims running (paired with `KillMode=process` on systemd and `AbandonProcessGroup=true` on launchd) and the updater swaps `akortd` only; boot reconciles handles and reaps orphaned Pipe shims before spawning `outbox_worker`.
     - Persists `update_resume_list` in `akortd.sqlite3`, stops all predecessor background workers/writers so **all predecessor SQLite writes are fenced**, checkpoints WAL, and takes an atomic online SQLite snapshot (`VACUUM INTO` / backup API → `$STATE_DIR/akortd.sqlite3.pre-update` + SHA-256 digest) **before** launching the candidate; atomically swaps `akortd` keeping **`akortd.prev`**, and launches the candidate.
     - **Activation barrier (`akortd.rs`):** Candidate `akortd` runs append-only migrations + full state load + read-only self-health validation **before** running boot reconciliation (`reconcile_from_store`, `reconcile_on_boot`, `maintenance::boot_pass`), spawning `outbox_worker`/`verify_worker`, or opening external sockets (`Ready` activation gate). Zero reconciliation, outbox, or external side effects occur until activation succeeds.
     - **Rollback contract:** If candidate boot, migration, state load, or health validation fails (even after schema migrations committed), the supervisor terminates the candidate, deletes candidate `akortd.sqlite3-wal` and `akortd.sqlite3-shm` sidecars, atomically restores `akortd.sqlite3.pre-update` → `akortd.sqlite3` (preserving exact `schema_migrations` checksums for `akortd.prev`), swaps back `akortd.prev`, and boots `akortd.prev`. Live multiplexed hosts, receipts, and `update_resume_list` survive intact with idempotent resumption (no duplicate turn execution).
     - On healthy `Ready`, the new `akortd` removes `akortd.sqlite3.pre-update`, runs boot reconciliation, reattaches surviving multiplexed hosts, **auto-resumes** every agent in `update_resume_list` right where it left off, and re-arms active `Wave` barriers & `Watcher`s.

---

## Track 4D · 1.0.0 GPUI desktop views, SDK/FFI parity, native iOS/Android & live certification

1. **GPUI Desktop 1.0.0 views (`ui/gpui`):**
   - **Docs** view (live subsystem map, `Stale` badges, 1-click **Initialize Project Docs** via `sub_coordinator`, **Refresh Stale Docs**, and **Re-audit Subsystem**).
   - **Coordinator composer addressing (`views/coordinator.rs`):** The left Coordinator pane's composer always addresses `Coordinator`. Opening a sub-agent's inline chat pane on the right, which has its own `Message <Agent>…` composer, never retargets the left composer to `To: <Agent> ×`, so no sub-agent is ever the target of two composers at once.
   - **Rich Chat Media** and the **Design Inspector** are native GPUI views specified under [Track 4F](#track-4f--plan-adoption-the-pure-rust-design-engine--the-daemon-enforced-designgate).
   - **Plan DAG** Wave 3C/4 badges (`review_rounds`, `code_kind`, `LeadScope`, `Stale` docs).
   - **Unified Accounts** view (`Local` + `CLIProxy` live 5h/7d bars & cooldown countdowns + `Custom / Local /v1`, drag-to-rank priority, `+ Add source`).
   - **`Update ready`** 1-click updater pill + progress/rollback status, **`Needs you` scarce-model approval card**, and **Import** flow.
2. **Client SDK, Mobile FFI & Native Mobile Apps (`client/client`, `client/mobile-ffi`, `apps/mobile-ios`, `apps/mobile-android`):**
   - Extend `akort-client` and `akort-mobile-ffi` with the 1.0.0 views/actions needed for mobile parity, and deliver thin-client SwiftUI (`apps/mobile-ios`) & Jetpack Compose (`apps/mobile-android`) 1.0.0 parity: 3-mode remote connect & QR pairing, live streaming Transcripts/Tree, `Needs you` & scarce-model approvals, mid-thread Context Handoff, ROI Usage cards, Docs map, and offline host-bound outbox.
3. **1.0.0 Live Certification & Pre-Publish Gates (required before publishing `v1.0.0`):**
   - Zero `not_served` production RPCs in `daemon.rs` and zero `NotWired` core controls (`Send`, `Steer`, `Stop`, `Restart`, `SetAgentRoute`).
   - Signed candidate native + OCI artifacts built and certified with recorded `source_sha`, exact SHA-256 artifact digests, and Ed25519 manifest signature prior to publication (final `v1.0.0` tag must point to that exact `source_sha`).
   - Native mobile parity build/test evidence for `apps/mobile-ios` and `apps/mobile-android`.
   - Live end-to-end smoke runs against real `claude` (inside `bwrap` + `akort-mcp-bridge`), `codex`, `opencode`, `agy acp`, and live `CLIProxy` / `Local /v1` endpoints.
   - Real outage-simulation gate: drop network/proxy mid-mission → agents hold cleanly with `ReconnectingOverlay` → restore connectivity → agents automatically pop back in and complete.
   - Real 1-click update + post-migration rollback gate: test with a predecessor `akortd` that persists `update_resume_list` and a candidate `akortd` that commits a real forward schema migration before an injected post-migration boot failure — verifying write-fenced `akortd.sqlite3.pre-update` + WAL/SHM cleanup + `akortd.prev` restore, surviving live hosts & receipts, and idempotent resumption with zero duplicate turn execution.

---

## Track 4E · Akort Browser Extension & the Native Messaging bridge

1. **Two pieces, one core (`apps/browser-extension`, `apps/browser-host`):**
   - A Manifest V3 extension (Chrome, Brave, Edge, Arc) and a Firefox WebExtension share one TypeScript core, so browser behavior is implemented once.
   - A Rust Native Messaging host, `akort-browser-host`, is the only thing the browser launches. It bridges to `akortd` over the local IPC transport (the `0600` Unix domain socket, or on Windows the user-only-DACL named pipe) and authenticates with the scoped `bridge.token` credential, never the owner `session.token`.
   - `bridge.token` is minted by the owner-only `MintBridgeToken` RPC, which writes it as a `0600` file (a protected current-user DACL on Windows) in the private state dir and revokes any earlier bridge token. It authorizes only the local `BrowserService` RPCs, is refused over TCP, MCP and every other service, expires, and is revocable through `RevokeBridgeToken`.
   - **0 open localhost HTTP ports for the extension bridge.** This covers the extension only, not the rest of Akort. A listening port is reachable by any local process and any web page, while a socket gated by file permissions, DACL and token is reachable only by the user's own processes.
2. **Browser-tool parity for every provider:**
   - Claude Code's browser-tool API is exposed through Akort's MCP gateway so every provider gets the same tools, not only Claude: `tabs_context`/`tabs_create`, `navigate`, `resize_window`, `read_page`, `find`, `get_page_text`, `screenshot`, `computer`, `form_input`, `javascript_tool`, `upload_image`, `read_console_messages`, `read_network_requests`, plus clip and GIF capture.
   - `read_network_requests` redacts auth headers and cookies by default.
3. **Containment of agent browsing:**
   - Agents act only in tabs of the amber (`#E5A93B`) `Akort` tab group or tabs the user explicitly attached. An in-tab **Stop** banner halts the agent from the page itself.
   - Every call is checked against `(actor, mission, profile, tab, frame, doc, origin)`, so a tab, frame or document that changed since the grant is not silently inherited.
   - Actions and JavaScript against external origins pause behind a 1-click `NeedsYou` approval.

---

## Track 4F · Plan adoption, the pure-Rust design engine & the daemon-enforced `DesignGate`

1. **`AdoptAgent` (`akort.plan_manage(action="adopt")`, 0 extra MCP tools):**
   - The Coordinator binds an already-running ad-hoc `Agent`, or a depth-1 `Lead`, onto a `PENDING` or `READY` `PlanNode`: `node.owner = agent_id` and `node.state = RUNNING`. Work started outside the plan joins it without a restart or a duplicate worker.
   - Adoption records `adopted_at_sha` and, when the worktree is shared, a snapshot of the pre-existing dirty state, so later diffs and verification can tell earlier work from work done for the node.
   - It fails closed on any conflicting `FileLock`, because adoption must never give a node's writer a path another lane holds.
2. **Lightweight pure-Rust design engine (no JS/WASM sidecar):**
   - Akort bundles no Node or Skia-WASM runtime and no external design binary. The `akort-design` crate runs inside `akortd` and `akort-desktop`. A native design is a repo-relative `.akd`, `.akdesign` or `.fig` file.
   - **Bundle:** `akortd` alone reads designs from the workspace, through a reader that refuses symlinks. It packs exactly the files a design uses into one canonical `DesignBundle` of at most 16 MiB and 256 files. The SHA-256 of the encoded bundle is what a preview reports, what the gate approves and what the desktop checks after `FetchArtifact`.
   - **Isolation:** the daemon and the desktop each unpack the bundle into a private folder and run the engine there, so it never touches the workspace.
   - **Bounded jobs:** every capture, layout and render runs on its own thread with a 64 MiB stack, because nested auto-layout overflows a default stack and that would abort the process. The daemon has 2 slots and a 15 s deadline, the desktop 1 slot and 20 s; the deadline includes the wait for a slot. A job past its deadline keeps its slot until its thread ends, and a panic fails only that job.
   - **Platforms:** rendering works on Linux and macOS. On Windows the engine cannot confine itself to a folder yet, so previews and the viewer report `UNSUPPORTED_PLATFORM_JAIL`. Attach, Revise and the skip waiver work there; Approve waits for a preview.
   - A design kept in Figma or OpenPencil can be attached as an `external_ref`. Akort stores the reference as metadata and never fetches it. The MCP server behind it is the user's own integration and never part of the shipped runtime.
   - Agents read designs through the built-in `akortd design-mcp` server specified in [07](07-agent-tooling-and-mcp.md#shared-streamable-http--unix-socket-mcp-gateway-inside-akortd).
3. **Daemon-enforced `DesignGate`:**
   - `PlanService` requires a `PlanNode` that matches a UI glob to have an attached `DesignArtifact` and a 1-click Owner **Approve Design** before it moves `SPEC → IMPLEMENT`. `hotfix` nodes and a 1-click skip waiver bypass it.
   - The check sits on the service transition, so every way into implementation hits it: `RunReady`, `AdoptAgent` and a direct MCP `Implement`. A caller-side check would leave a path around it.
   - An approval binds to the bundle digest. Attach also stores a source witness: the size and SHA-256 of every file in the bundle, every path that was probed and every folder that was listed. The gate opens only while the workspace still matches it, so an edit to a shared component or a new file that would change the design closes the gate again.
   - One request may hash 32 MiB and make 8,192 filesystem operations for these checks. `RunReady` does not launch a node over that budget; its receipt names the node under `design_verification_budget`, and running that node again checks it with a fresh budget.
4. **Native GPUI Rich Chat Media & Design Inspector (zero JS/WASM sidecar):**
   - **Rich Chat Media** supports inline PNG/WebP/JPEG/SVG; composer paste and drop; a 25–800% zoom/pan lightbox; Before/After swipe diff; Mermaid; syntax-highlighted code, diffs and tables; clickable `file:line`; and inert HTML and chart previews. Previews run with net, file and bridge access default-denied, so agent-produced HTML cannot reach out of the preview.
   - **Design Inspector** draws the fetched bundle in the desktop process and gives artboards, an interactive layer tree, selection and hover bounds, size, position, fill, tokens, zoom and pan, click-to-pin steer feedback delivered straight to the agent, and 1-click Approve or Revise. Approve is the Owner action that satisfies the `DesignGate`.
