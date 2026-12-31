"""Reads GitHub Actions run metadata through the `gh` command."""

from __future__ import annotations

import json
import subprocess
from typing import Any


class GitHubError(Exception):
    pass


def gh(*args: str) -> str:
    try:
        result = subprocess.run(["gh", *args], capture_output=True, text=True, timeout=1200)
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise GitHubError(f"gh {args[0]} did not run: {exc}") from exc
    if result.returncode != 0:
        raise GitHubError(f"gh {' '.join(args)} failed: {result.stderr.strip()}")
    return result.stdout


def gh_object(path: str) -> dict[str, Any]:
    try:
        data = json.loads(gh("api", path))
    except json.JSONDecodeError as exc:
        raise GitHubError(f"gh api {path} did not return JSON: {exc}") from exc
    if not isinstance(data, dict):
        raise GitHubError(f"gh api {path} did not return an object")
    return data


def workflow_path(run: dict[str, Any]) -> str:
    return str(run.get("path", "")).split("@", 1)[0]
