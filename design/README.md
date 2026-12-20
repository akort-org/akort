# Design Parity Harness

Compares OpenPencil `.fig` exports against headless `akort-desktop` captures.

## Directory Layout

- `design/parity.toml` — manifest defining defaults and screens to verify.
- `design/screens/<id>.fig` — checked-in OpenPencil source files (currently empty with `.gitkeep`; screens stay `enabled = false` until their `.fig` file is added).
- `design/.parity-out/` — default output directory for generated PNGs and JSON reports (gitignored).

## Manifest Schema (`design/parity.toml`)

`[defaults]` provides fallback values inherited by every `[[screen]]` entry.

| Field | Scope | Default | Description |
| --- | --- | --- | --- |
| `id` | `[[screen]]` | required | Unique screen identifier used for `--screen` and output filenames. |
| `fig` | `[[screen]]` | required | Path to the OpenPencil `.fig` source file. |
| `view` | `[[screen]]` | required | Target `akort-desktop` view identifier to capture. |
| `node` | `[[screen]]` | optional | Node ID to export from the `.fig` file (mutually exclusive with `page` and `page_id`). |
| `page` | `[[screen]]` | optional | Page name to export (mutually exclusive with `node` and `page_id`). |
| `page_id` | `[[screen]]` | optional | Page ID to export (mutually exclusive with `node` and `page`). |
| `size` | `[[screen]]` | optional | Target `WxH` capture size (`[[screen]]`-only; not valid in `[defaults]`). Auto-detected from the exported `.fig` PNG if omitted; asserted if specified. |
| `scale` | both | `1.0` | Export scale factor. |
| `backend` | both | `"shadow"` | Desktop rendering backend: `"shadow"` (in-process deterministic Atlas fixtures) or an externally managed loopback `"grpc://..."` daemon. See [Backend & Seeding](#backend--seeding). |
| `seed_atlas` | both | `false` | Whether to seed the Atlas fixture before capture. Rejected when `true` for `"shadow"` or `"grpc://..."` (only applies to auto-spawned local daemons). |
| `mode` | both | `"dense"` | Desktop layout mode: `"dense"`, `"guided"`, or `false` (omits `--mode` when invoking `akort-desktop`). |
| `max_diff_pct` | both | `2.0` | Maximum allowed percentage of differing pixels. |
| `color_threshold` | both | `0.10` | Per-pixel YIQ perceptual delta threshold. |
| `min_ssim` | both | `0.95` | Minimum allowed luminance SSIM score (`0.0..=1.0`), or `false` to disable SSIM gating. |
| `ignore_aa` | both | `true` | Exclude anti-aliased edge pixels from diff counts. |
| `font_policy` | both | `"warn"` | How font mismatches or missing fonts are handled. |
| `enabled` | both | `true` | Whether the screen is included in parity runs (set `false` on each screen until its `.fig` file exists). |

### Backend & Seeding

- `backend` accepts `"shadow"` (default, runs deterministic Atlas fixtures in-process) or an externally managed loopback `"grpc://..."` daemon.
- Local IPC transports (`unix://`, `npipe://`) and remote transports (`grpcs://`, `coord+wss://`) are rejected by the parity harness.
- `seed_atlas = true` is rejected for both `"shadow"` and `"grpc://..."` because Atlas seeding only affects auto-spawned local daemons.

## CLI Commands

Run via `./scripts/design-parity`:

```bash
./scripts/design-parity list [--manifest <path>] [--json <path>]
./scripts/design-parity export [--screen <id>...] [--out-dir <dir>] [--openpencil-bin <path>]
./scripts/design-parity capture [--screen <id>...] [--out-dir <dir>] [--desktop-bin <path>] [--size WxH]
./scripts/design-parity compare <ref.png> <app.png> [--diff <diff.png>] [--side-by-side <cmp.png>] [--max-diff-pct N] [--color-threshold T] [--min-ssim S] [--no-min-ssim] [--no-ignore-aa] [--json <report.json>]
./scripts/design-parity check [--screen <id>...] [--out-dir <dir>] [--desktop-bin <path>] [--openpencil-bin <path>] [--json <report.json>] [--skip-export] [--skip-capture]
```

### Exit Codes

- `0` — all selected screens passed, or 0 enabled screens were selected.
- `1` — parity failure, or a runtime/IO error.
- `2` — CLI argument error or manifest validation error.

## JSON Report Schemas

Passing `--json <path>` writes a UTF-8 JSON report:

- **`list`**: `{ version, manifest, repo_root, screens }`
  - `version`: schema version (`1`).
  - `manifest`: resolved path to `parity.toml`.
  - `repo_root`: resolved repository root path.
  - `screens`: array of manifest entries (`id`, `enabled`, `view`, `size`, `fig`, `fig_exists`, `node`, `page`, `page_id`, `scale`, `backend`, `seed_atlas`, `mode`, `max_diff_pct`, `color_threshold`, `min_ssim`, `ignore_aa`, `font_policy`).
- **`compare`**: `{ passed, reason, ref_size, app_size, total_pixels, diff_pixels, aa_pixels, diff_pct, ssim, diff_bbox, max_yiq_delta, mean_yiq_delta, diff_path, side_by_side_path }`
  - `passed`: boolean parity verdict.
  - `reason`: `"ok"`, `"dimension_mismatch"`, `"diff_pct_exceeded"`, `"ssim_below_min"`, or `"diff_pct_and_ssim_failed"`.
  - `ref_size` / `app_size`: `[width, height]` arrays.
  - `diff_bbox`: `{ x, y, width, height }` or `null`.
  - `ssim`: luminance SSIM score or `null` (for dimension mismatches).
  - `diff_path` / `side_by_side_path`: saved artifact paths or `null`.
- **`check`**: `{ version, passed, summary, screens }`
  - `version`: schema version (`1`).
  - `passed`: boolean overall verdict.
  - `summary`: `{ total, passed, failed, errored }`.
  - `screens`: array of per-screen objects (`id`, `status`, `passed`, `error`, `ref_path`, `app_path`, `diff_path`, `side_by_side_path`, `result`), where `result` matches the `compare` schema or is `null` on error.

## How Parity Is Measured

1. **Exact resolution gate**: reference and captured PNG dimensions must match exactly; any mismatch is a hard failure.
2. **YIQ perceptual delta (`color_threshold`)**: pixels whose perceptual YIQ color difference exceeds `color_threshold` are flagged as differing.
3. **Anti-aliasing exclusion (`ignore_aa`)**: uses Vysniauskas/pixelmatch anti-aliasing detection to ignore subpixel edge differences caused by Skia vs FreeType rasterization while still catching real layout and color regressions. Pass `--no-ignore-aa` to `compare` to disable.
4. **Luminance SSIM (`min_ssim`)**: checks structural similarity on luminance against the configured floor. Set `min_ssim = false` in TOML (or pass `--no-min-ssim` to `compare`) to disable.

Each checked screen writes these artifacts to `--out-dir` (default `design/.parity-out/`):

- `<id>.ref.png` — reference PNG exported from the `.fig` file.
- `<id>.app.png` — screenshot captured from `akort-desktop`.
- `<id>.diff.png` — highlighted pixel-diff overlay.
- `<id>.compare.png` — side-by-side comparison image.

Failed `export`, `capture`, or `check` runs clear stale outputs and publish atomically so subsequent `--skip-export` or `--skip-capture` runs cannot silently reuse stale PNGs.

## Prerequisites

- **Python 3** with `tomllib` (stdlib in 3.11+), `Pillow`, and `numpy`.
- **`openpencil` CLI (`v0.18.0+`)** — invoked headlessly on `.fig` files without touching any running OpenPencil GUI.
- **`akort-desktop`** binary.
- **`Xvfb`** for headless X11 display hosting.
- **ImageMagick `import`** for capturing the X11 window.
- **Lavapipe Vulkan ICD** (optional) for deterministic headless GPUI rendering.

## Quick Workflow

1. Drop `<screen>.fig` into `design/screens/`.
2. Set `enabled = true` for that screen in `design/parity.toml`.
3. Run:

```bash
./scripts/design-parity check --screen <id>
```
