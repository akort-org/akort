"""Strict TOML manifest loader and image dimension helpers for design parity."""

from __future__ import annotations

import math
import re
import struct
import tomllib
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from decimal import Decimal
from pathlib import Path, PurePosixPath, PureWindowsPath
from typing import Any

MIN_DIM = 320
MAX_DIM = 8192

_PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
_SIZE_RE = re.compile(r"([0-9]+)x([0-9]+)")
_ID_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,79}")
_LOOPBACK_GRPC_RE = re.compile(r"grpc://(?:127\.0\.0\.1|localhost|\[::1\]):([0-9]{1,5})")
_MAX_SIZE_DIGITS = 5

DEFAULT_ENGINE = "akort-design"
VALID_ENGINES = frozenset({"akort-design", "openpencil"})

_TOP_LEVEL_KEYS = frozenset({"defaults", "screen"})
_SHARED_OPTION_KEYS = frozenset(
    {
        "engine",
        "scale",
        "backend",
        "seed_atlas",
        "mode",
        "design_mode",
        "theme",
        "max_diff_pct",
        "color_threshold",
        "min_ssim",
        "ignore_aa",
        "font_policy",
        "enabled",
    }
)
_SCREEN_KEYS = _SHARED_OPTION_KEYS | frozenset(
    {"id", "fig", "source", "node", "page", "page_id", "view", "size"}
)
_MODES = frozenset({"dense", "guided"})
_FONT_POLICIES = frozenset({"warn", "strict", "allow"})
_TARGET_KEYS = ("node", "page", "page_id")
AKD_SUFFIXES = frozenset({".akd", ".akdesign"})
_FIG_SUFFIXES = frozenset({".fig"})
SOURCE_SUFFIXES = AKD_SUFFIXES | _FIG_SUFFIXES


class ManifestError(ValueError):
    """Raised when a design-parity manifest or PNG header is invalid."""


@dataclass(frozen=True)
class Dimensions:
    width: int
    height: int

    def __str__(self) -> str:
        return f"{self.width}x{self.height}"

    def as_tuple(self) -> tuple[int, int]:
        return (self.width, self.height)


@dataclass(frozen=True)
class DefaultsConfig:
    engine: str = DEFAULT_ENGINE
    scale: float = 1.0
    backend: str = "shadow"
    seed_atlas: bool = False
    mode: str | None = "dense"
    design_mode: str | None = None
    theme: str | None = None
    max_diff_pct: float = 2.0
    color_threshold: float = 0.10
    min_ssim: float | None = 0.95
    ignore_aa: bool = True
    font_policy: str = "warn"
    enabled: bool = True


def _resolve_jailed_path(repo_root: Path, rel_path: str, field: str, context: str) -> Path:
    root = repo_root.resolve()
    resolved = (root / rel_path).resolve()
    if not resolved.is_relative_to(root):
        raise ManifestError(
            f"{context}: {field} path resolves outside repository root: {rel_path} -> {resolved}"
        )
    return resolved


@dataclass(frozen=True)
class ScreenConfig:
    id: str
    fig: str = ""
    view: str = ""
    source: str | None = None
    node: str | None = None
    page: str | None = None
    page_id: str | None = None
    size: Dimensions | None = None
    engine: str = DEFAULT_ENGINE
    scale: float = 1.0
    backend: str = "shadow"
    seed_atlas: bool = False
    mode: str | None = "dense"
    design_mode: str | None = None
    theme: str | None = None
    max_diff_pct: float = 2.0
    color_threshold: float = 0.10
    min_ssim: float | None = 0.95
    ignore_aa: bool = True
    font_policy: str = "warn"
    enabled: bool = True

    def __post_init__(self) -> None:
        resolved_source = self.source if self.source is not None else self.fig
        if not resolved_source:
            raise ManifestError(f"screen '{self.id}': missing required source or fig path")
        if not self.fig:
            object.__setattr__(self, "fig", resolved_source)
        if self.source is None:
            object.__setattr__(self, "source", resolved_source)

    def source_path(self, repo_root: Path) -> Path:
        assert self.source is not None
        return _resolve_jailed_path(repo_root, self.source, "source", f"screen '{self.id}'")

    def fig_path(self, repo_root: Path) -> Path:
        return self.source_path(repo_root)

    def theme_path(self, repo_root: Path) -> Path | None:
        if self.theme is None:
            return None
        return _resolve_jailed_path(repo_root, self.theme, "theme", f"screen '{self.id}'")

    def scale_arg(self) -> str:
        if self.scale.is_integer():
            return str(int(self.scale))
        text = format(Decimal(str(self.scale)).normalize(), "f")
        if "." in text:
            text = text.rstrip("0").rstrip(".")
        return text


