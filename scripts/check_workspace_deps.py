#!/usr/bin/env python3
"""Checks that every workspace crate takes its dependencies from the root [workspace.dependencies].

Exit codes: 0 all entries inherit, 1 violations, 2 broken input or Python older than 3.11.
apps/coordination-server is a workspace of its own and is not checked.
"""

import argparse
import sys
from pathlib import Path
from typing import NamedTuple

try:
    import tomllib
except ImportError:
    print("check_workspace_deps: needs Python 3.11 or newer (tomllib)", file=sys.stderr)
    sys.exit(2)

DEPENDENCY_TABLES = (
    "dependencies",
    "dev-dependencies",
    "dev_dependencies",
    "build-dependencies",
    "build_dependencies",
)
# Cargo silently ignores other keys such as `version` or `path` next to `workspace = true`.
MEMBER_KEYS = {"workspace", "features", "optional", "public", "default-features", "default_features"}
HINT = (
    "Fix: declare the dependency in [workspace.dependencies] of the root Cargo.toml and write "
    "`name = { workspace = true }` in the crate; the crate's own features stay in the crate. "
    "A root `path` must point to a crate listed in [workspace] members."
)


class BrokenInput(Exception):
    pass


class Violation(NamedTuple):
    crate: str
    manifest: Path
    section: str
    dependency: str
    problem: str


def load(manifest):
    try:
        with manifest.open("rb") as file:
            return tomllib.load(file)
    except (OSError, ValueError) as error:
        raise BrokenInput(f"cannot read {manifest}: {error}") from error


def table(parent, key, where):
    value = parent.get(key, {})
    if not isinstance(value, dict):
        raise BrokenInput(f"{where}: {key} is not a table")
    return value


def member_folders(root, workspace):
    """Like Cargo, `exclude` only filters what a glob finds, not a member listed by its path."""
    excluded = [(root / path).resolve() for path in workspace.get("exclude", [])]
    folders = []
    for pattern in workspace.get("members", []):
        if any(character in pattern for character in "*?["):
            found = sorted(path.resolve() for path in root.glob(pattern) if path.is_dir())
            kept = [path for path in found if not any(path.is_relative_to(skip) for skip in excluded)]
        else:
            found = kept = [(root / pattern).resolve()]
        if not found:
            raise BrokenInput(f"workspace member pattern '{pattern}' matches nothing")
        folders += kept
    if not folders:
        raise BrokenInput(f"{root / 'Cargo.toml'} lists no workspace members")
    return list(dict.fromkeys(folders))


def dependency_tables(manifest, path):
    """Yields (section, entries) for the top level and for every target."""
    for name in DEPENDENCY_TABLES:
        yield name, table(manifest, name, path)
    targets = table(manifest, "target", path)
    for target in targets:
        settings = table(targets, target, path)
        for name in DEPENDENCY_TABLES:
            yield f"target.'{target}'.{name}", table(settings, name, path)


def entry_problem(entry):
    if not isinstance(entry, dict) or entry.get("workspace") is not True:
        return "does not use `workspace = true`"
    if extra := sorted(entry.keys() - MEMBER_KEYS):
        return f"sets {', '.join(extra)} next to `workspace = true`"
    return None


def check(root):
    """Returns (violations, number of members, number of dependency entries in them)."""
    root = root.resolve()
    root_path = root / "Cargo.toml"
    root_manifest = load(root_path)
    if "workspace" not in root_manifest:
        raise BrokenInput(f"{root_path} has no [workspace]")
    workspace = table(root_manifest, "workspace", root_path)
    folders = member_folders(root, workspace)
    if "package" in root_manifest and root not in folders:
        folders.insert(0, root)

    violations = []
    for name, entry in table(workspace, "dependencies", root_path).items():
        if isinstance(entry, dict) and "path" in entry and (root / entry["path"]).resolve() not in folders:
            problem = f"path '{entry['path']}' is not a listed workspace member"
            violations.append(Violation("workspace root", root_path, "workspace.dependencies", name, problem))

    entries = 0
    for folder in folders:
        path = folder / "Cargo.toml"
        manifest = load(path)
        crate = table(manifest, "package", path).get("name", folder.name)
        for section, dependencies in dependency_tables(manifest, path):
            for name, entry in dependencies.items():
                entries += 1
                if problem := entry_problem(entry):
                    violations.append(Violation(crate, path, section, name, problem))
    return violations, len(folders), entries


def main(arguments=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    root = parser.parse_args(arguments).root
    try:
        violations, members, entries = check(root)
    except BrokenInput as error:
        print(f"check_workspace_deps: {error}", file=sys.stderr)
        return 2
    for crate, path, section, name, problem in violations:
        print(f"{crate} ({path}): [{section}] {name}: {problem}", file=sys.stderr)
    if violations:
        print(f"check_workspace_deps: {len(violations)} violation(s). {HINT}", file=sys.stderr)
        return 1
    print(f"check_workspace_deps: ok, {members} members, {entries} dependency entries")
    return 0


if __name__ == "__main__":
    sys.exit(main())
