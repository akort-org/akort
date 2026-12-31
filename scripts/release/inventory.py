#!/usr/bin/env python3
"""The exact files of an Akort release, used from candidate assembly to promotion."""

from __future__ import annotations

import argparse
import sys
from dataclasses import dataclass
from pathlib import Path

import manifest

SIGNING_MODES = ("required", "off")
UNSIGNED_NOTICE = (
    "macOS binaries are unsigned, and there is no iOS build, because AKORT_APPLE_SIGNING is `off`."
)
SERVER_IMAGES = ("coordination-server", "coordination-portal")
IMAGE_ARCHES = ("amd64", "arm64")
EXTENSION_PACKAGES_DIR = "apps/browser-extension/dist/packages"


class InventoryError(Exception):
    pass


@dataclass(frozen=True)
class ReleaseFile:
    name: str
    artifact: str
    source: str
    on_github: bool = True


def validate_signing_mode(mode: str) -> str:
    if mode not in SIGNING_MODES:
        raise InventoryError(f"AKORT_APPLE_SIGNING must be `required` or `off`, got {mode!r}")
    return mode


def release_files(version: str, apple_signing: str) -> list[ReleaseFile]:
    try:
        manifest.validate_version(version)
    except manifest.ManifestError as exc:
        raise InventoryError(str(exc)) from exc
    validate_signing_mode(apple_signing)

    def same_name(artifact: str, name: str, on_github: bool = True) -> ReleaseFile:
        return ReleaseFile(name, artifact, name, on_github)

    files = [
        same_name(f"native-{target}", f"akort-{version}-{target}.tar.gz")
        for target in manifest.TARGETS
    ]
    for name, source in (
        (f"akort-browser-extension-chrome-mv3-{version}.zip", None),
        (f"akort-browser-extension-firefox-{version}.xpi", None),
        (f"akort-browser-extension-{version}-package-manifest.json", "package-manifest.json"),
    ):
        files.append(
            ReleaseFile(name, "browser-extension", f"{EXTENSION_PACKAGES_DIR}/{source or name}")
        )
    files += [
        same_name(f"oci-{image}-{arch}", f"{image}-{arch}.oci.tar")
        for image in SERVER_IMAGES
        for arch in IMAGE_ARCHES
    ]
    files.append(same_name("mobile-android", f"akort-{version}-android.apk"))
    if apple_signing == "required":
        files.append(same_name("mobile-ios", f"akort-{version}-ios.ipa", on_github=False))
    return files


def release_names(version: str, apple_signing: str) -> set[str]:
    return {file.name for file in release_files(version, apple_signing)}


def require_exact(what: str, expected: set[str], actual: set[str]) -> None:
    missing = sorted(expected - actual)
    unexpected = sorted(actual - expected)
    if missing or unexpected:
        raise InventoryError(f"{what}: inventory mismatch: missing {missing}, unexpected {unexpected}")


def directory_names(directory: Path) -> set[str]:
    if directory.is_symlink() or not directory.is_dir():
        raise InventoryError(f"not a directory: {directory}")
    return {entry.name for entry in directory.iterdir()}


def require_exact_files(what: str, directory: Path, expected: set[str]) -> None:
    require_exact(what, expected, directory_names(directory))
    for name in sorted(expected):
        path = directory / name
        if path.is_symlink() or not path.is_file():
            raise InventoryError(f"{what}: {name} is not a regular file")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    for command, text in (
        ("list", "print every file of the release"),
        ("github", "print the files published on GitHub, which leaves out the .ipa"),
        ("signing-mode", "print the Apple signing mode, or fail when it is not valid"),
        ("notice", "print the notice about unsigned macOS binaries; nothing when they are signed"),
    ):
        command_parser = sub.add_parser(command, help=text)
        command_parser.add_argument("--apple-signing", required=True)
        if command in ("list", "github"):
            command_parser.add_argument("--version", required=True)
    args = parser.parse_args(argv)
    try:
        mode = validate_signing_mode(args.apple_signing)
        if args.command == "signing-mode":
            print(mode)
        elif args.command == "notice":
            if mode == "off":
                print(UNSIGNED_NOTICE)
        else:
            for file in release_files(args.version, mode):
                if args.command == "list" or file.on_github:
                    print(file.name)
    except InventoryError as exc:
        print(f"inventory.py: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
