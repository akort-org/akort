"""Legacy .akd compatibility staging, top-level `use` rewriting, and bounded no-follow I/O."""

from __future__ import annotations

import errno
import os
import posixpath
import re
import stat
import time
from collections import deque
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

LEGACY_STAGE_SKIP_DIRS = frozenset(
    {".git", "target", "node_modules", "__pycache__", ".parity-out"}
)
LEGACY_STAGE_COPY_NAMES = frozenset({"akdesign.toml"})
LEGACY_STAGE_COPY_SUFFIXES = frozenset(
    {
        ".akdesign",
        ".json",
        ".png",
        ".jpg",
        ".jpeg",
        ".webp",
        ".svg",
        ".ttf",
        ".otf",
        ".woff",
        ".woff2",
    }
)
LEGACY_STAGE_MAX_FILES = 512
LEGACY_STAGE_MAX_BYTES = 32 * 1024 * 1024
_READ_CHUNK_BYTES = 64 * 1024
_MAX_WALK_DEPTH = 32
_DESIGN_SECTION_DIRS = frozenset({"tokens", "themes", "components", "screens", "pages"})
_AKD_REF_RE = re.compile(r"\.akd(?![A-Za-z0-9_])", re.IGNORECASE)
_SIMPLE_ESCAPES = {
    '"': '"',
    "\\": "\\",
    "/": "/",
    "b": "\b",
    "f": "\f",
    "n": "\n",
    "r": "\r",
    "t": "\t",
    "0": "\0",
}
_ENCODE_ESCAPES = {
    "\\": "\\\\",
    '"': '\\"',
    "\b": "\\b",
    "\f": "\\f",
    "\n": "\\n",
    "\r": "\\r",
    "\t": "\\t",
    "\0": "\\0",
}


class AkdStageError(RuntimeError):
    """Raised when bounded no-follow staging or legacy .akd compatibility fails."""


@dataclass(frozen=True)
class UseImport:
    module_path: str
    path_start: int
    path_end: int
    has_alias: bool


class _StageBudget:
    def __init__(
        self,
        *,
        deadline: float,
        max_files: int = LEGACY_STAGE_MAX_FILES,
        max_bytes: int = LEGACY_STAGE_MAX_BYTES,
    ) -> None:
        self.deadline = deadline
        self.max_files = max_files
        self.max_bytes = max_bytes
        self.files = 0
        self.read_bytes = 0
        self.written_bytes = 0

    def check_deadline(self) -> None:
        if time.monotonic() >= self.deadline:
            raise AkdStageError("legacy .akd staging timed out")

    def add_file(self) -> None:
        self.files += 1
        if self.files > self.max_files:
            raise AkdStageError(
                f"legacy .akd staging exceeded safety limits "
                f"(files={self.files}/{self.max_files}, bytes={max(self.read_bytes, self.written_bytes)}/{self.max_bytes})"
            )

    def add_read(self, count: int) -> None:
        self.read_bytes += count
        if self.read_bytes > self.max_bytes:
            raise AkdStageError(
                f"legacy .akd staging exceeded safety limits "
                f"(files={self.files}/{self.max_files}, read_bytes={self.read_bytes}/{self.max_bytes})"
            )

    def add_write(self, count: int) -> None:
        self.written_bytes += count
        if self.written_bytes > self.max_bytes:
            raise AkdStageError(
                f"legacy .akd staging exceeded safety limits "
                f"(files={self.files}/{self.max_files}, written_bytes={self.written_bytes}/{self.max_bytes})"
            )


def _ensure_unix_dir_fd_support() -> tuple[int, int]:
    if not (
        hasattr(os, "O_NOFOLLOW")
        and hasattr(os, "O_DIRECTORY")
        and os.open in os.supports_dir_fd
        and os.lstat in os.supports_dir_fd
    ):
        raise AkdStageError("descriptor-relative no-follow staging requires Unix dir_fd support")
    cloexec = getattr(os, "O_CLOEXEC", 0)
    nonblock = getattr(os, "O_NONBLOCK", 0)
    dir_flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | cloexec
    file_flags = os.O_RDONLY | os.O_NOFOLLOW | cloexec | nonblock
    return dir_flags, file_flags


