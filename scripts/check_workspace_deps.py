#!/usr/bin/env python3
"""Checks the dependencies of every workspace crate.

They come from the root [workspace.dependencies], and they keep to the layer table below: each crate
names its layer and its exceptions in [package.metadata.akort] of its own Cargo.toml.

Exit codes: 0 all entries pass, 1 violations, 2 broken input or Python older than 3.11.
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


class Layer(NamedTuple):
    job: str
    uses: tuple


# What a layer may use besides itself. A program wires the others together.
LAYERS = {
    0: Layer("program", (1, 2, 3, 4, 5, 6, 7, 8, 9)),
    1: Layer("contracts", ()),
    2: Layer("store", (1,)),
    3: Layer("host tools", (1,)),
    4: Layer("decisions", (1, 2)),
    5: Layer("adapters", (1, 3)),
    6: Layer("engine", (1, 2, 3, 4, 5)),
    7: Layer("doors", (1, 2, 4, 6)),
    8: Layer("client store", (1,)),
    9: Layer("screens", (1, 8)),
}
TONIC_LAYER = 7
TONIC_CRATES = {"akort-rpc", "akort-client-grpc"}
METADATA = "package.metadata.akort"
METADATA_KEYS = {"layer", "layer-exceptions", "tonic-exception"}
LAYER_HINT = (
    f"Layers: remove the dependency the table does not allow, or list it with its reason in [{METADATA}] "
    "of the crate; delete an entry that is no longer needed. CONTRIBUTING.md shows the form."
)


class BrokenInput(Exception):
    pass


class Violation(NamedTuple):
    crate: str
    manifest: Path
    section: str
    dependency: str
    problem: str
    hint: str = HINT


class Member(NamedTuple):
    crate: str
    path: Path
    manifest: dict
    settings: dict

    @property
    def layer(self):
        """`None` if missing or unknown. TOML's `true` and `1.0` equal 1 in Python, so the type counts."""
        layer = self.settings.get("layer")
        return layer if type(layer) is int and layer in LAYERS else None


class Counts(NamedTuple):
    members: int
    entries: int
    edges: int
    exceptions: int
    tonic_exceptions: int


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


def load_member(folder):
    path = folder / "Cargo.toml"
    manifest = load(path)
    package = table(manifest, "package", path)
    settings = table(table(package, "metadata", path), "akort", path)
    return Member(package.get("name", folder.name), path, manifest, settings)


def dependency_tables(manifest, path):
    """Yields (kind, section, entries) for the top level and for every target."""
    for name in DEPENDENCY_TABLES:
        yield name, name, table(manifest, name, path)
    targets = table(manifest, "target", path)
    for target in targets:
        settings = table(targets, target, path)
        for name in DEPENDENCY_TABLES:
            yield name, f"target.'{target}'.{name}", table(settings, name, path)


def normal_dependencies(member):
    """Yields (section, name); build and test dependencies are free of the layer rules."""
    for kind, section, dependencies in dependency_tables(member.manifest, member.path):
        if kind == "dependencies":
            yield from ((section, name) for name in dependencies)


def entry_problem(entry):
    if not isinstance(entry, dict) or entry.get("workspace") is not True:
        return "does not use `workspace = true`"
    if extra := sorted(entry.keys() - MEMBER_KEYS):
        return f"sets {', '.join(extra)} next to `workspace = true`"
    return None


