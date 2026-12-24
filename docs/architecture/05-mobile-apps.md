# 05 · Native mobile command center

**Review target.** Open Atlas → Live courier tracking on a phone. Follow the Location stream card to its branch, inspect Map view while its provider reconnects and answer the refresh question from Needs you. If the desktop answers first, show that outcome and preserve the unsent reply. Back returns to the same row. The mission, sibling results and account pin survive backgrounding either app.

This specifies future files after spec review. Use the [workspace boundary](00-workspace-and-seams.md), [wire records](01-proto-contracts.md) and [client store](03-client-sdk-and-shadow-seam.md#public-rust-contract). One native SwiftUI app and one native Jetpack Compose Material 3 app consume the same Rust client through UniFFI. They do not embed GPUI, a browser, a daemon or provider SDKs.

## Bridge and lifecycle

Use Rust `1.100.1`, edition `2024`, `uniffi = "0.33.0"` proc macros in `client/mobile-ffi`. Export a static library for the iOS XCFramework and a cdylib per Android ABI. Generate Swift and Kotlin bindings from the same library metadata with matching UniFFI tooling. Package the iOS module as `AkortMobileFFI` and Android bindings under `dev.akort.ffi`. Keep generated bindings out of handwritten views. Use `uniffi::setup_scaffolding!()` in `src/lib.rs`, derive `Object` on the session and subscription, `Record` or `Enum` on values and `Error` on failures. Export the listener as a callback interface. No UDL, duplicate protobuf definitions or database schema in the native shells. Rust tests run without mobile binding tooling.

| Path under `client/mobile-ffi/` | Public responsibility |
| --- | --- |
| `src/lib.rs`, `src/session.rs` | Register scaffolding. Export `MobileSession` as a UniFFI object. Use `connect(mode)` and `AkortStore::new(client, persistence)` once per selected environment with `BackendMode::Shadow` or `BackendMode::Grpc { endpoint }`. Hold one `Arc<dyn AkortClient>` and reactive `AkortStore`. Share across tabs. Never change backend after connection failure. |
| `src/records.rs` | Project bounded, typed `MobilePage`, `MobileRow`, `AgentBadge`, `RequestDetail`, `RouteDetail`, `MobileReceipt` and `MobileError` records/enums. Keep stable string IDs, 64-bit revisions, timestamps with units, optional telemetry, separate state and overlay, cursor and has-more. Evidence travels by reference. Preserve unknown reasons for display. |
| `src/subscription.rs` | `observe(query, listener) → Subscription` emits an initial bounded window and ordered changes from the store. Carry query generation and revision. Replace obsolete projections with an up-to-date bounded window if the consumer falls behind. Never discard command outcomes. Cancel on explicit close or handle release. No callback under a store lock. |
| `src/actions.rs` | Asynchronous `page(query, cursor)`, `submit(action)`, `receipt(client_request_id)`, `suspend()`, `resume()` and `close()`. Resolve the receipt query from the active device and environment. Map typed actions to `Command` and typed errors back to native prompts. Bridge page requests to `AkortStore::page` and deliver the resulting rows via observation. Only the shared client manages sync, deduplication and receipt reconciliation. |
| `src/hosts.rs` | Own paired-host enrollment and route state (direct TLS, Mode 2 relay, Mode 3) per store. A per-host generation, bumped under the store lock on enrollment, disable, reconfirm or a real SPKI rotation, gates session publish and reconfirm; older-generation sessions are shut down. Intents signed by a retired device id are review-or-cancel only, never replayed. |
| `src/outbox.rs` | Adapt protected device storage to `DeviceStorage::load` and `DeviceStorage::commit` with atomic batches scoped by environment, paired principal and device. `client/core/src/outbox.rs` alone owns pending intents. Recover identifiers and payload references on launch. Do not implement another dispatcher, retry loop or reducer. |

Use one process-level session owner per environment. Swift's `@MainActor` observable store and Android's lifecycle-aware `ViewModel` exposing `StateFlow` apply immutable projections on their main thread. Perform Rust calls and binding conversion away from frame rendering. Release route subscriptions on removal, cancel outdated requests on search changes and reject late callbacks after cancellation, sign-out or host switch. A tab switch preserves drafts, selected IDs and anchors. App suspension checkpoints view state, stops foreground observers and releases network work through the client. On foreground resume from the last applied sequence, recover gaps with a snapshot, reconcile receipts and only then enable commands requiring current ownership. Neither close nor suspension sends Stop.

### Sovereign sync and offline outbox

Settings → Environments lists machine identity, transport, latency, last contact, load, active roots and stale intervals. Pair by short-lived one-use manual code with identity confirmation, expiry and Cancel. Revoke an individual device and remove its local access. Support direct LAN, Tailscale, SSH and operator-owned self-hosted relay routes to the same sovereign environment. No Clerk, hosted account, cloud relay dependency, camera or guest sharing. Host credentials stay on the owning host by default (rotating OAuth refresh tokens never leave their owner; explicit opt-in E2EE static secret sharing and Single-Owner Refresh access-token leases across paired daemons follow [08](08-coordination-server-and-mesh.md#opt-in-e2ee-credential-sharing-single-owner-refresh)). Protect device pairing material with Keychain or Android Keystore-backed storage. A lost route never retargets a command to a different machine.

1. Distinguish device disconnection from a provider probe failure. Show stale cached history with one host-scoped Retry and data age. Keep authoring available. Save drafts locally by environment, mission and thread.
2. Explicit **Queue offline** persists the message, durable attachment references, stable UUIDv7 `client_request_id`, paired device ID, target, expected revision, owner epoch and local order before showing Pending on this device. Store app-private protected records with the paired identity. Surface storage errors and keep the draft. Pending is a delivery label. It contributes nothing to server queue or agent counts. Provide review and cancel before submission.
3. Reconnect to the same identity, reconcile first, then submit eligible pending Queue operations in per-thread order. Recover any uncertain send with `GetReceipt` before resubmission using the same ID and identical command digest. Only an authoritative absent receipt permits retry. Mark accepted only after a durable receipt, clear the local pending entry when the matching server item or terminal outcome is reconciled. Resolve ownership, attachment or revision conflicts explicitly. Preserve local content and allow edit and resubmit as a new intent after rejection.
4. Never enqueue delayed Steer, approval, grant, Stop, routing edit, land or Resume all on disconnect. Keep unsent answers as drafts and revalidate on return. A pending receipt remains distinguishable from an unsent draft. Revocation blocks replay. Switching hosts hides other outboxes without sending them.

## Shared visual contract

Use opaque sRGB at rest. These seven elevations, in order, are exhaustive. Surfaces stay flat. Signal fills and graph dots do not add elevations.

| Level | Token | Value | Use |
| --- | --- | --- | --- |
| L0 | `bg` | `#000000` | Reading bed and canvas |
| L1 | `nav` | `#0A0A0B` | Navigation and chrome |
| L2 | `panel`, `composer` | `#121214` | Cards and writing surfaces |
| L3 | `raised` | `#18181B` | Selection and hover |
| L4 | `tray` | `#1C1D21` | Attached actions |
| L5 | `menu` | `#1F2024` | Context menus and pickers |
| L6 | `palette` | `#232428` | Palette and dialogs |

| Family | Tokens |
| --- | --- |
| Boundaries | `hairline #19191A`, `line #262629`, `cardEdge #2A2A2C`, `hoverEdge #3D3D3F`, `inputEdge #666770` |
| Graph and overlays | `edgeIdle #747682`, `path #7A7B8A`, `lip #36373B`, `highlight #303136` |
| Type | `ink #F4F4F5`, `body #D4D4DC`, `muted #A1A1AA`, `tertiary #8E8E98`, `disabled #71717A` |
| Actions | `primary #3064E8`, `on #FFFFFF`, `accent #AD8DFD`, `focus #A689F1`, `tint #222F4A`, `danger #F89CA8` |
| Identity and recovery | `brand #E5A93B`, `reconnect #F0A85B`, `warn #271F13` |

At most one filled primary CTA per view, including overlays. Demote the underlying action while a sheet owns focus. Use a 2px focus ring with a 2px offset at 1×, a 64% `#000000` palette scrim, 4.5∶1 readable text and 3∶1 meaningful graphics. Keep explanations legible even when controls are disabled. Use [05 · Pin Block](../../brand/mark-accent.svg) unchanged. Brass belongs exclusively to the square pin. Never recolor the two ink halves.

| Agent state | Glyph | Color |
| --- | --- | --- |
| Running | `loader` radial ticks | `#72E0B0` |
| Waiting | `git-fork` | `#93BBFF` |
| Needs you | `diamond-plus` | `#FFCA6A` |
| Queued | `pause` | `#C3ACFF` |
| Done | `circle-check` | `#A9BBCF` |
| Failed | `circle-x` | `#FF9292` |
| Stopped | `square` | `#BCC3CC` |

Always pair glyph with color and an accessible state name. Role glyphs stay neutral. **Reconnecting** overlays Running, Waiting or Queued with `rotate-cw`, `warn` fill and `reconnect` text. Keep exactly seven state buckets. Count unique agents, including the root once. The Needs you inbox counts unresolved request IDs separately.

## Native surfaces

Boards 301–306 for each platform are separate 390×844 logical references. At default text size use 16 side gutters, 358 content width, 15/20 body, 16 minimum editable type, 13/18 tabular metadata and platform navigation typography. Respect actual safe areas, IME, Dynamic Type and Android font scale. The bars below include reference insets. Never add them twice. Rows may grow with type. Keep tap regions disjoint. Do not import desktop chrome, 60px rail, hover trays or inspector columns. For desktop imagery use [04's exact breakpoints, bundled Inter/JetBrains Mono and composer radii](04-frontend-gpui.md#window-geometry).

| Metric | iOS SwiftUI, pt | Android Compose M3, dp with type in sp |
| --- | --- | --- |
| Navigation | 88pt top bar including status, 44pt navigation content, 34/700 Missions large title below it | 96dp top app bar including status, 64dp app content |
| Targets and surfaces | HIG minimum 44×44pt. Grouped cards r12, selected-agent bottom sheet r16. | Minimum 48×48dp. Cards r16, search, composer and bottom sheet r28. Disable dynamic color and tonal elevation overrides. |
| Bottom destinations | 83pt tab bar at y=761, 49pt content + 34pt home-indicator area | 80dp navigation bar at y=764. Selected icon on 64×32dp r16 `tint` pill within the full target |
| Thread 302 | Hide tab bar. 358×106pt composer r20 at (16,712) in the reference. On devices clamp y to the smaller of 712 and the safe content bottom minus 106, then inset for keyboard. | Hide navigation bar. 48dp action band at y=656 and 358×56dp message field at (16,716). Move above IME. |
| Tree 303 | 56pt Outline rows and 157pt selected sheet from y=604 to 761 | 56dp Outline rows and 152dp selected sheet from y=612 to 764 |
| Needs you 304 | 44pt segmented filters at y=96. Decision card starts y=152. | 48dp filter chips at y=104. Decision card starts y=160. |

Use four persistent destinations **Missions · Tree · Needs you · Settings**. Tree without a current mission offers the mission picker. Thread is a full-screen push. Keep one navigation path per destination. A phone shows one task plus its sheet. A tablet can show list and selected destination together, with no inspector column. Support swipe-back and Back on iOS and system Back on Android. Dismiss keyboard first, then sheet, then route. Retain drafts throughout. Address deep links by stable environment, mission, node and request IDs. Resolve stale or already answered requests before presenting actions.

### File ownership and route contracts

iOS paths below are under `apps/mobile-ios/Akort/`. Android paths are under `apps/mobile-android/app/src/main/java/dev/akort/`. Each pair implements the same projection with platform-native controls.

| SwiftUI | Compose M3 | Responsibility |
| --- | --- | --- |
| `AkortApp.swift`, `AppModel.swift` | `MainActivity.kt`, `AppViewModel.kt` | Choose the client at composition, observe lifecycle, own paired sessions and bind the root navigation. Shadow is selectable in test launch configuration. |
| `Shell.swift`, `Theme.swift` | `Shell.kt`, `Theme.kt` | TabView and NavigationStack or Scaffold and NavigationBar. Apply shared colors, glyphs, accessibility labels and overlay priority. |
| `MissionsView.swift` | `MissionsScreen.kt` | 301 groups root missions by project with host badges, search, Needs you banner and New mission. Guided uses required stages with Restore preset. Back restores project and row. |
| `ThreadView.swift`, `Composer.swift` | `ThreadScreen.kt`, `Composer.kt` | 302 jumps to Decisions, Errors or Latest. Spawn cards reveal the exact subtree. Title opens stages, independent Root todos, Plan, PRs and read-only logs. Pinned transcripts have swipe and named previous/next controls. |
| `TreeView.swift`, `AgentSheet.swift` | `TreeScreen.kt`, `AgentSheet.kt` | 303 defaults to indented Outline. Provide selected path, pinchable Canvas and Plan. Tap selects, long press exposes actions. Sheet names target before Stop, Steer or Thread. Closing preserves expansion. |
| `NeedsYouView.swift`, `DecisionView.swift` | `NeedsYouScreen.kt`, `DecisionScreen.kt` | 304 filters All, Blocking and Other. Show project, mission, agent, machine, age and evidence. Reconcile each answer by request ID. |
| `SettingsView.swift`, `EnvironmentsView.swift` | `SettingsScreen.kt`, `EnvironmentsScreen.kt` | 305 search, capability comparison, roles, MCP, permissions, devices and appearance. Show effective capability and reason before changing access. |
| `AccountsView.swift`, `RoleRoutesView.swift` | `AccountsScreen.kt`, `RoleRoutesScreen.kt` | 306 drill from searchable harness to accounts, capacity, pins, routing chain, policy and trace. Back restores the prior query and profile. |
| `PlanView.swift`, `PullRequestsView.swift` | `PlanScreen.kt`, `PullRequestsScreen.kt` | Dependency list, milestone range, changes and follow-ups. PR guide, checks and shipping consume the exact-head gate. Link unmet findings, keep failed verification recoverable. |
| `PageWindow.swift`, `RecoveryBanner.swift` | `PageWindow.kt`, `RecoveryBanner.kt` | Bind cursor windows, reading position, retry and nonmodal recovery. Preserve focus during stream changes. |

**Reading at scale.** SwiftUI List or LazyVStack and Compose LazyColumn virtualize by stable row ID. Every collection, including nested children, role routes, capability records and account history, uses opaque `page_token`, `next_page_token` and `has_more`. Prefetch one adjacent window. Show more loads the next cursor, Retry repeats the failed one. Evict distant pages and heavyweight media. Anchor by ID and offset, preserve position on prepend and show unread while reading history. Load only the selected range of folded milestones. Tree indents 16pt or 16dp per level to depth 4, then a breadcrumb resets visible depth. `+118 folded` opens its own cursor window and refolds on request. Keep blocking signals accessible even when collapsed.

**Compose.** Name the recipient and route. Send begins an idle thread. Busy and backlogged threads default to Queue. Explicit Steer uses the advertised method and visible turn ID, with safe-restart confirmation where required. Omit unsupported actions. A stale turn keeps the draft. Edit queue exposes move, hold/release, remove/undo and explicit promotion. Stop holds pending work. Pause Tree remains separate from Stop. Wait for all host acknowledgments before reporting Paused. Mobile omits window commands and desktop keyboard copy.

**Needs you quick triage.** Sort blockers first, then oldest. Selecting Recommended only selects. Custom input clears the radio choice and switching back preserves the alternative draft. Send answer is the sole filled action and requires a current request. Review grants, commands and failed checks with scope and evidence. Batch only compatible decisions with a named count and confirmation. Remove successes after receipts and preserve partial failures. When desktop wins, display the outcome and offer Copy unsent reply. Return to the next pending row or the empty state. No automatic approval from a notification.

## Routing and recovery

Use vertical searchable rows for Claude, Antigravity, OpenCode, Codex, Local /v1 and Custom ACP. Consume the effective client snapshot for every adapter, including model, account, host and turn constraints. Local discovery requires the host's `/v1/models` listing and handshake, Custom ACP requires explicit permission review. Show the Capability Matrix as a harness list with a full profile drill-in and capability filter. Keep the nine capabilities in `harness.rs` `CAPABILITY_KEYS` order — the eight core fields Tools, MCP, Images, Plan, Resume, Subagents, Effort, Cost plus the 9th `Low memory` (`low_memory`) residency field ([07](07-agent-tooling-and-mcp.md#multiplexed-harness-pool-and-fenced-lru-ram-watermark-hibernation)). Pair `● / ◐ / —` with accessible supported, partial and unavailable labels. Unknown has its own explanation and refresh. The sample has 17 rows (7 connected, 9 available, 1 disabled). Local /v1 illustrates `● ● ◐ ◐ ◐ ● — ◐ ●` (`low_memory = ●`; Claude `low_memory = —`). On phones present the nine fields as labeled rows in that order.

**Routing & Accounts → Account pools** displays Tier 1 sticky cache-affinity. Show thread, account, pin generation, headroom, five-hour and weekly reset windows, sample age and rollover history. A healthy assignment stays pinned through turns and retries. A burst 429 retains the pin and shows retry time. Confirmed macro exhaustion or a configured sustained outage can roll once to an eligible same-harness account at a reconciled boundary. Show the 10:42 Codex Studio → North marker and reason. Keep past costs with the original account. Label unknown telemetry, never promise a cache hit.

**Accounts bridge.** `src/records.rs` exposes lifecycle and pin counts to `AccountsView.swift` and `AccountsScreen.kt`. `src/actions.rs` maps account actions to the generated request. Bind each account row to generated `AccountLifecycleStatus` (wire prefix `ACCOUNT_STATUS_`). Only healthy `ACTIVE` admits new pins. `COOLDOWN` shows reset time and waits for a successful probe. `DISABLED` keeps the profile linked without pins, and `DISCONNECTED` offers Reconnect. Submit `SetAccountStatusRequest { harness_id, account_id, status, drain_policy, idempotency_key }` for authorized changes. Use the key as `client_request_id`. Track the receipt, confirmed Account and per-pin RouteEvent deltas.

Drain requests `DRAINING` with `ACCOUNT_DRAIN_KEEP_PINS`. Exclude new spawns and retain existing pins for prompt-cache affinity. Show remaining pins and allow a return to `ACTIVE` when eligible. By default, Disconnect requests `DISCONNECTED` with `ACCOUNT_DRAIN_KEEP_PINS`. Show `DRAINING` while pins remain and wait for confirmed disconnection. Force migration requires a separate confirmation naming the account, affected pins and possible cache loss before requesting `DISCONNECTED` with `ACCOUNT_DRAIN_FORCE_MIGRATE_PINS`. Show each reconciled rollover or scoped stop. Uncertain ownership blocks detachment. Cancel sends nothing. Show unresolved pins and service errors without claiming success.

**Routing & Accounts → Roles & guidelines** edits the scoped, revisioned `FallbackPolicy`. Show the winning source and revision. Use the first complete policy in mission override → role → harness pool order. Edits apply to new assignments unless a safe update is explicitly authorized. Tier 2 is an ordered, cursor-paged `FallbackChain` across models and harnesses. Each `FallbackEntry` selects harness, model, effort and eligible pool. Start the example with Claude Opus [Team] → Codex GPT-5 [North] → Antigravity Neon [Main] → **Local /v1 (vLLM · Studio)** · `Qwen4-35B-A3B` [Studio GPU]. Provide Add, Replace, Move up/down, Remove, Cancel and Save. Reject duplicate or missing routes, empty required chains and invalid thresholds. A revision conflict retains edits and offers reload and comparison.

Configure `on_macro_quota`, `on_provider_outage_after_secs` (positive seconds), `on_model_error` and `on_offline_use_local`. Show eligibility, skipped reasons and the first safe continuation. A missing duration disables outage switching. Entry overrides replace the trigger set. Exhaust Tier 1 before using the chain for quota or sustained outage. Model rejection before execution and confirmed offline launches may select eligible new work only. A configured offline route requires a reachable local endpoint. Local capacity shows slots and prefix-cache age. Full slots mean Queued. No eligible route shows Queued with reason and next known reset. Keep unresolved side effects held for reconciliation.

**Automatic failback** exposes `FailbackPolicy` beside the chain. `NewAgentsImmediately` (default) returns new launches to primary on recovery while preserving existing pins. `NextTurn` switches eligible work at the next safe turn boundary. `Manual` requires an explicit switch. Show current route, preferred route and effective timing before confirmation. Never interrupt an in-flight turn to fail back.

Use a per-entry sheet with native move controls and an accessible reorder alternative. Save sends `SetFallbackPolicy` with the staged ordered entries. Manual return binds `Failback` to the current pin generation. Display the selected policy's scope and trigger overrides. Provider decisions always come from the service.

Display `Reconnecting · attempt N` and `Probe failing · last ok Xs ago` from the service overlay. Preserve the session and pin during transient failures. A provider outage honors retry hints and the configured threshold. No `[failed]` cascade, hand-up, new owner request or consumed wave wake. Completed siblings, queue order and armed barriers survive. Stop and Pause Tree remain discoverable. On recovery reconcile outstanding receipts and missed events before enabling unsafe actions. Eligible interrupted work resumes automatically. For paused leads show one non-focus-stealing **Connection restored · N leads paused — [Resume all]** banner. Announce once to VoiceOver or TalkBack without pushing a route. `src/records.rs` projects batch and per-lead outcomes. `src/actions.rs` preserves the typed response and paging fields for both native sheets.

Bind N exclusively to the store's confirmed `RecoveryBatch { recovery_id, revision, created_at, total_leads, unresolved_count }` projection (`unresolved_count`, ordered monotonically by `revision`). Use `ListRecoveryLeads(recovery_id, page)` to page the sheet and resolve the full eligible set for Resume all, including offscreen leads. Read `RecoveryLeadEntry.unresolved` and `last_outcome`. Submit `ResumeAll(recovery_id, lead_ids, idempotency_key)` for nonempty bounded groups of distinct eligible unresolved IDs in stable lead ID order. Use one key per group as `client_request_id`. Disable repeated taps while pending. Reconcile an uncertain result under the original key and identical payload.

Consume the generated `ResumeAllResponse { recovery_id, outcomes: [RecoveryLeadOutcome { lead_id, status, error_class?, detail }], page_info, remaining_unresolved }` strictly for per-lead attempt outcomes. Pass `page_info.next_page_token` to read-only `ListRecoveryOutcomes(recovery_id, idempotency_key, page)`. Merge by recovery and lead ID. Status names below omit the `RECOVERY_OUTCOME_` prefix. Remove `RESUMED` from retry candidates. Keep `STILL_PAUSED` and `FAILED_RETRYABLE` visible with the reason. Show `SKIPPED` detail and recheck eligibility against the batch. Never set the banner count from `remaining_unresolved`; refresh `ListRecoveryBatches` after a mutation if needed and derive the banner count solely from the confirmed `RecoveryBatch.unresolved_count` projection. Auto-clear only when the confirmed batch reaches zero, and keep the banner cleared even if a delayed attempt page arrives with a positive `remaining_unresolved`. Dismiss hides the banner without authorizing execution or losing the unresolved set. **Retry unresolved** refreshes the same recovery, selects only still-unresolved eligible IDs in stable order and submits with a new `idempotency_key` per group. Never retry successful leads or override manual pauses or stops.

## Acceptance after review

Freeze bridge records and session semantics first. Run the iOS and Android shell, route and integration work independently against the same Shadow observations. Resolve user-facing strings through `apps/mobile-ios/Akort/Localizable.xcstrings` and `apps/mobile-android/app/src/main/res/values/strings.xml`. Test plural counts, RTL, large type, reduced motion, external keyboard, VoiceOver and TalkBack. No new provider adapters, model prompts, wire service or daemon migration belong to mobile.

- **Bridge** — `RUSTUP_TOOLCHAIN=1.100.1 cargo test -p akort-mobile-ffi --test ffi session::` and `RUSTUP_TOOLCHAIN=1.100.1 cargo test -p akort-mobile-ffi --test ffi outbox::` cover `tests/ffi/session.rs` and `tests/ffi/outbox.rs` in the bridge crate. Assert bounded delivery, cancellation during callback, no stale emissions, process restart after lost receipt, one Queue effect and no offline approval or steer.
- **iOS** — `apps/mobile-ios/AkortUITests/CommandCenterTests.swift` and `RoutingTests.swift` in that suite run from the iOS root using `xcodebuild test -scheme Akort -destination "platform=iOS Simulator,id=$SIMULATOR_UDID" -only-testing:AkortUITests`. Capture boards 301–306 at 390×844pt. Check 44pt targets, bars, depth-4 breadcrumb, answer conflict, sheet return, IME and profile edit rollback on Cancel.
- **Android** — `apps/mobile-android/app/src/androidTest/java/dev/akort/CommandCenterTest.kt` and `RoutingTest.kt` in that package run via `./gradlew :app:connectedDebugAndroidTest` from the Android root. Capture boards 301–306 at 390×844dp. Check 48dp targets, tint pill, Back order, rotation and recreated activity subscriptions.
- **Parity** — Repeat with the same generated bindings against the isolated gRPC fixture by changing only backend construction. Exercise 10,000 turns, 200 nodes and 400 harnesses. Verify bounded resident rows, stable anchors, identical capabilities and pending counts, one wake after simultaneous desktop and phone recovery, no duplicate receipts, and all three failback choices. Repeat disconnect, resume, revoke and stale-host cases on LAN, Tailscale, SSH and self-hosted relay. Verify mixed recovery outcomes across pages, zero-count `RecoveryBatch` arriving before a delayed attempt page with positive `remaining_unresolved` (banner stays cleared), lost response versus explicit retry keys, graceful drain and cancellation before force migration.
