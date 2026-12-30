# Troubleshooting

Each entry shows the message, explains the cause, and gives the fix. In a message, `3:42` means line 3, column 42. Parsing stops at the first error, so run `akort-design check` again after each fix.

## Syntax errors

### line-height needs a unit

```text
parse error: 3:42: line-height needs a unit (hint: write `150%` for a 1.5x multiplier, `1.5px` for pixels (bare numbers meant pixels up to 1.0.0), or `auto`)
```

Bare numbers aren't allowed. Use `px`, `%`, or `auto`.

```akd-fragment
// wrong
text "Hello" id="hello" size=14 line-height=1.5
// right
text "Hello" id="hello" size=14 line-height=150%
```

In files written for 1.0.0, a bare number meant pixels, so change `line-height=24` to `line-height=24px`.

### unexpected keyword `px` or unexpected token `%`

```text
parse error: 3:25: unexpected keyword `px` inside node body
parse error: 8:27: unexpected token `%` inside node body
```

Sizes, gaps, and radii are plain numbers without a unit. Use `fill` to fill the parent and `hug` to fit the content.

```akd-fragment
// wrong
frame "Row" id="row" w=100% h=48px
// right
frame "Row" id="row" w=fill h=48
```

### expected `[`, found `8`

`padding` takes a list. To set the same padding on all sides, use `p`.

```akd-fragment
// wrong
frame "Box" id="box" w=100 h=50 padding=8
// right
frame "Box" id="box" w=100 h=50 p=8
```

### expected color or `$token` for fill, found `red`

Color names and CSS functions such as `linear(...)` don't work here. Use a hex color, `rgba(...)`, or a token. Gradients go on a `fill` line in the node's body; see `akort-design docs paints`.

```akd-fragment
// wrong
rect "Dot" id="dot" w=8 h=8 fill=red
// right
rect "Dot" id="dot" w=8 h=8 fill=#ff0000
```

### invalid hex color

```text
parse error: 3:36: invalid hex color `#00000` (hint: expected #rgb, #rgba, #rrggbb, or #rrggbbaa)
```

Hex colors have 3, 4, 6, or 8 digits. If the message shows only `#`, you probably started a comment with `#`; use `//` instead.

### missing required `id` attribute

```text
parse error: 3:5: missing required `id` attribute on `rect` (hint: add an explicit `id="..."` in strict mode)
```

Every node needs an id. Add one yourself, or let the formatter fill in all missing ids: `akort-design fmt card.akd --assign-ids`.

```akd-fragment
// wrong
rect "Line" w=100 h=1 fill=#000000
// right
rect "Line" id="card.line" w=100 h=1 fill=#000000
```

### duplicate node id, invalid SourceId

```text
parse error: 3:17: duplicate node id `a` (hint: every node and page in a module must have a unique id)
parse error: 3:17: invalid SourceId `R One` (hint: expected dot-kebab-case like `header.title`)
```

Ids must be unique within a file and lowercase, with `-` between words and `.` between levels. An id starts with a letter; a level after a `.` may start with a digit, as in `stat.1`.

```akd-fragment
// wrong
text "Title" id="Card Title"
// right
text "Title" id="card.title"
```

### unknown attribute

```text
parse error: 3:31: unknown attribute `shadow`
```

Either the attribute doesn't exist, or it belongs on its own line in the node's body, as shadows and blurs do.

```akd-fragment
// wrong
rect "Card" id="card" w=200 h=100 fill=#ffffff shadow="0 2 4"
// right
rect "Card" id="card" w=200 h=100 fill=#ffffff {
  shadow x=0 y=2 blur=4 color=rgba(0, 0, 0, 0.25)
}
```

If you're not sure where something belongs, search for it: `akort-design docs --search shadow`.

### unexpected keyword inside node body

```text
parse error: 3:5: unexpected keyword `box` inside node body
```

There is no node with that name. Use `frame` for a container or `rect` for a plain shape. For the full list, run `akort-design docs nodes`.

### unknown alignment `middle`

`items` accepts `start`, `center`, `end`, `stretch`, `baseline`, or `between`.

```akd-fragment
// wrong
frame "Row" id="row" w=200 h=48 layout=row items=middle
// right
frame "Row" id="row" w=200 h=48 layout=row items=center
```

### expected non-negative integer for font weight, found `bold`

Use a number: `weight=700`, not `weight=bold`.

### unterminated string literal, unexpected character

Use double quotes for strings, never single quotes, and don't put `;` or `,` between attributes. If a quote is missing, the mistake is at or before the reported column.

