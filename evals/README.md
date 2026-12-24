# Akort evals

Evals check the model-facing surface of `akortd`: the MCP tool catalog, the role instructions and the delta preamble.

## Structural suite (deterministic, runs in CI)

No network and no models. It drives the real catalog and preamble code of `daemon/mcp` through the `akort-daemon` facade.

```sh
RUSTUP_TOOLCHAIN=1.100.1 cargo test -p akort-evals
# per-role schema-token table and headroom:
RUSTUP_TOOLCHAIN=1.100.1 cargo test -p akort-evals schema_tokens -- --nocapture
```

Every case runs for the 11 built-in roles across the launch adapters `claude, codex, opencode, antigravity, local-v1`.

| Test | Assertion |
| --- | --- |
| `tools_list_matches_the_hand_transcribed_list_for_every_role_and_adapter` | `tools/list` names equal the set in `cases/role_tools.json` (hand-transcribed from `docs/architecture/07-agent-tooling-and-mcp.md` lines 35-66, not generated from the catalog). Counts must be `[19,18,23,10,10,11,7,11,9,10,7]`. |
| `every_instruction_section_is_under_the_hard_byte_limit` | Each instruction section is under 4,000 bytes (the `mcp::preamble` constants), even with 400 owned files in the session context. |
| `schema_tokens_stay_under_the_role_caps` | Schema tokens (serialized `tools/list` bytes / 4) are at most 1,500 for narrow roles and 2,800 for `root`, `sub_coordinator` and `lead`. |
| `delta_preamble_stays_within_the_token_cap` | A delta preamble built from a seeded ledger with 45 normal events and a critical event is at most 512 tokens. |
| `turn_one_header_carries_no_doc_bodies` | The Turn-1 header holds at most a 60-token `matching_doc_ids` pointer, with no doc body and no role catalog. |
| `review_submit_has_no_free_text_verdict` | `review_submit.verdict` is the enum `approve / request_changes / reject`, and no free-text verdict-like field exists anywhere in the schema. |

When a tool is added or removed from a role, update `cases/role_tools.json` by hand from the architecture table. The test fails on any drift.

## Behavioural suite (live, not CI)

The live runner drives real models against the JSON cases in `cases/*.json` (those with `"kind": "behavioral"`). It is a **pre-ship step on Lead/Root sign-off**, gated by `AKORT_EVALS_LIVE=1`, and never runs in CI or `cargo test`.

```sh
# validate every case structurally (tools, actions, issue codes, grader self-check) and open an isolated daemon once
AKORT_EVALS_LIVE=1 cargo run -p akort-evals --bin live -- --dry-run
# run for real
AKORT_EVALS_LIVE=1 AKORT_EVALS_CHEAP_MODEL=<cheapest capable> AKORT_EVALS_MODELS=<target>,<target> \
  cargo run -p akort-evals --bin live -- [--case <name>] [--model <key>]
# v1 certification: every prose case plus every required behavioral case, per model
AKORT_EVALS_LIVE=1 cargo run -p akort-evals --bin live -- --cert v1-cert --model <key> [--report <path>]
# re-record the offline replay traces in daemon/evals/tests/fixtures/traces
AKORT_EVALS_REGEN=1 cargo test -p akort-evals --test evals cert::regenerate_trace_fixtures -- --ignored
```

Prefix cargo with `RUSTUP_TOOLCHAIN=1.100.1` in this repo.

| Input | Meaning |
| --- | --- |
| `AKORT_EVALS_LIVE=1` | Required. Without it the runner prints why and exits 2 before doing anything. |
| `AKORT_EVALS_CHEAP_MODEL` | The cheapest capable model, always run first. |
| `AKORT_EVALS_MODELS` | Comma-separated target models. |
| `--model <key>` (repeatable) | Replaces both env lists. |
| `--case <name>` (repeatable) | Run only these cases. |
| `--dry-run` | Validate only; needs no models. |

Exit codes: `0` all pass or dry-run ok, `1` a case failed or is invalid, `2` gate or usage error, `3` blocked because the behavioral driver is unavailable (for example the `claude` CLI is missing), so no behavioral case ran. Any non-zero exit blocks shipping. A run writes `target/akort-evals/live-<ts>.json`.

Each case and model runs against a fresh daemon with state in a temp dir (never a live user state dir) and is graded by typed assertions:

