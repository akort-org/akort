# Command-line reference

```text
akort-design [--root DIR] [--json] [--large-file] <command> [options]
```

`<file>` is a source file (`.akd`, or the older `.akdesign` extension). `render`, `inspect-at`, and `diff` also accept `.fig` files. In a directory with an `akdesign.toml`, `.` refers to the whole project.

## Global flags

Global flags can appear before or after the command name.

| Flag | Effect |
| --- | --- |
| `--root DIR` | Workspace directory. Input paths are relative to it and can't point outside it. |
| `--json` | Print the result as JSON on stdout. Errors are written to stderr as `{"error":{"code","message"}}`. |
| `--large-file` | Raise the limits: 100,000 nodes instead of 5,000, and 256 MB per project instead of 32 MB. |
| `-h`, `--help`, `help [command]` | Show general help, or help for `build`, `render`, `inspect-at`, `diff`, `parity`, `icons`, `docs`, or `vcs`. |
| `-V`, `--version` | Print the version, such as `akort-design 1.5.0`. |

- Long flags accept `--flag value` or `--flag=value`. Short flags accept only `-o value`.
- Without `--root`, relative paths use the current directory as the root. An absolute path uses the nearest parent directory that contains an `akdesign.toml`, or the file's own directory if there is none.
- `-o/--out` is relative to the current directory, not to `--root`. The exception is `import`: when you pass `--root`, a relative `--out` is resolved inside the root.
- Warnings are written to stderr as `warning[Code]: ...` and don't affect the exit code. With `--json`, most commands also list them in `diagnostics`.

## Commands

| Command | Purpose | Writes (besides `.akort/`) |
| --- | --- | --- |
| `check` | Validate and lint a design | nothing |
| `build`, `compile` | Compile source to `.fig` | `--out` |
| `import` | Convert `.fig` to source | source files |
| `sync-back` | Merge a changed `.fig` into a project | source files |
| `extract` | Move a node into a component file | source files |
| `tokens` | Export design tokens | `--out` |
| `fmt` | Format source files | source files, unless `--check` |
| `lint` | Report lint findings | nothing, unless `--fix` |
| `render`, `export` | Render to PNG or SVG | `--out` |
| `inspect-at` | Show the nodes at a pixel | `--out` |
| `diff` | Compare two designs | nothing |
| `watch` | Recompile on change | nothing |
| `icons` | List bundled icons | nothing |
| `docs` | Show this documentation | nothing |
| `mcp` | Start the read-only MCP server | nothing |
| `parity` | Compare with reference PNGs | nothing |
| `vcs ...` | Integrate with Git | see each command |

Typed source edits (`EditOp`, `DesignEngine::apply_edits`) are available only in the Rust library, not through the CLI or MCP server.

### check

Parse, link, validate, and lint a file or project. Run it after every edit.

```bash
akort-design check card.akd
```