### expected `}`, found `end of file`

A block isn't closed. Every `{` needs a matching `}`, including the one that opens `design`.

### unknown import alias in a token reference

```text
link error: unknown import alias `bg` in `card.akd` for token reference `bg.card`
```

The token doesn't exist. The message mentions an import alias because the part before the dot could also be one. Check the spelling in your `tokens` block, or import the file that declares the token.

```akd-fragment
// top of the file
use "tokens/colors.akd" as colors
// reference
rect "Bar" id="bar" w=100 h=4 fill=$colors.bg.card
```

To list the available tokens, run `akort-design tokens card.akd`.

### unresolved component

```text
link error: unresolved component `button` in `card.akd`: `button` not found in `card.akd`
```

`component=` takes the id of a component in the same file, or `alias.Name` for an imported one. See `akort-design docs components`.

### forbidden placeholder name

```text
validation error: node `r` uses forbidden placeholder name `Rectangle 1`
```

Name nodes after their purpose: `rect "Divider"`, not `rect "Rectangle 1"`.

### wcag-contrast

```text
validation error: [wcag-contrast] Text node `low` contrast ratio 1.16:1 is below WCAG AA 4.5:1 (normal text, fg #eeeeee, bg #ffffff)
```

The text doesn't stand out enough from its background, which fails `check`. Pick a darker or lighter color; `lint --fix` can't do this for you. `render` still works.

The rule looks at everything painted below and above the text, not only its parents. If the message ends with ``: layer `Curtain` covers it``, that layer lies on top of the text and hides it: reorder the layers or move one of them. If an opaque layer hides all of the text, as an open dialog does, this is only a warning; if it hides a part, it is an error. A translucent layer that alone makes the text fail is named the same way, as ``layer `Veil` lies over it and lowers the contrast``.

An issue of severity `Info` that says `contrast not determined` neither passes nor fails. The message names the reason, such as an image, a mixed gradient, a blend mode, or a background blur, and the layer. Check that text by eye, or put an opaque solid between it and the layer.

### unknown mode, unknown collection

```text
validation error: unknown mode `blue` for collection `Theme` in theme overlay (available: dark, light)
validation error: unknown collection `Foo` in theme overlay
```

Use the names from your `tokens` block, such as `--mode Theme=light`. The related warning `VariableModeFallback` means a token has no value for the selected mode, so the default mode's value is used.

## Files and projects

### both extensions exist

```text
validation error: `card.akd` and `card.akdesign` name the same source; keep only one of them
```

`.akd` replaced `.akdesign` in 1.2.0, and the older extension still works. A project can contain both, but not for the same name. Compare the two files, keep the current one, and delete the other. The same applies to their `.fig-envelope.json` files.

### does not exist, but ... does

```text
not found: `card.akd` does not exist, but `card.akdesign` does; use that name
```

Use the name shown, or rename the file. If you rename it, also update the extension in every `use` line, in `akdesign.toml`, and in the name of its `.fig-envelope.json`.

### path outside the workspace root

```text
link error: module path `../card.akd` must be normalized without `.` or `..` segments
link error: module path `/home/me/card.akd` must be root-anchored relative, not absolute
path outside workspace root (../app.fig): dot path segment is forbidden
path outside workspace root (card.akd): symlink target is forbidden
```

Commands can only read files inside the root and don't follow symbolic links. The root is `--root`, or the current directory if you don't set it.

```bash
# wrong
akort-design check ../other/card.akd
# right: set the root, then name the file relative to it
akort-design --root ../other check card.akd
```

### module path must end with `.akd`

```text
link error: module path `my-project` must end with `.akd` (or `.akdesign`)
```

You can't pass a directory as a file. Set the directory as the root and refer to the project as `.`:

```bash
# wrong
akort-design build my-project -o out.fig
# right
akort-design --root my-project build . -o out.fig
```

If the message is about a `use` line, the extension is missing. Write `use "tokens/colors.akd" as colors`.

### module path must reside under `tokens/`, `themes/` ...

```text
link error: module path `card.akd` must reside under `tokens/`, `themes/`, `components/`, `screens/`, or `pages/`
```

The directory contains an `akdesign.toml`, so it is treated as a project and every file must be in one of these directories. Move the file, for example to `screens/card.akd`, or keep standalone files in a directory without a manifest.

### screen module must not declare token collections

```text
link error: screen module `screens/card.akd` must not declare token collections or shared styles
```

In a project, `tokens` and `styles` blocks belong in a file under `tokens/`. Import it with `use "tokens/colors.akd" as colors`.