def _validate_rel_posix(rel_posix: str) -> tuple[str, ...] | None:
    if not rel_posix or "\0" in rel_posix or "\\" in rel_posix or rel_posix.startswith("/"):
        return None
    parts = rel_posix.split("/")
    for seg in parts:
        if seg in ("", ".", "..") or ":" in seg:
            return None
    return tuple(parts)


def _open_root_dir_nofollow(resolved_root: Path) -> int:
    dir_flags, _ = _ensure_unix_dir_fd_support()
    if not resolved_root.is_absolute():
        raise AkdStageError("staging root must be absolute")
    raw_parts = resolved_root.parts
    if not raw_parts or raw_parts[0] != os.sep:
        raise AkdStageError("staging root must start at filesystem root")
    fd = os.open(os.sep, dir_flags)
    try:
        for seg in raw_parts[1:]:
            if seg in ("", ".", ".."):
                raise AkdStageError("staging root is not normalized")
            next_fd = os.open(seg, dir_flags, dir_fd=fd)
            os.close(fd)
            fd = next_fd
        st_fd = os.fstat(fd)
        st_path = os.lstat(resolved_root)
        if not stat.S_ISDIR(st_fd.st_mode) or stat.S_ISLNK(st_path.st_mode):
            raise AkdStageError("staging root is not a regular directory")
        if (st_fd.st_dev, st_fd.st_ino) != (st_path.st_dev, st_path.st_ino):
            raise AkdStageError("staging root identity changed while opening")
        return fd
    except AkdStageError:
        os.close(fd)
        raise
    except OSError as exc:
        os.close(fd)
        raise AkdStageError(f"failed to open staging root: {exc.strerror or exc}") from exc


def _open_parent_dir_fd(root_fd: int, parent_segs: Sequence[str], dir_flags: int) -> int | None:
    cur_fd = os.dup(root_fd)
    try:
        for seg in parent_segs:
            next_fd = os.open(seg, dir_flags, dir_fd=cur_fd)
            os.close(cur_fd)
            cur_fd = next_fd
        return cur_fd
    except OSError:
        os.close(cur_fd)
        return None


def _read_fd_bounded(fd: int, budget: _StageBudget) -> bytes:
    st = os.fstat(fd)
    if not stat.S_ISREG(st.st_mode):
        raise AkdStageError("staged input must be a regular file")
    rem = budget.max_bytes - budget.read_bytes
    if st.st_size < 0 or st.st_size > rem:
        raise AkdStageError(
            f"legacy .akd staging exceeded safety limits "
            f"(files={budget.files}/{budget.max_files}, bytes={budget.read_bytes + max(st.st_size, 0)}/{budget.max_bytes})"
        )
    chunks: list[bytes] = []
    while True:
        budget.check_deadline()
        read_len = min(_READ_CHUNK_BYTES, max(1, (budget.max_bytes - budget.read_bytes) + 1))
        chunk = os.read(fd, read_len)
        if not chunk:
            break
        budget.add_read(len(chunk))
        chunks.append(chunk)
    return b"".join(chunks)


def _read_rel_file_bounded(
    root_fd: int,
    rel_posix: str,
    budget: _StageBudget,
    *,
    required: bool = False,
) -> bytes | None:
    budget.check_deadline()
    segs = _validate_rel_posix(rel_posix)
    if segs is None:
        if required:
            raise AkdStageError(f"invalid relative path for staging: {rel_posix}")
        return None
    dir_flags, file_flags = _ensure_unix_dir_fd_support()
    parent_fd = _open_parent_dir_fd(root_fd, segs[:-1], dir_flags)
    if parent_fd is None:
        if required:
            raise AkdStageError(f"file not accessible for staging: {rel_posix}")
        return None
    file_fd: int | None = None
    try:
        try:
            file_fd = os.open(segs[-1], file_flags, dir_fd=parent_fd)
        except OSError as exc:
            if not required and exc.errno in (
                errno.ENOENT,
                errno.ELOOP,
                errno.ENOTDIR,
                errno.EISDIR,
            ):
                return None
            raise AkdStageError(f"failed to open staged input {rel_posix}: {exc.strerror or exc}") from exc
        st = os.fstat(file_fd)
        if not stat.S_ISREG(st.st_mode):
            if required:
                raise AkdStageError(f"staged input is not a regular file: {rel_posix}")
            return None
        return _read_fd_bounded(file_fd, budget)
    finally:
        if file_fd is not None:
            os.close(file_fd)
        os.close(parent_fd)


