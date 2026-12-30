# Troubleshooting

Each entry starts with the message you see, then the cause and the fix. `3:42` in a message means line 3, column 42. A parse error stops at the first problem, so run `akort-design check` again after each fix.

## Syntax errors

### line-height needs a unit

```text
parse error: 3:42: line-height needs a unit (hint: write `150%` for a 1.5x multiplier, `1.5px` for pixels (bare numbers meant pixels up to 1.0.0), or `auto`)
```

A bare number is not allowed. Use `px`, `%` or `auto`.

```akd-fragment
// wrong
text "Hello" id="hello" size=14 line-height=1.5
// right
text "Hello" id="hello" size=14 line-height=150%
```

In files written for 1.0.0 a bare number meant pixels: `line-height=24` becomes `line-height=24px`.

### unexpected keyword `px` or unexpected token `%`

```text
parse error: 3:25: unexpected keyword `px` inside node body
parse error: 8:27: unexpected token `%` inside node body
```

Sizes, gaps and radii are plain numbers. To fill the parent, use `fill`; to fit the content, `hug`.

```akd-fragment
// wrong
frame "Row" id="row" w=100% h=48px
// right
frame "Row" id="row" w=fill h=48
```

### expected `[`, found `8`

`padding` takes a list. For one value on all sides, use `p`.

```akd-fragment
// wrong
frame "Box" id="box" w=100 h=50 padding=8
// right
frame "Box" id="box" w=100 h=50 p=8
```

### expected color or `$token` for fill, found `red`

There are no color names, and no CSS functions such as `linear(...)`. Write a hex color, `rgba(...)` or a token. A gradient is a `fill` line in the body; see `akort-design docs paints`.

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

A color has 3, 4, 6 or 8 digits. The same message with only `#` means that a comment starts with `#`; comments start with `//`.

### missing required `id` attribute

```text
parse error: 3:5: missing required `id` attribute on `rect` (hint: add an explicit `id="..."` in strict mode)
```

Every node needs an id. Write one, or let the formatter add them all: `akort-design fmt card.akd --assign-ids`.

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

Ids are unique in a file, in lower case, with `-` inside words and `.` between levels.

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

The attribute does not exist, or it is a line in the body. Shadows and blurs are such lines.

```akd-fragment
// wrong
rect "Card" id="card" w=200 h=100 fill=#ffffff shadow="0 2 4"
// right
rect "Card" id="card" w=200 h=100 fill=#ffffff {
  shadow x=0 y=2 blur=4 color=rgba(0, 0, 0, 0.25)
}
```

Not sure where something belongs? `akort-design docs --search shadow`.

### unexpected keyword inside node body

```text
parse error: 3:5: unexpected keyword `box` inside node body
```

There is no such node. For a container use `frame`, for a plain shape `rect`. The list: `akort-design docs nodes`.

### unknown alignment `middle`

`items` takes `start`, `center`, `end`, `stretch`, `baseline` or `between`.

```akd-fragment
// wrong
frame "Row" id="row" w=200 h=48 layout=row items=middle
// right
frame "Row" id="row" w=200 h=48 layout=row items=center
```

### expected non-negative integer for font weight, found `bold`

Write `weight=700`, not `weight=bold`.

### unterminated string literal, unexpected character

Strings use double quotes, never single ones. No `;` or `,` between attributes. The real place of a missing quote is at or before the given column.

### expected `}`, found `end of file`

A block is not closed. Every `{` needs its `}`, that of `design` too.

### unknown import alias in a token reference

```text
link error: unknown import alias `bg` in `card.akd` for token reference `bg.card`
```

The token does not exist. In a reference with a dot, the part before it can also be the alias of an import, hence the wording. Check the spelling in the `tokens` block, or import the file that declares it.

```akd-fragment
// top of the file
use "tokens/colors.akd" as colors
// reference
rect "Bar" id="bar" w=100 h=4 fill=$colors.bg.card
```

`akort-design tokens card.akd` lists the tokens that exist.

### unresolved component

```text
link error: unresolved component `button` in `card.akd`: `button` not found in `card.akd`
```

`component=` takes the id of a component in this file, or `alias.Name` of an imported one. See `akort-design docs components`.

### forbidden placeholder name

```text
validation error: node `r` uses forbidden placeholder name `Rectangle 1`
```

Name the node after its role: `rect "Divider"`, not `rect "Rectangle 1"`.

### wcag-contrast

```text
validation error: [wcag-contrast] Text node `low` contrast ratio 1.16:1 is below WCAG AA 4.5:1 (normal text, fg #eeeeee, bg #ffffff)
```

Text and background are too similar, and this fails `check`. Choose a darker or lighter color. `lint --fix` does not repair it. `render` still draws the design.

### unknown mode, unknown collection