| Flag | Meaning |
| --- | --- |
| `--lossless` | Allow things that imports may contain but strict authoring forbids, such as missing ids. |
| `--font-dir DIR` | See [Fonts and emoji](#fonts-and-emoji). |

- After the totals, `check` lists validation warnings and the findings about correctness, then counts the [style hints](#lint) per rule with a few examples. Three or more overlapping pairs under one parent take one line. `lint --all` lists everything.
- Warnings alone exit with 0. Errors, including lint errors such as `wcag-contrast`, exit with 1 or 3.
- Unknown icon names and malformed path data are errors. With `--lossless`, they are only warnings on nodes with a `.fig` id such as `1:2`.
- Overrides, `bind` fields, and tokens that have no effect are also errors. In content imported from a `.fig`, you get one warning per kind instead.
- Glass on `text`, `text-path`, `icon`, or `line` is kept but not drawn, and gives the warning `glass-not-drawn`. `glass-not-checked` means that a layer could not be expanded to look for it.
- `check` doesn't detect missing fonts; `render` does.
- `--json`: `{passed, file, validation_issues[], lint: {issues[], overlaps, error_count, warning_count, info_count}}`. If the check fails, stdout is empty and the error is written to stderr.

### build

Compile a source file to `.fig`. Alias: `compile`.

```bash
akort-design build card.akd -o card.fig
```

| Flag | Meaning |
| --- | --- |
| `-o`, `--out PATH` | Copy the result to this path. With matrix flags, this is a directory. By default, the result is only cached. |
| `--font-dir DIR` | See [Fonts and emoji](#fonts-and-emoji). |
| Theme, viewport, matrix flags | See [Theme and viewport flags](#theme-and-viewport-flags). |

- To build a whole project: `akort-design --root my-project build . -o out.fig`. Passing a relative directory as `<file>` is an error.
- `--json`: `{file, path, sha256, bytes_len, cache_hit, out, diagnostics[]}`. Matrix: `{total_combinations, max_matrix, cells[{active_modes, viewport, artifact, lint, overlaps, diagnostics}]}`.

### import

Convert a `.fig` into source files.

```bash
akort-design import app.fig -o app.akd
akort-design import app.fig --split -o my-project/
```

| Flag | Meaning |
| --- | --- |
| `-o`, `--out PATH` | Target file, or target directory with `--split`. Defaults to the name of the `.fig`, in the root. |
| `--split` | Create a project: `akdesign.toml`, `tokens/`, `components/`, `screens/`, `pages/`, `preservation/`. Implied when `--out` ends in `/` or is an existing directory. |

- A single-file import also writes `app.akd.fig-envelope.json`, which preserves the original data. Keep the two files together.
- `--split` also adds `.akort/` to `.gitignore` if it isn't there yet.
- To keep the older extension, use `--out card.akdesign`.
- `--json`: a commit report `{tx_id, applied_writes, applied_deletes, elided_noops, conflicts_archived[]}`, plus `diagnostics` if there are any.

### sync-back

Merge a changed `.fig` back into the split project it came from. The project needs an `akdesign.toml`, and the `.fig` must be inside the root.

```bash
akort-design --root my-project sync-back updated.fig
```

The `.fig` takes precedence: layers it still contains are restored, and component or screen files it no longer contains are deleted.

This command has no flags of its own. `--json` returns the same commit report as `import`.

### extract

Move a node in a split project into its own component file and replace it with an instance. The argument is the node id.

```bash
akort-design --root my-project extract card.title --to components/title.akd --name Title
```

| Flag | Meaning |
| --- | --- |
| `--to PATH` | Required. Must be `components/<kebab-name>.akd`. Aliases: `-o`, `--out`. |
| `--name NAME` | PascalCase component name. Defaults to a name based on the file name. |

`--json`: `{node_id, to, component, commit}`.

### tokens

Export design tokens.

```bash
akort-design tokens card.akd -f css -o tokens.css
```

| Flag | Meaning |
| --- | --- |
| `-f`, `--format` | `json` (default), `css`, `tailwind`, `dtcg`, `gpui` |
| `-o`, `--out PATH` | Write to a file instead of stdout. |
| `--mode`, `--theme`, `--set` | See [Theme and viewport flags](#theme-and-viewport-flags). |

`--json`: `{file, format, out, bytes_len}` with `--out`, or `{file, format, output}` without it. The `json` format is always printed as is when there is no `--out`.

### fmt

Format a file and the project files it imports, in place.

```bash
akort-design fmt card.akd
```

| Flag | Meaning |
| --- | --- |
| `--check` | Don't write anything. If a file would change, print `needs formatting: <file>` and exit with 1. |
| `--assign-ids` | Add missing ids. |

- `fmt` puts each node header on one line, so headers you wrapped by hand are joined again.
- Comments stay at the statement they were written at: above it, at the end of its line, or at the end of its block. If `fmt` sorts statements, the comments move with them. A comment inside a header, or at a body line that `fmt` joins into the header, goes above the node.
- Comments above the first statement stay at the top of the file if an empty line follows them.
- If `fmt` can't keep a comment or the design as it is, it reports the file and line and writes nothing.
- `--json`: `{formatted_files[], commit}`, or `{checked, passed, unformatted[]}` with `--check`.

### lint

List the lint findings: first those about correctness, then a summary of the style hints.

```bash
akort-design lint card.akd --preset recommended
```

| Flag | Meaning |
| --- | --- |
| `--preset` | `all` (default); `recommended`: everything except `no-hidden-layers`; `strict`: treats warnings as errors; `accessibility` or `a11y`: only contrast, text size, touch target, and zero size |
| `--all` | List every overlapping pair and style hint instead of a summary. |
| `--fix` | Apply safe fixes to the source files. Can't be combined with matrix flags. |
| `--font-dir DIR` | See [Fonts and emoji](#fonts-and-emoji). |
| Theme, viewport, matrix flags | See [Theme and viewport flags](#theme-and-viewport-flags). |

- Style hints come from `pixel-perfect`, `consistent-spacing`, `consistent-radius`, and `consistent-typography`. They are warnings like any other: they count in the totals, and `--preset strict` turns them into errors, which are always listed in full. `--json` always contains every finding.
- Style hints are about values you wrote. Hugged, filled, and scaled sizes, positions set by auto-layout, pills and circles, and an inner radius equal to the outer radius minus the inset aren't reported.
- A value is reported once, on the node that states it. If components repeat it, the message ends with the number of occurrences. Overlapping siblings are reported once per pair of nodes in the same way; `overlaps` in `--json` has each occurrence.
- If one parent has three or more overlapping pairs, the text output shows one line for them, with two examples. A note says when the overlap check reached its limit; the overlap counts are then minimums.
- `repeated-siblings` warns about 6 or more identical siblings under one parent that aren't instances. `repeated-paint` warns about the same inline gradient or paint stack on 4 or more nodes. Each group gives one warning. These aren't style hints, so they are always listed in full, and `--fix` doesn't change them. For what to do instead, run `akort-design docs --search reuse`.
- To turn rules off or move these limits, use `[lint]` in `akdesign.toml`: `disabled = ["repeated-paint"]`, `min_repeated_siblings`, and `min_repeated_paints`. See the [manifest section](language.md#akdesigntoml-manifest).
- `--fix` covers `pixel-perfect`, `consistent-spacing`, `consistent-radius`, `consistent-typography`, `no-hardcoded-colors`, and `no-detached-opacity`. Fix other findings, and values set in an instance override, by hand.
- Exits with 1 if there are any errors.
- `--json`: `{issues[{rule, severity, node_id, file, line, message, fix_hint}], overlaps, error_count, warning_count, info_count}`; with `--fix` `{file, ops_count, plan, commit}`.

### render

Render a source file or `.fig` to PNG or SVG. Alias: `export`.

```bash
akort-design render card.akd --node card -s 2 -o card.png
akort-design render card.akd --node card --node card.title -o out/
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--node ID` | the whole first page | Node to render. Repeat it to render several nodes while loading the file once; `--out` is then a directory of `<ID>.png` files. |
| `-f`, `--format` | `png` | `png` or `svg`. An `--out` path ending in `.svg` implies `svg`. |
| `-s`, `--scale N` | `1` | Scale factor, greater than 0. |
| `--max-edge PX` | none | Scale down so the longer edge fits this size. |
| `--backend` | `auto` | `auto` (GPU through wgpu, falling back to the CPU with a warning), `gpu`, or `cpu` |
| `--rounding` | `export` | `export` (matches Figma's Export button) or `plugin` (matches a plugin's `exportAsync`) |
| `--blur-kernel` | `tent` | `tent` (matches Figma) or `gaussian` |
| `--dither` | `on` | `on` (matches Figma) or `off` |
| `--png-compression` | `fast` | `fast` (quick to encode) or `compact` (smaller files, for production exports). The pixels are identical. |
| `--font-dir`, `--emoji` | | See [Fonts and emoji](#fonts-and-emoji). |
| `--direct` | off | Skip the compiled `.fig` and both caches. |
| `--no-cache` | off | Skip only the display-list cache. |
| `-o`, `--out PATH` | none | Output file, or a directory when rendering several nodes or using matrix flags. |
| Theme, viewport, matrix flags | | See [Theme and viewport flags](#theme-and-viewport-flags). |

- Without `--out`, a PNG render prints only a summary and saves no image; an SVG render writes the SVG to stdout.
- `--backend`, `--rounding`, `--blur-kernel`, `--dither`, `--png-compression`, `--emoji`, and repeated `--node` flags apply only to PNG.
- If `fast` would make a noisy image larger than its raw pixels, it is encoded as `compact` instead and reported as `PngCompressionFallback`.
- In file names, any character of the node id other than letters, digits, `.`, `-`, and `_` becomes `_`.
- When you render several nodes and one fails, the rest are still rendered and the exit code is 1.
- `--json`, PNG: `{file, format, width, height, scale_applied, png_sha256, compiled_fig_path, compiled_fig_sha256, cache_hit, list_cache, backend_used, out, diagnostics[]}`.
- SVG: `{file, format, out, bytes_len, diagnostics[]}`, or `svg` in place of `out` and `bytes_len`.
- Several nodes: `{file, format, rendered, failed, nodes[{node_id, result, error}]}`. Matrix: `{file, format, total_combinations, cells[{active_modes, viewport, result}]}`.

### inspect-at

Show which nodes were drawn at a given point, front to back, with their source line, bounds, fills, text, and tokens.

```bash
akort-design inspect-at card.akd --node card --x 32 --y 24 --depth all --out insp
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--x N`, `--y N` | required | Point relative to the target's top-left corner, in design units (before `--scale`). |
| `--node ID` | same as `render` | Node to inspect. |
| `--depth N` | `1` | Number of hits to list; `0` or `all` lists every hit. |
| `--pad PX` | `24` | Margin around the point in the context image. |
| `-o`, `--out DIR` | none | Save `context.png` and `element_<n>.png` to this directory. |

These `render` flags also work here: `--scale`, `--max-edge`, `--backend`, `--rounding`, `--blur-kernel`, `--dither`, `--png-compression`, `--font-dir`, `--emoji`, `--no-cache`, and the theme and viewport flags. Matrix flags don't.

Sample output, shortened:

```text
pixel (32, 24) point (32, 24) #dbdee2ff | 240x100 @1x | backend cpu | cache stored
[0] Text "Ready" id=card.title occ=card/card.title
  source: card.akd:9:5
  world: [16, 16, 71, 38]  local: [0, 0, 55, 22]
  ...
```

`--json`: `{file, node_id, point, pixel, picture_size, scale_applied, rgba, hits[], has_more, context, backend_used, artifact, list_cache, diagnostics[]}`, plus `files: {context, elements[]}` with `--out`.

### diff

Compare two designs, either source or `.fig` files. Both must be inside the same root.

```bash
akort-design diff old.akd new.akd --visual -f markdown
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--node ID` | whole design | Compare only this node and its children. |
| `-f`, `--format` | `ansi` | `ansi` or `text`, `markdown` or `md`, `json` |
| `--visual` | off | Also render both designs and compare the pixels. |
| `--threshold N` | `0.1` | Color tolerance, from 0 to 1. |
| `--ignore-aa BOOL`, `--no-ignore-aa` | `true` | Ignore anti-aliasing differences. |

- `--backend`, `--blur-kernel`, `--dither`, `--emoji`, and the theme and viewport flags require `--visual`. `--font-dir` always works.
- The exit code is 0 even when the designs differ. Scripts should read `changes` in the JSON output.
- `--json`: `{semantic: {changes[{kind, node_id, property, before, after}], ...}, visual, ...}`. `visual` contains `changed_pixels`, `diff_pct`, and `ssim`.

### watch

Recompile a source file whenever it or its project changes.

```bash
akort-design watch card.akd --interval-ms 500
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--interval-ms N` | `250` | Polling interval in milliseconds. |
| `--max-ticks N` | unlimited | Stop after N polls. |
| `--once` | off | Compile, poll once, and exit. |

- Accepts `--font-dir` and the theme and viewport flags, but not matrix flags.
- If the source doesn't compile, `watch` prints `error[Code]: message` to stderr once and keeps running, even on the first compile. It recompiles as soon as you save a fix.
- `watch` exits only on errors that saving a file can't fix: invalid flags; a root, source, or `--theme` file that is missing at startup; a `--mode` or `--set` value that the design doesn't recognize on its first compile; or a cache it can't write to.
- With `--once`, a compile error sets the exit code. With `--max-ticks`, the exit code is 0 even after compile errors.
- `--json` prints one object per event: `{event: "recompiled", tick}` or `{event: "error", error: {code, message}}`. With `--once`, it prints `{file, initial, tick}`.

### icons

List the names you can use in `icon "NAME"`. Only bundled icons can be rendered.

```bash
akort-design icons arrow
```

The optional query matches any part of a name, ignoring case. If nothing matches, similar names are printed to stderr and the exit code is still 0. `--json`: `{query, count, icons[], suggestions[]}`.

### docs

Show this documentation.

```bash
akort-design docs
akort-design docs layout effects
akort-design docs --search "line-height"
```

- **No arguments:** a compact cheat sheet and a list of topics with their line counts. Start here.
- **One or more topics:** all of them in one call. Duplicates are printed once.
- **Topics:** `quickstart`, `header`, `nodes`, `layout`, `typography`, `paints`, `strokes`, `effects`, `tokens`, `components`, `exports`, `cli`, `patterns`, `troubleshooting`. For whole documents, use `language` or `all` (both are long).
- **Aliases:** `text`, `fills`, `radius`, `icons`, `manifest`, and others also work. A command name, such as `render` or `"vcs merge"`, shows its section of this reference. `tokens` and `icons` open the language topics; for the commands of the same name, use `docs cli`.
- **`--search QUERY`:** a case-insensitive search that shows the five best-matching sections, up to 150 lines, and tells you how many more match and where. Add topics to search only within them. If nothing matches, a note is printed to stderr and the exit code is 0.
- **Unknown topic:** the whole call fails with exit code 4 and lists the known topics.

`--json` returns one of three shapes:

- `{"kind":"index","cheat_sheet","topics":[{name,summary,lines,aliases}]}`
- `{"kind":"docs","docs":[{topic,title,lines,content}]}`
- `{"kind":"search","query","total_sections","shown_sections","omitted_lines","hits":[{topic,section,line,text}],"more"}`

### mcp

Start the read-only [MCP server](#mcp-server) over stdin and stdout.

```bash
akort-design --root my-project mcp
```

Flags: `--font-dir DIR`, `--emoji SOURCE`. The root is set at startup and can't change; without `--root`, it is the current directory.

### parity

Render the targets listed in a manifest and compare them with reference PNGs.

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

Pass the manifest as the argument or with `--manifest PATH`. If you pass neither, `parity` looks for `parity.toml`, `akdesign.toml`, and `design/parity.toml`, in that order.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--target NAME` | all | Compare only this target. Repeatable. |
| `--max-diff-pct N` | `2` | Maximum percentage of changed pixels. |
| `--threshold N`, `--color-threshold N` | `0.1` | Color tolerance, from 0 to 1. |
| `--min-ssim N` | `0.96` | Minimum structural similarity (SSIM). |
| `--ignore-aa BOOL`, `--no-ignore-aa` | `true` | Ignore anti-aliasing differences. |
| `--scale N` | `1` | Scale factor. |
| `--fail-fast` | off | Stop at the first failed target. |
| `--keep-going` | off | Report targets that can't be rendered and continue. |
| `--engine` | `rust` | `rust` or `openpencil` |
| `--openpencil-bin PATH` | `openpencil` | OpenPencil executable. Falls back to `AKORT_OPENPENCIL_BIN`, then `OPENPENCIL_BIN`. |
| `--font-policy NAME` | `strict` | Passed through to OpenPencil. |
| `--timeout-secs N` | `60` | Time limit for each OpenPencil call. |

- You can set comparison defaults per target in the manifest. Command-line flags override them.
- `--backend`, `--rounding`, `--blur-kernel`, `--dither`, and `--emoji` work as in `render`, but only with `--engine rust`. `--font-dir` works with both engines.
- Exits with 1 if any target fails.
- `--json`: `{engine, rounding, manifest_path, total_targets, passed_count, failed_count, passed, results[{target_name, source, passed, report, failure_reasons[], ...}]}`.

### vcs textconv

Print a design as plain text, for use by `git diff`.

```bash
akort-design vcs textconv app.fig
```

### vcs merge

Three-way merge two versions of a design by node and property, using their common base.

```bash
akort-design vcs merge base.akd ours.akd theirs.akd -o merged.akd
```

| Flag | Meaning |
| --- | --- |
| `-o`, `--out PATH` | Where to write the result. By default, this **overwrites `<ours>`**, as Git expects from a merge driver. |
| `--path PATH` | Original path to show in messages. |

- Conflicts exit with 1. In a source file, the merge keeps the value from `<ours>` and lists the conflicts at the end of the file, between `<<<<<<<` and `>>>>>>>`. Remove that block, or `check` will fail.
- `--json`: `{format, out, auto_merged_count, conflict_count, conflicts[{node_id, property, base, ours, theirs}]}`.

### vcs recover

Clean up after a command that was interrupted while writing. Run this when you see `INTERRUPTED_TRANSACTION_PENDING`.

```bash
akort-design --root my-project vcs recover
```

`--json`: `{cleaned_staging[], rolled_back_active[], cleaned_retired[], swept_conflict_tmps, conflicts_archived[]}`.

### vcs install-git-drivers

Set up `textconv` and `merge` for `*.fig`, `*.akd`, and `*.akdesign` files in this repository. This updates `.gitattributes` in the root and the local Git config. It is safe to run again.

```bash
akort-design --root . vcs install-git-drivers
```

Use `--bin PATH` to set the executable Git calls; the default is the one you are running. `--json`: `{root, bin, gitattributes, git_config, updated_gitattributes, updated_git_config}`.

## Theme and viewport flags

| Flag | Meaning |
| --- | --- |
| `--mode Collection=mode` | Select a mode. Repeat the flag or separate modes with commas. `--mode light` is short for `Theme=light`. |
| `--theme FILE` | Apply the `theme-override` blocks from a source file. |
| `--set token=value` | Override one token, such as `--set bg.card=#ff0000`. Repeatable. |
| `--viewport WxH`, `--size WxH` | Lay out the design at this size, such as `390x844`. |
| `--all-modes` | Produce one result per combination of modes. |
| `--all-viewports` | Produce one result per viewport listed under `[viewports]` in `akdesign.toml`. |
| `--matrix` | Combine `--all-modes` and `--all-viewports`. |
| `--max-matrix N` | Maximum number of results (default 16). Exceeding it exits with code 5. |

| Command | `--mode` `--theme` `--set` | `--viewport` | Matrix flags |
| --- | --- | --- | --- |
| `build`, `lint`, `render` | yes | yes | yes, except `lint --fix` and `render` of a `.fig` |
| `inspect-at`, `watch` | yes | yes | no |
| `diff` | with `--visual` | with `--visual` | no |
| `tokens` | yes | no | no |
| all others | no | no | no |

With matrix flags, `--out` is a directory, and files get names like `000_Theme-dark.png`.

## Fonts and emoji

Inter and JetBrains Mono are built in. Other text fonts, including those installed on your system, are found only in the directories you specify. If a font isn't found, a fallback is used and `FontFamilyFallback` is reported as a warning.

- `--font-dir DIR` searches a directory and its subdirectories. Repeatable. Accepted by `check`, `build`, `lint`, `render`, `inspect-at`, `diff`, `watch`, `parity`, and `mcp`.
- `OPENPENCIL_FONT_DIRS` lists additional directories, separated by `:` on Unix. They are searched after any `--font-dir` directories.
- `--emoji SOURCE` selects the color emoji font. Accepted by `render` (PNG), `inspect-at`, `diff --visual`, `parity`, and `mcp`.

| `--emoji` | Font |
| --- | --- |
| `auto` (default) | Apple Color Emoji, then Noto Color Emoji, then any other color emoji font |
| `apple`, `noto` | Only that font |
| a path | Only that font file |

If no font is available for an emoji, it is left out and `EmojiGlyphUnavailable` is reported as a warning. Apple Color Emoji can't be redistributed, so you need to supply your own copy.

## Profiling

`check`, `build`, `render`, and `inspect-at` accept profiling flags. They add no overhead when off.

| Flag | Effect |
| --- | --- |
| `--profile` | Print a timing waterfall, per-operation hotspots, counters, and GPU pass timings to stderr. With `--json`, also add a `profile` object to the result. |
| `--trace-out PATH` | Write a Chrome trace (`traceEvents` JSON) of CPU stages and GPU passes. Open it in `ui.perfetto.dev`. |

- GPU pass timings require an adapter that supports `wgpu::Features::TIMESTAMP_QUERY`. If yours doesn't, a diagnostic says so.

## Caches

| Cache | Location in the root | Skipped by |
| --- | --- | --- |
| Compiled `.fig` | `.akort/design-cache/*.fig` | `--direct` |
| Display lists | `.akort/design-cache/dl/*.akdl` | `--no-cache`, `--direct` |

- Only `render` (PNG) and `inspect-at` use display lists. A cache hit skips parsing and layout, which saves the most time on large files.
- Changes to the source, project, assets, fonts, limits, or `akort-design` itself create a new entry, so you never need to clear the cache by hand.
- Display lists use at most 1 GiB. The oldest entries are removed first.
- `list_cache` in the JSON output reports what happened: `hit`, `stored`, `rebuilt`, `off`, or `unavailable`.
- Display lists aren't used for SVG, `diff`, `watch`, or renders with several `--node` flags.
- You can delete `.akort/` whenever no command is running. Don't commit it.

## Exit codes

| Exit | Error codes in the JSON | Meaning |
| --- | --- | --- |
| 0 | | Success, possibly with warnings |
| 1 | `VALIDATION_ERROR`, `MERGE_CONFLICT` | Invalid design or merge conflict. Also returned without an error code for lint errors, `fmt --check`, failed parity, or a failed node in a multi-node render |
| 2 | `INVALID_PARAMS` | Invalid command, flag, or value |
| 3 | `PARSE_ERROR`, `LINK_ERROR`, `CODEC_ERROR` | Syntax error, unresolved import or reference, or damaged file |
| 4 | `NOT_FOUND`, `PATH_OUTSIDE_ROOT` | Missing file, node, or docs topic, or a path outside the root |
| 5 | `LIMIT_EXCEEDED`, `RESPONSE_TOO_LARGE` | A size limit was exceeded |
| 6 | `INTERRUPTED_TRANSACTION_PENDING`, `READ_ONLY_VIOLATION` | An interrupted write (run `vcs recover`), or a write in a read-only context |
| 7 | `UNSUPPORTED_FEATURE`, `UNSUPPORTED_PLATFORM_JAIL`, `UNSUPPORTED_FILESYSTEM_ATOMICS` | Not supported by this build or system |
| 8 | `LAYOUT_ERROR`, `RENDER_ERROR` | Layout or rendering failed |
| 9 | `IO_ERROR`, `INTERNAL_ERROR` | System error or a bug |

Text output uses the same codes in CamelCase, as in `error[ParseError]: ...`.

## MCP server

`akort-design --root DIR mcp` speaks JSON-RPC 2.0, with one message per line. All tools are read-only and never write files. `file` is relative to the root.

```json
{
  "mcpServers": {
    "akort-design": {
      "command": "akort-design",
      "args": ["--root", "/path/to/project", "mcp"]
    }
  }
}
```

| Tool | Required | Optional |
| --- | --- | --- |
| `get_authoring_docs`: this documentation | | `topics` (list of strings), `query` |
| `get_metadata`: node tree with bounds, as XML | `file` | `nodeId`, `maxDepth` |
| `get_design_context`: layout, tokens, and code | `file`, `nodeId` | `clientFrameworks`, `clientLanguages`, `mode`, `theme`, `size` |
| `get_variable_defs`: tokens, modes, styles | `file` | `nodeId`, `mode`, `theme`, `format` (as in `tokens`) |
| `get_screenshot`: PNG | `file` | `nodeId`, `scale`, `maxEdge`, `mode`, `theme`, `size`, `blurKernel` (`tent`, `gaussian`), `dither` (true, false) |
| `get_code_connect_map`: node ids mapped to code | `file` | `nodeIds` (list of strings) |
| `verify_design`: design checks | `file`, `mode` | depends on `mode`, see below |

- `get_authoring_docs({})` returns the cheat sheet, `{"topics": ["layout", "effects"]}` returns those topics, and `{"query": "line-height"}` searches.
- In most tools, `mode` is `Collection=mode` and `size` is `WxH`. In `verify_design`, `mode` selects the kind of check:

| `mode` | Required | Optional |
| --- | --- | --- |
| `lint` | | `preset`, `nodeId`, `themeMode`, `allModes`, `allViewports` |
| `overlaps` | | `nodeId`, `size`, `allViewports` |
| `diff_pixels` | `target` (PNG) | `nodeId`, `scale`, `threshold`, `ignoreAa` |
| `diff_design` | `base` (design) | `nodeId`, `visual` |

A failed call returns `isError: true` with the same error codes as the CLI. Unknown or malformed parameters return the JSON-RPC error `-32602` instead of a result.