def _write_all_fd(fd: int, data: bytes, budget: _StageBudget) -> None:
    budget.add_write(len(data))
    view = memoryview(data)
    offset = 0
    total = len(data)
    while offset < total:
        budget.check_deadline()
        end = min(offset + _READ_CHUNK_BYTES, total)
        written = os.write(fd, view[offset:end])
        if written <= 0:
            raise AkdStageError("short write while staging workspace")
        offset += written


def _ensure_stage_parent_dirs(stage_dir: Path, rel_posix: str) -> tuple[int, str]:
    segs = _validate_rel_posix(rel_posix)
    if segs is None:
        raise AkdStageError(f"invalid staging destination path: {rel_posix}")
    dir_flags, _ = _ensure_unix_dir_fd_support()
    cur_fd = os.open(stage_dir, dir_flags)
    try:
        for seg in segs[:-1]:
            try:
                os.mkdir(seg, 0o700, dir_fd=cur_fd)
            except FileExistsError:
                pass
            next_fd = os.open(seg, dir_flags, dir_fd=cur_fd)
            os.close(cur_fd)
            cur_fd = next_fd
        return cur_fd, segs[-1]
    except AkdStageError:
        os.close(cur_fd)
        raise
    except OSError as exc:
        os.close(cur_fd)
        raise AkdStageError(f"failed to create staging directory for {rel_posix}: {exc.strerror or exc}") from exc


def _create_exclusive_file(
    stage_dir: Path,
    rel_posix: str,
    data: bytes | None,
    budget: _StageBudget,
) -> None:
    cloexec = getattr(os, "O_CLOEXEC", 0)
    parent_fd, leaf = _ensure_stage_parent_dirs(stage_dir, rel_posix)
    try:
        fd = os.open(leaf, os.O_WRONLY | os.O_CREAT | os.O_EXCL | cloexec, 0o600, dir_fd=parent_fd)
        try:
            if data is not None:
                _write_all_fd(fd, data, budget)
        finally:
            os.close(fd)
    finally:
        os.close(parent_fd)


def _write_reserved_file(stage_dir: Path, rel_posix: str, data: bytes, budget: _StageBudget) -> None:
    cloexec = getattr(os, "O_CLOEXEC", 0)
    parent_fd, leaf = _ensure_stage_parent_dirs(stage_dir, rel_posix)
    try:
        fd = os.open(leaf, os.O_WRONLY | os.O_NOFOLLOW | os.O_TRUNC | cloexec, dir_fd=parent_fd)
        try:
            st = os.fstat(fd)
            if not stat.S_ISREG(st.st_mode):
                raise AkdStageError(f"reserved staging path is not a regular file: {rel_posix}")
            _write_all_fd(fd, data, budget)
        finally:
            os.close(fd)
    finally:
        os.close(parent_fd)


def _reserve_akdesign_alias(
    stage_dir: Path,
    rel_posix: str,
    occupied_lower: set[str],
    budget: _StageBudget,
) -> str:
    pure = PurePosixPath(rel_posix)
    parent = pure.parent
    stem = pure.stem
    idx = 0
    while True:
        budget.check_deadline()
        name = f"{stem}.akdesign" if idx == 0 else f"{stem}-akd-compat-{idx}.akdesign"
        candidate = (parent / name).as_posix() if parent != PurePosixPath(".") else name
        idx += 1
        key = candidate.lower()
        if key in occupied_lower:
            continue
        try:
            _create_exclusive_file(stage_dir, candidate, None, budget)
        except (FileExistsError, IsADirectoryError):
            occupied_lower.add(key)
            continue
        except OSError as exc:
            if exc.errno in (errno.EEXIST, errno.EISDIR):
                occupied_lower.add(key)
                continue
            raise AkdStageError(f"failed to reserve alias for {rel_posix}: {exc.strerror or exc}") from exc
        occupied_lower.add(key)
        return candidate


