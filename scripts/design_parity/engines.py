"""Engine binary resolution and export command execution for design parity."""

from __future__ import annotations

import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path

from .akd_compat import (
    AkdStageError,
    needs_akd_compat,
    stage_legacy_akd_workspace,
    stage_single_file_bounded,
)
from .manifest import (
    AKD_SUFFIXES,
    DEFAULT_ENGINE,
    SOURCE_SUFFIXES,
    VALID_ENGINES,
    ManifestError,
    ScreenConfig,
)

DEFAULT_AKORT_DESIGN_DEV_ROOT = Path("/projects/akort-design")
WORKSPACE_MANIFEST = "akdesign.toml"
_MAX_OUTPUT_CHARS = 800
_DIRECT_REJECTED_RE = re.compile(r"(?i)(?:unknown|unrecognized|unexpected|invalid)[^\n]*--direct")
_STAGING_PNG_PATH_RE = re.compile(r"(?:[^\s'\"()]+/)?\.[A-Za-z0-9._-]+\.tmp\.png")
_TEMP_PARITY_DIR_RE = re.compile(
    r"(?:[^\s'\"()]+/)?akort-parity-(?:akd|op|state)-[A-Za-z0-9_.-]+"
)
_STAGING_SEG_RE = re.compile(r"(?:[^\s'\"()]+/)?\.staging\.[A-Za-z0-9_.-]+")


class RunnerError(RuntimeError):
    """Raised when an export, Xvfb session, or desktop capture step fails."""

    def __init__(self, message: str, *, diagnostic: str | None = None) -> None:
        super().__init__(message)
        self.diagnostic = diagnostic if diagnostic is not None else message


def scrub_ephemeral_paths(
    text: str,
    *,
    staging_paths: Sequence[Path] = (),
    temp_dirs: Sequence[Path] = (),
) -> str:
    if not text:
        return text
    out = text
    replacements: list[tuple[str, str]] = []
    for path in staging_paths:
        for variant in {str(path), str(path.resolve())}:
            if variant:
                replacements.append((variant, "<staging-png>"))
    for path in temp_dirs:
        for variant in {str(path), str(path.resolve())}:
            if variant:
                replacements.append((variant, "<tmp-dir>"))
    for needle, token in sorted(replacements, key=lambda item: len(item[0]), reverse=True):
        out = out.replace(needle, token)
    out = _STAGING_PNG_PATH_RE.sub("<staging-png>", out)
    out = _TEMP_PARITY_DIR_RE.sub("<tmp-dir>", out)
    out = _STAGING_SEG_RE.sub("<staging>", out)
    return out