@dataclass(frozen=True)
class ParityManifest:
    path: Path
    repo_root: Path
    defaults: DefaultsConfig
    screens: tuple[ScreenConfig, ...]

    def by_id(self) -> dict[str, ScreenConfig]:
        return {screen.id: screen for screen in self.screens}


def parse_size(raw: str) -> Dimensions:
    if not isinstance(raw, str):
        raise ManifestError(f"size must be a 'WxH' string, got {type(raw).__name__}")
    match = _SIZE_RE.fullmatch(raw)
    if match is None:
        raise ManifestError(f"invalid size {raw!r}; expected 'WxH' with ASCII digits")
    w_raw, h_raw = match.group(1), match.group(2)
    w_norm = w_raw.lstrip("0") or "0"
    h_norm = h_raw.lstrip("0") or "0"
    if len(w_norm) > _MAX_SIZE_DIGITS or len(h_norm) > _MAX_SIZE_DIGITS:
        raise ManifestError(
            f"size {raw!r} out of range; each dimension must be within {MIN_DIM}..={MAX_DIM}"
        )
    try:
        width, height = int(w_norm), int(h_norm)
    except ValueError as exc:
        raise ManifestError(f"invalid size {raw!r}: {exc}") from exc
    if not (MIN_DIM <= width <= MAX_DIM and MIN_DIM <= height <= MAX_DIM):
        raise ManifestError(
            f"size {raw!r} out of range; each dimension must be within {MIN_DIM}..={MAX_DIM}"
        )
    return Dimensions(width=width, height=height)


def validate_backend_and_seed(backend: str, seed_atlas: bool, context: str) -> None:
    if backend != "shadow":
        match = _LOOPBACK_GRPC_RE.fullmatch(backend)
        port = int(match.group(1)) if match is not None else 0
        if match is None or not (1 <= port <= 65535):
            raise ManifestError(
                f"{context}: unsupported backend {backend!r}; parity capture requires deterministic "
                "'shadow' or an externally managed loopback 'grpc://' daemon (host 127.0.0.1, "
                "localhost, or [::1] with port 1..=65535) because local IPC backends auto-spawn "
                "detached akortd processes that outlive capture"
            )
    if seed_atlas:
        raise ManifestError(
            f"{context}: seed_atlas = true is not supported with backend {backend!r}; "
            "seed_atlas only affects an auto-spawned local daemon "
            "(backend = 'shadow' already seeds deterministic Atlas fixtures in-process)"
        )


def png_dimensions(path: Path) -> Dimensions:
    try:
        with Path(path).open("rb") as handle:
            header = handle.read(24)
    except OSError as exc:
        raise ManifestError(f"unable to read PNG {path}: {exc}") from exc
    if len(header) < 24:
        raise ManifestError(f"invalid PNG {path}: truncated header ({len(header)} bytes)")
    if header[:8] != _PNG_SIGNATURE:
        raise ManifestError(f"invalid PNG {path}: missing PNG signature")
    ihdr_len = struct.unpack(">I", header[8:12])[0]
    if ihdr_len != 13 or header[12:16] != b"IHDR":
        raise ManifestError(f"invalid PNG {path}: missing or malformed IHDR chunk")
    width, height = struct.unpack(">II", header[16:24])
    if width <= 0 or height <= 0:
        raise ManifestError(f"invalid PNG {path}: non-positive dimensions {width}x{height}")
    return Dimensions(width=width, height=height)


def _check_keys(table: Mapping[str, Any], allowed: frozenset[str], context: str) -> None:
    unknown = sorted(set(table) - allowed)
    if unknown:
        keys = ", ".join(unknown)
        raise ManifestError(f"{context}: unknown key(s): {keys}")