def layer_problems(member, internal, tonic):
    """Yields (section, name, problem). `internal` has the layer of each workspace crate, `tonic` the names of tonic."""
    settings, layer = member.settings, member.layer
    for key in sorted(settings.keys() - METADATA_KEYS):
        yield METADATA, key, "is not a known key"
    exceptions = table(settings, "layer-exceptions", member.path)
    reasons = [(f"{METADATA}.layer-exceptions", name, reason) for name, reason in exceptions.items()]
    if "tonic-exception" in settings:
        reasons.append((METADATA, "tonic-exception", settings["tonic-exception"]))
    for section, name, reason in reasons:
        if not isinstance(reason, str) or not reason.strip():
            yield section, name, "states no reason"
    if layer is None:
        problem = f"is {settings['layer']!r}, not a number of the layer table" if "layer" in settings else "is missing"
        yield METADATA, "layer", problem
        return

    may_not = f"layer {layer} ({LAYERS[layer].job}) may not use"
    needed, tonic_needed = set(), False
    for section, name in normal_dependencies(member):
        if name in internal:
            other = internal[name]
            if other == layer or other in LAYERS[layer].uses:
                continue
            needed.add(name)
            # A dependency without a layer is reported in its own crate.
            if other is not None and name not in exceptions:
                yield section, name, f"{may_not} layer {other} ({LAYERS[other].job})"
        elif name in tonic and layer != TONIC_LAYER and member.crate not in TONIC_CRATES:
            tonic_needed = True
            if "tonic-exception" not in settings:
                yield section, name, f"{may_not} tonic"
    for name in exceptions:
        if name not in needed:
            yield f"{METADATA}.layer-exceptions", name, "is listed, but the crate has no such forbidden dependency"
    if "tonic-exception" in settings and not tonic_needed:
        yield METADATA, "tonic-exception", "is listed, but the crate does not use tonic or may use it"


def check(root):
    """Returns (violations, counts)."""
    root = root.resolve()
    root_path = root / "Cargo.toml"
    root_manifest = load(root_path)
    if "workspace" not in root_manifest:
        raise BrokenInput(f"{root_path} has no [workspace]")
    workspace = table(root_manifest, "workspace", root_path)
    folders = member_folders(root, workspace)
    if "package" in root_manifest and root not in folders:
        folders.insert(0, root)

    members = {folder: load_member(folder) for folder in folders}
    violations = []
    internal, tonic = {}, set()
    for name, entry in table(workspace, "dependencies", root_path).items():
        if isinstance(entry, dict) and "path" in entry:
            member = members.get((root / entry["path"]).resolve())
            internal[name] = member.layer if member else None
            if not member:
                problem = f"path '{entry['path']}' is not a listed workspace member"
                violations.append(Violation("workspace root", root_path, "workspace.dependencies", name, problem))
        elif (entry.get("package", name) if isinstance(entry, dict) else name) == "tonic":
            tonic.add(name)

    entries = 0
    for member in members.values():
        for _, section, dependencies in dependency_tables(member.manifest, member.path):
            for name, entry in dependencies.items():
                entries += 1
                if problem := entry_problem(entry):
                    violations.append(Violation(member.crate, member.path, section, name, problem))
    for member in members.values():
        for section, name, problem in layer_problems(member, internal, tonic):
            violations.append(Violation(member.crate, member.path, section, name, problem, LAYER_HINT))
    counts = Counts(
        members=len(members),
        entries=entries,
        edges=sum(name in internal for member in members.values() for _, name in normal_dependencies(member)),
        exceptions=sum(len(member.settings.get("layer-exceptions", {})) for member in members.values()),
        tonic_exceptions=sum("tonic-exception" in member.settings for member in members.values()),
    )
    return violations, counts


def main(arguments=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    root = parser.parse_args(arguments).root
    try:
        violations, counts = check(root)
    except BrokenInput as error:
        print(f"check_workspace_deps: {error}", file=sys.stderr)
        return 2
    for crate, path, section, name, problem, _ in violations:
        print(f"{crate} ({path}): [{section}] {name}: {problem}", file=sys.stderr)
    if violations:
        hints = " ".join(dict.fromkeys(violation.hint for violation in violations))
        print(f"check_workspace_deps: {len(violations)} violation(s). {hints}", file=sys.stderr)
        return 1
    print(
        f"check_workspace_deps: ok, {counts.members} members, {counts.entries} dependency entries, "
        f"{counts.edges} edges, {counts.exceptions} exceptions, {counts.tonic_exceptions} tonic exceptions"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
