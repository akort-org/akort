"""Validate design sources with akort-design check, lint and fmt --check."""

from __future__ import annotations

import os
import re
import shlex
import subprocess
import sys
from collections.abc import Sequence
from dataclasses import dataclass, field
from pathlib import Path, PurePosixPath

from .engines import WORKSPACE_MANIFEST, require_akort_design, resolve_akd_workspace
from .manifest import AKD_SUFFIXES, ManifestError, ScreenConfig
from .tool_process import RunnerError, run_bounded, scrub_ephemeral_paths
from .tool_version import MIN_AKORT_DESIGN_VERSION, AkortDesignTool, minimum_version_text

__all__ = [
    "MIN_AKORT_DESIGN_VERSION",
    "STEPS",
    "SourceValidation",
    "print_validation",
    "skipped_validation",
    "validate_sources",
]

STEPS: tuple[tuple[str, ...], ...] = (("check",), ("lint",), ("fmt", "--check"))
# The only places akort-design looks for modules when it is given akdesign.toml.
_MODULE_DIRS = frozenset({"tokens", "components", "screens", "pages"})
_MAX_REPORT_OUTPUT_CHARS = 65536
_COUNTS_RE = re.compile(r"\d+ error(?:s|\(s\))?, \d+ warning")
_ADVISORY_RE = re.compile(r"\[[^\]]+\] (?:Warning|Info): ")


@dataclass(frozen=True)
class StepResult:
    step: str
    passed: bool
    exit_code: int | None
    summary: str
    output: str

    def to_dict(self) -> dict[str, object]:
        return {
            "step": self.step,
            "passed": self.passed,
            "exit_code": self.exit_code,
            "summary": self.summary,
            "output": self.output,
        }


@dataclass
class TargetReport:
    root: Path
    root_label: str
    target: str
    screens: list[str] = field(default_factory=list)
    steps: list[StepResult] = field(default_factory=list)

    @property
    def label(self) -> str:
        return self.target if self.root_label == "." else f"{self.root_label}/{self.target}"

    def to_dict(self) -> dict[str, object]:
        return {
            "root": self.root_label,
            "target": self.target,
            "screens": self.screens,
            "steps": [step.to_dict() for step in self.steps],
        }


@dataclass
class SourceValidation:
    status: str
    reason: str | None = None
    tool_version: str | None = None
    workspaces: list[TargetReport] = field(default_factory=list)
    unvalidated_sources: list[str] = field(default_factory=list)

    @property
    def failed(self) -> bool:
        return self.status == "failed"

    def to_dict(self) -> dict[str, object]:
        return {
            "status": self.status,
            "reason": None if self.reason is None else scrub_ephemeral_paths(self.reason),
            "tool_version": self.tool_version,
            "workspaces": [report.to_dict() for report in self.workspaces],
            "unvalidated_sources": self.unvalidated_sources,
        }


def skipped_validation(reason: str) -> SourceValidation:
    return SourceValidation(status="skipped", reason=reason)


def _workspace_target(root: Path, source_rel: str) -> tuple[Path, str]:
    workspace, ws_source, _ = resolve_akd_workspace(root, source_rel, None)
    pure = PurePosixPath(ws_source)
    covered = pure.suffix in AKD_SUFFIXES and pure.parts[0] in _MODULE_DIRS
    if covered and os.path.lexists(workspace / WORKSPACE_MANIFEST):
        return workspace, WORKSPACE_MANIFEST
    return workspace, ws_source


def _plan(
    screens: Sequence[ScreenConfig], repo_root: Path
) -> tuple[list[TargetReport], list[str], list[str]]:
    root = repo_root.resolve()
    targets: dict[tuple[Path, str], TargetReport] = {}
    unvalidated: dict[str, None] = {}
    problems: list[str] = []
    for screen in screens:
        try:
            source = screen.source_path(root)
        except ManifestError as exc:
            problems.append(str(exc))
            continue
        rel = source.relative_to(root).as_posix()
        if source.suffix.lower() not in AKD_SUFFIXES:
            unvalidated[rel] = None
            continue
        if not source.is_file():
            problems.append(f"screen '{screen.id}': source file not found: {rel}")
            continue
        workspace, target = _workspace_target(root, rel)
        report = targets.setdefault(
            (workspace, target),
            TargetReport(workspace, workspace.relative_to(root).as_posix(), target),
        )
        report.screens.append(screen.id)
    return list(targets.values()), list(unvalidated), problems