def _require_nonempty_str(value: Any, field: str, context: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise ManifestError(f"{context}: {field} must be a non-empty string")
    return value


def _require_bool(value: Any, field: str, context: str) -> bool:
    if not isinstance(value, bool):
        raise ManifestError(f"{context}: {field} must be a boolean")
    return value


def _require_number(value: Any, field: str, context: str) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ManifestError(f"{context}: {field} must be a number")
    number = float(value)
    if not math.isfinite(number):
        raise ManifestError(f"{context}: {field} must be finite")
    return number


def _parse_relative_path(
    value: Any,
    field: str,
    context: str,
    *,
    allowed_suffixes: frozenset[str] | None = None,
) -> str:
    raw = _require_nonempty_str(value, field, context)
    posix = PurePosixPath(raw)
    win = PureWindowsPath(raw)
    if posix.is_absolute() or win.is_absolute() or Path(raw).is_absolute():
        raise ManifestError(f"{context}: {field} path {raw!r} must be relative")
    if ".." in posix.parts or ".." in win.parts:
        raise ManifestError(f"{context}: {field} path {raw!r} must not contain '..'")
    if allowed_suffixes is not None:
        suffix = posix.suffix.lower()
        if suffix not in allowed_suffixes:
            expected = ", ".join(sorted(allowed_suffixes))
            raise ManifestError(
                f"{context}: {field} path {raw!r} must end with one of: {expected}"
            )
    return raw


def _parse_engine(value: Any, context: str) -> str:
    if isinstance(value, str) and value in VALID_ENGINES:
        return value
    expected = ", ".join(sorted(VALID_ENGINES))
    raise ManifestError(f"{context}: engine must be one of: {expected}")


def _parse_optional_str(value: Any, field: str, context: str) -> str | None:
    if value is False:
        return None
    return _require_nonempty_str(value, field, context)


def _parse_mode(value: Any, context: str) -> str | None:
    if value is False:
        return None
    if isinstance(value, str) and value in _MODES:
        return value
    raise ManifestError(f"{context}: mode must be 'dense', 'guided', or false")


def _parse_min_ssim(value: Any, context: str) -> float | None:
    if value is False:
        return None
    number = _require_number(value, "min_ssim", context)
    if not (0.0 <= number <= 1.0):
        raise ManifestError(f"{context}: min_ssim must be within 0.0..=1.0 or false")
    return number


def _parse_shared_options(
    table: Mapping[str, Any], base: DefaultsConfig, context: str
) -> DefaultsConfig:
    engine = base.engine
    if "engine" in table:
        engine = _parse_engine(table["engine"], context)

    scale = base.scale
    if "scale" in table:
        scale = _require_number(table["scale"], "scale", context)
        if scale <= 0.0:
            raise ManifestError(f"{context}: scale must be > 0")

    backend = base.backend
    if "backend" in table:
        backend = _require_nonempty_str(table["backend"], "backend", context)

    seed_atlas = base.seed_atlas
    if "seed_atlas" in table:
        seed_atlas = _require_bool(table["seed_atlas"], "seed_atlas", context)

    mode = base.mode
    if "mode" in table:
        mode = _parse_mode(table["mode"], context)

    design_mode = base.design_mode
    if "design_mode" in table:
        design_mode = _parse_optional_str(table["design_mode"], "design_mode", context)

    theme = base.theme
    if "theme" in table:
        raw_theme = table["theme"]
        theme = None if raw_theme is False else _parse_relative_path(raw_theme, "theme", context)

    max_diff_pct = base.max_diff_pct
    if "max_diff_pct" in table:
        max_diff_pct = _require_number(table["max_diff_pct"], "max_diff_pct", context)
        if not (0.0 <= max_diff_pct <= 100.0):
            raise ManifestError(f"{context}: max_diff_pct must be within 0.0..=100.0")

    color_threshold = base.color_threshold
    if "color_threshold" in table:
        color_threshold = _require_number(table["color_threshold"], "color_threshold", context)
        if not (0.0 <= color_threshold <= 1.0):
            raise ManifestError(f"{context}: color_threshold must be within 0.0..=1.0")

    min_ssim = base.min_ssim
    if "min_ssim" in table:
        min_ssim = _parse_min_ssim(table["min_ssim"], context)

    ignore_aa = base.ignore_aa
    if "ignore_aa" in table:
        ignore_aa = _require_bool(table["ignore_aa"], "ignore_aa", context)

    font_policy = base.font_policy
    if "font_policy" in table:
        policy = table["font_policy"]
        if not isinstance(policy, str) or policy not in _FONT_POLICIES:
            raise ManifestError(f"{context}: font_policy must be 'warn', 'strict', or 'allow'")
        font_policy = policy

    enabled = base.enabled
    if "enabled" in table:
        enabled = _require_bool(table["enabled"], "enabled", context)

    validate_backend_and_seed(backend, seed_atlas, context)

    return DefaultsConfig(
        engine=engine,
        scale=scale,
        backend=backend,
        seed_atlas=seed_atlas,
        mode=mode,
        design_mode=design_mode,
        theme=theme,
        max_diff_pct=max_diff_pct,
        color_threshold=color_threshold,
        min_ssim=min_ssim,
        ignore_aa=ignore_aa,
        font_policy=font_policy,
        enabled=enabled,
    )


def _parse_screen(
    table: Mapping[str, Any], defaults: DefaultsConfig, index: int
) -> ScreenConfig:
    context = f"screen[{index}]"
    _check_keys(table, _SCREEN_KEYS, context)

    if "id" not in table:
        raise ManifestError(f"{context}: missing required key 'id'")
    screen_id = _require_nonempty_str(table["id"], "id", context)
    if _ID_RE.fullmatch(screen_id) is None:
        raise ManifestError(
            f"{context}: invalid id {screen_id!r}; expected [A-Za-z0-9][A-Za-z0-9._-]{{0,79}}"
        )
    context = f"screen '{screen_id}'"

    has_fig = "fig" in table
    has_source = "source" in table
    if has_fig and has_source:
        raise ManifestError(f"{context}: 'fig' and 'source' are mutually exclusive; specify only one")
    if not has_fig and not has_source:
        raise ManifestError(f"{context}: missing required key 'source' (or legacy 'fig')")
    if has_source:
        source = _parse_relative_path(
            table["source"], "source", context, allowed_suffixes=SOURCE_SUFFIXES
        )
    else:
        source = _parse_relative_path(
            table["fig"], "fig", context, allowed_suffixes=_FIG_SUFFIXES
        )

    if "view" not in table:
        raise ManifestError(f"{context}: missing required key 'view'")
    view = _require_nonempty_str(table["view"], "view", context)

    targets: dict[str, str | None] = {}
    for key in _TARGET_KEYS:
        targets[key] = _require_nonempty_str(table[key], key, context) if key in table else None
    set_targets = [key for key, value in targets.items() if value is not None]
    # openpencil export --node cannot be combined with --page or --page-id.
    if len(set_targets) > 1:
        raise ManifestError(
            f"{context}: at most one of node, page, page_id may be set; got {', '.join(set_targets)}"
        )

    size: Dimensions | None = None
    if "size" in table:
        try:
            size = parse_size(table["size"])
        except ManifestError as exc:
            raise ManifestError(f"{context}: {exc}") from exc

    opts = _parse_shared_options(table, defaults, context)
    return ScreenConfig(
        id=screen_id,
        fig=source,
        source=source,
        view=view,
        node=targets["node"],
        page=targets["page"],
        page_id=targets["page_id"],
        size=size,
        engine=opts.engine,
        scale=opts.scale,
        backend=opts.backend,
        seed_atlas=opts.seed_atlas,
        mode=opts.mode,
        design_mode=opts.design_mode,
        theme=opts.theme,
        max_diff_pct=opts.max_diff_pct,
        color_threshold=opts.color_threshold,
        min_ssim=opts.min_ssim,
        ignore_aa=opts.ignore_aa,
        font_policy=opts.font_policy,
        enabled=opts.enabled,
    )


def load_manifest(path: Path, repo_root: Path | None = None) -> ParityManifest:
    resolved_path = Path(path).resolve()
    try:
        raw_text = resolved_path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        raise ManifestError(f"unable to read manifest {resolved_path}: {exc}") from exc

    try:
        data = tomllib.loads(raw_text)
    except tomllib.TOMLDecodeError as exc:
        raise ManifestError(f"invalid TOML in {resolved_path}: {exc}") from exc

    _check_keys(data, _TOP_LEVEL_KEYS, "manifest")

    if repo_root is None:
        resolved_root = (
            resolved_path.parent.parent if resolved_path.parent.name == "design" else resolved_path.parent
        )
    else:
        resolved_root = Path(repo_root).resolve()

    defaults = DefaultsConfig()
    if "defaults" in data:
        defaults_table = data["defaults"]
        if not isinstance(defaults_table, dict):
            raise ManifestError("manifest: 'defaults' must be a table")
        _check_keys(defaults_table, _SHARED_OPTION_KEYS, "defaults")
        defaults = _parse_shared_options(defaults_table, defaults, "defaults")
        if defaults.theme is not None:
            _resolve_jailed_path(resolved_root, defaults.theme, "theme", "defaults")

    screens: list[ScreenConfig] = []
    seen_ids: set[str] = set()
    if "screen" in data:
        screen_list = data["screen"]
        if not isinstance(screen_list, list):
            raise ManifestError("manifest: 'screen' must be an array of tables")
        for index, entry in enumerate(screen_list):
            if not isinstance(entry, dict):
                raise ManifestError(f"screen[{index}]: entry must be a table")
            screen = _parse_screen(entry, defaults, index)
            if screen.id in seen_ids:
                raise ManifestError(f"duplicate screen id {screen.id!r}")
            screen.source_path(resolved_root)
            screen.theme_path(resolved_root)
            seen_ids.add(screen.id)
            screens.append(screen)

    return ParityManifest(
        path=resolved_path,
        repo_root=resolved_root,
        defaults=defaults,
        screens=tuple(screens),
    )


def select_screens(
    manifest: ParityManifest, requested_ids: Sequence[str] | None = None
) -> list[ScreenConfig]:
    if not requested_ids:
        return [screen for screen in manifest.screens if screen.enabled]

    index = manifest.by_id()
    unique_ids = list(dict.fromkeys(requested_ids))
    missing = [screen_id for screen_id in unique_ids if screen_id not in index]
    if missing:
        known = ", ".join(index) if index else "(none)"
        raise ManifestError(
            f"unknown screen id(s): {', '.join(missing)}; known ids: {known}"
        )
    return [index[screen_id] for screen_id in unique_ids]
