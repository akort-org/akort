"""Digest records of the browser extension packages, shared by assembly and promotion."""

from __future__ import annotations

import re
from pathlib import Path

import manifest
from inventory import InventoryError


def bundle_names(version: str) -> dict[str, str]:
    return {
        "chrome_mv3_zip": f"akort-browser-extension-chrome-mv3-{version}.zip",
        "firefox_xpi": f"akort-browser-extension-firefox-{version}.xpi",
    }


def changelog(version: str, source_sha: str, artifacts: Path) -> str:
    """The changelog to sign; refuses bundles that differ from the extension's package manifest."""
    path = artifacts / f"akort-browser-extension-{version}-package-manifest.json"
    records = manifest.load_json_object(path, "package-manifest.json").get("artifacts")
    if not isinstance(records, dict):
        raise InventoryError("package-manifest.json has no artifacts object")
    lines = [f"Akort {version} candidate built from {source_sha}"]
    for key, name in bundle_names(version).items():
        digest, size = manifest.sha256_file(artifacts / name)
        record = records.get(key)
        if (
            not isinstance(record, dict)
            or record.get("sha256") != digest
            or record.get("size_bytes") != size
        ):
            raise InventoryError(f"{name} does not match package-manifest.json {key}")
        lines.append(f"{name} sha256={digest}")
    return "\n".join(lines) + "\n"


def verify_signed_changelog(version: str, text: str, artifacts: Path) -> None:
    for name in bundle_names(version).values():
        match = re.search(re.escape(name) + r" sha256=([0-9a-f]{64})", text)
        if not match:
            raise InventoryError(f"signed changelog does not record {name}")
        if match.group(1) != manifest.sha256_file(artifacts / name)[0]:
            raise InventoryError(f"signed changelog digest mismatch for {name}")
