#!/usr/bin/env python3
"""Collect the build artifacts of one run into the exact file set of a release candidate."""

from __future__ import annotations

import argparse
import json
import shutil
import sys
from pathlib import Path

import extension_records
import inventory
import manifest
from inventory import InventoryError

RELEASE_URL = "https://github.com/akort-org/akort/releases/download"


def check_download(files: list[inventory.ReleaseFile], downloaded: Path) -> None:
    """Every artifact folder holds its expected files and nothing else."""
    folders: dict[str, set[str]] = {}
    for file in files:
        folders.setdefault(file.artifact, set()).add(file.source)
    inventory.require_exact("downloaded artifacts", set(folders), inventory.directory_names(downloaded))
    for artifact, sources in folders.items():
        parents = {str(Path(source).parent) for source in sources}
        if len(parents) != 1:
            raise InventoryError(f"{artifact}: release files must share one folder")
        folder = downloaded / artifact / parents.pop()
        names = {Path(source).name for source in sources}
        # The extension artifact also carries native-host manifests in subfolders, which are not released.
        if artifact == "browser-extension":
            files_only = {name for name in inventory.directory_names(folder) if not (folder / name).is_dir()}
            inventory.require_exact(artifact, names, files_only)
        else:
            inventory.require_exact_files(artifact, folder, names)


def assemble(version: str, source_sha: str, apple_signing: str, downloaded: Path, output: Path) -> dict:
    manifest.validate_source_sha(source_sha)
    files = inventory.release_files(version, apple_signing)
    check_download(files, downloaded)
    output.mkdir()
    for file in files:
        source = downloaded / file.artifact / file.source
        if source.stat().st_size == 0:
            raise InventoryError(f"{file.name} is empty")
        shutil.copyfile(source, output / file.name)
    inventory.require_exact_files("assembled artifacts", output, {file.name for file in files})
    return {
        target: {
            "path": str(output / f"akort-{version}-{target}.tar.gz"),
            "url": f"{RELEASE_URL}/v{version}/akort-{version}-{target}.tar.gz",
        }
        for target in manifest.TARGETS
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--apple-signing", required=True)
    parser.add_argument("--downloaded", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--targets-config", type=Path, required=True)
    parser.add_argument("--changelog-file", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        targets = assemble(
            args.version, args.source_sha, args.apple_signing, args.downloaded, args.output
        )
        changelog = extension_records.changelog(args.version, args.source_sha, args.output)
        args.targets_config.write_text(json.dumps(targets), encoding="utf-8")
        args.changelog_file.write_text(changelog, encoding="utf-8")
    except (InventoryError, manifest.ManifestError, OSError) as exc:
        print(f"assemble_candidate.py: {exc}", file=sys.stderr)
        return 1
    print("\n".join(sorted(inventory.directory_names(args.output))))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