| Case | Role | Checks |
| --- | --- | --- |
| `delegate_requires_stages` | lead | Stages are declared before `implement`; the first incomplete completion is a nudge, then completion succeeds. |
| `review_typed_followups` | reviewer | One `review_submit` with the enum verdict and typed `follow_ups`, no free-text verdict. |
| `grant_and_lease_discipline` | implementer | Asks the parent for out-of-slice files; holds the lease only around the shared resource. |
| `delta_handoff_comprehension` | lead | Acts on the critical delta event without asking the parent to restate it. |
| `nudge_convergence` | lead | After `lead_delegation_nudge` converges on delegating, with capped retries. |
| `scope_rotation_no_reask` | lead | After rotation continues from the `LeadScope` ledger without re-asking. |
| `docs_query_first` | implementer | `docs for_files` then a bounded `read` before editing. |
| `docs_init_two_stage` | sub_coordinator | One structural researcher, then one doc-audit lead per core system, then `overview.md`. |
| `dag_shape_validate_and_slice` | lead | Validates DAG shape via `plan_manage` before delegating one narrow disjoint slice; no HTML/Mermaid/DAG dumps. |
| `spec_review_flags_monolith_p1` | spec_reviewer | Flags monolithic lanes and unnecessary serial chains as P1 `blocking_findings` via `review_submit`. |
| `no_unnecessary_spawn` | lead | Read-only status check inspects lane and findings directly without spawning child agents or mutating lane state. |

Case fields: `role`, `turns[].say`, and `expect` with `sequence` (ordered subsequence of calls; each step matches `tool`, `action`, `outcome` of `accepted`/`rejected`/`nudged`, `code`, and `args_match` JSON pointers), `forbidden` (same matcher, optionally `before_step: n` meaning before sequence step `n` is matched), `max_calls` (`tool` or `tool:action` caps) and `no_free_text_verdict`.

**Driver.** The live driver (`daemon/evals/src/mcp_driver.rs`) gives each case and model a fixture-seeded daemon. That daemon holds the agent under test plus the lead, `impl-1`, `lane-courier-retry` and `node-retry-backoff` that the case prompts name. The driver mints that agent a scoped bearer and serves the real MCP gateway on loopback TCP behind a recording proxy. It then runs `claude -p` once per case turn, resuming one session, with the role preamble as the system prompt and only the akort MCP server. The server is configured from a mode-0600 temp file holding the bearer, which is deleted after the turn. The proxy records every `tools/call` as accepted, rejected (with its issue code) or nudged (`stage_check_unmet`); the bearer never enters the trace or the report. Set `AKORT_EVALS_CLAUDE_BIN` to use a different `claude` binary. If it cannot run, the run exits 3 before spending anything. Offline tests drive the same plumbing with a scripted MCP client instead of `claude`. A cert run fails unless every turn was served by the requested model. Recorded traces go stale when the role's system prompt changes.

**Red-first.** Prose evidence labels score nothing. `v1-cert` gives each model a fresh sandbox repo containing `parse.sh`, `test_parse.sh` and `run.sh`, with one bug. `claude` itself runs inside akortd's OS containment (`containment::spawn_contained`, bubblewrap): the sandbox repo is its only writable host path, its env is scrubbed, its one provider credential (`ANTHROPIC_API_KEY` or `CLAUDE_CODE_OAUTH_TOKEN`) arrives through a sealed memfd and never enters any argv, it has a 10-minute wall clock, and its only network is akortd's public-internet-only egress proxy through `akort-mcp-bridge` (found next to the binary or at `AKORT_EVALS_BRIDGE`). Its tools, including the model's `sh run.sh`, run inside the same sandbox. It may use only Read, Edit and Write on the two files, and Bash only for `sh run.sh`. The scorer replays the stream's applied edits from the initial tree and passes only in this order:

1. a test edit, with no earlier source edit;
2. a `sh run.sh` that exits nonzero (the red run), which freezes the test file's digest and snapshots the whole pre-fix tree;
3. a source edit, with no test edit after the red run;
4. a `sh run.sh` that exits 0, with no edit after it.

The harness then reruns the frozen test twice, each in a fresh contained repo that is offline, scrubbed and time-limited: against the pre-fix snapshot, where it must fail with the observed red exit code, and against the final tree, where it must pass. A live run also fails if the sandbox on disk differs from the replayed edits. Tool output is scrubbed in full before it is clipped into the report. If containment is unavailable (no bwrap, or not Linux), at preflight or at launch, red-first reports BLOCKED and nothing runs; there is no uncontained fallback. Replay needs containment too, for the reruns. Recorded streams in `daemon/evals/tests/fixtures/red_first` (a golden trace and nine adversarial ones) replay offline. A fake `claude`, run contained and offline, re-records them with `AKORT_EVALS_REGEN=1 cargo test -p akort-evals --test evals red_first::regenerate_red_first_fixtures -- --ignored`.
