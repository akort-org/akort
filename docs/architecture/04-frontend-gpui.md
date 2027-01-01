# 04 · Desktop frontend in GPUI

**Review target.** In Atlas → Live courier tracking, keep the Coordinator draft visible while the operator finds Location stream, answers its refresh question, detaches Tree onto a second display and reviews a PR. Opening Map view twice focuses the same agent. Closing Tree restores its canvas without interrupting work. The same sequence must work against Shadow and gRPC with identical views.

This specifies future files relative to the Akort repository. Implementation follows spec review. The locked geometry below resolves conflicts in the earlier research and interaction prose. Board numbers refer to the cleanroom render manifest.

## Runtime and ownership

Use Rust `1.100.1` from `rust-toolchain.toml`, edition `2024`, official `gpui = "0.3.0"` and `gpui_platform = { version = "0.3.0", features = ["wayland", "x11"] }` for Linux. Use native macOS windows on macOS. Exclude `gpui-component`. Keep platform startup, arguments and capture in `apps/desktop` (binary `akort-desktop`). Put theme, layout, primitives and input in `ui/kit`, `DesktopSession` in `ui/session`, each surface in its own view crate under `ui/`, and the shell, sidebar, home, overlays and pop-out windows in `ui/gpui`, which re-exports the others. No GPUI dependency flows into `client/client`.

| Owner | Interface and lifetime |
| --- | --- |
| `apps/desktop/src/main.rs`, `cli.rs` | Parse `--backend shadow\|grpc://...`, `--mode guided\|dense`, `--size WxH`, `--view <name>`, `--screenshot <path>`. Reject malformed endpoints, unknown names and incompatible capture inputs with a nonzero exit. For each paired environment call `connect(mode)` and `AkortStore::new(client, persistence)` once. Help, usage errors, a Quit asked before the start and `mint-bridge-token` end without a window. Otherwise open the window first with a loading view, run the startup steps in the background (`startup.rs`), then build the session and swap in `RootView`; a startup failure is shown in that window and exits 3. |
| `ui/session/src/session.rs` | `DesktopSession` receives the `AkortClient` implementation and wraps the reactive `AkortStore` in one shared `Entity<AkortStore>` per environment. Use one environment sync stream with shared interest in each active thread. Deliver ordered changes to the foreground, notify affected selectors once per batch and release subscriptions on last consumer. |
| `src/workspace.rs` in `ui/gpui`, `src/layout.rs` in `ui/kit` | `Workspace` composes `MissionRail`, `Coordinator`, `ControlPanel` and `MissionStatus`. `WorkspaceLayout` resolves logical rectangles from window, scale, preset and fold state. `PanelRoute` retains tab, target and drill-in stack. Persist layout per device, mission and orientation. |
| `src/commands.rs`, `src/windows.rs` | `CommandRegistry` resolves capability, named target, focus and keyboard binding for every entry point. `WindowRegistry` owns OS handles and pending opens. Windows own local view state. Draft ownership follows thread ID. |

