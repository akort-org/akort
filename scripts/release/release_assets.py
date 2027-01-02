#!/usr/bin/env python3
"""Publish a verified candidate to a GitHub release atomically via a draft."""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import inventory
import manifest
from github_runs import GitHubError, gh, gh_object
from inventory import InventoryError

PAGE_SIZE = 100


class ReleaseError(Exception):
    pass


class AssetMismatchError(ReleaseError):
    pass


@dataclass(frozen=True)
class ExpectedState:
    repository: str
    tag: str
    sha: str
    prerelease: bool
    files: dict[str, tuple[Path, str, int]]


def full_version_key(tag_name: str) -> tuple[int, int, int, str] | None:
    """The order of full versions; of two that differ only in their build, one must be higher too."""
    core, _, build = tag_name.removeprefix("v").partition("+")
    parts = core.split(".")
    if "-" in core or len(parts) != 3 or not all(p.isdigit() for p in parts):
        return None
    return (int(parts[0]), int(parts[1]), int(parts[2]), build)


def should_be_latest(state: ExpectedState, releases: list[dict[str, Any]]) -> bool:
    if state.prerelease:
        return False
    my_key = full_version_key(state.tag)
    if my_key is None:
        return False
    return not any(
        (k := full_version_key(r["tag_name"])) is not None and k > my_key
        for r in releases
        if r.get("draft") is False and r.get("prerelease") is False
    )


def gh_list(path: str) -> list[dict[str, Any]]:
    sep = "&" if "?" in path else "?"
    url = f"{path}{sep}per_page={PAGE_SIZE}"
    try:
        pages = json.loads(gh("api", "--paginate", "--slurp", url))
    except json.JSONDecodeError as exc:
        raise GitHubError(f"gh api --paginate --slurp {url} did not return JSON: {exc}") from exc
    if not isinstance(pages, list):
        raise GitHubError(f"gh api --paginate --slurp {url} did not return a JSON array of pages")
    items: list[dict[str, Any]] = []
    for page in pages:
        if not isinstance(page, list) or not all(isinstance(row, dict) for row in page):
            raise GitHubError(f"gh api --paginate --slurp {url} returned a page that is not a list of objects")
        items.extend(page)
    return items


def verify_tag(repository: str, tag: str, expected_sha: str) -> None:
    obj = gh_object(f"repos/{repository}/git/ref/tags/{tag}").get("object")
    for _ in range(5):
        if not isinstance(obj, dict) or obj.get("type") != "tag":
            break
        obj = gh_object(f"repos/{repository}/git/tags/{obj.get('sha', '')}").get("object")
    if not isinstance(obj, dict) or obj.get("type") != "commit":
        raise ReleaseError(f"tag {tag} does not resolve to a commit")
    if obj.get("sha") != expected_sha:
        raise ReleaseError(f"tag {tag} points to {obj.get('sha')!r}, expected {expected_sha}")


def download_and_hash(repository: str, asset_id: int) -> tuple[str, int]:
    path = f"repos/{repository}/releases/assets/{asset_id}"
    with tempfile.TemporaryDirectory(prefix="akort-asset-") as tmp:
        dest = Path(tmp) / "asset"
        try:
            with dest.open("wb") as out:
                res = subprocess.run(
                    ["gh", "api", "-H", "Accept: application/octet-stream", path],
                    stdout=out, stderr=subprocess.PIPE, timeout=1200,
                )
        except (OSError, subprocess.TimeoutExpired) as exc:
            raise GitHubError(f"gh api {path} did not run: {exc}") from exc
        if res.returncode != 0:
            raise GitHubError(f"gh api {path} failed: {res.stderr.decode('utf-8', 'replace').strip()}")
        return manifest.sha256_file(dest)


def verify_assets(repository: str, release_id: int, expected: dict[str, tuple[Path, str, int]]) -> None:
    by_name: dict[str, dict[str, Any]] = {}
    for asset in gh_list(f"repos/{repository}/releases/{release_id}/assets"):
        name = asset.get("name")
        if not isinstance(name, str) or not name:
            raise AssetMismatchError(f"release {release_id} has an asset without a name")
        if name in by_name:
            raise AssetMismatchError(f"release {release_id} lists asset {name} twice")
        by_name[name] = asset
    try:
        inventory.require_exact(f"release {release_id} assets", set(expected), set(by_name))
    except InventoryError as exc:
        raise AssetMismatchError(str(exc)) from exc
    for name, (_, local_sha, local_size) in sorted(expected.items()):
        asset = by_name[name]
        if asset.get("state") != "uploaded":
            raise AssetMismatchError(f"asset {name} is not uploaded (state={asset.get('state')!r})")
        if type(asset.get("size")) is not int or asset["size"] != local_size:
            raise AssetMismatchError(f"asset {name} size mismatch: expected {local_size}, got {asset.get('size')!r}")
        digest = asset.get("digest")
        if digest is None or digest == "":
            if type(asset.get("id")) is not int:
                raise AssetMismatchError(f"asset {name} has no integer id")
            print(f"release_assets.py: no digest reported for {name}; downloading once to verify sha256", file=sys.stderr)
            actual_sha, actual_size = download_and_hash(repository, asset["id"])
            if actual_size != local_size or actual_sha != local_sha:
                raise AssetMismatchError(f"downloaded asset {name} mismatch: expected {local_sha} ({local_size})")
        elif digest != f"sha256:{local_sha}":
            raise AssetMismatchError(f"asset {name} digest mismatch: expected sha256:{local_sha}, got {digest!r}")


