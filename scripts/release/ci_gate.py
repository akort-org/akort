#!/usr/bin/env python3
"""Refuse a release unless the newest CI push run on main for this exact commit succeeded."""

from __future__ import annotations

import argparse
import sys
from typing import Any

import manifest
from github_runs import GitHubError, gh_object, workflow_path

CI_WORKFLOW = ".github/workflows/ci.yml"


class GateError(Exception):
    pass


def check_runs(runs: list[dict[str, Any]], sha: str) -> dict[str, Any]:
    matching = [
        run
        for run in runs
        if workflow_path(run) == CI_WORKFLOW
        and run.get("head_sha") == sha
        and run.get("event") == "push"
        and run.get("head_branch") == "main"
    ]
    if not matching:
        raise GateError(f"no CI push run on main for {sha}; push the commit to main first")
    newest = max(matching, key=lambda run: run["run_number"])
    state = (newest.get("status"), newest.get("conclusion"))
    if state != ("completed", "success"):
        raise GateError(
            f"the newest CI run on main for {sha} is {state[0]}/{state[1]}, not completed/success: "
            f"{newest.get('html_url')}"
        )
    return newest


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repository", required=True)
    parser.add_argument("--sha", required=True)
    args = parser.parse_args(argv)
    try:
        manifest.validate_source_sha(args.sha)
        found = gh_object(
            f"repos/{args.repository}/actions/workflows/ci.yml/runs"
            f"?head_sha={args.sha}&event=push&branch=main&per_page=100"
        )
        run = check_runs(found.get("workflow_runs", []), args.sha)
    except (GateError, GitHubError, manifest.ManifestError) as exc:
        print(f"::error::ci_gate.py: {exc}", file=sys.stderr)
        return 1
    print(f"CI is green for {args.sha}: {run.get('html_url')}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
