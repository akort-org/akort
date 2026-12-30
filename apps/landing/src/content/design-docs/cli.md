# Command-line reference

```text
akort-design [--root DIR] [--json] [--large-file] <command> [options]
```

`<file>` is a source (`.akd`, or the older alias `.akdesign`). `render`, `inspect-at` and `diff` also take a `.fig`. In a folder with `akdesign.toml`, `.` means the whole project.

## Global flags

They work before or after the command name.

| Flag | Effect |
| --- | --- |
| `--root DIR` | Workspace folder. Input paths are relative to it and may not leave it. |
| `--json` | Print the result as JSON on stdout. Errors become `{"error":{"code","message"}}` on stderr. |
| `--large-file` | Raise the limits: 100,000 nodes instead of 5,000, a project of 256 MB instead of 32 MB. |
| `-h`, `--help`, `help [command]` | General help, or that of `build`, `render`, `inspect-at`, `diff`, `parity`, `icons`, `docs`, `vcs`. |
| `-V`, `--version` | Print `akort-design 1.3.0`. |

- Flags with a value take `--flag value` or `--flag=value`. Short flags take only `-o value`.
- Without `--root`, a relative path uses the current folder as the root. An absolute path uses the nearest parent folder with an `akdesign.toml`, else the folder of the file.
- `-o/--out` is an ordinary path from the current folder, not from `--root`. The exception is `import`: with `--root`, a relative `--out` lies below the root.
- Warnings go to stderr as `warning[Code]: ...` and do not change the exit code. With `--json`, most commands list them in `diagnostics`.

## Commands

| Command | Purpose | Writes, apart from `.akort/` |
| --- | --- | --- |
| `check` | Validate and lint | nothing |
| `build`, `compile` | Source to `.fig` | `--out` |
| `import` | `.fig` to source | source files |
| `sync-back` | Changed `.fig` into a project | source files |
| `extract` | Node to component file | source files |
| `tokens` | Export design tokens | `--out` |
| `fmt` | Format | source files, unless `--check` |
| `lint` | Lint rules | nothing, unless `--fix` |
| `render`, `export` | PNG or SVG | `--out` |
| `inspect-at` | What lies at a point | `--out` |
| `diff` | Compare two designs | nothing |
| `watch` | Recompile on change | nothing |
| `icons` | List bundled icons | nothing |
| `docs` | This documentation | nothing |
| `mcp` | Read-only MCP server | nothing |
| `parity` | Compare with reference PNGs | nothing |
| `vcs ...` | Git integration | see each command |

The typed source edits (`EditOp`, `DesignEngine::apply_edits`) exist in the Rust library only. No command and no MCP tool exposes them.

### check

Parse, link, validate and lint a file or project. Run it after every edit.

```bash
akort-design check card.akd
```

| Flag | Meaning |
| --- | --- |
| `--lossless` | Accept what an import may contain but strict authoring forbids, such as missing ids. |
| `--font-dir DIR` | See Fonts and emoji. |

- Exit code 0 with warnings; an error, a lint error such as `wcag-contrast` included, gives 1 or 3.
- It does not notice unknown icon names or missing fonts. `render` reports those.
- `--json`: `{passed, file, validation_issues[], lint: {issues[], overlaps, error_count, warning_count, info_count}}`. If the check fails, stdout is empty and the error goes to stderr.

### build

Alias `compile`. Compile a source to a `.fig` file.

```bash
akort-design build card.akd -o card.fig
```

| Flag | Meaning |
| --- | --- |
| `-o`, `--out PATH` | Copy the result there. With matrix flags it is a folder. Default: only the cache. |
| `--font-dir DIR` | See Fonts and emoji. |
| Theme, viewport, matrix flags | See Theme and viewport flags. |

- For a whole project: `akort-design --root my-project build . -o out.fig`. A relative folder as `<file>` is an error.
- `--json`: `{file, path, sha256, bytes_len, cache_hit, out, diagnostics[]}`. Matrix: `{total_combinations, max_matrix, cells[{active_modes, viewport, artifact, lint, overlaps, diagnostics}]}`.

### import

Turn a `.fig` into source files.

```bash
akort-design import app.fig -o app.akd
akort-design import app.fig --split -o my-project/
```

