"""Command-line interface for Akort Desktop design parity checks."""

from __future__ import annotations

import argparse
import json
import math
import sys
from collections.abc import Mapping, Sequence
from pathlib import Path

from .compare import CompareOptions, CompareResult, _validate_output_paths, compare_images
from .engines import scrub_ephemeral_paths
from .manifest import (
    VALID_ENGINES,
    Dimensions,
    ManifestError,
    ParityManifest,
    ScreenConfig,
    load_manifest,
    parse_size,
    png_dimensions,
    select_screens,
)
from .runner import (
    RunnerError,
    capture_screen,
    export_screen,
    screen_artifact_lock,
    validate_png_file,
)
from .source_check import (
    SourceValidation,
    print_validation,
    skipped_validation,
    validate_sources,
)

_DEFAULT_EXPORT_TIMEOUT = 60.0
_DEFAULT_CAPTURE_TIMEOUT = 90.0
_DEFAULT_VALIDATE_TIMEOUT = 60.0


def _default_repo_root() -> Path:
    return Path(__file__).resolve().parents[2]


def _default_manifest_path(repo_root: Path) -> Path:
    return repo_root / "design" / "parity.toml"


def _default_out_dir(repo_root: Path) -> Path:
    return repo_root / "design" / ".parity-out"


def _format_table(headers: Sequence[str], rows: Sequence[Sequence[str]]) -> str:
    widths = [len(header) for header in headers]
    for row in rows:
        for idx, cell in enumerate(row):
            widths[idx] = max(widths[idx], len(cell))

    def render_row(cells: Sequence[str]) -> str:
        return " | ".join(cell.ljust(widths[idx]) for idx, cell in enumerate(cells))

    separator = "-+-".join("-" * width for width in widths)
    lines = [render_row(headers), separator]
    lines.extend(render_row(row) for row in rows)
    return "\n".join(lines)