### forbidden import edge

```text
link error: forbidden import edge `components/title.akd` (Component) -> `screens/card.akd` (Screen)
```

| Directory | Can import from |
| --- | --- |
| `tokens/`, `themes/` | `tokens/` |
| `components/`, `screens/` | `tokens/`, `components/` |
| `pages/` | `tokens/`, `components/`, `screens/`, `pages/` |

Move the shared part to a lower level, usually `components/` or `tokens/`.

### a project file is not found

```text
not found: tokens/tokens.akd
```

Import paths start at the root, not at the importing file. If the file exists, the root is wrong. Run the command from the project directory or pass `--root`.

```bash
# wrong
akort-design render my-project/screens/card.akd -o card.png
# right
akort-design --root my-project render screens/card.akd -o card.png
```

### akdesign.toml not found in workspace

`sync-back` and `extract` only work on split projects. Import with `--split`, then set `--root` to the project directory.

### malformed asset reference

```text
validation error: malformed asset reference `assets/photo.png` at `image_asset`: expected 64-hex SHA-256 hash or `assets/<sha256>.<ext>`
```

Image files are named after the SHA-256 of their contents. Copy the image to a file with that name, then use it in your design:

```bash
mkdir -p assets
cp photo.png "assets/$(sha256sum photo.png | cut -d' ' -f1).png"
```

For the `image` node, see `akort-design docs nodes`.

### node not found

```text
not found: node `title` not found
```

`--node` takes the node's `id`, not its quoted name. `akort-design vcs textconv card.akd` lists every node. If an id is shown as `source:card.title`, pass `card.title`.

### unknown flag `--node` for `check`

Each command has its own flags. To see them, run `akort-design docs check`, replacing `check` with your command.

### watch exits with an error

A design that doesn't compile won't stop `watch`: it reports the error once and recompiles when you save a fix. It exits only on problems that saving can't fix, such as an invalid flag, a file or root that is missing at startup, an unknown `--mode` or `--set` value, or a directory it can't write to. With `--once`, any error makes it exit. Correct the command and start it again.

### interrupted transaction pending

A command was interrupted while writing. Run `akort-design --root my-project vcs recover`, then try the command again.

### unexpected character `<` after a merge

`vcs merge` found a conflict, kept the value from your side, and listed both versions at the end of the file. Correct the value in the design if needed, then delete everything from `<<<<<<<` to `>>>>>>>`.

## Icons, fonts and emoji

`render` reports these problems as warnings: the exit code is 0, but the image may not look right. `check` treats unknown icons as errors but doesn't check fonts, so always read the output of `render`.

### unknown icon

```text
warning[UnknownIconName] (i): unknown icon `gear`. Run `akort-design icons` to list all bundled icons.
```

`check` fails with the same text (`unknown-icon-name`). Only bundled icons can be rendered. Search for one:

```bash
akort-design icons settings
```

```akd-fragment
// wrong
icon "gear" id="nav.settings" size=16 color=#111827
// right
icon "settings" id="nav.settings" size=16 color=#111827
```

Search matches names, not meanings, so searching for `gear` won't suggest `settings`. If you're not sure what an icon is called, run `akort-design icons` to see them all. If the icon you need isn't there, draw it as a `vector`.

### a fallback font is used

```text
warning[FontFamilyFallback] (a/t): requested font family 'Nope Sans' resolved to fallback family 'Inter'
```

The font family wasn't found. Fonts installed on your system aren't searched automatically, so pass their directory, such as `/usr/share/fonts`. Also make sure `font=` matches the family name stored in the font file.

```bash
akort-design render card.akd --font-dir ./fonts -o card.png
```

To set this for every command, use `export OPENPENCIL_FONT_DIRS=/path/to/fonts`. Inter and JetBrains Mono are always available.

### warning FontDirUnusable

The `--font-dir` path is wrong, or the directory contains no fonts. The path is relative to the current directory, not to `--root`.

### an emoji is missing

```text
warning[EmojiGlyphUnavailable] (t): emoji `U+1F600` was not drawn: requested emoji source `apple` (`Apple Color Emoji`) is not installed
```

Install a color emoji font, or point to one with `--emoji /path/to/font.ttf`. `--emoji auto` uses any installed color emoji font.

### emoji look different from Figma

```text
warning[EmojiFontNotFigma]: emoji drawn with 'Noto Color Emoji' (asked for 'auto'); Figma draws emoji with 'Apple Color Emoji'
```

You can ignore this unless you're comparing pixels. To match Figma, pass your own copy of Apple Color Emoji with `--emoji PATH`.

