# Design Parity Harness

Compares `akort-design` (primary) or OpenPencil (fallback) `.akd` (legacy `.akdesign`) / `.fig` exports against headless `akort-desktop` captures.

## Directory Layout

- `design/parity.toml` — manifest defining defaults and screens to verify.
- `design/akdesign.toml` — workspace manifest; `use` paths in every source are relative to `design/`.
- `design/tokens/` — `akort.akdesign` (colour, `space` and `radius` tokens and the text styles the sources use) and `akort-oled.akdesign` (mirrors `theme.rs`, checked by `design_token_parity`).
- `design/components/` — shared parts: `primitives`, `chrome` (rail, headers, status bar), `home`, `conversation` (turns, worker cards, composer, coordinator pane), `workspace` (request, tree and plan cards, outline row) and the onboarding parts. Change these, not a screen's copy.
- `design/screens/<id>.akdesign` — one artboard per file, 1512x960: `home-triage`, `home-zero`, `thread-tree`, `thread-focus`, `thread-chat`, `needs-you`, `plan`, `onboarding-providers` (setup step 1, Accounts), `onboarding-no-accounts` and `onboarding-add-account` (states of that step, without a parity entry), `onboarding-import`. `.akd` and `.fig` sources also work.
- `design/pages/` — pages used to build a `.fig`: `components` holds every shared part, and each `<screen>` page adds one screen to it.
- `design/.parity-out/` — default output directory for generated PNGs and JSON reports (gitignored).

### Authoring notes

- Content follows the Atlas fixture that the headless captures render, so the design and the app can be compared directly.
- `app-*` text styles use weight 400 because the app bundles one Inter face and GPUI draws every weight with it.
- Single-line labels hug their text (`auto-resize=width-and-height`). The engine rounds the width up, as GPUI does, so never give a label a measured `w`.
- Set text colour with `color=$tok.*` only, and use tokens inline (`gap=$tok.space.sm`, `px=`, `radius=`). Use `bind` only where there is no shorthand, such as single corners.
- Give an instance `w` or `h` only when it differs from its component.
- `spacing_grid` in `akdesign.toml` is 4 px and applies to literal values; off-grid spacing needs a `space` token.
- The faint dot grid behind the tree and plan canvases is left out. The disabled Send label and the Start thread keycap are more contrasty than the app so that they meet WCAG AA.
- To read an exported `.fig` back in, build a page from `design/pages/`. A `.fig` built directly from a screen needs `import --split`.
- `line-height` needs a unit: `20px`, `140%` or `auto`. akort-design 1.1.0 and later reject a bare number.
- Check changes with `./scripts/design-parity validate`. It runs `akort-design --root design <step> akdesign.toml` for `check`, `lint` and `fmt --check`, which cover every `.akdesign` file under `tokens/`, `components/`, `screens/` and `pages/`, including files that no screen uses. To fix formatting, run `akort-design --root design fmt akdesign.toml`.

## Manifest Schema (`design/parity.toml`)

`[defaults]` provides fallback values inherited by every `[[screen]]` entry.