def _is_ident_char(ch: str) -> bool:
    return ch.isascii() and (ch.isalnum() or ch in ("_", "-", "."))


def _skip_ws_and_comments(text: str, pos: int) -> int:
    length = len(text)
    while pos < length:
        ch = text[pos]
        if ch.isspace():
            pos += 1
            continue
        if ch == "/" and pos + 1 < length:
            nxt = text[pos + 1]
            if nxt == "/":
                pos += 2
                nl = text.find("\n", pos)
                pos = length if nl == -1 else nl + 1
                continue
            if nxt == "*":
                pos += 2
                end = text.find("*/", pos)
                pos = length if end == -1 else end + 2
                continue
        break
    return pos


def _scan_string_literal(text: str, pos: int) -> tuple[str, int] | None:
    length = len(text)
    if pos >= length or text[pos] != '"':
        return None
    i = pos + 1
    out: list[str] = []
    while i < length:
        ch = text[i]
        if ch == '"':
            return "".join(out), i + 1
        if ch == "\\":
            if i + 1 >= length:
                return None
            esc = text[i + 1]
            if esc in _SIMPLE_ESCAPES:
                out.append(_SIMPLE_ESCAPES[esc])
                i += 2
            elif esc == "x" and i + 4 <= length:
                try:
                    out.append(chr(int(text[i + 2 : i + 4], 16)))
                except ValueError:
                    return None
                i += 4
            elif esc == "u" and i + 2 < length:
                if text[i + 2] == "{":
                    close = text.find("}", i + 3)
                    if close == -1:
                        return None
                    try:
                        code = int(text[i + 3 : close], 16)
                        out.append(chr(code))
                    except ValueError:
                        return None
                    i = close + 1
                elif i + 6 <= length:
                    try:
                        code = int(text[i + 2 : i + 6], 16)
                        out.append(chr(code))
                    except ValueError:
                        return None
                    i += 6
                else:
                    return None
            else:
                out.append(esc)
                i += 2
            continue
        out.append(ch)
        i += 1
    return None


def _escape_dsl_string(value: str) -> str:
    return "".join(_ENCODE_ESCAPES.get(ch, ch) for ch in value)


def _derive_alias_stem(module_path: str) -> str:
    base = module_path.rsplit("/", 1)[-1]
    for ext in (".akdesign", ".akd"):
        if base.lower().endswith(ext):
            stem = base[: -len(ext)]
            return stem or "mod"
    return base or "mod"


def scan_use_imports(text: str, *, deadline: float | None = None) -> list[UseImport]:
    imports: list[UseImport] = []
    pos = 0
    length = len(text)
    brace_depth = 0
    step = 0
    while pos < length:
        if deadline is not None and (step & 1023) == 0 and time.monotonic() >= deadline:
            raise AkdStageError("legacy .akd staging timed out")
        step += 1
        pos = _skip_ws_and_comments(text, pos)
        if pos >= length:
            break
        ch = text[pos]
        if ch == "{":
            brace_depth += 1
            pos += 1
            continue
        if ch == "}":
            if brace_depth > 0:
                brace_depth -= 1
            pos += 1
            continue
        if ch == '"':
            scanned = _scan_string_literal(text, pos)
            if scanned is None:
                break
            _, pos = scanned
            continue
        if _is_ident_char(ch):
            start = pos
            while pos < length and _is_ident_char(text[pos]):
                pos += 1
            if brace_depth == 0 and text[start:pos] == "use":
                after_kw = _skip_ws_and_comments(text, pos)
                scanned = _scan_string_literal(text, after_kw)
                if scanned is None:
                    continue
                mod_path, str_end = scanned
                after_str = _skip_ws_and_comments(text, str_end)
                has_alias = False
                next_pos = str_end
                if after_str < length and _is_ident_char(text[after_str]):
                    as_end = after_str
                    while as_end < length and _is_ident_char(text[as_end]):
                        as_end += 1
                    if text[after_str:as_end] == "as":
                        after_as = _skip_ws_and_comments(text, as_end)
                        if after_as < length and text[after_as] == '"':
                            alias_scan = _scan_string_literal(text, after_as)
                            if alias_scan is not None:
                                has_alias = True
                                next_pos = alias_scan[1]
                        elif after_as < length and _is_ident_char(text[after_as]):
                            ident_end = after_as
                            while ident_end < length and _is_ident_char(text[ident_end]):
                                ident_end += 1
                            has_alias = True
                            next_pos = ident_end
                imports.append(
                    UseImport(
                        module_path=mod_path,
                        path_start=after_kw,
                        path_end=str_end,
                        has_alias=has_alias,
                    )
                )
                pos = next_pos
            continue
        pos += 1
    return imports