### missing glyphs

```text
warning[MissingGlyphTofu] (a/t): font family 'Inter' (face 'inter-regular#0') is missing one or more glyphs
```

The font doesn't include one of the characters. Choose a font family that does. For text with emoji, this warning can appear even when the emoji rendered correctly, so check the image.

### warning GlassNotDrawn

```text
warning[GlassNotDrawn] (hello): `glass` is kept for the .fig file but not drawn on text; put it on a frame or shape behind the text instead
```

`check` reports the same as `glass-not-drawn`. Glass needs the outline of a frame or shape, so it isn't drawn on `text`, `text-path`, `icon`, or `line`.

```akd-fragment
// wrong
text "Hello" id="hello" size=14 { glass depth=20 }
// right
frame "Pane" id="pane" w=120 h=40 radius=12 {
  glass depth=20
  text "Hello" id="hello" x=12 y=10 size=14
}
```

### the GPU is not used

`GpuFallbackToCpu` means no usable GPU was found, so the CPU rendered the image. Use `--backend cpu` to choose the CPU directly and avoid the warning. `--backend gpu` fails instead of falling back.

## Limits and large files

### limit exceeded

```text
limit exceeded for MAX_NODES: actual 5001 > max 5000
```

The design exceeds the default limits, which protect against damaged files. To raise them for one command:

```bash
akort-design --large-file check big.akd
```

To raise them permanently for a project, edit `akdesign.toml`:

```toml
[limits]
profile = "large_file"
```

You can also raise a single limit, such as `max_nodes = 20000` under `[limits]`. Note the underscore in `large_file`.

| Limit | Default | `--large-file` |
| --- | --- | --- |
| Nodes, `max_nodes` | 5,000 | 100,000 |
| One source file, `max_source_bytes` | 4 MiB | 16 MiB |
| `.fig` data in memory, `max_fig_input_bytes` | 16 MiB | 32 MiB |
| Project size, `max_project_total_bytes` | 32 MiB | 256 MiB |
| Files in a project, `max_project_files` | 256 | 2,048 |
| Expanded instances, `max_expanded_instances` | 10,000 | 100,000 |

### the image is too large

```text
limit exceeded for MAX_RENDER_EDGE: actual 20000 > max 16384
```

Neither edge can exceed 16,384 pixels, even with `--large-file`. Use a smaller `--scale`, or set `--max-edge 8000`. The total size is limited to 33 million pixels on the CPU and 67 million on the GPU.

### too many combinations

```text
limit exceeded for MAX_MATRIX: actual 24 > max 16
```

`--matrix` or `--all-modes` would produce more results than allowed. Raise the limit with `--max-matrix 24`, or drop those flags and select one mode with `--mode`. Adding `--mode` to `--all-modes` doesn't reduce the number of results.

### warning ManifestLimitsRaised

`--large-file` overrides lower limits in `akdesign.toml`. If you want the lower limits, leave the flag out.

### warning IdInvalid, IdMissing

```text
warning[IdInvalid] (Home.Recent): 1 id(s) in `card.akd` are not dot-kebab-case: `Home.Recent` (line 3); `check` refuses them, so rename them to match `^[a-z][a-z0-9-]*(\.[a-z0-9][a-z0-9-]*)*$`
```

`render` and `build` accept these ids, but `check` fails. There is one warning per file, with the first few places. Rename the ids, or add missing ones with `fmt --assign-ids`. Ids like `12:34` don't cause a warning in a project imported from a `.fig`; check it with `check --lossless`.

## Git drivers

### `.akd` files show or merge as plain text

The drivers were installed before `.akd` was introduced, so `.gitattributes` lists only `*.fig` and `*.akdesign`. Install them again in each repository. Existing entries are kept:

```bash
akort-design --root . vcs install-git-drivers
git check-attr diff merge -- card.akd
```

The second command should print `akort-design` for both attributes, and `.gitattributes` should contain:

```text
*.fig diff=akort-design merge=akort-design
*.akd diff=akort-design merge=akort-design
*.akdesign diff=akort-design merge=akort-design
```

### the drivers work for me, but not for others

`.gitattributes` is committed, but the drivers themselves are configured in each local Git config. Everyone needs to run `vcs install-git-drivers` once per clone.

### Git cannot run the driver

The Git config stores the full path to `akort-design`. If the binary has moved, run `vcs install-git-drivers` again, or set the path with `--bin /path/to/akort-design`.

### git repository not found

Run the command inside a Git repository, or point to one with `--root`.