| Field | Scope | Default | Description |
| --- | --- | --- | --- |
| `id` | `[[screen]]` | required | Unique screen identifier used for `--screen` and output filenames. |
| `source` | `[[screen]]` | required* | Relative path to a `.akd`, legacy `.akdesign`, or `.fig` source file, symlink-jailed to repo root (mutually exclusive with `fig`). |
| `fig` | `[[screen]]` | required* | Legacy alias for `.fig` source files (mutually exclusive with `source`). Exactly one of `source` or `fig` must be set. |
| `view` | `[[screen]]` | required | Target `akort-desktop` view identifier to capture. |
| `node` | `[[screen]]` | optional | Node ID to export (mutually exclusive with `page` and `page_id`). |
| `page` | `[[screen]]` | optional | Page name to export (supported only with `--engine openpencil`; mutually exclusive with `node` and `page_id`). |
| `page_id` | `[[screen]]` | optional | Page ID to export (passed as `--node <page_id>` on `akort-design`; mutually exclusive with `node` and `page`). |
| `size` | `[[screen]]` | optional | Target `WxH` capture size (`[[screen]]`-only; not valid in `[defaults]`). Passed as `--viewport WxH` to `akort-design` when set; auto-detected from the exported PNG if omitted; asserted if specified. |
| `engine` | both | `"akort-design"` | Reference export engine: `"akort-design"` (primary headless engine) or `"openpencil"` (fallback). |
| `scale` | both | `1.0` | Export scale factor. |
| `backend` | both | `"shadow"` | Desktop rendering backend: `"shadow"` (in-process deterministic Atlas fixtures) or an externally managed loopback `"grpc://..."` daemon. See [Backend & Seeding](#backend--seeding). |
| `seed_atlas` | both | `false` | Whether to seed the Atlas fixture before capture. Rejected when `true` for `"shadow"` or `"grpc://..."` (only applies to auto-spawned local daemons). |
| `mode` | both | `"dense"` | Desktop layout mode: `"dense"`, `"guided"`, or `false` (omits `--mode` when invoking `akort-desktop`). |
| `design_mode` | both | optional | Design variable mode passed as `--mode <value>` to `akort-design` (e.g. `"Theme=Dark"`), or `false` to clear an inherited default. Does not affect desktop layout `mode`. |
| `theme` | both | optional | Relative path to a theme overlay file (symlink-jailed to repo root) passed as `--theme <path>` to `akort-design`, or `false` to clear an inherited default. |
| `max_diff_pct` | both | `2.0` | Maximum allowed percentage of differing pixels. |
| `color_threshold` | both | `0.10` | Per-pixel YIQ perceptual delta threshold. |
| `min_ssim` | both | `0.95` | Minimum allowed luminance SSIM score (`0.0..=1.0`), or `false` to disable SSIM gating. |
| `ignore_aa` | both | `true` | Exclude anti-aliased edge pixels from diff counts. |
| `font_policy` | both | `"warn"` | How font mismatches or missing fonts are handled by the OpenPencil fallback (`"warn"`, `"strict"`, or `"allow"`). |
| `enabled` | both | `true` | Whether the screen is included in parity runs (set `false`, with a one-line reason, on a screen that does not pass yet). |

### Reference Export Engines & Binary Resolution

`akort-design` 1.1.0 is the minimum version. The harness runs `akort-design --version` before it uses the binary, with either engine, and fails if the version is older (`1.1.0-rc1` counts as older), unreadable, or not reported within 10 seconds. There is no fallback. OpenPencil exports of `.fig` sources do not use `akort-design` and skip this test.

- **`akort-design` (default)**:
  - `.akd` (primary) and `.akdesign` (legacy alias) sources run `akort-design --root <workspace> render <source> --direct -f png -s <scale> -o <out>` (plus `--node`, `--viewport`, `--mode`, `--theme` when configured). `<workspace>` is the nearest ancestor of the source that holds `akdesign.toml`, never above the repo root, or the repo root when there is none. Source and theme are passed relative to it.
  - Parity uses direct rendering, so it does not validate the `.fig` round trip. A binary without `render --direct` fails; the harness never falls back to compile-first rendering.
  - When paired with an older `.akdesign`-only `akort-design` binary that rejects `.akd` paths (or `.akd` `theme` paths), the harness prints a warning, stages a bounded, symlink-jailed copy in a private temp directory with non-colliding `.akdesign` aliases and retries without modifying the repository.
  - `.fig` sources run a 2-step headless flow in a private temp dir: `akort-design import <fig> -o <tmp>/source.akdesign` followed by `akort-design --root <tmp> render source.akdesign ...`.
  - Page-by-name (`page`) is not supported by `akort-design render`; use `node` / `page_id` or pass `--engine openpencil`.
  - Binary precedence: `--akort-design-bin` → `AKORT_DESIGN_BIN` → `akort-design` on `PATH` → `/projects/akort-design/target/release/akort-design` → `/projects/akort-design/target/debug/akort-design`.
- **`openpencil` (fallback via `--engine openpencil` or `engine = "openpencil"`)**:
  - `.fig` sources run `openpencil export <fig> -f png -s <scale> --font-policy <policy> -o <out>`.
  - `.akd` and legacy `.akdesign` sources compile in a private temp dir via `akort-design --root <workspace> build <source> -o <tmp>/source.fig` (forwarding `--viewport`, `--mode`, `--theme`, with the same transparent `.akdesign` staging fallback for legacy binaries), then invoke `openpencil export`.
  - Binary precedence: `--openpencil-bin` → `OPENPENCIL_BIN` → `openpencil` on `PATH` → `~/.local/bin/openpencil`.

### Backend & Seeding

- `backend` accepts `"shadow"` (default, runs deterministic Atlas fixtures in-process) or an externally managed loopback `"grpc://..."` daemon.
- Local IPC transports (`unix://`, `npipe://`) and remote transports (`grpcs://`, `coord+wss://`) are rejected by the parity harness.
- `seed_atlas = true` is rejected for both `"shadow"` and `"grpc://..."` because Atlas seeding only affects auto-spawned local daemons.

## CLI Commands

Run via `./scripts/design-parity`:

```bash
./scripts/design-parity list [--manifest <path>] [--json <path>]
./scripts/design-parity validate [--manifest <path>] [--akort-design-bin <path>] [--timeout <seconds>] [--json <path>]
./scripts/design-parity export [--screen <id>...] [--out-dir <dir>] [--engine akort-design|openpencil] [--akort-design-bin <path>] [--openpencil-bin <path>]
./scripts/design-parity capture [--screen <id>...] [--out-dir <dir>] [--desktop-bin <path>] [--size WxH]
./scripts/design-parity compare <ref.png> <app.png> [--diff <diff.png>] [--side-by-side <cmp.png>] [--max-diff-pct N] [--color-threshold T] [--min-ssim S] [--no-min-ssim] [--no-ignore-aa] [--json <report.json>]
./scripts/design-parity check [--screen <id>...] [--out-dir <dir>] [--engine akort-design|openpencil] [--desktop-bin <path>] [--akort-design-bin <path>] [--openpencil-bin <path>] [--json <report.json>] [--skip-validate] [--skip-export] [--skip-capture] [--require-enabled] [--timeout <seconds>]
```

### Source Validation

`validate` runs `check`, `lint` and `fmt --check` on the sources of every screen in the manifest, disabled ones included. All three steps run even if one fails, and `--timeout` (default 60) limits each step.

- Each design workspace is validated once, through its `akdesign.toml`. A source that this does not cover is validated on its own: one with no `akdesign.toml` above it, one outside the four module directories, or a `.akd` file.
- `akort-design` 1.1.0 itself rejects the `.akd` extension, so a `.akd` source fails validation even though export can still stage it. Use `.akdesign`.
- `.fig` sources have nothing to validate, and the output says so. A manifest with nothing to validate is an error (exit 2).
- Errors and wrong formatting fail. Warnings do not: many of them describe the shipped app, such as desktop controls smaller than 44 px. Their count is always printed, and `akort-design --root design lint akdesign.toml` lists them. Do not relax `[rules]` in `akdesign.toml` to remove them.

`check` validates the selected screens once before it exports them. If validation fails, the screens are still compared, but the run fails with exit 1. `--skip-validate` turns validation off, and `--skip-export` does too because it needs no `akort-design`; both print a warning.

### Exit Codes

- `0` — all selected screens passed, or 0 enabled screens were selected.
- `1` — parity failure, source validation failure, or a runtime/IO error.
- `2` — CLI argument error, manifest validation error, nothing to validate (`validate`), or no enabled screens with `--require-enabled`.

## JSON Report Schemas

Passing `--json <path>` writes a UTF-8 JSON report:

- **`list`**: `{ version, manifest, repo_root, screens }`
  - `version`: schema version (`1`).
  - `manifest`: resolved path to `parity.toml`.
  - `repo_root`: resolved repository root path.
  - `screens`: array of manifest entries (`id`, `enabled`, `engine`, `view`, `size`, `fig`, `fig_exists`, `source`, `node`, `page`, `page_id`, `scale`, `backend`, `seed_atlas`, `mode`, `design_mode`, `theme`, `max_diff_pct`, `color_threshold`, `min_ssim`, `ignore_aa`, `font_policy`).
- **`compare`**: `{ passed, reason, ref_size, app_size, total_pixels, diff_pixels, aa_pixels, diff_pct, ssim, diff_bbox, max_yiq_delta, mean_yiq_delta, diff_path, side_by_side_path }`
  - `passed`: boolean parity verdict.
  - `reason`: `"ok"`, `"dimension_mismatch"`, `"diff_pct_exceeded"`, `"ssim_below_min"`, or `"diff_pct_and_ssim_failed"`.
  - `ref_size` / `app_size`: `[width, height]` arrays.
  - `diff_bbox`: `{ x, y, width, height }` or `null`.
  - `ssim`: luminance SSIM score or `null` (for dimension mismatches).
  - `diff_path` / `side_by_side_path`: saved artifact paths or `null`.
- **`validate`**: `{ version, manifest, validation }`, with `validation` as described under `check`.
- **`check`**: `{ version, passed, summary, screens, validation }`
  - `version`: schema version (`1`).
  - `passed`: boolean overall verdict; `false` if a screen or the source validation failed.
  - `summary`: `{ total, passed, failed, errored }`, counting screens only.
  - `screens`: array of per-screen objects (`id`, `status`, `passed`, `error`, `ref_path`, `app_path`, `diff_path`, `side_by_side_path`, `result`), where `result` matches the `compare` schema or is `null` on error.
  - `validation`: `{ status, reason, tool_version, workspaces, unvalidated_sources }`.
    - `status`: `"passed"`, `"failed"` or `"skipped"`; `reason` explains the last two and is otherwise `null`.
    - `tool_version`: the `akort-design` version used, or `null` if none was accepted or needed.
    - `workspaces`: one `{ root, target, screens, steps }` per validated target; each step is `{ step, passed, exit_code, summary, output }`, with `exit_code` `null` on a timeout.
    - `unvalidated_sources`: `.fig` sources.

## How Parity Is Measured

1. **Exact resolution gate**: reference and captured PNG dimensions must match exactly; any mismatch is a hard failure.
2. **YIQ perceptual delta (`color_threshold`)**: pixels whose perceptual YIQ color difference exceeds `color_threshold` are flagged as differing.
3. **Anti-aliasing exclusion (`ignore_aa`)**: uses Vysniauskas/pixelmatch anti-aliasing detection to ignore subpixel edge differences caused by Skia vs FreeType rasterization while still catching real layout and color regressions. Pass `--no-ignore-aa` to `compare` to disable.
4. **Luminance SSIM (`min_ssim`)**: checks structural similarity on luminance against the configured floor. Set `min_ssim = false` in TOML (or pass `--no-min-ssim` to `compare`) to disable.

Each checked screen writes these artifacts to `--out-dir` (default `design/.parity-out/`):

- `<id>.ref.png` — reference PNG exported from the `.akd`, `.akdesign`, or `.fig` file.
- `<id>.app.png` — screenshot captured from `akort-desktop`.
- `<id>.diff.png` — highlighted pixel-diff overlay.
- `<id>.compare.png` — side-by-side comparison image.

Failed `export`, `capture`, or `check` runs clear stale outputs and publish atomically so subsequent `--skip-export` or `--skip-capture` runs cannot silently reuse stale PNGs.

## Prerequisites

- **Python 3** with `tomllib` (stdlib in 3.11+), `Pillow`, and `numpy`.
- **`akort-design` CLI 1.1.0 or later** — primary headless reference engine (resolved from `--akort-design-bin`, `AKORT_DESIGN_BIN`, `PATH`, or `/projects/akort-design/target/{release,debug}/akort-design`). Install it with `cargo install --git https://github.com/akort-org/akort-design --tag v1.1.0 --locked --no-default-features --bin akort-design`.
- **`openpencil` CLI (`v0.18.0+`)** — optional fallback reference engine invoked headlessly with `--engine openpencil`.
- **`akort-desktop`** binary.
- **`Xvfb`** for headless X11 display hosting.
- **ImageMagick `import`** for capturing the X11 window.
- **Lavapipe Vulkan ICD** (optional) for deterministic headless GPUI rendering.

## Quick Workflow

1. Drop `<screen>.akdesign` (or `<screen>.fig`) into `design/screens/`.
2. Point `source = "design/screens/<screen>.akdesign"` (or `fig`) and set `enabled = true` in `design/parity.toml`.
3. Run:

```bash
./scripts/design-parity check --screen <id>
```