def _normalize_candidate(path: str) -> str | None:
    if not path or "\\" in path or "\0" in path or path.startswith("/"):
        return None
    norm = posixpath.normpath(path)
    if norm in ("", ".", "..") or norm.startswith("../"):
        return None
    if _validate_rel_posix(norm) is None:
        return None
    return norm


def _resolve_import_candidates(
    raw_path: str,
    orig_rel: str,
) -> list[tuple[str, str]]:
    """Return ordered `(resolved_rel_posix, rewrite_mode)` pairs."""
    if raw_path.startswith("../"):
        orig_dir = posixpath.dirname(orig_rel)
        joined = posixpath.join(orig_dir, raw_path) if orig_dir else raw_path
        norm = _normalize_candidate(joined)
        return [(norm, "rel")] if norm is not None else []
    norm = _normalize_candidate(raw_path)
    return [(norm, "root")] if norm is not None else []


def _format_rewritten_path(target_rel: str, orig_rel: str, mode: str) -> str:
    if mode == "rel":
        orig_dir = posixpath.dirname(orig_rel) or "."
        return posixpath.relpath(target_rel, start=orig_dir)
    return target_rel


def rewrite_use_imports(
    text: str,
    orig_rel: str,
    aliases: Mapping[str, str],
    *,
    deadline: float | None = None,
) -> tuple[str, bool]:
    imports = scan_use_imports(text, deadline=deadline)
    if not imports:
        return text, False
    edits: list[tuple[int, int, str]] = []
    for imp in imports:
        if deadline is not None and time.monotonic() >= deadline:
            raise AkdStageError("legacy .akd staging timed out")
        for resolved, mode in _resolve_import_candidates(imp.module_path, orig_rel):
            mapped = aliases.get(resolved)
            if mapped is None:
                continue
            new_path = _format_rewritten_path(mapped, orig_rel, mode)
            replacement = f'"{_escape_dsl_string(new_path)}"'
            orig_stem = _derive_alias_stem(imp.module_path)
            new_stem = _derive_alias_stem(new_path)
            if not imp.has_alias and orig_stem != new_stem:
                replacement = f'{replacement} as "{_escape_dsl_string(orig_stem)}"'
            edits.append((imp.path_start, imp.path_end, replacement))
            break
    if not edits:
        return text, False
    parts: list[str] = []
    cursor = 0
    for start, end, replacement in edits:
        if deadline is not None and time.monotonic() >= deadline:
            raise AkdStageError("legacy .akd staging timed out")
        parts.append(text[cursor:start])
        parts.append(replacement)
        cursor = end
    parts.append(text[cursor:])
    updated = "".join(parts)
    return updated, updated != text


def _should_stage_name(name: str) -> bool:
    lower = name.lower()
    if lower in LEGACY_STAGE_COPY_NAMES or lower.endswith(".akd"):
        return True
    _, ext = posixpath.splitext(lower)
    return ext in LEGACY_STAGE_COPY_SUFFIXES