```text
validation error: unknown mode `blue` for collection `Theme` in theme overlay (available: dark, light)
validation error: unknown collection `Foo` in theme overlay
```

Use the names of the `tokens` block: `--mode Theme=light`. If the warning `VariableModeFallback` appears, a token has no value for that mode and uses that of the default mode.

## Files and projects

### both extensions exist

```text
validation error: `card.akd` and `card.akdesign` name the same source; keep only one of them
```

`.akd` is the extension since 1.2.0, `.akdesign` its older alias. Both may appear in a project, but not for the same name. Compare the two files, keep the current one and remove the other. The same holds for their `.fig-envelope.json` files.

### does not exist, but ... does

```text
not found: `card.akd` does not exist, but `card.akdesign` does; use that name
```

Use the name shown, or rename the file. After renaming, also change the extension in every `use` line, in `akdesign.toml` and in the name of its `.fig-envelope.json`.

### path outside the workspace root

```text
link error: module path `../card.akd` must be normalized without `.` or `..` segments
link error: module path `/home/me/card.akd` must be root-anchored relative, not absolute
path outside workspace root (../app.fig): dot path segment is forbidden
path outside workspace root (card.akd): symlink target is forbidden
```

Commands read only below the root, and follow no symbolic links. The root is `--root`, else the current folder.

```bash
# wrong
akort-design check ../other/card.akd
# right: name the folder as the root, the file relative to it
akort-design --root ../other check card.akd
```

### module path must end with `.akd`

```text
link error: module path `my-project` must end with `.akd` (or `.akdesign`)
```

A folder is not a file argument. Name the folder as the root, and the project as `.`:

```bash
# wrong
akort-design build my-project -o out.fig
# right
akort-design --root my-project build . -o out.fig
```

The same message for a `use` line means that the extension is missing: `use "tokens/colors.akd" as colors`.

### module path must reside under `tokens/`, `themes/` ...

```text
link error: module path `card.akd` must reside under `tokens/`, `themes/`, `components/`, `screens/`, or `pages/`
```

The folder has an `akdesign.toml`, so it is a project and each file belongs in one of these folders. Move the file, for instance to `screens/card.akd`, or keep single files in a folder without a manifest.

### screen module must not declare token collections

```text
link error: screen module `screens/card.akd` must not declare token collections or shared styles
```

In a project, `tokens` and `styles` blocks belong in a file in `tokens/`. Import it with `use "tokens/colors.akd" as colors`.

### forbidden import edge

```text
link error: forbidden import edge `components/title.akd` (Component) -> `screens/card.akd` (Screen)
```

| Folder | May import from |
| --- | --- |
| `tokens/`, `themes/` | `tokens/` |
| `components/`, `screens/` | `tokens/`, `components/` |
| `pages/` | `tokens/`, `components/`, `screens/`, `pages/` |

Move the shared part down, usually into `components/` or `tokens/`.

### a file of the project is not found

```text
not found: tokens/tokens.akd
```

Import paths start at the root, not at the importing file. If the file exists, the root is wrong: run the command in the project folder or with `--root`.

```bash
# wrong
akort-design render my-project/screens/card.akd -o card.png
# right
akort-design --root my-project render screens/card.akd -o card.png
```

### akdesign.toml not found in workspace

`sync-back` and `extract` work on split projects only. Import with `--split`, and set `--root` to the project.

### malformed asset reference

```text
validation error: malformed asset reference `assets/photo.png` at `image_asset`: expected 64-hex SHA-256 hash or `assets/<sha256>.<ext>`
```

Images are named after the SHA-256 of their content. Copy the picture under that name and use the name:

```bash
mkdir -p assets
cp photo.png "assets/$(sha256sum photo.png | cut -d' ' -f1).png"
```

See `akort-design docs nodes` for the `image` node.

### node not found

```text
not found: node `title` not found
```

`--node` takes the `id`, not the name in quotes. `akort-design vcs textconv card.akd` lists all nodes; an id shown as `source:card.title` is given as `card.title`.

### unknown flag `--node` for `check`

Each command has its own flags. See `akort-design docs check`, with the name of your command.

### watch ends with an error

`watch` stops at the first version that does not compile. Fix the error it shows and start it again.

### interrupted transaction pending

A command was stopped while writing. Run `akort-design --root my-project vcs recover`, then repeat the command.

### unexpected character `<` after a merge

`vcs merge` found a conflict, kept our value and listed both at the end of the file. Correct the value in the design if needed, then delete everything from `<<<<<<<` to `>>>>>>>`.

## Icons, fonts and emoji

These are warnings: the exit code is 0, but the picture is not what you want. `check` does not show them, so read the output of `render`.

### unknown icon

```text
warning[UnknownIconName] (i): unknown icon `gear`. Run `akort-design icons` to list all bundled icons.
```

Only the bundled icons can be drawn. Search for one:

