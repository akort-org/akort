#!/usr/bin/env python3
"""Checks that no crate with `doctest = false` holds a doc test, which nothing would ever run.

Exit codes: 0 no such doc test, 1 violations, 2 broken input or Python older than 3.11.
`--packages` prints the crates whose doc tests must run instead, one per line.
"""

import argparse
import os
import re
import sys
from pathlib import Path
from typing import NamedTuple

from check_workspace_deps import BrokenInput, load, member_folders, table

HINT = (
    "Fix: delete `doctest = false` from the [lib] section of the named Cargo.toml, so that the block runs as a doc "
    "test. A block that is no Rust example needs a language, such as ```text."
)
SEPARATE_TARGETS = ("tests", "benches", "examples", "target", "src/bin", "src/main.rs", "build.rs")

# A quick filter with false positives, one pattern for each kind of doc because `re` is fast only with a fixed start.
MAYBE_CODE = (
    re.compile(rb"//[/!][^\n]*(?:```|~~~|[ ]{4}|\t)"),
    re.compile(rb"/\*(?:!|\*(?![*/]))"),
    re.compile(rb"doc(?<![\w.]doc)(?:\s|/\*.*?\*/|//[^\n]*\n)*=(?!=)", re.DOTALL),
)
TOKEN = re.compile(
    r"""(?P<line>//[^\n]*)
    |(?P<block>/\*)
    |(?P<raw>(?<!\w)[bc]?r(?P<hashes>\#*)"(?P<raw_text>.*?)"(?P=hashes))
    |(?P<string>"(?P<text>(?:[^"\\]|\\.)*)")
    |(?P<char>'(?:\\.[^'\n]*|[^\\'\n])')
    |(?P<attribute>\#!?\s*\[)
    |(?P<doc>(?<![\w.])doc(?:\s|/\*.*?\*/|//[^\n]*\n)*=(?!=))
    |(?P<open>\[)
    |(?P<close>\])""",
    re.DOTALL | re.VERBOSE,
)
# TOKEN without what matters only in attributes; it begins with a plain character set, which `re` finds much faster.
TOKEN_OUTSIDE = re.compile(
    r"""[/"'\#](?:
    (?<=/)(?:(?P<line>/[^\n]*)|(?P<block>\*))
    |(?<=r["\#])(?:(?<!\w..)|(?<=[bc]..)(?<!\w...))(?:(?<=")|(?P<hashes>\#*)").*?"(?(hashes)\#(?P=hashes))
    |(?<=")[^"\\]*+(?:\\.[^"\\]*+)*+"
    |(?<=')(?:\\.[^'\n]*|[^\\'\n])'
    |(?<=\#)(?P<attribute>!?\s*\[)
    )""",
    re.DOTALL | re.VERBOSE,
)
BLOCK_EDGE = re.compile(r"/\*|\*/")
INCLUDE_STR = re.compile(r'\s*include_str!\s*[(\[{]\s*"([^"]+)"\s*,?\s*[)\]}]')
MAYBE_PATH = re.compile(rb'#\[[^"\w]*path')
OUTSIDE_FILE = re.compile(r'(?:#\[\s*path\s*=|\binclude!\s*\()\s*"([^"]+)"')
FENCE = re.compile(r"(`{3,}|~{3,})(.*)$")
LIST_MARKER = re.compile(r"([-*+]|\d{1,9}[.)])([ ]+|$)")
ENDS_PARAGRAPH = re.compile(r"#{1,6}(\s|$)|=+\s*$|([-*_])(\s*\2){2,}\s*$|-+\s*$")
PROTO_FENCE = re.compile(r"\s*(?://+|/?\*+)?\s*(?:`{3,}|~{3,})\s*rust\s*$")
ESCAPE = re.compile(r"\\(?:\n\s*|(.))", re.DOTALL)
ESCAPED = {"n": "\n", "t": "\t", "r": "\r"}


class Line(NamedTuple):
    number: int
    text: str


class Violation(NamedTuple):
    crate: str
    manifest: Path
    file: Path
    line: int
    problem: str


def runs_as_test(info):
    """`LangString::parse` of rustdoc 1.99; a plain `ignore` block is never run by rustdoc either."""
    rust = other = custom = ignored = some_targets = False
    for tag in re.sub(r"\{[^}]*\}|\([^)]*\)", " ", info).replace(",", " ").split():
        if tag in ("should_panic", "no_run", "ignore") or tag.startswith("ignore-"):
            ignored |= tag == "ignore"
            some_targets |= tag.startswith("ignore-")
            rust = not other
        elif tag in ("test_harness", "compile_fail", "standalone_crate"):
            rust = rust or not other
        elif tag == "rust":
            rust = True
        elif tag == "custom":
            custom = True
        elif not tag.startswith("edition"):
            other = True
    return not custom and (rust or not other) and (some_targets or not ignored)