| Flag | Meaning |
| --- | --- |
| `-o`, `--out PATH` | Target file, or target folder with `--split`. Default: named after the `.fig`, in the root. |
| `--split` | Write a project: `akdesign.toml`, `tokens/`, `components/`, `screens/`, `pages/`, `preservation/`. Implied if `--out` ends in `/` or is an existing folder. |

- A single file comes with `app.akd.fig-envelope.json`, which keeps the original data. Keep the two together.
- `--split` also makes sure that `.gitignore` lists `.akort/`.
- `--out card.akdesign` keeps the old extension.
- `--json`: a commit report `{tx_id, applied_writes, applied_deletes, elided_noops, conflicts_archived[]}`, plus `diagnostics` if there are any.

### sync-back

Merge a changed `.fig` into the split project it came from. Needs `akdesign.toml`, and the `.fig` must lie inside the root.

```bash
akort-design --root my-project sync-back updated.fig
```

No flags of its own. `--json`: the commit report of `import`.

### extract

Move a node of a split project into a component file and put an instance in its place. The argument is the node id.

```bash
akort-design --root my-project extract card.title --to components/title.akd --name Title
```

| Flag | Meaning |
| --- | --- |
| `--to PATH` | Required; also `-o`, `--out`. Must be `components/<kebab-name>.akd`. |
| `--name NAME` | PascalCase component name. Default: from the file name. |

`--json`: `{node_id, to, component, commit}`.

### tokens

Export the design tokens.

```bash
akort-design tokens card.akd -f css -o tokens.css
```

| Flag | Meaning |
| --- | --- |
| `-f`, `--format` | `json` (default), `css`, `tailwind`, `dtcg`, `gpui` |
| `-o`, `--out PATH` | Write a file. Default: stdout. |
| `--mode`, `--theme`, `--set` | See Theme and viewport flags. |

`--json`: with `--out` `{file, format, out, bytes_len}`; without it `{file, format, output}`, except that format `json` is printed as it is.

### fmt

Format a file and the project files it uses, in place.

```bash
akort-design fmt card.akd
```

| Flag | Meaning |
| --- | --- |
| `--check` | Write nothing; exit code 1 and `needs formatting: <file>` if something would change. |
| `--assign-ids` | Add the missing ids. |

`--json`: `{formatted_files[], commit}`; with `--check` `{checked, passed, unformatted[]}`.

### lint

List every finding of the lint rules.

```bash
akort-design lint card.akd --preset recommended
```

| Flag | Meaning |
| --- | --- |
| `--preset` | `all` (default); `recommended`: without `no-hidden-layers`; `strict`: warnings count as errors; `accessibility` or `a11y`: contrast, text size, touch target and zero size only |
| `--fix` | Apply the safe fixes to the source files. Not with matrix flags. |
| `--font-dir DIR` | See Fonts and emoji. |
| Theme, viewport, matrix flags | See Theme and viewport flags. |

- `--fix` covers `pixel-perfect`, `consistent-spacing`, `consistent-radius`, `consistent-typography`, `no-hardcoded-colors` and `no-detached-opacity`. The others need a change by hand.
- Exit code 1 if there is an error.
- `--json`: `{issues[{rule, severity, node_id, file, line, message, fix_hint}], overlaps, error_count, warning_count, info_count}`; with `--fix` `{file, ops_count, plan, commit}`.

### render

Alias `export`. Draw a source or `.fig` as PNG or SVG.