```bash
akort-design icons settings
```

```akd-fragment
// wrong
icon "gear" id="nav.settings" size=16 color=#111827
// right
icon "settings" id="nav.settings" size=16 color=#111827
```

The search looks at names, not meanings, so the suggestions for `gear` do not include `settings`. If unsure, read the whole list with `akort-design icons`. For a shape that is not there, draw a `vector`.

### a font is replaced

```text
warning[FontFamilyFallback] (a/t): requested font family 'Nope Sans' resolved to fallback family 'Inter'
```

The family was not found. Fonts installed on the system are not searched: give the folder, for instance `/usr/share/fonts`. Also check that `font=` is the family name inside the file.

```bash
akort-design render card.akd --font-dir ./fonts -o card.png
```

To set it for every command: `export OPENPENCIL_FONT_DIRS=/path/to/fonts`. Inter and JetBrains Mono always work.

### warning FontDirUnusable

The path of `--font-dir` is wrong, or the folder holds no font. It is relative to the current folder, not to `--root`.

### an emoji is missing

```text
warning[EmojiGlyphUnavailable] (t): emoji `U+1F600` was not drawn: requested emoji source `apple` (`Apple Color Emoji`) is not installed
```

Install a color emoji font, or point to one with `--emoji /path/to/font.ttf`. `--emoji auto` takes any that is installed.

### emoji look different from Figma

```text
warning[EmojiFontNotFigma]: emoji drawn with 'Noto Color Emoji' (asked for 'auto'); Figma draws emoji with 'Apple Color Emoji'
```

Harmless, unless you compare pixels. For the same look, give your own copy of Apple Color Emoji with `--emoji PATH`.

### missing glyphs

```text
warning[MissingGlyphTofu] (a/t): font family 'Inter' (face 'inter-regular#0') is missing one or more glyphs
```

The font lacks a character. Choose a family that has it. For a text with emoji the warning can appear although the emoji was drawn; look at the picture.

### the GPU is not used

`GpuFallbackToCpu` means that no GPU could be used and the CPU drew the picture. `--backend cpu` chooses that at once, without the warning. `--backend gpu` fails instead of falling back.

## Limits and large files

### limit exceeded

```text
limit exceeded for MAX_NODES: actual 5001 > max 5000
```

The design is larger than the default limits, which protect against broken files. For one command:

```bash
akort-design --large-file check big.akd
```

For a project, for good, in `akdesign.toml`:

```toml
[limits]
profile = "large_file"
```

Or raise a single value, such as `max_nodes = 20000` under `[limits]`. The profile is spelled with an underscore.

| Limit | Default | `--large-file` |
| --- | --- | --- |
| Nodes, `max_nodes` | 5,000 | 100,000 |
| One source file, `max_source_bytes` | 4 MiB | 16 MiB |
| `.fig` data in memory, `max_fig_input_bytes` | 16 MiB | 32 MiB |
| Project size, `max_project_total_bytes` | 32 MiB | 256 MiB |
| Files in a project, `max_project_files` | 256 | 2,048 |
| Expanded instances, `max_expanded_instances` | 10,000 | 100,000 |

### the picture is too large

```text
limit exceeded for MAX_RENDER_EDGE: actual 20000 > max 16384
```

An edge has at most 16,384 pixels, and `--large-file` does not change that. Use a smaller `--scale`, or `--max-edge 8000`. The CPU draws at most 33 million pixels, the GPU 67 million.

### too many combinations

```text
limit exceeded for MAX_MATRIX: actual 24 > max 16
```

`--matrix` or `--all-modes` gives more results than allowed. Raise the limit with `--max-matrix 24`, or leave out `--matrix` and `--all-modes` and pick one mode with `--mode`. Together with `--all-modes`, `--mode` does not lower the number.

### warning ManifestLimitsRaised

`--large-file` wins over lower limits in `akdesign.toml`. Leave the flag out if the lower limits are meant.

## Git drivers

### `.akd` files show or merge as plain text

The drivers were installed before `.akd` existed, so `.gitattributes` names only `*.fig` and `*.akdesign`. Install them again in each repository; what is there stays:

```bash
akort-design --root . vcs install-git-drivers
git check-attr diff merge -- card.akd
```

The second command must print `akort-design` for both. `.gitattributes` should then contain:

```text
*.fig diff=akort-design merge=akort-design
*.akd diff=akort-design merge=akort-design
*.akdesign diff=akort-design merge=akort-design
```

### works for me, but not for others

`.gitattributes` is committed, but the drivers themselves are in the local Git config. Everyone runs `vcs install-git-drivers` once per clone.

### Git cannot run the driver

The Git config holds the full path of the program. If it has moved, run `vcs install-git-drivers` again, or set the path with `--bin /path/to/akort-design`.

### git repository not found

Run the command inside a repository, or name one with `--root`.
