"""Shared helpers for Akort Desktop design parity unit tests."""

from __future__ import annotations

import contextlib
import io
import sys
from pathlib import Path

import numpy as np
from PIL import Image

_SCRIPTS_DIR = str(Path(__file__).resolve().parents[1])
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from design_parity import cli, manifest  # noqa: E402

_REPO_ROOT = Path(__file__).resolve().parents[2]
_WRAPPER_BIN = _REPO_ROOT / "scripts" / "design-parity"


def _write_rgba_png(path: Path, array: np.ndarray) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    Image.fromarray(np.asarray(array, dtype=np.uint8), mode="RGBA").save(path, format="PNG")
    return path


def _solid_rgba(width: int, height: int, rgba: tuple[int, int, int, int]) -> np.ndarray:
    arr = np.empty((height, width, 4), dtype=np.uint8)
    arr[..., 0] = rgba[0]
    arr[..., 1] = rgba[1]
    arr[..., 2] = rgba[2]
    arr[..., 3] = rgba[3]
    return arr


def _diagonal_aa_pair(size: int = 48) -> tuple[np.ndarray, np.ndarray, int]:
    dark = (20, 20, 20, 255)
    light = (240, 240, 240, 255)
    fringe = (130, 130, 130, 255)
    ref = _solid_rgba(size, size, dark)
    yy, xx = np.indices((size, size))
    ref[yy >= xx] = light
    app = ref.copy()
    fringe_coords = [(i, i) for i in range(10, size - 10)]
    for y, x in fringe_coords:
        app[y, x] = fringe
    return ref, app, len(fringe_coords)


def _make_screen(
    screen_id: str = "imports",
    *,
    fig: str = "design/screens/imports.fig",
    view: str = "imports",
    node: str | None = None,
    page: str | None = None,
    page_id: str | None = None,
    size: manifest.Dimensions | None = manifest.Dimensions(1512, 960),
    engine: str = "akort-design",
    scale: float = 1.0,
    backend: str = "shadow",
    seed_atlas: bool = False,
    mode: str | None = "dense",
    font_policy: str = "warn",
    enabled: bool = True,
) -> manifest.ScreenConfig:
    return manifest.ScreenConfig(
        id=screen_id,
        fig=fig,
        view=view,
        node=node,
        page=page,
        page_id=page_id,
        size=size,
        engine=engine,
        scale=scale,
        backend=backend,
        seed_atlas=seed_atlas,
        mode=mode,
        font_policy=font_policy,
        enabled=enabled,
    )


def _run_cli(argv: list[str]) -> tuple[int, str, str]:
    stdout = io.StringIO()
    stderr = io.StringIO()
    with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
        rc = cli.main(argv)
    return rc, stdout.getvalue(), stderr.getvalue()