```bash
akort-design render card.akd --node card -s 2 -o card.png
akort-design render card.akd --node card --node card.title -o out/
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--node ID` | the whole first page | Node to draw. Repeat it to draw several with one load; `--out` is then a folder of `<ID>.png`. |
| `-f`, `--format` | `png` | `png` or `svg`. An `--out` ending in `.svg` implies `svg`. |
| `-s`, `--scale N` | `1` | Scale factor, above 0. |
| `--max-edge PX` | none | Scale down so that the longer edge fits. |
| `--backend` | `auto` | `auto` (GPU through wgpu, else CPU with a warning), `gpu`, `cpu` |
| `--rounding` | `export` | `export` (Figma's Export button) or `plugin` (a plugin's `exportAsync`) |
| `--blur-kernel` | `tent` | `tent` (Figma's look) or `gaussian` |
| `--dither` | `on` | `on` (Figma's look) or `off` |
| `--font-dir`, `--emoji` | | See Fonts and emoji. |
| `--direct` | off | Skip the compiled `.fig` and both caches. |
| `--no-cache` | off | Skip only the display-list cache. |
| `-o`, `--out PATH` | none | Output file; a folder with several nodes or matrix flags. |
| Theme, viewport, matrix flags | | See Theme and viewport flags. |

- PNG without `--out` writes no picture, only the summary. SVG without `--out` goes to stdout.
- `--backend`, `--rounding`, `--blur-kernel`, `--dither`, `--emoji` and a repeated `--node` are for PNG only.
- In a file name, characters of the node id other than letters, digits, `.`, `-`, `_` become `_`.
- If one of several nodes fails, the others are still drawn and the exit code is 1.
- `--json`, PNG: `{file, format, width, height, scale_applied, png_sha256, compiled_fig_path, compiled_fig_sha256, cache_hit, list_cache, backend_used, out, diagnostics[]}`.
- SVG: `{file, format, out, bytes_len, diagnostics[]}`, or `svg` in place of `out` and `bytes_len`.
- Several nodes: `{file, format, rendered, failed, nodes[{node_id, result, error}]}`. Matrix: `{file, format, total_combinations, cells[{active_modes, viewport, result}]}`.

### inspect-at

Say which nodes lie at a point of the picture, front to back, with source line, box, fills, text and tokens.

```bash
akort-design inspect-at card.akd --node card --x 32 --y 24 --depth all --out insp
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--x N`, `--y N` | required | Point from the upper-left corner of the target, in its own units (before `--scale`). |
| `--node ID` | as in `render` | Target. |
| `--depth N` | `1` | Number of hits; `0` or `all` for every one. |
| `--pad PX` | `24` | Border around the point in the context picture. |
| `-o`, `--out DIR` | none | Write `context.png` and `element_<n>.png`. |

Also accepts, as `render` does: `--scale`, `--max-edge`, `--backend`, `--rounding`, `--blur-kernel`, `--dither`, `--font-dir`, `--emoji`, `--no-cache` and the theme and viewport flags, but no matrix flags.

```text
pixel (32, 24) point (32, 24) #dbdee2ff | 240x100 @1x | backend cpu | cache hit
[0] Text "Ready" id=card.title occ=card/card.title
  source: card.akd:8:5
  world: [16, 16, 71, 38]  local: [0, 0, 55, 22]
```

`--json`: `{file, node_id, point, pixel, picture_size, scale_applied, rgba, hits[], has_more, context, backend_used, artifact, list_cache, diagnostics[]}`, plus `files: {context, elements[]}` with `--out`.

### diff

Compare two designs, sources or `.fig` files. Both must lie in the same root.

```bash
akort-design diff old.akd new.akd --visual -f markdown
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--node ID` | whole design | Compare one subtree. |
| `-f`, `--format` | `ansi` | `ansi` or `text`, `markdown` or `md`, `json` |
| `--visual` | off | Also draw both and compare the pixels. |
| `--threshold N` | `0.1` | Color tolerance, 0 to 1. |
| `--ignore-aa BOOL`, `--no-ignore-aa` | `true` | Ignore differences of anti-aliasing. |

- Only with `--visual`: `--backend`, `--blur-kernel`, `--dither`, `--emoji` and the theme and viewport flags. `--font-dir` works always.
- The exit code is 0 even if the designs differ. Read `changes` in the JSON.
- `--json`: `{semantic: {changes[{kind, node_id, property, before, after}], ...}, visual, ...}`; `visual` has `changed_pixels`, `diff_pct` and `ssim`.

### watch

Compile a source again whenever its project changes.

```bash
akort-design watch card.akd --interval-ms 500
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--interval-ms N` | `250` | Time between two looks. |
| `--max-ticks N` | endless | Stop after N looks. |
| `--once` | off | Compile, look once, stop. |

- Accepts `--font-dir` and the theme and viewport flags, but no matrix flags.
- It ends with an error as soon as the source does not compile. Start it again after the fix.
- `--json`: one `{event: "recompiled", tick}` per change; with `--once` `{file, initial, tick}`.

### icons

List the names for `icon "NAME"`. Only bundled icons can be drawn.

```bash
akort-design icons arrow
```

Takes an optional query, a part of the name in any case. Without a match, the closest names go to stderr and the exit code is 0. `--json`: `{query, count, icons[], suggestions[]}`.

### docs

Print this documentation.

```bash
akort-design docs
akort-design docs layout effects
akort-design docs --search "line-height"
```

- **No arguments:** a compact cheat sheet and the topics with their line counts. Start here.
- **One or more topics:** all of them in one call; repeats print once.
- **Topics:** `quickstart`, `header`, `nodes`, `layout`, `typography`, `paints`, `strokes`, `effects`, `tokens`, `components`, `exports`, `cli`, `patterns`, `troubleshooting`. Whole documents: `language`, `all` (long).
- **Aliases** work too: `text`, `fills`, `radius`, `icons`, `manifest` and more. The name of a command, such as `render` or `"vcs merge"`, gives its section of this file. `tokens` and `icons` are language topics; for those commands use `docs cli`.
- **`--search QUERY`:** any case; the 5 best sections, at most 150 lines, and a note of how many more match and in which topics. With topics, it searches only those. No match: a note on stderr, exit code 0.
- **Unknown topic:** the whole call fails with exit code 4 and lists the known ones.

`--json` has one of three forms:

- `{"kind":"index","cheat_sheet","topics":[{name,summary,lines,aliases}]}`
- `{"kind":"docs","docs":[{topic,title,lines,content}]}`
- `{"kind":"search","query","total_sections","shown_sections","omitted_lines","hits":[{topic,section,line,text}],"more"}`

### mcp

Serve the read-only tools of the MCP server section over stdin and stdout.

```bash
akort-design --root my-project mcp
```

Flags: `--font-dir DIR`, `--emoji SOURCE`. The root is fixed at the start; without `--root` it is the current folder.

### parity

Draw the targets of a manifest and compare them with reference PNGs.

```bash
akort-design parity parity.toml
```

```toml
[[targets]]
name = "card"
source = "card.akd"
node_id = "card"
target_png = "ref/card.png"
```

The manifest is the argument or `--manifest PATH`. Without either: `parity.toml`, `akdesign.toml`, `design/parity.toml`, in this order.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--target NAME` | all | Only this target; repeatable. |
| `--max-diff-pct N` | `2` | Changed pixels allowed, in percent. |
| `--threshold N`, `--color-threshold N` | `0.1` | Color tolerance, 0 to 1. |
| `--min-ssim N` | `0.96` | Lowest structural similarity. |
| `--ignore-aa BOOL`, `--no-ignore-aa` | `true` | Ignore differences of anti-aliasing. |
| `--scale N` | `1` | Scale factor. |
| `--fail-fast` | off | Stop at the first failed target. |
| `--keep-going` | off | Report a target that cannot be drawn and go on. |
| `--engine` | `rust` | `rust` or `openpencil` |
| `--openpencil-bin PATH` | `openpencil` | Else `AKORT_OPENPENCIL_BIN`, then `OPENPENCIL_BIN`. |
| `--font-policy NAME` | `strict` | Passed on to OpenPencil. |
| `--timeout-secs N` | `60` | Time limit of each OpenPencil call. |

- The defaults of the comparison can be set per target in the manifest; a flag wins over it.
- `--backend`, `--rounding`, `--blur-kernel`, `--dither` and `--emoji` work as in `render`, with `--engine rust` only. `--font-dir` works with both.
- Exit code 1 if a target fails.
- `--json`: `{engine, rounding, manifest_path, total_targets, passed_count, failed_count, passed, results[{target_name, source, passed, report, failure_reasons[], ...}]}`.

### vcs textconv

Print a design as plain text for `git diff`.

```bash
akort-design vcs textconv app.fig
```

### vcs merge

Merge two versions by node and property, with their common base.

```bash
akort-design vcs merge base.akd ours.akd theirs.akd -o merged.akd
```

| Flag | Meaning |
| --- | --- |
| `-o`, `--out PATH` | Result. Default: **overwrites `<ours>`**, as Git expects of a merge driver. |
| `--path PATH` | Original path, for messages. |

- Exit code 1 on conflicts. A source then keeps our value and has the conflicts at its end between `<<<<<<<` and `>>>>>>>`. Remove that block, or `check` fails.
- `--json`: `{format, out, auto_merged_count, conflict_count, conflicts[{node_id, property, base, ours, theirs}]}`.

### vcs recover

Clean up after a command that was stopped while writing. Needed after `INTERRUPTED_TRANSACTION_PENDING`.

```bash
akort-design --root my-project vcs recover
```

`--json`: `{cleaned_staging[], rolled_back_active[], cleaned_retired[], swept_conflict_tmps, conflicts_archived[]}`.

### vcs install-git-drivers

Use `textconv` and `merge` for `*.fig`, `*.akd` and `*.akdesign` in this repository. Writes `.gitattributes` in the root and the local Git config. Safe to repeat.

```bash
akort-design --root . vcs install-git-drivers
```

`--bin PATH` sets the program that Git calls; default: the one that is running. `--json`: `{root, bin, gitattributes, git_config, updated_gitattributes, updated_git_config}`.

## Theme and viewport flags

| Flag | Meaning |
| --- | --- |
| `--mode Collection=mode` | Choose a mode; repeatable, or separated by commas. `--mode light` means `Theme=light`. |
| `--theme FILE` | Apply the `theme-override` blocks of a source file. |
| `--set token=value` | Override one token, such as `--set bg.card=#ff0000`; repeatable. |
| `--viewport WxH`, `--size WxH` | Lay out at this size, such as `390x844`. |
| `--all-modes` | One result per combination of modes. |
| `--all-viewports` | One result per viewport in `[viewports]` of `akdesign.toml`. |
| `--matrix` | Both of these. |
| `--max-matrix N` | Most results allowed; default 16. More is exit code 5. |

| Command | `--mode` `--theme` `--set` | `--viewport` | Matrix flags |
| --- | --- | --- | --- |
| `build`, `lint`, `render` | yes | yes | yes, except `lint --fix` and `render` of a `.fig` |
| `inspect-at`, `watch` | yes | yes | no |
| `diff` | with `--visual` | with `--visual` | no |
| `tokens` | yes | no | no |
| all others | no | no | no |

With matrix flags `--out` is a folder. Files are named like `000_Theme-dark.png`.

## Fonts and emoji

Inter and JetBrains Mono are built in. Other text fonts, also those installed on the system, are found only in the folders given below. Else the text is drawn in a fallback with the warning `FontFamilyFallback`.

- `--font-dir DIR` searches a folder and its subfolders. Repeatable. Accepted by `check`, `build`, `lint`, `render`, `inspect-at`, `diff`, `watch`, `parity`, `mcp`.
- `OPENPENCIL_FONT_DIRS` lists more folders, separated by `:` on Unix. They come after those of `--font-dir`.
- `--emoji SOURCE` picks the color emoji font. Accepted by `render` (PNG), `inspect-at`, `diff --visual`, `parity`, `mcp`.

| `--emoji` | Font |
| --- | --- |
| `auto` (default) | Apple Color Emoji, then Noto Color Emoji, then others |
| `apple`, `noto` | Only that one |
| a path | Only that font file |

An emoji without a font is left out with the warning `EmojiGlyphUnavailable`. Apple Color Emoji may not be redistributed; point to your own copy.

## Profiling

`check`, `build`, `render` and `inspect-at` accept profiling flags with zero overhead when off.

| Flag | Effect |
| --- | --- |
| `--profile` | Print a stage waterfall, per-op hotspots, counters and GPU pass timestamps to stderr; with `--json`, attach a typed `profile` object. |
| `--trace-out PATH` | Write Chrome Trace / Perfetto JSON (`traceEvents`, opens in `ui.perfetto.dev`) for CPU stages and hardware GPU passes. |

- Hardware GPU pass timings use `wgpu::Features::TIMESTAMP_QUERY` when the adapter supports it, and emit an explicit diagnostic when unavailable.

## Caches

| Cache | Place in the root | Skipped by |
| --- | --- | --- |
| Compiled `.fig` | `.akort/design-cache/*.fig` | `--direct` |
| Display lists | `.akort/design-cache/dl/*.akdl` | `--no-cache`, `--direct` |

- Only `render` (PNG) and `inspect-at` use display lists. A hit skips parsing and layout, which pays off for large files.
- A change to the source, project, assets, fonts, limits or the program itself makes a new entry. You need not clear the cache by hand.
- The display lists take at most 1 GiB; the oldest go first.
- `list_cache` in the JSON says what happened: `hit`, `stored`, `rebuilt`, `off`, `unavailable`.
- Several `--node` values in one call, SVG, `diff` and `watch` do not use display lists.
- `.akort/` can be deleted when no command is running. Do not commit it.

## Exit codes

| Exit | Error codes in the JSON | Meaning |
| --- | --- | --- |
| 0 | | Success, also with warnings |
| 1 | `VALIDATION_ERROR`, `MERGE_CONFLICT` | Invalid design or conflict. Also without an error: lint errors, `fmt --check`, failed parity, a failed node of several |
| 2 | `INVALID_PARAMS` | Wrong command, flag or value |
| 3 | `PARSE_ERROR`, `LINK_ERROR`, `CODEC_ERROR` | Syntax, imports and references, or a damaged file |
| 4 | `NOT_FOUND`, `PATH_OUTSIDE_ROOT` | Missing file, node or docs topic, or a path outside the root |
| 5 | `LIMIT_EXCEEDED`, `RESPONSE_TOO_LARGE` | Too large |
| 6 | `INTERRUPTED_TRANSACTION_PENDING`, `READ_ONLY_VIOLATION` | Run `vcs recover`, or a write where only reading is allowed |
| 7 | `UNSUPPORTED_FEATURE`, `UNSUPPORTED_PLATFORM_JAIL`, `UNSUPPORTED_FILESYSTEM_ATOMICS` | Not possible in this build or on this system |
| 8 | `LAYOUT_ERROR`, `RENDER_ERROR` | Layout or drawing failed |
| 9 | `IO_ERROR`, `INTERNAL_ERROR` | System error or a bug |

In text output the same codes appear in CamelCase, as in `error[ParseError]: ...`.

## MCP server

`akort-design --root DIR mcp` speaks JSON-RPC 2.0, one message per line. All tools are read-only and write no files. `file` is relative to the root.

```json
{"mcpServers": {"akort-design": {"command": "akort-design", "args": ["--root", "/path/to/project", "mcp"]}}}
```

| Tool | Required | Optional |
| --- | --- | --- |
| `get_authoring_docs`: this documentation | | `topics` (list of strings), `query` |
| `get_metadata`: node tree with boxes, as XML | `file` | `nodeId`, `maxDepth` |
| `get_design_context`: layout, tokens, code | `file`, `nodeId` | `clientFrameworks`, `clientLanguages`, `mode`, `theme`, `size` |
| `get_variable_defs`: tokens, modes, styles | `file` | `nodeId`, `mode`, `theme`, `format` (as in `tokens`) |
| `get_screenshot`: PNG | `file` | `nodeId`, `scale`, `maxEdge`, `mode`, `theme`, `size`, `blurKernel` (`tent`, `gaussian`), `dither` (true, false) |
| `get_code_connect_map`: node ids to code | `file` | `nodeIds` (list of strings) |
| `verify_design`: checks | `file`, `mode` | depends on `mode`, see below |

- `get_authoring_docs({})` gives the cheat sheet; `{"topics": ["layout", "effects"]}` gives those topics; `{"query": "line-height"}` searches.
- In most tools `mode` is `Collection=mode` and `size` is `WxH`. In `verify_design`, `mode` is the kind of check:

| `mode` | Required | Optional |
| --- | --- | --- |
| `lint` | | `preset`, `nodeId`, `themeMode`, `allModes`, `allViewports` |
| `overlaps` | | `nodeId`, `size`, `allViewports` |
| `diff_pixels` | `target` (PNG) | `nodeId`, `scale`, `threshold`, `ignoreAa` |
| `diff_design` | `base` (design) | `nodeId`, `visual` |

A failed call returns `isError: true` with the same error codes as the command line. A call with unknown or malformed parameters gives the JSON-RPC error `-32602` instead of a result.