Below, `src/` is relative to the `ui/` crate that owns the surface ([crate table](00-workspace-and-seams.md#workspace-contract)); `tests/` and `benches/` are relative to `ui/gpui`. The only backend branch is construction of `Arc<dyn AkortClient>` in the binary. Map the argument to `BackendMode::Shadow` or `BackendMode::Grpc { endpoint }`. A five-minute swap means relaunching with the other flag, zero changes in views, fixtures, commands or rendering. Never substitute Shadow for a failed connection. Read identities, capabilities, cursor pages, ordered revisions, route decisions and command receipts through the shared client. Submit `CommandMeta` with UUIDv7 `client_request_id`, device ID, target including owner epoch and expected entity revision, plus turn or head when relevant. Distinguish accepted from completed. Resolve a lost receipt before retry. The service owns execution, authorization, adapters, arbitration and persistence. This library introduces no wire schema or database migration.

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

**Themes.** OLED is the default and the reference for every value and board above. Graphite, Midnight and Ember are opt-in dark alternatives chosen under Settings → App → Appearance. They vary only surfaces, edges, primary, accent, focus and tint; ink, brand brass, agent-state and status colors stay fixed. Each keeps strictly brighter elevations and passes the contrast tests in `theme.rs`. The choice is device-local (`$STATE_DIR/desktop-theme`); screenshot capture always uses OLED.

`ui/kit/src/theme.rs` owns the token names and role/status glyph maps; `ui/kit/src/theme/palette.rs` owns the per-theme values. Bundle licensed Inter 400/500/600/700 and JetBrains Mono under `ui/gpui/assets/fonts/`. Register the embedded bytes with `cx.text_system().add_fonts(...)` before first measure. Verify family and weight resolution, fail capture on missing faces. Keep glyph vectors and their license in `assets/icons/`. Use Inter 12–13px for chrome, 12.5–13px medium for node titles, 13.5/20px for conversation, 11.5px for tray labels and JetBrains Mono 11/16px for counters, 12/18px for logs. Add 1px to type sizes on wide displays. Scale text independently of geometry, recompute wrapping and preserve the active anchor. Source labels and plural forms from `locales/en.json`, mirror navigation in RTL and isolate IDs, paths and SHAs. Use 28–32px targets, platform keycaps, named focus regions and reduced motion.

## Window geometry

Resolve in logical pixels. Round boundaries once at paint scale. **Zero inspector columns at every width.** Detail replaces the body of the active Control Panel with Back, or opens a transient sheet. Only Open mission changes the anchored Coordinator. Guided and Dense are reversible presentation choices. Reset layout restores Coordinator + Tree. Neither action changes routing, permissions, work or queue order.

| Width or fixture | Rail / Coordinator / Control Panel | Rules |
| --- | --- | --- |
| Below 1280px or portrait, board 201 at 1080×1920 | Sheet navigation, no rail | Control Panel above Coordinator. Top = round(0.56 × height), then 8px draggable splitter with centered 40×2px `edgeIdle` grip. Bottom gets remaining 44% less splitter, with 2px accent top edge. Exact heights 1075 / 8 / 837. Center reading column at max 736px. |
| 1280–1679px, 1440×900 Guided 101 | 224 / 566 / 650 | Default to a three-node, two-column Tree. |
| 1440×900 Dense 102 | 212 / 516 / 712 | Restore last tab and filters. |
| 1440×900 Folded 103–104 | 60 / 512 / 868 | ⌘B or Ctrl+B toggles prior rail. A/B project monograms, 3px active accent stripe, accessible project names. |
| 1680–2399px expanded | 240–270 / 700–780 / remainder | Interpolate the first two widths linearly over the interval. |
| 2400px up, board 122 at 2560×1440 logical, 3840×2160 physical at 150% | 270 / 800 / 1490 | Cap Coordinator at 800px, center 736–800px reading measure and 704px composer. Give all surplus to the panel. At least 60% of board 122 pixels must be pure `#000000`. The reference has 2,354,557 of 3,686,400 opaque black pixels (63.87%). |
| Management, boards 105–106, 116–117, 124–128 | 236 / remaining management view | Independent window, master list and current detail. Use a sheet below 1280px. |

Within the laptop band keep the listed rail and Coordinator widths, let the panel absorb the delta. Folded overrides the expanded rail in landscape, retaining the expanded Coordinator cap outside the laptop band. When space tightens provide Outline and page four Grid pins in pairs. Keep independent scroll and keyboard-adjustable splitters.

One unified 40px chrome row holds the mission name, single stage pill, Pause Tree disclosure and panel tabs. The 32px Coordinator jump strip and 36px panel toolbar sit side by side **inside** their respective bodies. A shared 34px status strip across the work area shows host latency, Resources and mission tokens/cache/cost. Body height = H − 74, giving 826px at 900 and 1366px at 1440. Portrait places tabs beneath chrome and status within the lower allocation. Composer is L2, 72px tall, radius 10px, 12px internal inset, 18px side margins at laptop, 48px at 4K. Portrait uses 736×104px at reference size, radius 16px.

## Windows, commands and focus

1. Resolve the immutable target from a spawn, pin, inbox item, link, shortcut or menu. Look up `(mission_id, surface, target_id)` before navigating. A live match activates the OS window, reveals the requested item and returns. Reuse an existing agent pin. Otherwise ordinary Open reveals the path in the main panel. Pop out applies to Tree, Grid, Plan, PRs and individual agents.
2. For detachment reserve an Opening entry synchronously. Coalesce repeat requests while opening. Call `cx.open_window(...)` and retain its `Task<anyhow::Result<WindowHandle<V>>>` until completion. Install the handle only on success. Pass the same store entity, window-local selection, zoom and scroll anchor, and the one draft owner. Explicit takeover transfers current text before editor focus. A failed open clears the reservation, explains the error and leaves the original pane intact. Scope a new pop-out interest by `(interest_id, generation)` on the shared stream. Read `SubscribeReady.snapshot_cursor` as cut S, load `Window.at` at S and buffer matching deltas with cursor > S. Apply the snapshot and ordered deltas, then acknowledge only the pair’s durably committed cursor. A gap rebases only that interest. Keep main-window delivery and acknowledgments advancing independently. Drop obsolete generations and release only the closing window's interest on last use.
3. Title with project, mission, target and machine. Return the original panel to the previous available tab without moving the Coordinator. On close, save the last selection, camera, scroll and filters back to the matching tab, remove the matching handle and make the tab available. Preserve any other currently active tab. Persist display identity, bounds, scale and maximized state, clamp to an attached monitor on restore or unplug. Closing a window never stops an agent.
4. `src/palette.rs` and `src/menu.rs` consume the same registry as tooltips, buttons and accessibility actions. Cmd/Ctrl+1–6 opens Tree, Grid, Plan, PRs, Needs you, Details in that order. F6 cycles regions. Cmd/Ctrl+Shift+O detaches, +Shift+G pins, +F searches the focused record. Shift+F10 and secondary click open a 256px L5 menu at the target, flipping at edges. Revalidate target and revision on activation. Escape unwinds the top layer and restores prior focus. Remap, resolve conflicts and reset in Settings → Keybindings.
5. Cmd/Ctrl+K opens L6 at 18% of height, centered, 640px wide, max height min(480px, 60vh), radius 12px. Board 129 places it at (400,162). Inset search 10×8px, 40px high. Tab cycles scopes. Rank exact IDs first, then names, paths and recency. Keep selection by ID during updates. Enter opens, arrows and Page Up/Down navigate, Show more fetches the next cursor. Never auto-select destructive actions. Preserve IME composition and all drafts.

## Rendering the left-to-right Agent Tree

`src/tree/layout.rs` produces an immutable `TreeLayout` for a topology revision, folded IDs and density. Order siblings by stable service order, then ID. Allocate depth columns from the Coordinator to the right. Measure subtree spans bottom-up, place leaves in order and center parents over child spans. Preserve the selected node's screen point when expansion changes positions. Update affected branches on topology changes. Metrics and hover never enter layout. Use board geometry as fixture constraints.

| Board | Card at 1×, r8 | Column pitch | Detail |
| --- | --- | --- | --- |
| 101 | 256×120 | 320 | 152px sibling pitch |
| 102 | 156×100 | 178 | x = 10, 188, 366, 544 within panel. Minimap 156×116 |
| 122 | 272×120 | 352 | x = 81, 433, 785, 1137. Minimap 206×150 |
| 201 | 256×120 | 344 | x = 36, 380, 724. Use Outline when requested |

`src/tree/canvas.rs` converts pointer coordinates through a single inverse camera transform. Expand the visible world rect by 50% of its width and height on **each** side. Query sorted column intervals for intersecting cards and conservative edge bounds before constructing GPUI elements. Retain crossing edges even when both endpoints are offscreen. Clip paint to the actual viewport. Draw a 20px pitch `#0D0D0F` dot grid, then smooth cubic Bézier curves in GPUI `canvas()`. For right-midpoint A and left-midpoint B use controls (midX, Ay) and (midX, By). Use `edgeIdle` and the brighter `path` on the selected ancestry. Wheel pans vertically, horizontal input traverses depth, pinch or modified wheel zooms at pointer. Fit centers active work. Arrow keys navigate parent, children and siblings. Enter opens detail. Search expands the match path temporarily. Back and clear restore camera and folds.

`src/tree/minimap.rs` owns a resolution-bounded `MinimapCache`. Project the folded topology before viewport culling into a normalized grid of at most 16×16 (≤256) occupancy buckets with per-state counts. Cache the geometry and rasterized base texture. Invalidate buckets **only** on topology or agent-state mutations. Rebuild for changed topology including fold changes, and update affected counts for state changes. Draw the cached base in O(minimap_px), never O(total_nodes) per frame. Pan and zoom reuse the base without rebucketing or traversing nodes or edges. Repaint only the draggable viewport overlay as one stroked rectangle (four lines) using the cached world bounds.

`src/tree/card.rs` chooses detail by zoom z without changing world bounds. At z ≥ 0.75 Full shows role, title, state, stage, telemetry and 2px progress track with count. At 0.45 ≤ z < 0.75 Compact preserves role, title, state glyph and blocking signal. Below 0.45 Micro uses semantic blocks with role and state shapes, blocker marker and folded counts. All tiers expose the full accessible name and Outline equivalent. Fold completed siblings into a deck with two edges offset 4 and 8px. The 126-agent fixture has eight visible agents and `+118 folded`. Open via the parent's cursor, preserve blockers, allow refold.

`src/tree/tray.rs` draws one L4 pop-down in **screen space**, above cards and links, below menus. At rest show no actions. On hover after 120ms or immediately on focus/selection anchor to the projected card rect. Exact card width, 0px gap, 28px tall, `lip` border, 1px `highlight` seam, 8px bottom corners. Flip above at the viewport bottom. Never pan or reflow. Stay open over the union or while focus is inside. Dismiss on Escape, deselection or 200ms after leaving both. Suppress during pan/zoom. Use Open · Split · Todos · ⋯ | Stop, with Stop neutral until hover/focus. At 0.6 ≤ z < 1 or on narrow cards use Open · Split · ⋯ | Stop icons when four 28px targets and three 8px gaps fit. Otherwise expose the same menu on selection or keyboard. Below 0.6 omit hover tray. Watchers use Logs, Pause/Resume, Kill request to Root and More. Confirm target and scope before stopping. Tray events never bubble to the card. Assert unchanged sibling, camera, minimap and hit geometry across hover transitions.

## Bounded reading and commands

`apps/desktop/src/storage.rs` implements [DeviceStorage](03-client-sdk-and-shadow-seam.md#public-rust-contract) with atomic load and commit scoped by environment, principal and device. Use isolated memory for Shadow captures. Pending edits follow the [SDK outbox](03-client-sdk-and-shadow-seam.md#optimistic-mutations-and-the-local-outbox). Explicit Queue offline preserves body and attachment references. Review or cancel before sending. Reconcile by request ID after reconnect. Never replay a stale turn or sensitive operation automatically.

`src/paging.rs` binds the [shared client](03-client-sdk-and-shadow-seam.md#store-and-reconnect-algorithm) page windows to stable IDs. All collections, including nested results, are cursor-paginated and virtualized. Use `PageRequest { page_size, page_token }` and `PageInfo { next_page_token, has_more, total_count_hint }`. Load one neighboring page ahead, offer Show more while more exist, cancel superseded queries, discard stale responses and deduplicate by identity and revision. Distinguish loading, empty, unavailable gap, Retry at same cursor and end. Do not allocate from count hints. Preserve first visible ID and intra-row offset across prepend, eviction, refold and text scale changes.

Use GPUI `uniform_list` for Coordinator transcript and waves, Harness Registry, Capability Matrix and ⌘K Command Palette. For variable heights, map measured event spans to equal-height vertical bands using prefix offsets. Cache by ID, revision, width and font scale. Paint only intersecting slices with one semantic target per event. Premeasure off the scroll path. Use fixed-height rows directly for homogeneous lists. Bound resident render objects to visible and adjacent pages. Load evidence on demand. Streaming while reading history increments unread and exposes Latest without scrolling. Keep errors and decisions visible across folded waves. Jump back to the exact previous event.

| Module | Interaction contract and reverse path |
| --- | --- |
| `src/coordinator.rs`, `src/composer.rs` | The 32px strip exposes Decisions, Errors and Latest. Spawn cards resolve by ID. Keep per-thread draft, citations and validated attachments. Enter sends when idle with no backlog, otherwise Queue. Cmd/Ctrl+Enter inserts a newline. Honor IME and picker first. Explicit Steer uses current turn and advertised native or safe-restart path. Omit unavailable actions. On stale turn preserve text. Edit, move, remove/undo, hold/release or promote queued items by receipt. Stop holds backlog. |
| `src/panel/grid.rs`, `src/panel/details.rs` | Pin two to four agents, reorder, maximize/restore and unpin. Only the focused draft has primary emphasis. Show Resources, ownership, contracts, stages, independent Root todos, Watcher controls and read-only log one section at a time (110–112, 119–121). Closing logs leaves execution intact. |
| `src/panel/plan.rs`, `src/panel/prs.rs` | Canvas and List share prerequisite → dependent edges, per-node revisions and gated delta review. Expand folded milestones by evidence cursor. Show grants, leases and findings. Boards 108, 114, 115, 123 bind review to current head. Two untriaged follow-ups block MarkDone and Land Lane. Offer Fix now, Bind lane, Spawn hotfix, Defer with reason. Reflect server gates, exact-head verification, retry unfinished step and return to review on head change. |
| `src/panel/inbox.rs` | Rail and tab share one cross-mission queue. Blocking first, oldest within urgency. A choice or custom text requires explicit Send answer. Show scope and evidence for grants, approvals and CI. On concurrent resolution show result and retain unsent text for copying. Restore list anchor. |
| `src/launch.rs`, `src/environments.rs` | Guided first run connects one host profile and project. Validate nonempty ordered Research → Spec → Build → Review → Verify → Ship or scoped stages, offer Restore preset. The stage pill opens exact unmet checks. Local, LAN, Tailscale, SSH and self-hosted relay show host, age, latency, pair/revoke and Retry. Degraded host data stays marked stale. Pause Tree waits for every host. Resume rechecks ownership. Stop all is a separately confirmed disclosure. |

## Routing, accounts and recovery

`src/routing/registry.rs` owns host-scoped discovery, account linking, drain and disconnect. `src/routing/matrix.rs` keeps search, filters and legend within 108px and selected cell detail below the table. Keep the nine capability columns in the `CAPABILITY_KEYS` order of `daemon/kernel/src/provider_catalog.rs` — the eight core columns Tools, MCP, Images, Plan, Resume, Subagents, Effort, Cost plus the 9th `Low memory` column (`low_memory`, indicating multiplexed/in-process residency vs. per-session CLI processes per [07](07-agent-tooling-and-mcp.md#multiplexed-harness-pool-and-fenced-lru-ram-watermark-hibernation)). Pair `● / ◐ / —` with accessible supported, partial and unavailable labels. Unknown has its own explanation and refresh. The sample has 17 rows (7 connected, 9 available, 1 disabled). Local /v1 illustrates `● ● ◐ ◐ ◐ ● — ◐ ●` (with `low_memory = ●`; Claude illustrates `low_memory = —`). Read each provider's support and its reasons from the descriptor's `turn_support`. Custom ACP needs handshake and permission review. Local discovery reads the host's `/v1/models` and capability handshake. Keep credentials on the owning host by default (rotating OAuth refresh tokens never leave their owner; explicit opt-in E2EE static secret sharing and Single-Owner Refresh access-token leases follow [08](08-coordination-server-and-mesh.md#opt-in-e2ee-credential-sharing-single-owner-refresh)). The route picker uses stable IDs and previews timing before any change.

**Providers in the UI.** Views draw providers from the [descriptors in the snapshot](03-client-sdk-and-shadow-seam.md#recovery-routing-and-plan-selectors), through `ui/session/src/providers.rs`. No view keeps a provider list, label or colour of its own.

- Onboarding Step 01 and Settings → Add account offer the providers that have an import, sign-in or endpoint hook. A way to add an account shows only when its hook exists.
- A held provider is a disabled card with its reason. A provider without hooks and without a reason, such as OpenCode, is left out.
- Step 01 shows the logins that the host found. A login that cannot be copied is only mentioned, with the reason.
- For a pasted-code sign-in both views show the same form (`ui/session/src/paste_code_form.rs`): "Open the sign-in page", a field for the code or the full landing address, and "Finish". The field is cleared on send. A failed attempt offers to start again.
- `Unloaded` and `Denied` each have their own text. `Denied` does not look like loading or like an empty list.
- When a conversation or the project list could not be loaded, the view says so, gives the host's reason and offers Retry. Messages that were already loaded stay visible.

`src/routing/pools.rs` and `src/routing/roles.rs` render service decisions. Read `ListPolicies`, `ListFallbackEntries`, `ListPins` and `ListRouteHistory` by cursor. Save with `SetFallbackPolicy(policy, entries_ref)` and bind the manual `Failback` action to the current pin generation. Never rank candidates locally.

**Routing & Accounts → Account pools** displays Tier 1 sticky cache-affinity. Show thread, account, pin generation, headroom, five-hour and weekly reset windows, sample age and rollover history. A healthy assignment stays pinned through turns and retries. A burst 429 retains the pin and shows retry time. Confirmed macro exhaustion or a configured sustained outage can roll once to an eligible same-harness account at a reconciled boundary. Show the 10:42 Codex Studio → North marker and reason. Keep past costs with the original account. Label unknown telemetry, never promise a cache hit.

**Account lifecycle.** Bind each account row to generated `AccountLifecycleStatus` (wire prefix `ACCOUNT_STATUS_`). Only healthy `ACTIVE` admits new pins. `COOLDOWN` shows reset time and waits for a successful probe. `DISABLED` keeps the profile linked without pins, and `DISCONNECTED` offers Reconnect. Submit `SetAccountStatusRequest { harness_id, account_id, status, drain_policy, idempotency_key }` for authorized changes. Use the key as `client_request_id`. Track the receipt, confirmed Account and per-pin RouteEvent deltas.

Drain requests `DRAINING` with `ACCOUNT_DRAIN_KEEP_PINS`. Exclude new spawns and retain existing pins for prompt-cache affinity. Show remaining pins and allow a return to `ACTIVE` when eligible. By default, Disconnect requests `DISCONNECTED` with `ACCOUNT_DRAIN_KEEP_PINS`. Show `DRAINING` while pins remain and wait for confirmed disconnection. Force migration requires a separate confirmation naming the account, affected pins and possible cache loss before requesting `DISCONNECTED` with `ACCOUNT_DRAIN_FORCE_MIGRATE_PINS`. Show each reconciled rollover or scoped stop. Uncertain ownership blocks detachment. Cancel sends nothing. Show unresolved pins and service errors without claiming success.

**Routing & Accounts → Roles & guidelines** edits the scoped, revisioned `FallbackPolicy`. Show the winning source and revision. Use the first complete policy in mission override → role → harness pool order. Edits apply to new assignments unless a safe update is explicitly authorized. Tier 2 is an ordered, cursor-paged `FallbackChain` across models and harnesses. Each `FallbackEntry` selects harness, model, effort and eligible pool. Start the example with Claude Opus [Team] → Codex GPT-5 [North] → Antigravity Neon [Main] → **Local /v1 (vLLM · Studio)** · `Qwen4-35B-A3B` [Studio GPU]. Provide Add, Replace, Move up/down, Remove, Cancel and Save. Reject duplicate or missing routes, empty required chains and invalid thresholds. A revision conflict retains edits and offers reload and comparison.

Configure `on_macro_quota`, `on_provider_outage_after_secs` (positive seconds), `on_model_error` and `on_offline_use_local`. Show eligibility, skipped reasons and the first safe continuation. A missing duration disables outage switching. Entry overrides replace the trigger set. Exhaust Tier 1 before using the chain for quota or sustained outage. Model rejection before execution and confirmed offline launches may select eligible new work only. A configured offline route requires a reachable local endpoint. Local capacity shows slots and prefix-cache age. Full slots mean Queued. No eligible route shows Queued with reason and next known reset. Keep unresolved side effects held for reconciliation.

**Automatic failback** exposes `FailbackPolicy` beside the chain. `NewAgentsImmediately` (default) returns new launches to primary on recovery while preserving existing pins. `NextTurn` switches eligible work at the next safe turn boundary. `Manual` requires an explicit switch. Show current route, preferred route and effective timing before confirmation. Never interrupt an in-flight turn to fail back.

`src/recovery.rs` separates stale environment banners from provider recovery. Session loss shows reattachment in progress. Only fatal configuration may say “not accepted” with a repair link. Display `Reconnecting · attempt N` and `Probe failing · last ok Xs ago` from the service overlay. Preserve the session and pin during transient failures. A provider outage honors retry hints and the configured threshold. No `[failed]` cascade, hand-up, new owner request or consumed wave wake. Completed siblings, queue order and armed barriers survive. Stop and Pause Tree remain discoverable. On recovery reconcile outstanding receipts and missed events before enabling unsafe actions. Eligible interrupted work resumes automatically. For paused leads show one non-focus-stealing **Connection restored · N leads paused — [Resume all]** banner.

Bind N exclusively to the store's confirmed `RecoveryBatch { recovery_id, revision, created_at, total_leads, unresolved_count }` projection (`unresolved_count`, ordered monotonically by `revision`). Use `ListRecoveryLeads(recovery_id, page)` to page the sheet and resolve the full eligible set for Resume all, including offscreen leads. Read `RecoveryLeadEntry.unresolved` and `last_outcome`. Submit `ResumeAll(recovery_id, lead_ids, idempotency_key)` for nonempty bounded groups of distinct eligible unresolved IDs in stable lead ID order. Use one key per group as `client_request_id`. Disable repeated taps while pending. Reconcile an uncertain result under the original key and identical payload.

Consume the generated `ResumeAllResponse { recovery_id, outcomes: [RecoveryLeadOutcome { lead_id, status, error_class?, detail }], page_info, remaining_unresolved }` strictly for per-lead attempt outcomes. Pass `page_info.next_page_token` to read-only `ListRecoveryOutcomes(recovery_id, idempotency_key, page)`. Merge by recovery and lead ID. Status names below omit the `RECOVERY_OUTCOME_` prefix. Remove `RESUMED` from retry candidates. Keep `STILL_PAUSED` and `FAILED_RETRYABLE` visible with the reason. Show `SKIPPED` detail and recheck eligibility against the batch. Never set the banner count from `remaining_unresolved`; refresh `ListRecoveryBatches` after a mutation if needed and derive the banner count solely from the confirmed `RecoveryBatch.unresolved_count` projection. Auto-clear only when the confirmed batch reaches zero, and keep the banner cleared even if a delayed attempt page arrives with a positive `remaining_unresolved`. Dismiss hides the banner without authorizing execution or losing the unresolved set. **Retry unresolved** refreshes the same recovery, selects only still-unresolved eligible IDs in stable order and submits with a new `idempotency_key` per group. Never retry successful leads or override manual pauses or stops.

## Verification after review

First freeze `DesktopSession`, `PanelRoute`, geometry and semantic tokens against [00](00-workspace-and-seams.md). Then work independently by file ownership above. These are future checks. Use `RUSTUP_TOOLCHAIN=1.100.1 cargo test -p akort-gpui --test gpui <folder>::<file>::` for each named integration target, such as `--test gpui shell::layout::`.

| Target | Required evidence |
| --- | --- |
| `tests/shell/layout.rs` | Assert rectangles at 1279, 1280, 1440, 1680, 2400, 2560 and portrait, tab and density reversals, overlay CTA count, focus and zero extra columns. |
| `tests/work/tree.rs` | At 0.44, 0.45, 0.74, 0.75 and 1.0 verify LOD, clipping, crossing edges, deck, zoom anchor, zero hover reflow and keyboard parity. Count ≤256 buckets, zero camera-only cache rebuilds and exactly one viewport rectangle per camera update. Check state and fold invalidation. |
| `tests/windows.rs` | Race repeated opens, failed creation, monitor removal, editor takeover and close. Assert one handle and draft per target and one subscription per distinct interest. Delay a pop-out snapshot while main-window deltas advance. Reopen and inject stale-generation frames. Verify isolated cursors, restored canvas and no cancel. |
| `tests/paging.rs` | Exercise 10,000+ turns, 400 harnesses, jumps, duplicates and stale pages. Resident rows plateau. Focus and scroll stay stable as data arrives. |
| `tests/shell/actions.rs` | Check stale steer, held queue, one receipt, manual pauses, all three failback modes, triage gate, one wake across recovery and reconnection without focus theft. Verify mixed recovery outcomes across pages, zero-count `RecoveryBatch` arriving before a delayed attempt page with positive `remaining_unresolved` (banner stays cleared), lost response versus explicit retry keys, graceful drain and cancellation before force migration. |

**120fps budget.** Run `RUSTUP_TOOLCHAIN=1.100.1 cargo bench -p akort-gpui --bench tree` from `benches/tree.rs`. Include the main canvas and minimap in both tiers. Use deep and broad trees, 712px and 1490px panels and all three LODs. After warmup sample 1,000 frames per case. Record CPU, build, visible primitives, bucket and rebuild counts, p95 and p99.

- **200 expanded nodes, 199 edges** — Require p95 layout + cull + minimap draw **< 2.0 ms** on topology-change frames, including minimap rebuild.
- **2,000+ expanded nodes** — Require p95 camera pan/zoom frame **< 4.0 ms** for main canvas cull + visible paint + cached minimap viewport rect. Repeat with additional offscreen branches at fixed visible density. Count visited primitives and bucket accesses to verify O(visible + minimap_buckets) work with zero full-graph scans or cache rebuilds during camera movement.

Separately replay pan/zoom and streaming on target 120Hz hardware, require p95 end-to-end frame ≤8.33ms. Coalesce updates, call `cx.notify()` only on changed inputs and step finite transitions only while active. Zero continuous idle repaints. Assert zero additional application redraw requests over 10 seconds after settling. No permanent frame callback or spinner loop.

**Capture.** `apps/desktop/src/capture.rs` selects the board stem without `-dark` as the view name (101–130, 201). Use Shadow with fixture time, locale, scale 1, loaded fonts, fixed pointer/focus and transitions settled. In isolated Xvfb force X11 and Lavapipe via the runner's Vulkan ICD path. Await the actual presented frame and capture the app client rectangle losslessly as PNG. Fail on missing frame, wrong dimensions or write error. No sleeps. With a prebuilt binary and configured Lavapipe, capture board 122 as follows.

```sh
xvfb-run -a -s "-screen 0 2560x1440x24" akort-desktop --backend shadow --mode dense --size 2560x1440 --view 122-command-center-4k --screenshot /tmp/akort-122.png
```

Compare 101, 102, 103, 105, 106, 122, 129, 130 and 201 to manifest dimensions and reference pixels. Document locked differences such as the unified status strip. Sample flat fills exactly and check text bounds, occlusion and pure-black fraction. Exercise actual multi-window behavior on macOS and Linux separately. Software capture cannot certify GPU frame time. Run the [transport substitution](00-workspace-and-seams.md#acceptance-and-substitution) with equivalent data.

## CUTS enforcement checklist

Reject these from views, command registry, menus, shortcuts, palette results, accessibility actions and localized copy. Test absence in `tests/cuts.rs`.

- [ ] Zero embedded terminal, file explorer or issues tracker.
- [ ] Zero Snooze, Settled, Schedules or Shift+Enter copy.
- [ ] Zero checkpoint rollback UI. Internal durable recovery stays service-owned.
- [ ] Zero voice, camera or guest share.
- [ ] Zero browser or mobile simulator.
- [ ] Zero Clerk or hosted cloud relay. Operator-owned relay remains an explicit route.