def doc_tests(lines):
    """Yields the line number of each code block in this Markdown that rustdoc runs."""
    fence = None
    lists = []
    paragraph = in_code = False
    for number, raw in lines:
        text = raw.expandtabs(4)
        quotes = 0
        while quoted := re.match(r" {0,3}> ?", text):
            text = text[quoted.end() :]
            quotes += 1
        stripped = text.strip()
        indent = len(text) - len(text.lstrip())
        if fence:
            mark, fence_quotes, base = fence
            if quotes >= fence_quotes and (not stripped or indent >= base):
                if len(stripped) >= len(mark) and not stripped.strip(mark[0]):
                    fence = None
                continue
            fence = None
        if not stripped:
            paragraph = False
            continue
        while True:
            while lists and indent < lists[-1] and not paragraph:
                lists.pop()
            base = lists[-1] if lists else 0
            if not paragraph and indent >= base + 4:
                if not in_code:
                    yield number
                in_code = True
                break
            in_code = False
            marker = LIST_MARKER.match(stripped)
            if not marker or ENDS_PARAGRAPH.match(stripped):
                break
            while lists and indent < lists[-1]:
                lists.pop()
            gap = len(marker[2])
            width = len(marker[1]) + (gap if 1 <= gap <= 4 else 1)
            lists.append(indent + width)
            text = " " * (indent + width) + text[indent + width :]
            indent = len(text) - len(text.lstrip())
            stripped = text.strip()
            paragraph = False
            if not stripped:
                break
        if in_code or not stripped:
            continue
        while lists and indent < lists[-1] and FENCE.match(stripped):
            lists.pop()
        opening = FENCE.match(stripped)
        if opening and not (opening[1][0] == "`" and "`" in opening[2]):
            fence = (opening[1], quotes, lists[-1] if lists else 0)
            paragraph = False
            if runs_as_test(opening[2]):
                yield number
            continue
        paragraph = not ENDS_PARAGRAPH.match(stripped)


def unindented(fragments):
    """Joins the doc comments of one item and removes their common indentation, as rustdoc does."""
    mixed = len({sugared for sugared, _ in fragments}) > 1
    lines = [(sugared, line) for sugared, part in fragments for line in part]
    widths = [
        len(line.text) - len(line.text.lstrip()) + (mixed and not sugared)
        for sugared, line in lines
        if line.text.strip()
    ]
    common = min(widths, default=0)
    for sugared, (number, text) in lines:
        cut = common - (mixed and not sugared)
        yield Line(number, text[max(cut, 0) :] if text.strip() else "")


def numbered(text, first):
    return [Line(first + offset, line) for offset, line in enumerate(text.split("\n"))]


def without_stars(lines):
    """Removes the column of `*` that decorates a block comment."""
    rest = [line for line in lines[1:] if line.text.strip()]
    if rest and all(line.text.lstrip().startswith("*") for line in rest):
        return lines[:1] + [Line(number, re.sub(r"^\s*\*", "", text)) for number, text in lines[1:]]
    return lines


def end_of_block(source, start):
    depth = 0
    for edge in BLOCK_EDGE.finditer(source, start):
        depth += 1 if edge[0] == "/*" else -1
        if depth == 0:
            return edge.end()
    return len(source)


def string_value(match):
    if match["raw"] is not None:
        return match["raw_text"]
    return ESCAPE.sub(lambda escape: ESCAPED.get(escape[1], escape[1] or ""), match["text"])


def scan_source(path, source):
    """Yields (file, line, problem) for the doc tests of one Rust file."""
    group, group_kind, attribute_kind = [], None, None
    position, counted, line = 0, 0, 1
    depth = 0

    def flush():
        nonlocal group
        done, group = group, []
        for number in doc_tests(unindented(done)):
            yield path, number, "this doc test never runs"

    while match := (TOKEN if depth else TOKEN_OUTSIDE).search(source, position):
        start, end = match.span()
        between = source[position:start].strip()
        line += source.count("\n", counted, start)
        counted = start
        kind = match.lastgroup
        outside = not depth
        fragment = fragment_kind = None
        if match["line"] is not None:
            comment = match[0]
            if comment.startswith(("///", "//!")) and not comment.startswith("////"):
                fragment = (True, [Line(line, comment[3:].rstrip("\r"))])
                fragment_kind = comment[2]
        elif match["block"] is not None:
            end = end_of_block(source, start)
            comment = source[start:end]
            if comment.startswith("/*!") or (comment.startswith("/**") and comment[3:4] not in ("*", "/")):
                fragment = (True, without_stars(numbered(comment[3:-2], line)))
                fragment_kind = "!" if comment[2] == "!" else "/"
        elif depth and match["doc"] is not None:
            include = INCLUDE_STR.match(source, end)
            value = re.compile(r"\s*").match(source, end).end()
            literal = TOKEN.match(source, value)
            if include:
                end = include.end()
                yield from flush()
                included = path.parent / include[1]
                try:
                    text = included.read_text(encoding="utf-8")
                except (OSError, ValueError) as error:
                    raise BrokenInput(f"cannot read {included}, the docs of {path}:{line}: {error}") from error
                for number in doc_tests(numbered(text, 1)):
                    yield included, number, "this doc test never runs"
            elif literal and (literal["raw"] is not None or literal["string"] is not None):
                end = literal.end()
                fragment = (False, [Line(line, part) for part in string_value(literal).split("\n")])
                fragment_kind = attribute_kind
            else:
                yield path, line, "this check cannot read a doc attribute without a plain string"
        elif kind == "attribute" and not depth:
            depth = 1
            attribute_kind = "!" if "!" in match[0] else "/"
        elif depth and kind in ("open", "attribute"):
            depth += 1
        elif depth and kind == "close":
            depth -= 1
        elif not depth:
            between = between or match[0]
        if group and ((between and outside) or (fragment and fragment_kind != group_kind)):
            yield from flush()
        if fragment:
            group.append(fragment)
            group_kind = fragment_kind
        position = end
    yield from flush()


