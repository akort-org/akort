#!/usr/bin/env python3
"""Download a certified release candidate and refuse it unless every promotion rule holds."""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

import extension_records
import inventory
import manifest
from github_runs import GitHubError, gh, gh_object, workflow_path
from inventory import InventoryError

RELEASE_WORKFLOW = ".github/workflows/release.yml"
CHECKSUM_LINE_RE = re.compile(r"([0-9a-f]{64}) [ *]([^/\\]+)")


class CandidateError(Exception):
    pass


def check_request(args: argparse.Namespace) -> None:
    if not re.fullmatch(r"[0-9]+", args.run_id):
        raise CandidateError("candidate_run_id must be numeric")
    if not re.fullmatch(r"[0-9a-f]{40}", args.source_sha):
        raise CandidateError("certified_source_sha must be 40 lowercase hex chars")
    if not re.fullmatch(r"[0-9a-f]{64}", args.artifacts_sha256):
        raise CandidateError("certified_artifacts_sha256 must be 64 lowercase hex chars")
    if args.ref != f"refs/tags/v{args.version}":
        raise CandidateError(f"{args.ref} is not the tag v{args.version}")
    if args.checkout_sha != args.source_sha:
        raise CandidateError(
            f"the tag points to {args.checkout_sha}, not to the certified commit {args.source_sha}"
        )


def check_run(run: dict[str, Any], run_id: str, source_sha: str) -> None:
    actual = (
        str(run.get("id")),
        workflow_path(run),
        run.get("head_sha"),
        run.get("status"),
        run.get("conclusion"),
    )
    expected = (run_id, RELEASE_WORKFLOW, source_sha, "completed", "success")
    if actual != expected:
        raise CandidateError(f"candidate run metadata mismatch: expected {expected}, got {actual}")


def parse_checksums(text: str) -> dict[str, str]:
    digests: dict[str, str] = {}
    for line in text.splitlines():
        match = CHECKSUM_LINE_RE.fullmatch(line)
        if not match:
            raise CandidateError(f"artifacts.sha256 has a malformed line: {line!r}")
        digest, name = match.groups()
        if name in digests:
            raise CandidateError(f"artifacts.sha256 lists {name} twice")
        digests[name] = digest
    return digests


def check_files(candidate: Path, version: str, apple_signing: str, certified_digest: str) -> None:
    expected = inventory.release_names(version, apple_signing)
    inventory.require_exact(
        "candidate",
        {"release-manifest.json", "artifacts.sha256", "artifacts"},
        inventory.directory_names(candidate),
    )
    checksums = candidate / "artifacts.sha256"
    actual_digest = manifest.sha256_file(checksums)[0]
    if actual_digest != certified_digest:
        raise CandidateError(f"artifacts.sha256 digest mismatch: {actual_digest}")
    digests = parse_checksums(checksums.read_text(encoding="utf-8"))
    inventory.require_exact("artifacts.sha256", expected, set(digests))
    artifacts = candidate / "artifacts"
    inventory.require_exact_files("candidate/artifacts", artifacts, expected)
    for name, digest in sorted(digests.items()):
        if manifest.sha256_file(artifacts / name)[0] != digest:
            raise CandidateError(f"{name} does not match artifacts.sha256")


def check_manifest(candidate: Path, args: argparse.Namespace) -> None:
    signed = candidate / "release-manifest.json"
    result = subprocess.run(
        [
            sys.executable,
            str(Path(manifest.__file__).resolve()),
            "verify",
            "--manifest",
            str(signed),
            "--pubkey-from-rust",
            str(args.pubkey_from_rust),
            "--verify-files",
            str(candidate / "artifacts"),
            "--expect-version",
            args.version,
            "--expect-source-sha",
            args.source_sha,
            "--min-schema-version",
            str(args.min_schema_version),
        ],
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        raise CandidateError(result.stderr.strip() or "manifest.py verify failed")
    changelog = manifest.load_json_object(signed, "manifest")["changelog"]
    extension_records.verify_signed_changelog(args.version, changelog, candidate / "artifacts")


def verify(args: argparse.Namespace) -> None:
    check_request(args)
    inventory.validate_signing_mode(args.apple_signing)
    check_run(
        gh_object(f"repos/{args.repository}/actions/runs/{args.run_id}"), args.run_id, args.source_sha
    )
    if args.dir.exists():
        raise CandidateError(f"{args.dir} already exists; the candidate needs a new folder")
    gh(
        "run", "download", args.run_id,
        "--repo", args.repository,
        "--name", "release-candidate",
        "--dir", str(args.dir),
    )
    check_files(args.dir, args.version, args.apple_signing, args.artifacts_sha256)
    check_manifest(args.dir, args)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repository", required=True)
    parser.add_argument("--ref", required=True, help="git ref of the promotion, refs/tags/v<version>")
    parser.add_argument("--checkout-sha", required=True, help="commit the promotion runs on")
    parser.add_argument("--version", required=True)
    parser.add_argument("--min-schema-version", type=int, required=True)
    parser.add_argument("--apple-signing", required=True)
    parser.add_argument("--run-id", required=True)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--artifacts-sha256", required=True)
    parser.add_argument("--pubkey-from-rust", type=Path, required=True)
    parser.add_argument("--dir", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        verify(args)
    except (
        CandidateError, InventoryError, GitHubError, manifest.ManifestError, OSError, UnicodeDecodeError
    ) as exc:
        print(f"::error::verify_candidate.py: {exc}", file=sys.stderr)
        return 1
    print(f"candidate {args.run_id} is certified for v{args.version}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