def _summarize(stdout: str, stderr: str, exit_code: int) -> str:
    lines = [line.strip() for line in stdout.splitlines() if line.strip()]
    errors = [line.strip() for line in stderr.splitlines() if line.strip()]
    if exit_code != 0 and errors:
        return errors[0]
    counts = [line for line in lines if _COUNTS_RE.search(line)]
    if counts:
        return counts[-1]
    if lines:
        return lines[-1]
    return errors[0] if errors else "no output"


def _join_output(stdout: str, stderr: str) -> str:
    text = "\n".join(part.rstrip() for part in (stderr, stdout) if part.strip())
    text = scrub_ephemeral_paths(text)
    if len(text) > _MAX_REPORT_OUTPUT_CHARS:
        dropped = len(text) - _MAX_REPORT_OUTPUT_CHARS
        text = f"{text[:_MAX_REPORT_OUTPUT_CHARS]}\n[truncated: {dropped} more characters]"
    return text


def _run_check_step(
    tool: AkortDesignTool, report: TargetReport, step: tuple[str, ...], timeout_secs: float
) -> StepResult:
    name = " ".join(step)
    cmd = [str(tool.path), "--root", str(report.root), *step, report.target]
    try:
        proc = run_bounded(cmd, timeout_secs)
    except subprocess.TimeoutExpired:
        return StepResult(name, False, None, f"timed out after {timeout_secs:g}s", "")
    except OSError as exc:
        return StepResult(name, False, None, f"failed to execute: {exc}", "")
    return StepResult(
        name,
        proc.returncode == 0,
        proc.returncode,
        scrub_ephemeral_paths(_summarize(proc.stdout, proc.stderr, proc.returncode)),
        _join_output(proc.stdout, proc.stderr),
    )


def _step_failure(report: TargetReport, step: StepResult) -> str:
    code = "" if step.exit_code is None else f" (exit {step.exit_code})"
    return f"{report.label}: {step.step} failed{code}: {step.summary}"


def validate_sources(
    screens: Sequence[ScreenConfig],
    repo_root: Path,
    *,
    akort_design_bin: Path | str | None = None,
    timeout_secs: float = 60.0,
) -> SourceValidation:
    """Run every step on every distinct target; failures are reported in the result, never raised."""
    targets, unvalidated, problems = _plan(screens, repo_root)
    result = SourceValidation(status="passed", workspaces=targets, unvalidated_sources=unvalidated)
    if targets:
        try:
            tool = require_akort_design(akort_design_bin)
        except RunnerError as exc:
            problems.append(str(exc))
        else:
            result.tool_version = tool.version
            for report in targets:
                for step in STEPS:
                    outcome = _run_check_step(tool, report, step, timeout_secs)
                    report.steps.append(outcome)
                    if not outcome.passed:
                        problems.append(_step_failure(report, outcome))
    if problems:
        result.status, result.reason = "failed", "; ".join(problems)
    elif not targets:
        result.status = "skipped"
        result.reason = "no .akdesign or .akd sources to validate"
    return result


def _print_failed_output(step: StepResult) -> None:
    advisories = 0
    for line in step.output.splitlines():
        if _ADVISORY_RE.match(line):
            advisories += 1
        else:
            print(f"  {line}", file=sys.stderr)
    if advisories:
        print(f"  ({advisories} warning and info lines not repeated here)", file=sys.stderr)


def print_validation(result: SourceValidation) -> None:
    """Print passing steps and their warning counts to stdout, everything else to stderr."""
    if result.tool_version is not None:
        print(f"validate: akort-design {result.tool_version} (minimum {minimum_version_text()})")
    for report in result.workspaces:
        for step in report.steps:
            if step.passed:
                print(f"validate: {report.label}: {step.step}: {step.summary}")
            else:
                print(f"validate: ERROR: {_step_failure(report, step)}", file=sys.stderr)
                _print_failed_output(step)
        if any(not step.passed for step in report.steps):
            hint = shlex.join(["akort-design", "--root", str(report.root), "lint", report.target])
            print(f"  full output: {hint}", file=sys.stderr)
    for source in result.unvalidated_sources:
        print(f"validate: {source}: .fig source, nothing to validate", file=sys.stderr)
    if result.status == "failed":
        print(f"validate: FAILED: {result.reason}", file=sys.stderr)
    elif result.status == "skipped":
        print(f"validate: WARNING: validation skipped: {result.reason}", file=sys.stderr)