def source_files(folder):
    """The Rust files of a crate that its library can contain; those of other targets only when it names them."""
    skipped = {str(folder / name) for name in SEPARATE_TARGETS}
    found = []
    for parent, folders, files in os.walk(folder):
        folders[:] = [name for name in folders if os.path.join(parent, name) not in skipped]
        found += [os.path.join(parent, name) for name in folders + files if name.endswith(".rs")]
    queue = [Path(path) for path in sorted(found, key=lambda path: path.split(os.sep)) if path not in skipped]
    seen = set(queue)
    while queue:
        path = queue.pop()
        try:
            content = path.read_bytes()
        except OSError as error:
            raise BrokenInput(f"cannot read {path}: {error}") from error
        yield path, content
        if b"include!" in content or MAYBE_PATH.search(content):
            for named in OUTSIDE_FILE.findall(content.decode("utf-8", "replace")):
                other = (path.parent / named).resolve()
                if other not in seen and other.is_file():
                    seen.add(other)
                    queue.append(other)


def generated_doc_tests(root, folder):
    """prost-build turns only a ```rust block of a .proto comment into a doc test, any other one into text."""
    build = folder / "build.rs"
    if not build.is_file() or b"compile_protos" not in build.read_bytes():
        return
    for path in sorted((root / "proto").rglob("*.proto")):
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            if PROTO_FENCE.match(line):
                yield path, number


def check(root):
    """Returns (violations, crates whose doc tests run, number of crates with `doctest = false`)."""
    root = root.resolve()
    workspace = table(load(root / "Cargo.toml"), "workspace", root / "Cargo.toml")
    folders = member_folders(root, workspace)
    if (root / "src/lib.rs").is_file() and root not in folders:
        folders.insert(0, root)
    violations, enabled, disabled = [], [], 0
    for folder in folders:
        path = folder / "Cargo.toml"
        manifest = load(path)
        crate = table(manifest, "package", path).get("name", folder.name)
        library = table(manifest, "lib", path)
        if "lib" not in manifest and not (folder / "src/lib.rs").is_file():
            continue
        doctest = library.get("doctest", True)
        if not isinstance(doctest, bool):
            raise BrokenInput(f"{path}: lib.doctest is neither true nor false")
        if doctest:
            enabled.append(crate)
            continue
        disabled += 1
        for file, number in generated_doc_tests(root, folder):
            violations.append(Violation(crate, path, file, number, "the doc test generated from this never runs"))
        for file, content in source_files(folder):
            if not any(pattern.search(content) for pattern in MAYBE_CODE):
                continue
            try:
                source = content.decode("utf-8")
            except ValueError as error:
                raise BrokenInput(f"cannot read {file}: {error}") from error
            violations += [Violation(crate, path, *found) for found in scan_source(file, source)]
    return violations, enabled, disabled


def main(arguments=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--packages", action="store_true")
    options = parser.parse_args(arguments)
    try:
        violations, enabled, disabled = check(options.root)
    except BrokenInput as error:
        print(f"check_doc_tests: {error}", file=sys.stderr)
        return 2
    for crate, manifest, file, line, problem in violations:
        print(f"{file}:{line}: {problem}: {crate} sets `doctest = false` in {manifest}", file=sys.stderr)
    if violations:
        print(f"check_doc_tests: {len(violations)} violation(s). {HINT}", file=sys.stderr)
        return 1
    summary = (
        f"check_doc_tests: ok, {disabled} crates without doc tests, doc tests run for: {', '.join(enabled) or 'none'}"
    )
    print(summary, file=sys.stderr if options.packages else sys.stdout)
    if options.packages:
        print("\n".join(enabled))
    return 0


if __name__ == "__main__":
    sys.exit(main())