def _write_json(path: Path, payload: Mapping[str, object]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


def _diagnostic_error(exc: Exception) -> str:
    if isinstance(exc, RunnerError):
        return exc.diagnostic
    return str(exc)


def _report_error(exc: Exception) -> str:
    return scrub_ephemeral_paths(str(exc))


def _validate_timeout(value: float) -> None:
    if not math.isfinite(value) or value <= 0.0:
        raise ValueError(f"--timeout must be a finite number > 0, got {value!r}")


def _validate_compare_options(options: CompareOptions) -> None:
    if not math.isfinite(options.max_diff_pct) or not (0.0 <= options.max_diff_pct <= 100.0):
        raise ValueError(f"--max-diff-pct must be within 0.0..=100.0, got {options.max_diff_pct!r}")
    if not math.isfinite(options.color_threshold) or not (0.0 <= options.color_threshold <= 1.0):
        raise ValueError(
            f"--color-threshold must be within 0.0..=1.0, got {options.color_threshold!r}"
        )
    if options.min_ssim is not None and (
        not math.isfinite(options.min_ssim) or not (0.0 <= options.min_ssim <= 1.0)
    ):
        raise ValueError(f"--min-ssim must be within 0.0..=1.0, got {options.min_ssim!r}")


def _load_and_select(
    manifest_path: Path,
    requested_screens: Sequence[str] | None,
) -> tuple[ParityManifest, list[ScreenConfig]]:
    manifest = load_manifest(manifest_path)
    selected = select_screens(manifest, requested_screens)
    return manifest, selected


def _no_enabled_message(manifest_path: Path) -> str:
    return f"No enabled screens in {manifest_path}. Enable screens or pass --screen <id>."


def _screen_json_entry(screen: ScreenConfig, repo_root: Path) -> dict[str, object]:
    source_exists = screen.source_path(repo_root).is_file()
    return {
        "id": screen.id,
        "enabled": screen.enabled,
        "engine": screen.engine,
        "view": screen.view,
        "size": str(screen.size) if screen.size is not None else None,
        "fig": screen.fig,
        "fig_exists": source_exists,
        "source": screen.source,
        "node": screen.node,
        "page": screen.page,
        "page_id": screen.page_id,
        "scale": screen.scale,
        "backend": screen.backend,
        "seed_atlas": screen.seed_atlas,
        "mode": screen.mode,
        "design_mode": screen.design_mode,
        "theme": screen.theme,
        "max_diff_pct": screen.max_diff_pct,
        "color_threshold": screen.color_threshold,
        "min_ssim": screen.min_ssim,
        "ignore_aa": screen.ignore_aa,
        "font_policy": screen.font_policy,
    }


def _cmd_list(args: argparse.Namespace) -> int:
    try:
        manifest = load_manifest(Path(args.manifest))
    except ManifestError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    rows: list[list[str]] = []
    for screen in manifest.screens:
        source_exists = screen.source_path(manifest.repo_root).is_file()
        rows.append(
            [
                screen.id,
                "yes" if screen.enabled else "no",
                screen.engine,
                screen.view,
                str(screen.size) if screen.size is not None else "auto",
                screen.source or screen.fig,
                "yes" if source_exists else "no",
            ]
        )

    headers = ["ID", "ENABLED", "ENGINE", "VIEW", "SIZE", "SOURCE", "EXISTS"]
    if rows:
        print(_format_table(headers, rows))
    else:
        print(f"No screens defined in {manifest.path}.")

    if args.json:
        payload: dict[str, object] = {
            "version": 1,
            "manifest": str(manifest.path),
            "repo_root": str(manifest.repo_root),
            "screens": [_screen_json_entry(screen, manifest.repo_root) for screen in manifest.screens],
        }
        try:
            _write_json(Path(args.json), payload)
        except OSError as exc:
            print(f"ERROR: failed to write JSON report {args.json}: {exc}", file=sys.stderr)
            return 1

    return 0


def _cmd_export(args: argparse.Namespace) -> int:
    try:
        _validate_timeout(args.timeout)
        manifest, screens = _load_and_select(Path(args.manifest), args.screen)
    except (ManifestError, ValueError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    if not screens:
        print(_no_enabled_message(manifest.path))
        return 0

    out_dir = Path(args.out_dir)
    engine_override: str | None = args.engine
    akort_design_bin: str | None = args.akort_design_bin
    openpencil_bin: str | None = args.openpencil_bin
    failed = False

    for screen in screens:
        ref_png = out_dir / f"{screen.id}.ref.png"
        try:
            with screen_artifact_lock(out_dir, screen.id):
                dims = export_screen(
                    screen,
                    manifest.repo_root,
                    ref_png,
                    engine=engine_override,
                    akort_design_bin=akort_design_bin,
                    openpencil_bin=openpencil_bin,
                    timeout_secs=args.timeout,
                )
        except (RunnerError, ManifestError, OSError) as exc:
            err_msg = _diagnostic_error(exc) if args.verbose else _report_error(exc)
            print(f"{screen.id}: ERROR: {err_msg}", file=sys.stderr)
            failed = True
            continue
        print(f"{screen.id}: exported {ref_png} ({dims})")

    return 1 if failed else 0


def _resolve_capture_size(
    screen: ScreenConfig,
    cli_size: Dimensions | None,
    ref_png: Path,
) -> Dimensions:
    if cli_size is not None:
        return cli_size
    if screen.size is not None:
        return screen.size
    if ref_png.is_file():
        return png_dimensions(ref_png)
    raise RunnerError(
        f"no capture size for screen '{screen.id}'; pass --size WxH or run export first ({ref_png})"
    )


def _cmd_capture(args: argparse.Namespace) -> int:
    try:
        _validate_timeout(args.timeout)
        cli_size = parse_size(args.size) if args.size is not None else None
        manifest, screens = _load_and_select(Path(args.manifest), args.screen)
    except (ManifestError, ValueError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    if not screens:
        print(_no_enabled_message(manifest.path))
        return 0

    out_dir = Path(args.out_dir)
    desktop_bin: str | None = args.desktop_bin
    failed = False

    for screen in screens:
        ref_png = out_dir / f"{screen.id}.ref.png"
        app_png = out_dir / f"{screen.id}.app.png"
        try:
            with screen_artifact_lock(out_dir, screen.id):
                app_png.unlink(missing_ok=True)
                size = _resolve_capture_size(screen, cli_size, ref_png)
                dims = capture_screen(
                    screen,
                    manifest.repo_root,
                    size,
                    app_png,
                    desktop_bin=desktop_bin,
                    vk_icd=args.vk_icd,
                    use_lavapipe=not args.no_lavapipe,
                    timeout_secs=args.timeout,
                )
        except (RunnerError, ManifestError, OSError) as exc:
            print(f"{screen.id}: ERROR: {_diagnostic_error(exc)}", file=sys.stderr)
            failed = True
            continue
        print(f"{screen.id}: captured {app_png} ({dims})")

    return 1 if failed else 0


def _format_size_pair(result: CompareResult) -> str:
    rw, rh = result.ref_size
    aw, ah = result.app_size
    if result.ref_size == result.app_size:
        return f"{rw}x{rh}"
    return f"{rw}x{rh}!={aw}x{ah}"


def _cmd_compare(args: argparse.Namespace) -> int:
    options = CompareOptions(
        max_diff_pct=args.max_diff_pct,
        color_threshold=args.color_threshold,
        min_ssim=None if args.no_min_ssim else args.min_ssim,
        ignore_aa=not args.no_ignore_aa,
    )
    ref_path = Path(args.ref)
    app_path = Path(args.app)
    diff_path = Path(args.diff) if args.diff else None
    side_by_side_path = Path(args.side_by_side) if args.side_by_side else None
    try:
        _validate_compare_options(options)
        _validate_output_paths(ref_path, app_path, diff_path, side_by_side_path)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    try:
        result = compare_images(
            ref_path,
            app_path,
            options,
            diff_path=diff_path,
            side_by_side_path=side_by_side_path,
        )
    except (OSError, ValueError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    status = "PASS" if result.passed else "FAIL"
    ssim_str = f"{result.ssim:.4f}" if result.ssim is not None else "n/a"
    bbox_str = result.diff_bbox.format_short() if result.diff_bbox is not None else "-"
    headers = ["SIZE", "DIFF %", "DIFF PX", "AA PX", "SSIM", "BBOX", "STATUS", "REASON"]
    row = [
        _format_size_pair(result),
        f"{result.diff_pct:.2f}%",
        str(result.diff_pixels),
        str(result.aa_pixels),
        ssim_str,
        bbox_str,
        status,
        result.reason,
    ]
    print(_format_table(headers, [row]))
    if result.diff_path is not None:
        print(f"diff: {result.diff_path}")
    if result.side_by_side_path is not None:
        print(f"side-by-side: {result.side_by_side_path}")

    if args.json:
        try:
            _write_json(Path(args.json), result.to_dict())
        except OSError as exc:
            print(f"ERROR: failed to write JSON report {args.json}: {exc}", file=sys.stderr)
            return 1

    return 0 if result.passed else 1


def _cmd_validate(args: argparse.Namespace) -> int:
    try:
        _validate_timeout(args.timeout)
        manifest = load_manifest(Path(args.manifest))
    except (ManifestError, ValueError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    result = validate_sources(
        manifest.screens,
        manifest.repo_root,
        akort_design_bin=args.akort_design_bin,
        timeout_secs=args.timeout,
    )
    nothing_to_validate = result.status == "skipped"
    if nothing_to_validate:
        result.status = "failed"
        result.reason = f"{result.reason} in {manifest.path}"
    print_validation(result)
    if args.json:
        payload: dict[str, object] = {
            "version": 1,
            "manifest": str(manifest.path),
            "validation": result.to_dict(),
        }
        try:
            _write_json(Path(args.json), payload)
        except OSError as exc:
            print(f"ERROR: failed to write JSON report {args.json}: {exc}", file=sys.stderr)
            return 1
    if nothing_to_validate:
        return 2
    return 1 if result.failed else 0


def _validate_for_check(
    args: argparse.Namespace, manifest: ParityManifest, screens: Sequence[ScreenConfig]
) -> SourceValidation:
    if args.skip_validate:
        result = skipped_validation("--skip-validate was passed")
    elif args.skip_export:
        result = skipped_validation("--skip-export reuses existing references and runs no akort-design")
    else:
        result = validate_sources(
            screens,
            manifest.repo_root,
            akort_design_bin=args.akort_design_bin,
            timeout_secs=args.timeout if args.timeout is not None else _DEFAULT_VALIDATE_TIMEOUT,
        )
    print_validation(result)
    return result


def _cmd_check(args: argparse.Namespace) -> int:
    try:
        if args.timeout is not None:
            _validate_timeout(args.timeout)
        manifest, screens = _load_and_select(Path(args.manifest), args.screen)
    except (ManifestError, ValueError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    if not screens:
        message = _no_enabled_message(manifest.path)
        require_enabled = bool(args.require_enabled)
        if require_enabled:
            print(f"ERROR: {message}", file=sys.stderr)
        else:
            print(message)
        if args.json:
            payload: dict[str, object] = {
                "version": 1,
                "passed": not require_enabled,
                "summary": {"total": 0, "passed": 0, "failed": 0, "errored": 0},
                "screens": [],
                "validation": skipped_validation("no enabled screens").to_dict(),
            }
            if require_enabled:
                payload["error"] = message
            try:
                _write_json(Path(args.json), payload)
            except OSError as exc:
                print(f"ERROR: failed to write JSON report {args.json}: {exc}", file=sys.stderr)
                return 1
        return 2 if require_enabled else 0

    out_dir = Path(args.out_dir)
    engine_override: str | None = args.engine
    akort_design_bin: str | None = args.akort_design_bin
    openpencil_bin: str | None = args.openpencil_bin
    desktop_bin: str | None = args.desktop_bin
    export_timeout = args.timeout if args.timeout is not None else _DEFAULT_EXPORT_TIMEOUT
    capture_timeout = args.timeout if args.timeout is not None else _DEFAULT_CAPTURE_TIMEOUT

    validation = _validate_for_check(args, manifest, screens)

    table_rows: list[list[str]] = []
    details: list[str] = []
    screen_entries: list[dict[str, object]] = []
    passed_count = 0
    failed_count = 0
    errored_count = 0

    for screen in screens:
        ref_png = out_dir / f"{screen.id}.ref.png"
        app_png = out_dir / f"{screen.id}.app.png"
        diff_png = out_dir / f"{screen.id}.diff.png"
        compare_png = out_dir / f"{screen.id}.compare.png"
        ref_size: Dimensions | None = None

        try:
            with screen_artifact_lock(out_dir, screen.id):
                if not args.skip_export:
                    ref_png.unlink(missing_ok=True)
                if not args.skip_capture:
                    app_png.unlink(missing_ok=True)
                diff_png.unlink(missing_ok=True)
                compare_png.unlink(missing_ok=True)

                if args.skip_export:
                    if not ref_png.is_file():
                        raise RunnerError(f"missing reference PNG for --skip-export: {ref_png}")
                    ref_size = validate_png_file(ref_png)
                    if screen.size is not None and ref_size != screen.size:
                        raise RunnerError(
                            f"reference PNG size {ref_size} does not match manifest size {screen.size}"
                        )
                else:
                    ref_size = export_screen(
                        screen,
                        manifest.repo_root,
                        ref_png,
                        engine=engine_override,
                        akort_design_bin=akort_design_bin,
                        openpencil_bin=openpencil_bin,
                        timeout_secs=export_timeout,
                    )

                target_size = screen.size if screen.size is not None else ref_size

                if args.skip_capture:
                    if not app_png.is_file():
                        raise RunnerError(f"missing captured PNG for --skip-capture: {app_png}")
                    validate_png_file(app_png)
                else:
                    capture_screen(
                        screen,
                        manifest.repo_root,
                        target_size,
                        app_png,
                        desktop_bin=desktop_bin,
                        vk_icd=args.vk_icd,
                        use_lavapipe=not args.no_lavapipe,
                        timeout_secs=capture_timeout,
                    )

                options = CompareOptions(
                    max_diff_pct=screen.max_diff_pct,
                    color_threshold=screen.color_threshold,
                    min_ssim=screen.min_ssim,
                    ignore_aa=screen.ignore_aa,
                )
                result = compare_images(
                    ref_png,
                    app_png,
                    options,
                    diff_path=diff_png,
                    side_by_side_path=compare_png,
                )
        except (RunnerError, ManifestError, OSError, ValueError) as exc:
            errored_count += 1
            table_rows.append(
                [
                    screen.id,
                    str(ref_size) if ref_size is not None else "-",
                    "-",
                    "-",
                    "-",
                    "-",
                    "-",
                    "ERROR",
                ]
            )
            details.append(f"{screen.id}: ERROR: {_diagnostic_error(exc)}")
            screen_entries.append(
                {
                    "id": screen.id,
                    "status": "error",
                    "passed": False,
                    "error": _report_error(exc),
                    "ref_path": str(ref_png),
                    "app_path": str(app_png),
                    "diff_path": None,
                    "side_by_side_path": None,
                    "result": None,
                }
            )
            continue

        ssim_str = f"{result.ssim:.4f}" if result.ssim is not None else "n/a"
        bbox_str = result.diff_bbox.format_short() if result.diff_bbox is not None else "-"
        status_label = "PASS" if result.passed else "FAIL"
        table_rows.append(
            [
                screen.id,
                _format_size_pair(result),
                f"{result.diff_pct:.2f}%",
                str(result.diff_pixels),
                str(result.aa_pixels),
                ssim_str,
                bbox_str,
                status_label,
            ]
        )

        if result.passed:
            passed_count += 1
        else:
            failed_count += 1
            artifacts = [
                path
                for path in (result.diff_path, result.side_by_side_path)
                if path is not None
            ]
            suffix = f" ({', '.join(artifacts)})" if artifacts else ""
            details.append(f"{screen.id}: FAIL: {result.reason}{suffix}")

        screen_entries.append(
            {
                "id": screen.id,
                "status": "pass" if result.passed else "fail",
                "passed": result.passed,
                "error": None,
                "ref_path": str(ref_png),
                "app_path": str(app_png),
                "diff_path": result.diff_path,
                "side_by_side_path": result.side_by_side_path,
                "result": result.to_dict(),
            }
        )

    headers = ["SCREEN", "SIZE", "DIFF %", "DIFF PX", "AA PX", "SSIM", "BBOX", "STATUS"]
    print(_format_table(headers, table_rows))
    for line in details:
        print(line, file=sys.stderr)

    all_passed = failed_count == 0 and errored_count == 0 and not validation.failed
    if args.json:
        payload = {
            "version": 1,
            "passed": all_passed,
            "summary": {
                "total": len(screens),
                "passed": passed_count,
                "failed": failed_count,
                "errored": errored_count,
            },
            "screens": screen_entries,
            "validation": validation.to_dict(),
        }
        try:
            _write_json(Path(args.json), payload)
        except OSError as exc:
            print(f"ERROR: failed to write JSON report {args.json}: {exc}", file=sys.stderr)
            return 1

    return 0 if all_passed else 1


def build_parser(repo_root: Path | None = None) -> argparse.ArgumentParser:
    root = _default_repo_root() if repo_root is None else repo_root
    default_manifest = str(_default_manifest_path(root))
    default_out = str(_default_out_dir(root))

    parser = argparse.ArgumentParser(
        prog="design-parity",
        description=(
            "Compare akort-design (or OpenPencil fallback) exports against headless akort-desktop captures."
        ),
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    list_parser = subparsers.add_parser("list", help="Validate and list screens in the manifest.")
    list_parser.add_argument("--manifest", default=default_manifest, help="Path to parity.toml.")
    list_parser.add_argument("--json", help="Write structured screen listing JSON to path.")
    list_parser.set_defaults(handler=_cmd_list)

    validate_parser = subparsers.add_parser(
        "validate",
        help="Run akort-design check, lint and fmt --check on every manifest source.",
    )
    validate_parser.add_argument("--manifest", default=default_manifest, help="Path to parity.toml.")
    validate_parser.add_argument("--akort-design-bin", help="Explicit path to akort-design CLI.")
    validate_parser.add_argument(
        "--timeout",
        type=float,
        default=_DEFAULT_VALIDATE_TIMEOUT,
        help="Per-step timeout in seconds.",
    )
    validate_parser.add_argument("--json", help="Write JSON validation report to path.")
    validate_parser.set_defaults(handler=_cmd_validate)

    export_parser = subparsers.add_parser(
        "export", help="Export reference PNGs via akort-design or OpenPencil."
    )
    export_parser.add_argument("--manifest", default=default_manifest, help="Path to parity.toml.")
    export_parser.add_argument(
        "--screen",
        action="append",
        help="Screen id to export (repeatable; defaults to all enabled screens).",
    )
    export_parser.add_argument("--out-dir", default=default_out, help="Output directory.")
    export_parser.add_argument(
        "--engine",
        choices=sorted(VALID_ENGINES),
        help="Reference export engine override (defaults to manifest engine).",
    )
    export_parser.add_argument(
        "--akort-design-bin", help="Explicit path to akort-design CLI."
    )
    export_parser.add_argument("--openpencil-bin", help="Explicit path to openpencil CLI.")
    export_parser.add_argument(
        "--timeout",
        type=float,
        default=_DEFAULT_EXPORT_TIMEOUT,
        help="Per-screen export timeout in seconds.",
    )
    export_parser.add_argument(
        "--verbose",
        "-v",
        action="store_true",
        help="Print full unscrubbed command diagnostics on export errors.",
    )
    export_parser.set_defaults(handler=_cmd_export)

    capture_parser = subparsers.add_parser("capture", help="Capture headless akort-desktop PNGs.")
    capture_parser.add_argument("--manifest", default=default_manifest, help="Path to parity.toml.")
    capture_parser.add_argument(
        "--screen",
        action="append",
        help="Screen id to capture (repeatable; defaults to all enabled screens).",
    )
    capture_parser.add_argument("--out-dir", default=default_out, help="Output directory.")
    capture_parser.add_argument("--desktop-bin", help="Explicit path to akort-desktop binary.")
    capture_parser.add_argument("--size", help="Capture size override as WxH.")
    capture_parser.add_argument("--vk-icd", help="Explicit Vulkan ICD JSON file path.")
    capture_parser.add_argument(
        "--no-lavapipe",
        action="store_true",
        help="Do not auto-select the Lavapipe Vulkan ICD.",
    )
    capture_parser.add_argument(
        "--timeout",
        type=float,
        default=_DEFAULT_CAPTURE_TIMEOUT,
        help="Per-screen capture timeout in seconds.",
    )
    capture_parser.set_defaults(handler=_cmd_capture)

    compare_parser = subparsers.add_parser("compare", help="Compare a reference and captured PNG.")
    compare_parser.add_argument("ref", help="Reference PNG path.")
    compare_parser.add_argument("app", help="Captured app PNG path.")
    compare_parser.add_argument("--diff", help="Write diff overlay PNG to path.")
    compare_parser.add_argument("--side-by-side", help="Write 3-panel side-by-side PNG to path.")
    compare_parser.add_argument(
        "--max-diff-pct",
        type=float,
        default=2.0,
        help="Maximum allowed percentage of differing pixels.",
    )
    compare_parser.add_argument(
        "--color-threshold",
        type=float,
        default=0.10,
        help="Per-pixel YIQ perceptual delta threshold (0.0..=1.0).",
    )
    compare_parser.add_argument(
        "--min-ssim",
        type=float,
        default=0.95,
        help="Minimum allowed luminance SSIM score (0.0..=1.0).",
    )
    compare_parser.add_argument(
        "--no-min-ssim",
        action="store_true",
        help="Disable the luminance SSIM gate.",
    )
    compare_parser.add_argument(
        "--no-ignore-aa",
        action="store_true",
        help="Count anti-aliased edge pixels as diffs.",
    )
    compare_parser.add_argument("--json", help="Write JSON comparison report to path.")
    compare_parser.set_defaults(handler=_cmd_compare)

    check_parser = subparsers.add_parser(
        "check",
        help="Validate, export, capture, and compare selected screens.",
    )
    check_parser.add_argument("--manifest", default=default_manifest, help="Path to parity.toml.")
    check_parser.add_argument(
        "--screen",
        action="append",
        help="Screen id to check (repeatable; defaults to all enabled screens).",
    )
    check_parser.add_argument("--out-dir", default=default_out, help="Output directory.")
    check_parser.add_argument("--desktop-bin", help="Explicit path to akort-desktop binary.")
    check_parser.add_argument(
        "--engine",
        choices=sorted(VALID_ENGINES),
        help="Reference export engine override (defaults to manifest engine).",
    )
    check_parser.add_argument(
        "--akort-design-bin", help="Explicit path to akort-design CLI."
    )
    check_parser.add_argument("--openpencil-bin", help="Explicit path to openpencil CLI.")
    check_parser.add_argument("--vk-icd", help="Explicit Vulkan ICD JSON file path.")
    check_parser.add_argument(
        "--no-lavapipe",
        action="store_true",
        help="Do not auto-select the Lavapipe Vulkan ICD.",
    )
    check_parser.add_argument("--json", help="Write deterministic JSON report to path.")
    check_parser.add_argument(
        "--skip-export",
        action="store_true",
        help="Reuse existing <out-dir>/<id>.ref.png files instead of exporting; also skips validation.",
    )
    check_parser.add_argument(
        "--skip-validate",
        action="store_true",
        help="Do not run akort-design check, lint and fmt --check on the selected sources.",
    )
    check_parser.add_argument(
        "--skip-capture",
        action="store_true",
        help="Reuse existing <out-dir>/<id>.app.png files instead of capturing.",
    )
    check_parser.add_argument(
        "--require-enabled",
        action="store_true",
        help="Exit with status 2 when no enabled or requested screens are selected.",
    )
    check_parser.add_argument(
        "--timeout",
        type=float,
        default=None,
        help="Per-step timeout in seconds (overrides export/capture defaults).",
    )
    check_parser.set_defaults(handler=_cmd_check)

    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.handler(args))
