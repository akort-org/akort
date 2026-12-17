#!/usr/bin/env python3
"""Install the Akort native messaging host manifests and binary for a user.

Consumes the `package-manifest.json` emitted by apps/browser-extension
`npm run package` (dist/packages/package-manifest.json) and the packaged
native-host binary. Dry-run by default; pass --apply to write files/registry keys.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path

PLATFORM_ALIASES = {"linux": "linux", "darwin": "macos", "macos": "macos", "win32": "windows", "windows": "windows"}


def detect_platform() -> str:
    system = platform.system().lower()
    if system not in PLATFORM_ALIASES:
        raise SystemExit(f"unsupported platform: {platform.system()}")
    return PLATFORM_ALIASES[system]


def load_manifest(packages_dir: Path) -> dict:
    manifest_path = packages_dir / "package-manifest.json"
    if not manifest_path.is_file():
        raise SystemExit(f"package manifest missing: {manifest_path}")
    with manifest_path.open("r", encoding="utf-8") as handle:
        return json.load(handle)


def expand_user_path(value: str) -> Path:
    return Path(os.path.expanduser(value))


def install_posix(packages_dir: Path, manifest: dict, platform_name: str, host_binary: Path, apply: bool) -> int:
    native_hosts = manifest["artifacts"]["native_hosts"]
    install_locations = manifest["install_locations"][platform_name]
    destinations: list[tuple[Path, Path]] = []
    for browser, entries in install_locations.items():
        for entry in entries:
            source = packages_dir / native_hosts[f"{platform_name}/{browser}"]["path"]
            destinations.append((source, expand_user_path(entry["path"])))

    install_dir = Path.home() / ".local" / "share" / "akort" / "native-host"
    target_binary = install_dir / host_binary.name
    print(f"native host binary: {host_binary} -> {target_binary}")
    for source, destination in destinations:
        print(f"manifest: {source} -> {destination}")
    if not apply:
        print("dry run (pass --apply to install)")
        return 0

    install_dir.mkdir(parents=True, exist_ok=True)
    if host_binary.resolve() != target_binary.resolve():
        shutil.copy2(host_binary, target_binary)
        os.chmod(target_binary, 0o755)

    for source, destination in destinations:
        data = json.loads(source.read_text(encoding="utf-8"))
        data["path"] = str(target_binary)
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    print("installed native messaging host manifests")
    return 0


def install_windows(packages_dir: Path, manifest: dict, host_binary: Path, apply: bool) -> int:
    native_hosts = manifest["artifacts"]["native_hosts"]
    install_locations = manifest["install_locations"]["windows"]
    install_dir = Path(os.environ.get("LOCALAPPDATA", str(Path.home()))) / "Akort" / "NativeHost"
    target_binary = install_dir / host_binary.name
    print(f"native host binary: {host_binary} -> {target_binary}")
    plans: list[tuple[Path, Path, str]] = []
    for browser, entries in install_locations.items():
        for entry in entries:
            source = packages_dir / native_hosts[f"windows/{browser}"]["path"]
            manifest_path = install_dir / f"{browser}-{source.name}"
            plans.append((source, manifest_path, entry["registry_key"]))
            print(f"registry: {entry['registry_key']} -> {manifest_path}")
    if not apply:
        print("dry run (pass --apply to install)")
        return 0

    install_dir.mkdir(parents=True, exist_ok=True)
    if host_binary.resolve() != target_binary.resolve():
        shutil.copy2(host_binary, target_binary)

    for source, manifest_path, registry_key in plans:
        data = json.loads(source.read_text(encoding="utf-8"))
        data["path"] = str(target_binary)
        manifest_path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        subprocess.run(
            ["reg", "add", registry_key, "/ve", "/t", "REG_SZ", "/d", str(manifest_path), "/f"],
            check=True,
        )
    print("installed native messaging host manifests")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--packages-dir", required=True, help="directory containing package-manifest.json")
    parser.add_argument("--host-binary", help="path to the akort-browser-host binary")
    parser.add_argument("--platform", choices=sorted(set(PLATFORM_ALIASES.values())))
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args(argv)

    platform_name = args.platform or detect_platform()
    packages_dir = Path(args.packages_dir)
    manifest = load_manifest(packages_dir)
    host_binary = Path(args.host_binary) if args.host_binary else None
    if host_binary is None or not host_binary.is_file():
        raise SystemExit("--host-binary must point to an existing akort-browser-host executable")
    if platform_name == "windows":
        return install_windows(packages_dir, manifest, host_binary, args.apply)
    return install_posix(packages_dir, manifest, platform_name, host_binary, args.apply)


if __name__ == "__main__":
    raise SystemExit(main())