def _is_executable_file(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _decode_stream(data: str | bytes | None) -> str:
    if data is None:
        return ""
    return data.decode("utf-8", errors="replace") if isinstance(data, bytes) else data


def _format_output(stdout: str | bytes | None, stderr: str | bytes | None) -> str:
    parts = []
    err_text, out_text = _decode_stream(stderr).strip(), _decode_stream(stdout).strip()
    if err_text:
        parts.append(f"stderr: {err_text}")
    if out_text:
        parts.append(f"stdout: {out_text}")
    if not parts:
        return ""
    combined = " | ".join(parts)
    if len(combined) > _MAX_OUTPUT_CHARS:
        combined = combined[: _MAX_OUTPUT_CHARS - 3] + "..."
    return f" ({combined})"


def _resolve_explicit_bin(value: Path | str, label: str, *, which: Callable[[str], str | None]) -> Path:
    raw = os.fspath(value).strip()
    if not raw:
        raise RunnerError(f"{label} is empty")
    has_sep = os.sep in raw or (bool(os.altsep) and os.altsep in raw)
    if has_sep or raw.startswith("."):
        path = Path(raw).expanduser().resolve()
    else:
        found = which(raw)
        if found is None:
            raise RunnerError(f"{label} not found or not executable: {raw}")
        path = Path(found)
    if not _is_executable_file(path):
        raise RunnerError(f"{label} not found or not executable: {path}")
    return path


def resolve_openpencil_bin(
    explicit: Path | str | None = None,
    *,
    env: Mapping[str, str] | None = None,
    which: Callable[[str], str | None] = shutil.which,
    home: Path | None = None,
) -> Path:
    if explicit is not None:
        return _resolve_explicit_bin(explicit, "openpencil binary", which=which)
    env_bin = (os.environ if env is None else env).get("OPENPENCIL_BIN")
    if env_bin:
        return _resolve_explicit_bin(env_bin, "OPENPENCIL_BIN", which=which)
    found = which("openpencil")
    if found is not None and _is_executable_file(Path(found)):
        return Path(found)
    local_bin = (Path.home() if home is None else home) / ".local" / "bin" / "openpencil"
    if _is_executable_file(local_bin):
        return local_bin
    raise RunnerError(
        "openpencil binary not found; pass --openpencil-bin, set OPENPENCIL_BIN, "
        "or install openpencil in PATH or ~/.local/bin/openpencil"
    )


def resolve_akort_design_bin(
    explicit: Path | str | None = None,
    *,
    env: Mapping[str, str] | None = None,
    which: Callable[[str], str | None] = shutil.which,
    dev_root: Path | None = None,
) -> Path:
    if explicit is not None:
        return _resolve_explicit_bin(explicit, "akort-design binary", which=which)
    env_bin = (os.environ if env is None else env).get("AKORT_DESIGN_BIN")
    if env_bin:
        return _resolve_explicit_bin(env_bin, "AKORT_DESIGN_BIN", which=which)
    found = which("akort-design")
    if found is not None and _is_executable_file(Path(found)):
        return Path(found)
    base = DEFAULT_AKORT_DESIGN_DEV_ROOT if dev_root is None else Path(dev_root)
    for rel in (("target", "release", "akort-design"), ("target", "debug", "akort-design")):
        candidate = base.joinpath(*rel)
        if _is_executable_file(candidate):
            return candidate
    raise RunnerError(
        "akort-design binary not found; pass --akort-design-bin, set AKORT_DESIGN_BIN, "
        f"install akort-design in PATH, or build {base / 'target' / 'release' / 'akort-design'} (or debug)"
    )


def _validate_export_targets(screen: ScreenConfig) -> list[tuple[str, str]]:
    targets = (("--node", screen.node), ("--page", screen.page), ("--page-id", screen.page_id))
    selected = [(flag, value) for flag, value in targets if value is not None]
    if len(selected) > 1:
        flags = ", ".join(flag for flag, _ in selected)
        raise RunnerError(f"screen '{screen.id}': mutually exclusive export targets set: {flags}")
    return selected


def _akd_theme_opts(screen: ScreenConfig, theme_rel: str | None) -> list[str]:
    opts: list[str] = []
    if screen.size is not None:
        opts.extend(["--viewport", str(screen.size)])
    if screen.design_mode is not None:
        opts.extend(["--mode", screen.design_mode])
    if theme_rel is not None:
        opts.extend(["--theme", theme_rel])
    return opts


def build_openpencil_export_command(
    openpencil_bin: Path, fig_path: Path, out_png: Path, screen: ScreenConfig
) -> list[str]:
    selected_targets = _validate_export_targets(screen)
    cmd = [
        str(openpencil_bin), "export", str(fig_path), "-f", "png",
        "-s", screen.scale_arg(), "--font-policy", screen.font_policy, "-o", str(out_png),
    ]
    if selected_targets:
        cmd.extend(selected_targets[0])
    return cmd


def build_akort_design_import_command(
    akort_design_bin: Path, fig_path: Path, out_akdesign: Path
) -> list[str]:
    return [str(akort_design_bin), "import", str(fig_path), "-o", str(out_akdesign)]


def build_akort_design_build_command(
    akort_design_bin: Path,
    root_dir: Path,
    rel_source: str,
    out_fig: Path,
    screen: ScreenConfig,
    *,
    theme_rel: str | None = None,
) -> list[str]:
    cmd = [str(akort_design_bin), "--root", str(root_dir), "build", rel_source, "-o", str(out_fig)]
    cmd.extend(_akd_theme_opts(screen, theme_rel))
    return cmd


def build_akort_design_render_command(
    akort_design_bin: Path,
    root_dir: Path,
    rel_source: str,
    out_png: Path,
    screen: ScreenConfig,
    *,
    theme_rel: str | None = None,
    direct: bool = False,
) -> list[str]:
    _validate_export_targets(screen)
    if screen.page is not None:
        raise RunnerError(
            f"screen '{screen.id}': akort-design render does not support 'page' selector "
            f"({screen.page!r}); use 'node' or 'page_id', or pass --engine openpencil"
        )
    cmd = [
        str(akort_design_bin), "--root", str(root_dir), "render", rel_source, *(["--direct"] if direct else []),
        "-f", "png", "-s", screen.scale_arg(), "-o", str(out_png),
    ]
    node_or_page_id = screen.node if screen.node is not None else screen.page_id
    if node_or_page_id is not None:
        cmd.extend(["--node", node_or_page_id])
    cmd.extend(_akd_theme_opts(screen, theme_rel))
    return cmd


def _run_step(
    cmd: list[str],
    *,
    screen_id: str,
    label: str,
    source_rel: str,
    deadline: float,
    total_timeout: float,
    staging_paths: Sequence[Path] = (),
    temp_dirs: Sequence[Path] = (),
) -> subprocess.CompletedProcess[str]:
    remaining = deadline - time.monotonic()
    if remaining <= 0.0:
        raise RunnerError(
            f"screen '{screen_id}': {label} timed out for {source_rel} after {total_timeout:g}s"
        )
    try:
        proc = subprocess.run(
            cmd, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=remaining
        )
    except subprocess.TimeoutExpired as exc:
        raw_detail = _format_output(exc.stdout, exc.stderr)
        clean_detail = scrub_ephemeral_paths(
            raw_detail, staging_paths=staging_paths, temp_dirs=temp_dirs
        )
        raise RunnerError(
            f"screen '{screen_id}': {label} timed out for {source_rel} after {total_timeout:g}s{clean_detail}",
            diagnostic=f"screen '{screen_id}': {label} timed out after {remaining:g}s: {shlex.join(cmd)}{raw_detail}",
        ) from exc
    except OSError as exc:
        clean_err = scrub_ephemeral_paths(
            str(exc), staging_paths=staging_paths, temp_dirs=temp_dirs
        )
        raise RunnerError(
            f"screen '{screen_id}': {label} failed to execute for {source_rel}: {clean_err}",
            diagnostic=f"screen '{screen_id}': failed to execute {shlex.join(cmd)}: {exc}",
        ) from exc
    if proc.returncode != 0:
        raw_detail = _format_output(proc.stdout, proc.stderr)
        clean_detail = scrub_ephemeral_paths(
            raw_detail, staging_paths=staging_paths, temp_dirs=temp_dirs
        )
        if "--direct" in cmd and _DIRECT_REJECTED_RE.search(raw_detail):
            clean_detail += "\nthis akort-design binary does not support render --direct; upgrade it (the parity harness never falls back to compile-first rendering)"
        raise RunnerError(
            f"screen '{screen_id}': {label} failed for {source_rel} (exit {proc.returncode}){clean_detail}",
            diagnostic=f"screen '{screen_id}': {label} failed (exit {proc.returncode}): {shlex.join(cmd)}{raw_detail}",
        )
    return proc


def _resolve_theme_rel(screen: ScreenConfig, resolved_root: Path) -> tuple[Path | None, str | None]:
    if screen.theme is None:
        return None, None
    try:
        theme_path = screen.theme_path(resolved_root)
    except ManifestError as exc:
        raise RunnerError(str(exc)) from exc
    if theme_path is None or not theme_path.is_file():
        raise RunnerError(f"screen '{screen.id}': theme file not found: {theme_path}")
    return theme_path, theme_path.relative_to(resolved_root).as_posix()


def resolve_akd_workspace(
    resolved_root: Path, rel_source: str, theme_rel: str | None
) -> tuple[Path, str, str | None]:
    """Re-root source and theme on the nearest akdesign.toml ancestor, never above resolved_root."""
    workspace = resolved_root
    for parent in (resolved_root / rel_source).parents:
        # lexists: a symlinked manifest still marks the workspace, so the CLI jail rejects it loudly.
        if os.path.lexists(parent / WORKSPACE_MANIFEST):
            workspace = parent
            break
        if parent == resolved_root:
            break
    prefix = workspace.relative_to(resolved_root)
    if theme_rel is not None:
        if not Path(theme_rel).is_relative_to(prefix):
            raise RunnerError(f"theme {theme_rel!r} is outside the design workspace {prefix.as_posix()!r}")
        theme_rel = Path(theme_rel).relative_to(prefix).as_posix()
    return workspace, Path(rel_source).relative_to(prefix).as_posix(), theme_rel


def _is_legacy_akdesign_ext_error(exc: RunnerError) -> bool:
    text = f"{exc}\n{exc.diagnostic}".lower()
    return "must end with" in text and ".akdesign" in text


def _wrap_stage_error(
    exc: AkdStageError,
    *,
    staging_paths: Sequence[Path] = (),
    temp_dirs: Sequence[Path] = (),
) -> RunnerError:
    clean = scrub_ephemeral_paths(str(exc), staging_paths=staging_paths, temp_dirs=temp_dirs)
    return RunnerError(clean, diagnostic=str(exc))


def _run_akd_with_legacy_fallback(
    *,
    build_cmd: Callable[[Path, str, str | None], list[str]],
    resolved_root: Path,
    rel_source: str,
    theme_rel: str | None,
    screen_id: str,
    label: str,
    deadline: float,
    total_timeout: float,
    staging_png: Path,
    extra_temp_dirs: Sequence[Path] = (),
) -> None:
    try:
        ws_root, ws_source, ws_theme = resolve_akd_workspace(resolved_root, rel_source, theme_rel)
    except RunnerError as exc:
        raise RunnerError(f"screen '{screen_id}': {exc}") from exc
    try:
        _run_step(
            build_cmd(ws_root, ws_source, ws_theme),
            screen_id=screen_id,
            label=label,
            source_rel=rel_source,
            deadline=deadline,
            total_timeout=total_timeout,
            staging_paths=(staging_png,),
            temp_dirs=extra_temp_dirs,
        )
    except RunnerError as exc:
        if not _is_legacy_akdesign_ext_error(exc) or deadline <= time.monotonic():
            raise
        try:
            should_retry = needs_akd_compat(
                ws_root,
                ws_source,
                ws_theme,
                f"{exc}\n{exc.diagnostic}",
                deadline=deadline,
            )
        except AkdStageError as stage_exc:
            raise _wrap_stage_error(
                stage_exc, staging_paths=(staging_png,), temp_dirs=extra_temp_dirs
            ) from stage_exc
        if not should_retry:
            raise
        with tempfile.TemporaryDirectory(prefix="akort-parity-akd-") as stage_str:
            stage_dir = Path(stage_str)
            try:
                aliased_source, aliased_theme = stage_legacy_akd_workspace(
                    ws_root, stage_dir, ws_source, ws_theme, deadline=deadline
                )
            except AkdStageError as stage_exc:
                raise _wrap_stage_error(
                    stage_exc,
                    staging_paths=(staging_png,),
                    temp_dirs=(*extra_temp_dirs, stage_dir),
                ) from stage_exc
            _run_step(
                build_cmd(stage_dir, aliased_source, aliased_theme),
                screen_id=screen_id,
                label=label,
                source_rel=rel_source,
                deadline=deadline,
                total_timeout=total_timeout,
                staging_paths=(staging_png,),
                temp_dirs=(*extra_temp_dirs, stage_dir),
            )


def export_with_engine(
    screen: ScreenConfig,
    repo_root: Path,
    source_path: Path,
    staging_png: Path,
    *,
    engine: str | None = None,
    akort_design_bin: Path | str | None = None,
    openpencil_bin: Path | str | None = None,
    timeout_secs: float = 60.0,
) -> None:
    effective_engine = engine if engine is not None else (screen.engine or DEFAULT_ENGINE)
    if effective_engine not in VALID_ENGINES:
        allowed = ", ".join(sorted(VALID_ENGINES))
        raise RunnerError(
            f"screen '{screen.id}': unsupported engine {effective_engine!r}; expected one of: {allowed}"
        )
    _validate_export_targets(screen)

    resolved_root = repo_root.resolve()
    rel_source = source_path.relative_to(resolved_root).as_posix()
    suffix = source_path.suffix.lower()
    if suffix not in SOURCE_SUFFIXES:
        raise RunnerError(f"screen '{screen.id}': unsupported source extension {suffix!r}: {source_path}")
    deadline = time.monotonic() + timeout_secs

    if effective_engine == "akort-design":
        if screen.page is not None:
            raise RunnerError(
                f"screen '{screen.id}': akort-design render does not support 'page' selector "
                f"({screen.page!r}); use 'node' or 'page_id', or pass --engine openpencil"
            )
        theme_path, theme_rel = _resolve_theme_rel(screen, resolved_root)
        akd_bin = resolve_akort_design_bin(akort_design_bin)
        if suffix in AKD_SUFFIXES:
            _run_akd_with_legacy_fallback(
                build_cmd=lambda root, src, thm: build_akort_design_render_command(
                    akd_bin, root, src, staging_png, screen, theme_rel=thm, direct=True
                ),
                resolved_root=resolved_root,
                rel_source=rel_source,
                theme_rel=theme_rel,
                screen_id=screen.id,
                label="akort-design render",
                deadline=deadline,
                total_timeout=timeout_secs,
                staging_png=staging_png,
            )
            return
        with tempfile.TemporaryDirectory(prefix="akort-parity-akd-") as tmp_str:
            tmp_dir = Path(tmp_str)
            import_cmd = build_akort_design_import_command(akd_bin, source_path, tmp_dir / "source.akdesign")
            _run_step(
                import_cmd,
                screen_id=screen.id,
                label="akort-design import",
                source_rel=rel_source,
                deadline=deadline,
                total_timeout=timeout_secs,
                staging_paths=(staging_png,),
                temp_dirs=(tmp_dir,),
            )
            # akort-design jails --theme inside --root, so stage theme inside tmp_dir for imported .fig.
            if theme_path is not None and theme_rel is not None:
                try:
                    stage_single_file_bounded(
                        resolved_root, theme_rel, tmp_dir, deadline=deadline
                    )
                except AkdStageError as stage_exc:
                    raise _wrap_stage_error(
                        stage_exc, staging_paths=(staging_png,), temp_dirs=(tmp_dir,)
                    ) from stage_exc
            render_cmd = build_akort_design_render_command(
                akd_bin, tmp_dir, "source.akdesign", staging_png, screen, theme_rel=theme_rel
            )
            try:
                _run_step(
                    render_cmd,
                    screen_id=screen.id,
                    label="akort-design render",
                    source_rel=rel_source,
                    deadline=deadline,
                    total_timeout=timeout_secs,
                    staging_paths=(staging_png,),
                    temp_dirs=(tmp_dir,),
                )
            except RunnerError as exc:
                if (
                    theme_path is None
                    or theme_rel is None
                    or not theme_rel.lower().endswith(".akd")
                    or not _is_legacy_akdesign_ext_error(exc)
                    or deadline <= time.monotonic()
                ):
                    raise
                try:
                    aliased_theme = stage_single_file_bounded(
                        resolved_root,
                        theme_rel,
                        tmp_dir,
                        deadline=deadline,
                        allocate_alias=True,
                    )
                except AkdStageError as stage_exc:
                    raise _wrap_stage_error(
                        stage_exc, staging_paths=(staging_png,), temp_dirs=(tmp_dir,)
                    ) from stage_exc
                (tmp_dir / theme_rel).unlink(missing_ok=True)
                retry_cmd = build_akort_design_render_command(
                    akd_bin, tmp_dir, "source.akdesign", staging_png, screen, theme_rel=aliased_theme
                )
                _run_step(
                    retry_cmd,
                    screen_id=screen.id,
                    label="akort-design render",
                    source_rel=rel_source,
                    deadline=deadline,
                    total_timeout=timeout_secs,
                    staging_paths=(staging_png,),
                    temp_dirs=(tmp_dir,),
                )
        return

    if suffix == ".fig":
        op_bin = resolve_openpencil_bin(openpencil_bin)
        cmd = build_openpencil_export_command(op_bin, source_path, staging_png, screen)
        proc = _run_step(
            cmd,
            screen_id=screen.id,
            label="openpencil export",
            source_rel=rel_source,
            deadline=deadline,
            total_timeout=timeout_secs,
            staging_paths=(staging_png,),
        )
    else:
        _, theme_rel = _resolve_theme_rel(screen, resolved_root)
        akd_bin = resolve_akort_design_bin(akort_design_bin)
        op_bin = resolve_openpencil_bin(openpencil_bin)
        with tempfile.TemporaryDirectory(prefix="akort-parity-op-") as tmp_str:
            tmp_dir = Path(tmp_str)
            compiled_fig = tmp_dir / "source.fig"
            _run_akd_with_legacy_fallback(
                build_cmd=lambda root, src, thm: build_akort_design_build_command(
                    akd_bin, root, src, compiled_fig, screen, theme_rel=thm
                ),
                resolved_root=resolved_root,
                rel_source=rel_source,
                theme_rel=theme_rel,
                screen_id=screen.id,
                label="akort-design build",
                deadline=deadline,
                total_timeout=timeout_secs,
                staging_png=staging_png,
                extra_temp_dirs=(tmp_dir,),
            )
            export_cmd = build_openpencil_export_command(op_bin, compiled_fig, staging_png, screen)
            proc = _run_step(
                export_cmd,
                screen_id=screen.id,
                label="openpencil export",
                source_rel=rel_source,
                deadline=deadline,
                total_timeout=timeout_secs,
                staging_paths=(staging_png,),
                temp_dirs=(tmp_dir,),
            )

    if screen.font_policy == "warn" and proc.stderr and proc.stderr.strip():
        print(proc.stderr.rstrip("\n"), file=sys.stderr)