def matching_releases(releases: list[dict[str, Any]], tag: str) -> list[dict[str, Any]]:
    found: list[dict[str, Any]] = []
    for r in releases:
        tag_name = r.get("tag_name")
        if not isinstance(tag_name, str) or not tag_name:
            raise ReleaseError(f"release {r.get('id')!r} has no tag_name")
        if tag_name == tag:
            found.append(r)
    if len(found) > 1:
        raise ReleaseError(f"multiple releases found for {tag}: {', '.join(str(r.get('id')) for r in found)}")
    return found


def verify_public_state(state: ExpectedState, releases: list[dict[str, Any]] | None = None) -> None:
    if releases is None:
        verify_tag(state.repository, state.tag, state.sha)
        releases = gh_list(f"repos/{state.repository}/releases")
    found = matching_releases(releases, state.tag)
    if len(found) != 1 or found[0].get("draft") is not False or type(found[0].get("id")) is not int:
        raise ReleaseError(f"expected one public release for {state.tag}, found {len(found)}")
    release, release_id = found[0], found[0]["id"]
    try:
        verify_assets(state.repository, release_id, state.files)
    except AssetMismatchError as exc:
        raise ReleaseError(f"{state.tag} is published with other files. Publish a new version. ({exc})") from exc
    if release.get("prerelease") is not state.prerelease:
        raise ReleaseError(f"conflict on {state.tag}: prerelease is {release.get('prerelease')!r}, expected {state.prerelease!r}")
    public_full = [r for r in releases if r.get("draft") is False and r.get("prerelease") is False]
    want_latest = should_be_latest(state, releases)
    if public_full:
        latest = gh_object(f"repos/{state.repository}/releases/latest")
        if latest.get("prerelease") is not False or latest.get("draft") is not False:
            raise ReleaseError(f"conflict on {state.tag}: latest release {latest.get('id')!r} is not a public full release")
        if (latest.get("id") == release_id) != want_latest:
            raise ReleaseError(
                f"conflict on {state.tag}: latest is {latest.get('tag_name')!r} (id {latest.get('id')!r}), "
                f"expected {'this release' if want_latest else 'another release'}"
            )


def publish(state: ExpectedState, title: str, notes_file: Path) -> None:
    verify_tag(state.repository, state.tag, state.sha)
    releases = gh_list(f"repos/{state.repository}/releases")
    found = matching_releases(releases, state.tag)
    old_draft_id: int | None = None
    if len(found) == 1:
        draft = found[0].get("draft")
        if not isinstance(draft, bool) or type(found[0].get("id")) is not int:
            raise ReleaseError(f"release {found[0].get('id')!r} has invalid draft/id metadata")
        if not draft:
            verify_public_state(state, releases=releases)
            return
        old_draft_id = found[0]["id"]
        current = gh_object(f"repos/{state.repository}/releases/{old_draft_id}")
        if current.get("id") != old_draft_id or current.get("tag_name") != state.tag or not isinstance(current.get("draft"), bool):
            raise ReleaseError(f"draft {old_draft_id} changed unexpectedly before deletion")
        if not current["draft"]:
            verify_public_state(state)
            return
        gh("api", "-X", "DELETE", f"repos/{state.repository}/releases/{old_draft_id}")
    gh(
        "release", "create", state.tag, *(str(p) for p, _, _ in state.files.values()),
        "--repo", state.repository, "--draft", "--verify-tag",
        f"--prerelease={'true' if state.prerelease else 'false'}",
        "--title", title, "--notes-file", str(notes_file),
    )
    found = matching_releases(gh_list(f"repos/{state.repository}/releases"), state.tag)
    if len(found) != 1 or found[0].get("draft") is not True or type(found[0].get("id")) is not int:
        raise ReleaseError(f"created draft for {state.tag} not found")
    draft_id = found[0]["id"]
    if old_draft_id is not None and draft_id == old_draft_id:
        raise ReleaseError(f"deleted draft {old_draft_id} for {state.tag} is still present")
    verify_assets(state.repository, draft_id, state.files)
    # Read again: another version may have become public while this one was uploaded and compared.
    releases = gh_list(f"repos/{state.repository}/releases")
    make_latest = "true" if should_be_latest(state, releases) else "false"
    verify_tag(state.repository, state.tag, state.sha)
    patch_error: GitHubError | None = None
    try:
        gh(
            "api", "-X", "PATCH", f"repos/{state.repository}/releases/{draft_id}",
            "-F", "draft=false", "-F", f"prerelease={'true' if state.prerelease else 'false'}",
            "-f", f"make_latest={make_latest}",
        )
    except GitHubError as exc:
        patch_error = exc
    try:
        verify_public_state(state)
    except ReleaseError as exc:
        raise ReleaseError(f"{exc} (publish call failed: {patch_error})" if patch_error else str(exc)) from exc
    if patch_error is not None:
        print(f"release_assets.py: publish call errored ({patch_error}), but read-back confirmed public state", file=sys.stderr)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    for opt in ("--repository", "--tag", "--version", "--sha", "--title"):
        parser.add_argument(opt, required=True)
    parser.add_argument("--notes-file", type=Path, required=True)
    parser.add_argument("files", nargs="+", type=Path)
    args = parser.parse_args(argv)
    try:
        files: dict[str, tuple[Path, str, int]] = {}
        for path in args.files:
            if path.name in files:
                raise ReleaseError(f"duplicate local file name: {path.name}")
            files[path.name] = (path, *manifest.sha256_file(path))
        state = ExpectedState(
            args.repository, args.tag, args.sha, full_version_key(args.version) is None, files,
        )
        publish(state, args.title, args.notes_file)
    except (ReleaseError, InventoryError, GitHubError, manifest.ManifestError, OSError) as exc:
        print(f"::error::release_assets.py: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