def _discover_stage_paths(
    root_fd: int,
    explicit_rels: Sequence[str],
    budget: _StageBudget,
) -> tuple[list[str], list[str]]:
    """Return `(walk_dirs, manifest_rels)` ordered deterministically."""
    base_set: set[str] = set()
    manifest_rels: list[str] = []
    manifest_seen: set[str] = set()
    dir_flags, _ = _ensure_unix_dir_fd_support()

    def _has_regular(rel: str) -> bool:
        segs = _validate_rel_posix(rel)
        if segs is None:
            return False
        pfd = _open_parent_dir_fd(root_fd, segs[:-1], dir_flags)
        if pfd is None:
            return False
        try:
            st = os.lstat(segs[-1], dir_fd=pfd)
            return stat.S_ISREG(st.st_mode)
        except OSError:
            return False
        finally:
            os.close(pfd)

    def _is_dir(rel: str) -> bool:
        if not rel:
            return True
        segs = _validate_rel_posix(rel)
        if segs is None:
            return False
        pfd = _open_parent_dir_fd(root_fd, segs, dir_flags)
        if pfd is None:
            return False
        os.close(pfd)
        return True

    def _note_manifest(base: str) -> None:
        mrel = f"{base}/akdesign.toml" if base else "akdesign.toml"
        if mrel not in manifest_seen and _has_regular(mrel):
            manifest_seen.add(mrel)
            manifest_rels.append(mrel)
            base_set.add(base)

    _note_manifest("")
    for rel in explicit_rels:
        budget.check_deadline()
        cur = PurePosixPath(rel).parent
        while True:
            base = "" if cur == PurePosixPath(".") else cur.as_posix()
            _note_manifest(base)
            if cur.name in _DESIGN_SECTION_DIRS:
                parent_str = "" if cur.parent == PurePosixPath(".") else cur.parent.as_posix()
                base_set.add(parent_str)
            if cur == PurePosixPath("."):
                break
            cur = cur.parent

    if not base_set:
        base_set.add("")
    stage_bases = sorted(base_set, key=lambda b: (-len(b), b))
    if "" not in stage_bases:
        stage_bases.append("")

    walk_dirs: list[str] = []
    walk_seen: set[str] = set()

    def _add_walk(rel_dir: str) -> None:
        if rel_dir in walk_seen or not _is_dir(rel_dir):
            return
        walk_seen.add(rel_dir)
        walk_dirs.append(rel_dir)

    for base in stage_bases:
        if base and f"{base}/akdesign.toml" in manifest_seen:
            _add_walk(base)
            continue
        for sec in sorted(_DESIGN_SECTION_DIRS):
            _add_walk(f"{base}/{sec}" if base else sec)
    for rel in explicit_rels:
        parent = posixpath.dirname(rel)
        if parent:
            _add_walk(parent)
    return walk_dirs, manifest_rels


def _error_references_akd(text: str) -> bool:
    return bool(_AKD_REF_RE.search(text))


def needs_akd_compat(
    resolved_root: Path,
    source_rel: str,
    theme_rel: str | None,
    error_text: str,
    *,
    deadline: float,
) -> bool:
    if source_rel.lower().endswith(".akd"):
        return True
    if theme_rel is not None and theme_rel.lower().endswith(".akd"):
        return True
    if _error_references_akd(error_text):
        return True
    explicit_rels = [source_rel] + ([theme_rel] if theme_rel is not None else [])
    budget = _StageBudget(deadline=deadline)
    root_fd = _open_root_dir_nofollow(resolved_root)
    try:
        visited: set[str] = set()
        queue = deque(explicit_rels)
        while queue:
            budget.check_deadline()
            rel = queue.popleft()
            if rel in visited:
                continue
            visited.add(rel)
            if rel.lower().endswith(".akd"):
                return True
            if not rel.lower().endswith(".akdesign"):
                continue
            raw = _read_rel_file_bounded(root_fd, rel, budget, required=False)
            if raw is None:
                continue
            try:
                text = raw.decode("utf-8")
            except UnicodeDecodeError:
                continue
            for imp in scan_use_imports(text, deadline=deadline):
                if imp.module_path.lower().endswith(".akd"):
                    return True
                for resolved, _ in _resolve_import_candidates(imp.module_path, rel):
                    if resolved.lower().endswith(".akd"):
                        return True
                    if resolved.lower().endswith(".akdesign") and resolved not in visited:
                        queue.append(resolved)
                        break
        return False
    finally:
        os.close(root_fd)


def stage_single_file_bounded(
    resolved_root: Path,
    rel_posix: str,
    stage_dir: Path,
    *,
    deadline: float,
    max_bytes: int = LEGACY_STAGE_MAX_BYTES,
    allocate_alias: bool = False,
) -> str:
    budget = _StageBudget(deadline=deadline, max_files=1, max_bytes=max_bytes)
    root_fd = _open_root_dir_nofollow(resolved_root)
    try:
        budget.add_file()
        data = _read_rel_file_bounded(root_fd, rel_posix, budget, required=True)
        assert data is not None
    finally:
        os.close(root_fd)
    if allocate_alias:
        occupied_lower: set[str] = set()
        dest_rel = _reserve_akdesign_alias(stage_dir, rel_posix, occupied_lower, budget)
        _write_reserved_file(stage_dir, dest_rel, data, budget)
        return dest_rel
    _create_exclusive_file(stage_dir, rel_posix, data, budget)
    return rel_posix


def stage_legacy_akd_workspace(
    resolved_root: Path,
    stage_dir: Path,
    rel_source: str,
    theme_rel: str | None,
    *,
    deadline: float,
    max_files: int = LEGACY_STAGE_MAX_FILES,
    max_bytes: int = LEGACY_STAGE_MAX_BYTES,
) -> tuple[str, str | None]:
    explicit_rels = [rel_source] + ([theme_rel] if theme_rel is not None else [])
    budget = _StageBudget(deadline=deadline, max_files=max_files, max_bytes=max_bytes)
    root_fd = _open_root_dir_nofollow(resolved_root)
    dir_flags, file_flags = _ensure_unix_dir_fd_support()
    files: dict[str, bytes] = {}
    parse_queue: deque[str] = deque()
    parsed_seen: set[str] = set()

    def _record_bytes(rel_posix: str, data: bytes) -> None:
        if rel_posix in files:
            return
        budget.add_file()
        files[rel_posix] = data
        lower = rel_posix.lower()
        if lower.endswith(".akd") or lower.endswith(".akdesign"):
            parse_queue.append(rel_posix)

    def _record_rel(rel_posix: str, *, required: bool = False) -> bool:
        if rel_posix in files:
            return True
        data = _read_rel_file_bounded(root_fd, rel_posix, budget, required=required)
        if data is None:
            return False
        _record_bytes(rel_posix, data)
        return True

    def _walk_dir_rel(rel_dir: str, visited_inodes: set[tuple[int, int]]) -> None:
        budget.check_deadline()
        segs = () if not rel_dir else _validate_rel_posix(rel_dir)
        if segs is None:
            return
        start_fd = _open_parent_dir_fd(root_fd, segs, dir_flags)
        if start_fd is None:
            return
        stack: list[tuple[int, str, int]] = [(start_fd, rel_dir, 0)]
        try:
            while stack:
                cur_fd, prefix, depth = stack.pop()
                try:
                    budget.check_deadline()
                    st_dir = os.fstat(cur_fd)
                    dir_key = (st_dir.st_dev, st_dir.st_ino)
                    if dir_key in visited_inodes:
                        continue
                    visited_inodes.add(dir_key)
                    for name in sorted(os.listdir(cur_fd)):
                        budget.check_deadline()
                        if name in (".", ".."):
                            continue
                        try:
                            st = os.lstat(name, dir_fd=cur_fd)
                        except OSError:
                            continue
                        child_rel = f"{prefix}/{name}" if prefix else name
                        if stat.S_ISDIR(st.st_mode):
                            if name in LEGACY_STAGE_SKIP_DIRS or depth + 1 >= _MAX_WALK_DEPTH:
                                continue
                            try:
                                child_fd = os.open(name, dir_flags, dir_fd=cur_fd)
                            except OSError:
                                continue
                            stack.append((child_fd, child_rel, depth + 1))
                        elif stat.S_ISREG(st.st_mode) and _should_stage_name(name):
                            if child_rel in files:
                                continue
                            try:
                                ffd = os.open(name, file_flags, dir_fd=cur_fd)
                            except OSError:
                                continue
                            try:
                                data = _read_fd_bounded(ffd, budget)
                            finally:
                                os.close(ffd)
                            _record_bytes(child_rel, data)
                finally:
                    os.close(cur_fd)
        finally:
            while stack:
                leftover_fd, _, _ = stack.pop()
                os.close(leftover_fd)

    try:
        walk_dirs, manifest_rels = _discover_stage_paths(root_fd, explicit_rels, budget)
        for mrel in manifest_rels:
            _record_rel(mrel, required=False)
        for rel in explicit_rels:
            _record_rel(rel, required=True)
        visited_inodes: set[tuple[int, int]] = set()
        for wdir in walk_dirs:
            _walk_dir_rel(wdir, visited_inodes)

        while parse_queue:
            budget.check_deadline()
            rel = parse_queue.popleft()
            if rel in parsed_seen:
                continue
            parsed_seen.add(rel)
            try:
                text = files[rel].decode("utf-8")
            except UnicodeDecodeError:
                continue
            for imp in scan_use_imports(text, deadline=budget.deadline):
                for resolved, _ in _resolve_import_candidates(imp.module_path, rel):
                    if _record_rel(resolved, required=False):
                        break
        for rel_posix in sorted(r for r in list(files) if r.lower().endswith(".akd")):
            budget.check_deadline()
            _record_rel(f"{rel_posix}.fig-envelope.json", required=False)
            _record_rel(PurePosixPath(rel_posix).with_suffix(".akdesign").as_posix(), required=False)
    finally:
        os.close(root_fd)

    copy_rels = sorted(r for r in files if not r.lower().endswith(".akd"))
    akd_rels = list(
        dict.fromkeys(
            [r for r in explicit_rels if r in files and r.lower().endswith(".akd")]
            + sorted(r for r in files if r.lower().endswith(".akd"))
        )
    )
    occupied_lower: set[str] = set()
    deferred_akdesign: dict[str, str] = {}

    for rel_posix in copy_rels:
        budget.check_deadline()
        data = files[rel_posix]
        lower_key = rel_posix.lower()
        if rel_posix.lower().endswith(".akdesign"):
            try:
                text = data.decode("utf-8")
            except UnicodeDecodeError:
                text = None
            if text is not None and any(
                imp.module_path.lower().endswith(".akd")
                for imp in scan_use_imports(text, deadline=budget.deadline)
            ):
                _create_exclusive_file(stage_dir, rel_posix, None, budget)
                occupied_lower.add(lower_key)
                deferred_akdesign[rel_posix] = text
                continue
        _create_exclusive_file(stage_dir, rel_posix, data, budget)
        occupied_lower.add(lower_key)

    aliases: dict[str, str] = {}
    for rel_posix in akd_rels:
        budget.check_deadline()
        dest_rel = _reserve_akdesign_alias(stage_dir, rel_posix, occupied_lower, budget)
        aliases[rel_posix] = dest_rel

    for rel_posix in akd_rels:
        budget.check_deadline()
        dest_rel = aliases[rel_posix]
        raw = files[rel_posix]
        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            _write_reserved_file(stage_dir, dest_rel, raw, budget)
            continue
        rewritten, changed = rewrite_use_imports(
            text, rel_posix, aliases, deadline=budget.deadline
        )
        out = rewritten.encode("utf-8") if changed else raw
        _write_reserved_file(stage_dir, dest_rel, out, budget)

    for rel_posix in akd_rels:
        budget.check_deadline()
        src_sidecar = f"{rel_posix}.fig-envelope.json"
        if src_sidecar not in files:
            continue
        dst_sidecar = f"{aliases[rel_posix]}.fig-envelope.json"
        dst_key = dst_sidecar.lower()
        if dst_key in occupied_lower:
            continue
        if budget.files >= budget.max_files:
            budget.add_file()
        try:
            _create_exclusive_file(stage_dir, dst_sidecar, files[src_sidecar], budget)
        except (FileExistsError, IsADirectoryError):
            occupied_lower.add(dst_key)
            continue
        except OSError as exc:
            if exc.errno in (errno.EEXIST, errno.EISDIR):
                occupied_lower.add(dst_key)
                continue
            raise AkdStageError(
                f"failed to stage sidecar for {rel_posix}: {exc.strerror or exc}"
            ) from exc
        budget.add_file()
        occupied_lower.add(dst_key)

    for rel_posix, text in deferred_akdesign.items():
        budget.check_deadline()
        rewritten, changed = rewrite_use_imports(
            text, rel_posix, aliases, deadline=budget.deadline
        )
        out = rewritten.encode("utf-8") if changed else files[rel_posix]
        _write_reserved_file(stage_dir, rel_posix, out, budget)

    return (
        aliases.get(rel_source, rel_source),
        aliases.get(theme_rel, theme_rel) if theme_rel is not None else None,
    )
