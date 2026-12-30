# The .akd language

This reference covers version 1.5.0. An `.akd` file is a static description of a design, with no expressions or loops. All keywords are lowercase: there is no `Canvas`, `Rect`, or `BooleanOp`.

In the tables, a name in parentheses, such as `row` (`horizontal`), is an alias you can use instead. Names labeled CSS or Figma are for comparison only and are errors in a file.

Code blocks marked `akd` are complete files. Blocks marked `akd-fragment` belong inside a design or node.

## File header
```akd-fragment
design "Name" version=1 color-profile=srgb { ... }
```

| Attribute of `design` | Value | Default |
|---|---|---|
| `version` | whole number | 1 |
| `color-profile` | `srgb`, `display-p3` | `srgb` |
| `preservation` | path to a `.fig` envelope, written by import | none |

The wrapper is optional; you can also put its content at the top level. A file can have at most one `design` block.

### Smallest complete file
```akd
design "Hello" version=1 {
  artboard "Home" id="home" w=320 h=200 fill=#ffffff
      layout=column gap=8 p=24 {
    text "Hello" id="home.title" size=24 weight=700
        line-height=120% fill=#111827
    rect "Line" id="home.line" w=fill h=2 fill=#3b82f6
  }
}
```

### Top-level blocks
| Word | Purpose | Details |
|---|---|---|
| `use` | import a module | below |
| `tokens`, `theme-override` (alias `theme`), `styles` | variables and shared styles | `akort-design docs tokens` |
| `page`, or any node keyword | content | `akort-design docs nodes` |
| `internal-components` | hidden components | `akort-design docs components` |
| `code-connect` | link to source code | `akort-design docs exports` |
| `preservation "path"` | statement form of the `design` attribute | written by import |

### Lexical rules: comments, strings, numbers, colors
- Attributes are `key=value` pairs separated by spaces or line breaks, so a long node header can span several lines. Don't put commas between attributes; commas inside `[ ]` and `( )` are required.
- Comments: `// line` and `/* block */`.
- Strings use double quotes. Escapes: `\"` `\\` `\/` `\b` `\f` `\n` `\r` `\t` `\0` `\xHH` `\uHHHH` `\u{...}`.
- Numbers: `12`, `-4`, `0.5`, `1e3`. A leading dot (`.5`) is an error. Lengths are plain numbers in px, without a unit.
- Booleans: `true`, `false`.
- Colors: `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, or `rgba(r, g, b, a)` with all four channels from **0 to 1**, not 0 to 255. Color names, `rgb()`, and `hsl()` aren't supported.
- `$name` refers to a token and `@name` to a style. Both can contain letters, digits, `_`, `-`, and `.`.
- If you repeat an attribute, the last value wins. The exception is `fill=`: each one adds a paint.

### Ids
Every page and node needs an `id`, such as `id="header.title"`, that is unique in its `.akd` file; other files of the project may use the same id. Ids use dot-kebab-case: `^[a-z][a-z0-9-]*(\.[a-z0-9][a-z0-9-]*)*$`. The first segment starts with a letter; later ones may start with a digit, as in `stat.1`. Ids like `12:34` come from a `.fig` and require `check --lossless`. `render` and `build` accept ids that `check` rejects, but warn with `IdInvalid` or `IdMissing`. Run `fmt --assign-ids` to add missing ids.

Inside a file, an id means the layer of that file. Reach a component of another file through its import, as in `component="card.header"`. Where a command, `link-to`, or a pattern needs a layer whose id several files use, write the file in front: `--node "screens/home.akd#header"`. A bare id that fits several files is an error that lists the choices. Ids like `12:34` must stay unique in the whole project.

## Projects and imports
### File extensions: .akd and .akdesign
Use `.akd` for new files. `.akdesign` is the older extension and works the same way; a project can contain both. Having both `home.akd` and `home.akdesign` in one directory is an error, and an import must use the extension the file actually has. The manifest is always named `akdesign.toml`.

### Import modules with use
```akd-fragment
use "tokens/base.akd" as t
use "components/chip.akd"
```

- Paths start at the project root, use `/`, and can't contain `.` or `..` segments.
- Without `as`, the alias is the file name without its extension, here `chip`. Aliases must be unique within a file.
- Prefix names from another module with its alias: `$t.surface`, `@t.panel`, `component="chip.chip"` (or `"chip::chip"`). Names from the same file need no prefix.
- Import cycles are errors.

### Folder layout of a project
When the root contains an `akdesign.toml`, a file's directory determines what it can contain and import:

| Directory | Contains | Can import |
|---|---|---|
| `tokens/` | only `tokens` and `styles` | `tokens/` |
| `themes/` | token overrides, only for `--theme FILE`; running `check` on such a file fails | `tokens/` |
| `components/` | top-level `component` and `component-set`; no tokens, styles, pages, or artboards | `tokens/`, `components/` |
| `screens/` | top-level artboards; no tokens, styles, or top-level components | `tokens/`, `components/` |
| `pages/` | anything; a `page` also shows the artboards of the screens its file imports | all but `themes/` |

File and directory names use kebab-case. Without a manifest, a single file is the whole design and can import from anywhere. For a complete example, see `akort-design docs patterns`.

### akdesign.toml manifest
```toml
name = "Shop"
pages = ["pages/home.akd"]

[rules]
spacing_grid = 4

[lint]
disabled = ["no-hidden-layers"]

[viewports.phone]
width = 390
height = 844
```

| Key | Meaning | Default |
|---|---|---|
| `name` | document name; can't be empty | required |
| `color_profile` | `"Srgb"` or `"DisplayP3"`, with this exact spelling; overrides `color-profile=` in the files | |
| `pages` | page order, by path, id, or name | |
| `rules.max_artboards_per_screen` | maximum artboards in one `screens/` file, at least 1 | 1 |
| `rules.require_tokens` | treat literal colors in `screens/` as errors | false |
| `rules.spacing_grid` | grid step for the lint rule `consistent-spacing`, above 0 | lint default |
| `rules.min_duplicate_nodes` | size of the smallest subtree that lint reports as a duplicate | 4 |
| `rules.allow_orphan_assets` | report unused files in `assets/` as warnings instead of errors | false |
| `lint.disabled` | ids of lint rules to switch off, for `check` and `lint`; an unknown id is an error | none |
| `lint.min_repeated_siblings` | number of identical siblings from which `repeated-siblings` reports them, at least 2 | 6 |
| `lint.min_repeated_paints` | number of nodes with the same inline paint from which `repeated-paint` reports them, at least 2 | 4 |
| `[viewports.NAME]` | viewports for `--all-viewports`; `width` and `height` are required, `scale` and `name` are optional | `scale` 1 |
| `[limits]` | see [Limits](#limits) | |
| `[parity]` | `targets` for the `parity` command | |
| `page_root_order`, `child_order` | layer order, written by import | |
| `rules.strict_ids` | with `false`, `render` and `build` don't warn about ids like `12:34`; no effect on `check` | true |
| `default_mode`, `rules.forbid_placeholder_names`, `rules.max_matrix` | accepted, but have no effect on `check` or `render`; `max_matrix = 0` is an error | |

Unknown keys are errors in `[limits]` and `[lint]`. Elsewhere they are silently ignored.

## Pages and nodes
```akd-fragment
keyword "Name" id="kebab.id" key=value ... { children and directives }
```

The name and the body are both optional. Later siblings are drawn on top of earlier ones.

### Page
`page "Name" id="page.home" bg=#f5f5f5 { ... }`. A page takes `id` and `bg` (aliases `background`, `fill`), which is a color or a color token such as `$bg.page`, and contains only nodes. `bg-token="..."` names a token that `$` can't spell. If you don't declare a `page`, top-level nodes go on an implicit "Page 1".

### Node keywords
| Keyword | Description | The string after it is |
|---|---|---|
| `artboard` | frame that represents a screen; counts toward `max_artboards` | name |
| `frame` | container with a box, auto layout, and clipping (CSS `div`) | name |
| `group` | container with no appearance of its own | name |
| `section` | labeled area on a page | name |
| `component`, `component-set`, `instance` | see `akort-design docs components` | name; for `instance`, the component unless `component=` is set |
| `rect`, `rounded-rect` | rectangle; both accept `radius` | name |
| `ellipse` | ellipse, circle, arc, or ring | name |
| `line` | straight line of width `w` | name |
| `polygon`, `star` | regular shapes | name |
| `vector`, `boolean` | paths and combined shapes | name |
| `text`, `text-path` | see `akort-design docs typography` | **the text itself** |
| `icon` | bundled icon | **icon name** |
| `image` | image | **asset**, unless `src=` is set |
| `slice` | export area; draws nothing and accepts no fill, stroke, effect, style, or children | name |

`page` and `slot` aren't nodes. `slot "name" { ... }` goes inside a node's body; see `akort-design docs components`.

Lint and `check` reject placeholder names such as "Rectangle 1" and "Frame 12".

### Attributes available on every node
| Attribute | Value | Default |
|---|---|---|
| `id` | string, required | |
| `name` | string; replaces the name after the keyword | |
| `visible` | bool | true |
| `locked` | bool; only affects the editor | false |
| `opacity` | 0 to 1, or `$token` | 1 |
| `blend`, `mask` | see `akort-design docs paints` | `pass-through`, none |
| `clip` (alias `clips`; CSS `overflow: hidden`) | bool; children are **not** clipped by default | false |
| `mode` | `"Collection:mode"`, see `akort-design docs tokens` | |
| `slot` | name of the slot that this child of an instance fills | |
| `description`, `description-html`, `docs` | see `akort-design docs exports` | |

For position, size, and rotation, see `akort-design docs layout`. For fills, see `docs paints`. For strokes and `radius`, see `docs strokes`.

`opacity=$token` takes a fraction from 0 to 1, just like a literal number, so 0.5 means 50%. Figma reads opacity variables as percentages, so the `.fig` is bound to a generated variable named `<token>-opacity-percent` instead. Bindings imported from a Figma file appear as `bind opacity_percent $token`, where 8 means 0.08.

### Body directives
A body can contain child nodes and any of these directives, in any order:

| Directive | See `akort-design docs ...` |
|---|---|
| `fill`, `mask` | `paints` |
| `stroke`, `width-point`, `dynamic-stroke`, `stroke-seed` | `strokes` |
| `shadow`, `inner-shadow`, `blur`, `backdrop-blur`, `noise`, `texture`, `glass`, `effect-exotic` | `effects` |
| `span` | `typography` |
| `vertex` | `nodes`, under vectors |
| `bind`, `mode`, `style` | `tokens` |
| `prop`, `prop-ref`, `override`, `slot` | `components` |
| `layout-guide`, `ruler`, `export` | `exports` |

## Layout and sizing
### Position: x, y, rotation, flip
| Attribute | Value |
|---|---|
| `x`, `y` | px from the parent's top-left corner, with y pointing down; default 0. Ignored for children positioned by auto layout |
| `rotation` (alias `rotate`), `flip-x`, `flip-y` | clockwise degrees around the center of the box; bool to mirror horizontally or vertically |
| `transform` | `[m00, m01, x, m10, m11, y]`, an affine matrix that replaces `x` and `y`; for example, `[1, 0, 40, 0, 1, 20]` is x=40 y=20 |

`x` and `y` don't accept a `$token`.

### Size: w, h, fill, hug
| Attribute | Value |
|---|---|
| `w`, `h` | px, `$token`, `fill` (CSS `100%`, `flex: 1`) or `hug` (CSS `fit-content`) |
| `size` | px or `$token` for both width and height. On `text` and `text-path`, it is the **font size** |
| `width`, `height` | px only; set the number without changing `fill` or `hug` |
| `min-w`, `max-w`, `min-h`, `max-h` | px or `$token` |
| `aspect-ratio` | `[16, 9]`, both above 0; when one side fills the parent, the other follows the ratio |
| `lock-ratio` | bool; only affects manual resizing, not layout |

`fill` only works inside a parent with `layout`. Elsewhere, the side keeps its numeric size, or 0 if it has none. The default size is 0.

### Auto layout (flexbox)
```akd-fragment
frame "Bar" id="bar" w=fill h=hug
    layout=row justify=between items=center gap=12 px=16 py=8 { ... }
```

| Attribute | CSS name | Values | Default |
|---|---|---|---|
| `layout` | `flex-direction`, `display` | `row` (`horizontal`), `column` (`col`, `vertical`), `grid`, `none` | `none` |
| `gap` | `gap` | px or `$token`; negative values overlap children; no effect with `justify=between` | 0 |
| `row-gap` (`counter-gap`) | `row-gap` | px or `$token`; gap between wrapped lines or grid rows | `gap` |
| `justify` | `justify-content` | `start`, `center`, `end`, `between` (`space-between`), `around` (`space-around`), `evenly` (`space-evenly`) | `start` |
| `items` (`align-items`) | `align-items` | `start`, `center`, `end`, `stretch`, `baseline`, `between` (`space-between`) | `start` |
| `align-content` | `align-content` | same values as `items`; for wrapped lines and grids | `start` |
| `wrap` | `flex-wrap` | bool | false |
| `reverse-z` | | bool; draw the first child on top | false |
| `strokes-in-layout` | `box-sizing` | bool; strokes take up space | false |

`gap` and padding have no effect until you set `layout`. `items=between` only spreads wrapped lines; within a line, it behaves like `start`.

### Padding
`p` sets all four sides, `px` sets left and right, `py` sets top and bottom, and `pt`, `pr`, `pb`, `pl` set one side each. All of them accept px or a `$token`. `padding=[top, right, bottom, left]` takes exactly four numbers. There is no margin; use `gap` or a frame with padding instead.

### Children of an auto layout: grow, align-self, absolute
| Attribute | Value |
|---|---|
| `grow` | number, like CSS `flex-grow`; `w=fill` in a row is the same as `grow=1` |
| `align-self` | same values as `items` |
| `position` | `absolute` removes the child from the flow and positions it with `x` and `y`; `auto` (`relative`) is the default. `absolute=true` does the same as `position=absolute` |

### Grid
```akd-fragment
frame "Stats" id="stats" w=400 h=200
    layout=grid cols=[1fr, 1fr, 80] rows=[1fr, 1fr] gap=8 row-gap=16 {
  rect "Wide" id="stats.wide" w=fill h=fill
      grid-row=1 grid-col=1 col-span=2 fill=#dbeafe
  rect "Side" id="stats.side" w=fill h=fill
      grid-row=1 grid-col=3 row-span=2 fill=#bfdbfe
}
```

| Attribute | Value |
|---|---|
| `cols` (`grid-cols`), `rows` (`grid-rows`) | list of tracks: `120` or `120px`, `1fr` (any number with the unit `fr`), `auto`, `hug` |
| `grid-row`, `grid-col` | cell position, starting at **1**; without it, the child takes the next free cell |
| `row-span`, `col-span` | at least 1 |
| `grid-align-x`, `grid-align-y` | `start`, `center`, `end`, `stretch` inside the cell |

`gap` sets the space between columns, and `row-gap` the space between rows.

### Constraints (pinning)
Constraints control how a child outside auto layout responds when its parent is resized in an instance. Set `constraints-h=` and `constraints-v=`, or both with `constraints=[h, v]`. Values: `min` (left or top, the default), `center`, `max` (right or bottom), `stretch` (both sides), `scale`.

## Fills
```akd-fragment
rect "Card" id="card" w=200 h=100 fill=#ffffff
rect "Hero" id="hero" w=200 h=100 {
  fill linear(#3b82f6 0, #1e3a8a 1)
  fill #00000033 blend=multiply
}
```

The short form `fill=` takes a color, `$token`, or `@style`. For gradients, images, and paint attributes, use a `fill` directive in the body. Fills stack, with the **last one on top**. A shape without a fill is transparent. On shapes, `color=` is an alias of `fill=`. `fill=none` works only on `text` and in overrides; elsewhere, just leave the fill out.

### Paint kinds and attributes
You can use the same paints after `fill` and `stroke`, and in styles.

| Paint | Form |
|---|---|
| solid | `fill #ff0000`, `fill $brand`, `fill solid color=#ff0000`, `fill solid token="brand"` |
| gradient | `fill linear(...)`, `radial(...)`, `angular(...)`, `diamond(...)` |
| image | `fill image "<sha256>"` |
| pattern | `fill pattern "node-id"` |
| video | `fill video "<asset>" poster="<asset>"`; preserved but not rendered |
| other | `fill custom "KIND" kiwi("<base64>")`, or `{ ... }` or `null` as payload; written by import, not rendered |

| Attribute of every paint | Value | Default |
|---|---|---|
| `opacity` | 0 to 1; **ignored on a plain `$token` color**, which uses its own alpha (with a warning), but multiplied with the alpha of `$token/20%` | 1 |
| `visible` | bool | true |
| `blend` | blend mode, see [below](#blend-modes-and-masks) | `normal` |

### Gradients
```akd-fragment
fill linear(#3b82f6 0, #a855f7 0.5, #ec4899 1)
fill linear(#ffffff 0, #000000 1) angle=180deg
fill angular(#3b82f6 0, #ec4899 1) angle=0deg
stroke linear(#3b82f6 0, #ec4899 1) angle=45deg weight=2
fill linear(#ffffff 0, #000000 1) transform=[2, 0, -0.5, 0, 1, 0]
fill radial(#fde68a 0, #fde68a00 1) opacity=0.8
```

- A stop is a color followed by a position from 0 to 1, not a percentage. Token stops: `$brand 0`, `$brand #3b82f6 0`, or `#3b82f6 token="brand" 0`.
- `linear` (CSS `linear-gradient`) runs left to right. Add `angle=180deg` to run top to bottom.
- `angle` turns `linear`, `angular` and `diamond` gradients, in fills and strokes. It takes degrees clockwise, as in CSS: `0deg` runs up, `90deg` right (the default), `180deg` down, `270deg` left. The unit `deg` is optional, so `angle=180` means the same; there are no other units.
- Angles are measured in the unit box, which is then stretched to the size of the layer. So on a box that is not square, a diagonal `linear` goes corner to corner: `angle=135deg` equals CSS `to bottom right`, not CSS `135deg`.
- On `angular`, `angle` is where stop 0 starts, like `from` in CSS `conic-gradient(from 0deg, ...)`. On `diamond` it turns the shape about its center.
- `angle` on `radial` is an error, because turning it changes nothing. `angle` together with `transform` on one paint is an error too; keep one of them.
- `radial` starts at the center and ends at the middle of each side. `diamond` covers the same distance.
- `angular` (CSS `conic-gradient`) starts at 3 o'clock and runs clockwise; `angle=0deg` starts it at 12 o'clock, as in CSS.
- `transform=[a, b, c, d, e, f]` maps the box, from 0 to 1 on both axes, to gradient space. For `linear`, position = `a*x + b*y + c`. Use it for what an angle cannot say, such as a scale or an offset. `fmt` writes `angle=` instead wherever an angle gives exactly the same matrix, so `transform=[0, 1, 0, -1, 0, 1]` on a `linear` becomes `angle=180deg`.
- `interpolation`: `default`, `oklab`, `oklch`, `hsl`, `srgb-linear`; `hue`: `shorter`, `longer`, `increasing`, `decreasing`. Both are preserved in the `.fig` but not rendered; `check` and `render` warn with `GradientInterpolationNotDrawn`.

### Image fills
`fill image "<sha256>" scale=fill`. The asset is a file named `assets/<sha256>.png`, `.jpg`, `.jpeg`, or `.webp`, where the name is the SHA-256 of its contents. You can write just the hash or the full path. Any other name fails `check`.

| Attribute | Value | Default |
|---|---|---|
| `scale` | `fill` (CSS `cover`), `fit` (CSS `contain`), `crop`, `tile` | `fill` |
| `transform` | for `crop`: the visible part of the image, as fractions of its size; `[0.5, 0, 0.5, 0, 1, 0]` is the right half | whole image, stretched |
| `scaling-factor` | for `tile`: tile scale, where 1 is one px per image px | 1 |
| `rotation` | degrees; only quarter turns are rendered, and only in PNG | 0 |
| `filters` | `[exposure, contrast, saturation, temperature, tint, highlights, shadows]`; 0 leaves the image unchanged, and a saturation of -1 is grayscale | all 0 |

### Pattern fills
`fill pattern "tile" tile=grid scale=1 spacing=[0, 0] align-x=start align-y=start` repeats the node with that id. `tile` is `grid`, `horizontal-hexagonal`, or `vertical-hexagonal`. `spacing` is a fraction of the tile size. `align-x` and `align-y` are `start`, `center`, or `end`.

## Strokes
```akd-fragment
rect "Field" id="field" w=200 h=40
    stroke=#d1d5db stroke-width=1 stroke-align=inside
rect "Dashed" id="dashed" w=200 h=40 {
  stroke #3b82f6 weight=2 align=center cap=round join=round dash=[6, 4]
}
```

Strokes are the equivalent of a CSS `border` or `outline`. The short form goes in the node header: `stroke=` (color, `$token`, or `@style`), `stroke-width=` (alias `stroke-weight`; px or `$token`), and `stroke-align=`. If you set a width without a color, the stroke is black.

### Stroke attributes: align, cap, join, dash
The directive is `stroke <paint> key=value ...`. It accepts any paint from `akort-design docs paints`, along with that paint's attributes (`opacity`, `visible`, `blend`, ...). Strokes stack, with the last one on top.

| Attribute | Value | Default |
|---|---|---|
| `weight` (alias `width`) | px | 1 |
| `align` | `inside`, `center`, `outside` | `inside` |
| `cap` (CSS `stroke-linecap`) | `none` (CSS `butt`), `round`, `square`, `line-arrow`, `triangle-arrow`, `triangle-filled`, `diamond`, `circle` | `none` |
| `join` (CSS `stroke-linejoin`) | `miter`, `bevel`, `round` | `miter` |
| `miter` | miter limit | 4 |
| `dash` (CSS `stroke-dasharray`) | `[on, off, ...]` in px | solid |

A `line` always draws its stroke on its upper side, regardless of `align`. To center a stroke on a line, use a `vector` with `align=center`. To add an arrowhead at one end only, use `vertex` rows; see `akort-design docs nodes`.

### Border on individual sides
Set `stroke-weights=[top, right, bottom, left]` in the header together with a stroke color. For example, `stroke=#e5e7eb stroke-weights=[0, 0, 1, 0]` is a bottom border. Works on frames, artboards, sections, rects, images, components, and instances.

### Variable width strokes
Add one `width-point <position> ascent=1 descent=1 segment=0` line per point, where the position runs from 0 to 1 along the stroke. `ascent` and `descent` set how far the stroke extends on each side, in stroke weights: 0.5 on both sides gives an even stroke, and 0 tapers to a point. `segment` is a whole number written by import. Strokes with more than 1024 points are drawn at an even width, with a warning.

```akd-fragment
vector "Swoosh" id="swoosh" w=180 h=1 path="M 0 0 L 180 0" {
  stroke #111827 weight=12 align=center
  width-point 0 ascent=0 descent=0
  width-point 0.5 ascent=0.5 descent=0.5
  width-point 1 ascent=0 descent=0
}
```

### Dynamic, wavering strokes
`dynamic-stroke frequency=1 wiggle=0 smoothen=0 seed=1` gives the stroke a hand-drawn look. The first three values shown are the defaults, and without `wiggle` the stroke doesn't change. `wiggle` is measured in stroke weights and capped at 1024. `seed=` is shorthand for a separate `stroke-seed 1` line. Seeds are 64-bit whole numbers.

## Corners
`radius=12`, `radius=$card`, or `radius=[top-left, top-right, bottom-right, bottom-left]` (CSS `border-radius`). Works on frames, artboards, sections, rects, images, components, and instances; `polygon` and `star` use the first value. `rect` and `rounded-rect` behave the same. For a pill shape, use at least half the height.

### Corner smoothing (squircle)
`corner-smoothing=0.6` (0 to 1, default 0) matches Figma's corner smoothing; 0.6 gives the iOS look. Values above 1, or too large for the space next to the corner, are clamped.

## Blend modes and masks
### Blend modes
Set `blend=` on a node (default `pass-through`), a paint, or an effect (default `normal`). The CSS equivalent is `mix-blend-mode`.

`pass-through`, `normal`, `darken`, `multiply`, `linear-burn` (plus darker), `color-burn`, `lighten`, `screen`, `linear-dodge` (plus lighter), `color-dodge`, `overlay`, `soft-light`, `hard-light`, `difference`, `exclusion`, `hue`, `saturation`, `color`, `luminosity`.

### Masks and clipping
```akd-fragment
group "Avatar" id="avatar" w=80 h=80 {
  ellipse "Shape" id="avatar.shape" w=80 h=80 fill=#000000 mask=alpha
  rect "Photo" id="avatar.photo" w=80 h=80 fill=#3b82f6
}
```

A mask clips the **siblings that come after it** in the same parent, so put it first. The mask itself isn't drawn.

In a header: `mask=alpha` (or `true`), `mask=vector` (outline only), `mask=luminance` (brightness), `mask=false`. In a body: `mask`, which means `alpha`, or `mask vector` and so on.

To clip children to a frame's box, use `clip=true` on the frame instead.

## Effects
Effects are directives in a node's body or in an `effect` style; there is no short form such as `shadow=`. To apply a shared effect, use `effect=@name`; see `akort-design docs tokens`.

| Figma or CSS name | `.akd` keyword |
|---|---|
| `drop-shadow`, `box-shadow`, drop shadow | `shadow` |
| inner shadow, `box-shadow: inset` | `inner-shadow` |
| `layer-blur`, `filter: blur()` | `blur` |
| `background-blur`, `backdrop-filter: blur()` | `backdrop-blur` |
| progressive blur | `blur` or `backdrop-blur` with `start-radius` |
| noise, grain | `noise mono`, `noise duo`, `noise multi` |
| texture | `texture` |
| glass, liquid glass | `glass` |

Every effect also accepts `visible` (bool, default true) and `blend` (a blend mode, default `normal`). `shadow` and `inner-shadow` take a color token, with or without an [alpha](#fade-a-color-with-tokenalpha); the colors of `noise` and `glass` must be literals.

### Drop shadow and inner shadow
`shadow x=0 y=4 blur=12 spread=0 color=#00000026`

| Attribute | Value | Default |
|---|---|---|
| `x`, `y` | offset in px | 0 |
| `blur` (alias `radius`) | px, up to 16384 | 0 |
| `spread` | px | 0 |
| `color` | color with alpha, `$token`, or `$token/<alpha>` | opaque black |
| `color-token` | `$token` or `"token"`, for names that `$` can't spell; wins over a literal `color` | |
| `behind` | bool, for `shadow`: show the shadow through a transparent node | false |

`inner-shadow` accepts the same attributes, but `behind` has no effect on it.

```akd-fragment
rect "Card" id="card" w=160 h=80 radius=12 fill=#ffffff {
  shadow y=1 blur=2 color=#0000000f
  shadow y=8 blur=24 spread=-4 color=#00000026
  inner-shadow y=1 color=#ffffffcc
}
```

### Layer blur and background blur
`blur 8` blurs the node itself; `backdrop-blur 20` blurs whatever is behind it. The number is the radius in px and can also be written as `radius=8`. Radii above 16384 are drawn as 16384. A background blur is visible only through a fill that isn't fully opaque.

### Progressive blur
`blur 24 start-radius=0 start=[0.5, 0] end=[0.5, 1]`; `backdrop-blur` works the same way. Setting any of these three attributes makes the blur progressive: it grows from `start-radius` (default 0) at `start` (default `[0.5, 0]`) to the main radius at `end` (default `[0.5, 1]`). Points are fractions of the box, from 0 to 1.

### Noise
`noise duo size=2 density=0.4 color=#000000 secondary-color=#ff0000 seed=7`. The kind (`mono`, `duo`, or `multi`) is required and comes first.

| Attribute | Kinds | Value | Default |
|---|---|---|---|
| `size` | all | grain size: a number or `[x, y]`, above 0 | 1 |
| `density` | all | 0 to 1 | 0.5 |
| `color` | `mono`, `duo` (accepted on `multi`) | color | black |
| `secondary-color` | `duo` | color | red |
| `opacity` | `multi` | 0 to 1 | 1 |
| `seed` | all | 32-bit whole number | 0 |

Noise is applied to what the node paints, so the node needs a fill. Renders report `NoiseEffectApproximated` because Figma's grain depends on the graphics card.

### Texture
`texture size=2 radius=4 clip=true seed=3` roughens the node.

| Attribute | Value | Default |
|---|---|---|
| `size` | number or `[x, y]`, above 0 | 1 |
| `radius` | strength in px, 0 to 512; 0 has no effect | 4 |
| `clip` | bool; stay inside the shape | true |
| `seed` | 32-bit whole number | 0 |

At most 16 textures are drawn per node.

### Glass
`glass depth=20 refraction=0.8 light=0.5 angle=45 dispersion=0.5 frost=0`

| Attribute | Meaning | Default |
|---|---|---|
| `depth` | depth of the glass edge, in px | 20 |
| `refraction` | refraction strength | 0.8 |
| `light` | highlight strength | 0.5 |
| `angle` | light direction, in degrees | 45 |
| `dispersion` | color fringing | 0.5 |
| `frost` | background blur, in px | 0 |
| `bevel`, `reflection` | extra rim and reflection; approximated, with a warning | 0 |

Glass refracts whatever is behind the node, so give the node a transparent fill and place something under it.

Glass isn't drawn on `text`, `text-path`, `icon`, or `line`. It is preserved in the `.fig`, and `check` warns with `glass-not-drawn` and `render` with `GlassNotDrawn`. Put the glass on a frame or shape behind the layer instead.

SVG export doesn't support glass, noise, texture, or background blur, and warns when it leaves them out.

### Raw effects: effect-exotic
`effect-exotic "KIND" kiwi("<base64>")`, or `{ ... }` or `null` as payload. Import writes this for effects that have no keyword of their own. Don't write it by hand.

## Text
```akd-fragment
text "Sign in" id="title" font="Inter" size=20 weight=600
    line-height=28px fill=#111827
```

The string is the text content. Use `name=` to name the layer and `content=` to replace the string. `\n` starts a new line. Text is black by default; `fill=none` makes it invisible.

### line-height needs a unit
**`line-height` takes `24px`, `150%`, or `auto`. A bare number is an error**: `line-height=24` and `line-height=1.5` both fail. For the CSS value `1.5`, write `150%`. The default is `auto`.

### Font, size, weight, spacing
These attributes work on `text`, `text-path`, and `span`, and in `text` styles.

| Attribute | CSS or Figma name | Value | Default |
|---|---|---|---|
| `font` | `font-family` | string | `"Inter"` |
| `size` | `font-size` | px; on a node, also `$token` | 14 |
| `weight` | `font-weight` | whole number such as 700 | 400 |
| `italic` | `font-style: italic` | bool | false |
| `font-style` | style name in Figma | string such as `"Bold"` | `"Regular"` |
| `line-height` | `line-height` | `24px`, `150%`, `auto` | `auto` |
| `letter-spacing` | `letter-spacing`, tracking | a bare number in px, or a percentage of the font size such as `-2%` | 0 |
| `color` | `color` | color or `$token` | black |
| `color-token` | | `$token` or `"token"` | |
| `case` | `text-transform` | `original`, `upper`, `lower`, `title`, `small-caps`, `small-caps-forced` | `original` |
| `leading-trim` | `text-box-trim` | `none`, `cap-height` | `none` |
| `axes` | `font-variation-settings` | `{wght=650, slnt=-4}`, with four-letter tags | |
| `opentype` | `font-feature-settings` | `{tnum=1, ss01=1}` | |

On text, `fill=` and `color=` set the same paint, so use only one. Giving them different values is an error. Gradients go in the body: `fill linear(...)`.

`font-size`, `font-weight`, and `font-family` aren't attributes. The first two exist only in `override ... layer { }`.

### Text box: align, auto-resize, truncate
| Attribute | Value | Default |
|---|---|---|
| `align` (CSS `text-align`) | `left`, `center`, `right`, `justified` (`justify`) | `left` |
| `align-v` (CSS `vertical-align`) | `top`, `center`, `bottom` | `top` |
| `auto-resize` | see below | `none` |
| `max-lines` (CSS `line-clamp`) | whole number; later lines are hidden, with an ellipsis only if `auto-resize` truncates | |
| `paragraph-spacing`, `paragraph-indent` | px | 0 |
| `hanging-punctuation` | bool; preserved, but doesn't affect layout | false |

| `auto-resize` | Behavior |
|---|---|
| `none` | fixed `w` and `h`; text that sets neither is sized to its content |
| `width-and-height` | grows with the text, one line per paragraph |
| `height` | fixed `w`; wraps and grows downward |
| `truncate` | fixed box; cut off with an ellipsis (CSS `text-overflow: ellipsis`) |
| `height-truncate`, `width-and-height-truncate` | grows up to `max-lines`, `max-w`, or `max-h`, then adds an ellipsis |

For a paragraph in auto layout, use `w=fill auto-resize=height`.

### Underline and strikethrough
| Attribute | Value | Default |
|---|---|---|
| `decoration` (CSS `text-decoration`) | `none`, `underline`, `strikethrough` | `none` |
| `decoration-style` | `solid`, `dotted`, `wavy` | `solid` |
| `decoration-color` | color | the text color |
| `decoration-thickness`, `underline-offset` | a bare number in px, or a percentage of the font size such as `10%` | from the font |
| `skip-ink` | bool; preserved, but the line is drawn without gaps | |

### Rich text with span
```akd-fragment
text "Read the " id="note" size=16 line-height=150% fill=#111827 {
  span "terms" weight=700 color=#2563eb link="https://example.com"
  span " first."
}
```

- `span "text"` **appends** its text to the content and inherits the node's style. Prefer this form.
- `span start=0 end=4 ...` styles a range of the existing text, measured in UTF-8 bytes, with `end` excluded. It starts from the **defaults** (Inter, 14 px), so set the font, size, and color again.

### Links
Use `link="https://..."` for a URL or `link-to="node-or-page-id"` for a place in the design, but not both. `link-new-tab=true` requires one of them. `link=none` removes the link in a span. Links work on `text`, `text-path`, and `span`.

### Lists, bullets and numbering
Use `list=unordered`, `list=ordered`, or `list=none` for all lines, or give one entry per line with an optional level starting at 1: `list=[ordered, unordered 2, none]`. The last entry also applies to any remaining lines. Having more entries than lines is an error.

### Text on a path
`text-path "Around the bend" id="curve" w=200 h=80 path="M 0 80 C 40 0 160 0 200 80" size=16 fill=#111827`. It accepts the text attributes plus `path`.

## Icons and images
### Icon
`icon "check" id="ok" size=20 color=#16a34a`. The string, or `icon="check"`, is the name of a bundled icon; list the names with `akort-design icons [query]`. An unknown name fails `check`, which suggests similar names; `render` skips the icon and warns with `UnknownIconName`. For icons, `color=` and `fill=` mean the same thing. The default is black.

### Image
`image "<sha256>" id="photo" w=320 h=200`, or `image "Photo" id="photo" src="assets/<sha256>.png" ...` (`asset=` is the same as `src=`). The image covers the box. Store the file in `assets/`, named after the SHA-256 of its contents. For `fit`, `crop`, `tile`, or filters, use a `rect` with an image fill; see `akort-design docs paints`.

## Vectors and booleans
### Ellipse, arc, line, polygon, star
| Keyword | Attribute | Value | Default |
|---|---|---|---|
| `ellipse` | `arc` | `[start, end, inner]`; angles in **radians**, clockwise from 3 o'clock; `inner`, from 0 to 1, is the size of the hole | whole ellipse |
| `line` | `w` | length; use `rotation=` to change the angle | |
| `polygon` | `sides` (alias `points`) | up to 1024 | 3 |
| `star` | `points` (alias `sides`) | up to 1024 | 5 |
| `star` | `inner-radius` | 0 to 1 | 0.382 |

For example, a half ring: `ellipse "Gauge" id="gauge" w=80 h=80 arc=[3.1416, 6.2832, 0.7] fill=#3b82f6`.

### Vector path
`vector "Tick" id="tick" w=24 h=24 path="M 4 12 L 10 18 L 20 6"` takes SVG path data, absolute or relative, in the node's px coordinates. `winding=evenodd` (or `odd`) cuts holes; every other value means non-zero, the default. Malformed path data fails both `check` and `render`.

### Vertex: caps and corners of individual points
```akd-fragment
vector "Arrow" id="arrow" w=100 h=40 path="M 0 0 L 50 40 L 100 0" {
  stroke #111827 weight=2 align=center
  vertex first cap=round
  vertex 1 radius=8
  vertex last cap=line-arrow join=round
}
```

`vertex <n>` counts from 0; `first` and `last` also work. Attributes: `cap` and `join` (same values as in `akort-design docs strokes`), and `radius`, at least 0. The `path` must be in the header. Use one row per vertex.

### Boolean operations
`boolean "Ring" id="ring" op=subtract w=40 h=40 fill=#111827 { shapes }`. `op` is `union` (default), `subtract` (the first shape minus the later ones), `intersect`, or `exclude`. The result uses the fill and stroke of the `boolean` itself; those of the shapes inside aren't drawn.

### Geometry written by import
Import writes these attributes to reproduce a `.fig` exactly. Don't write them by hand, and delete them if you change `path`.

| Attribute | Content |
|---|---|
| `paths`, `path-windings` | several paths and a winding rule for each |
| `outline`, `outlines` | the path before corner rounding |
| `stroke-path`, `stroke-paths` | stroke center lines |
| `baked-stroke-path`, `baked-stroke-paths`, `baked-stroke-windings` | final stroke outlines |
| `vector-network-blob`, `fill-geometry-blobs`, `stroke-geometry-blobs` | indexes of binary blobs in the envelope |
| `matrix` | exact rotation values; must agree with `rotation` and the flips |

## Tokens, modes and styles
```akd
design "Themed" version=1 {
  tokens "Theme" modes=[light, dark] default=light {
    color surface  = #ffffff dark=#111318
    color text.primary = #111827 dark=#f3f4f6
    color accent   = #3b82f6
    color focus    = $accent
    space pad.md   = 16
    radius card    = 12
    string cta     = "Buy now" description="Main button"
  }
  styles {
    paint panel fill=$surface
    text body font="Inter" size=14 line-height=150%
    effect raised { shadow y=2 blur=8 color=#00000026 }
  }
  artboard "Shop" id="shop" w=320 h=200 fill=$surface
      layout=column p=$pad.md gap=8 {
    frame "Card" id="shop.card" w=fill h=hug layout=column p=$pad.md
        radius=$card fill=@panel effect=@raised {
      text "Hello" id="shop.card.title" text-style=@body color=$text.primary
    }
  }
}
```

A token corresponds to a Figma variable, and a `tokens` block to a variable collection.

### Token types
`<type> <name> = <default value> <mode>=<value> ...`

| Type | Value |
|---|---|
| `color` | color |
| `float` (alias `number`) | number |
| `space`, `radius`, `size` | number; the type records its intended use |
| `string` (alias `text`) | string |
| `bool` (alias `boolean`) | `true`, `false` |

Token names use dot-kebab-case. A value can refer to another token: `$name` in the same collection, or `$Other.name` or `alias("Other", "name")` in another one.

After the values, you can add `description="..."`, `scopes=[...]`, and platform-specific code names: `code-web="--surface"`, `code-android="..."`, `code-ios="..."`.

Scopes control where Figma offers the variable: `all`, `text-content`, `corner-radius`, `width-height`, `gap`, `all-fills`, `frame-fill`, `shape-fill`, `text-fill`, `stroke`, `stroke-width`, `effect-size`, `effect-color`, `opacity`, `font-style`, `font-family`, `font-size`, `line-height`, `letter-spacing`, `paragraph-spacing`, `paragraph-indent`, `font-variations`, `transform`, `color-opacity`.

### Modes: light and dark
- `modes=[light, dark]` declares the modes. `default=light` sets the default; otherwise, it is the first mode. The value after `=` belongs to the default mode.
- Using an undeclared mode name creates that mode, so a typo such as `drak=#000` adds a new mode instead of failing.
- If a token has no value for a mode, the default mode's value is used, with a warning.
- To render a specific mode, use `--mode Theme=dark`.
- To fix the mode of a node and its children, use `mode="Theme:dark"` in the header or `mode Theme = dark` in the body. An unknown mode is an error.

### Use a token with $ref
Write `fill=$surface`, `$Theme.surface` to name the collection, or `$t.surface` with an import alias (see `akort-design docs header`). These attributes accept a `$token`:

`fill`, `stroke`, `color`, `color-token`, `opacity`, `radius`, `stroke-width`, `w`, `h`, `size`, `min-w`, `max-w`, `min-h`, `max-h`, `gap`, `row-gap`, `p`, `px`, `py`, `pt`, `pr`, `pb`, `pl`, plus `bg` on a page, and paints, gradient stops, and the `color` of a `shadow` or `inner-shadow` in a body.

All other attributes take literal values, including `x`, `y`, `weight`, `line-height`, `padding`, `rotation`, and the colors of `noise` and `glass`. An unknown token is an error, and so is a non-color token where a color is needed (`must resolve to Color`). Elsewhere, such as in `w` or `gap`, a token whose type is wrong in any mode has no effect: `check` fails with `token-type-mismatch`, and `render` warns with `TokenTypeMismatch`.

### Fade a color with $token/<alpha>
```akd
design "Faded" version=1 {
  tokens "Theme" modes=[light, dark] {
    color bg    = #ffffff dark=#111318
    color ink   = #17251d dark=#000000
    color brand = #166534 dark=#4ade80
    color line  = $brand/12.5%
  }
  page "Home" id="home" bg=$bg {
    artboard "Hero" id="hero" w=320 h=160 fill=$bg {
      rect "Glow" id="hero.glow" x=24 y=24 w=272 h=112 radius=16 {
        fill linear($brand 0, $brand/0 1)
        stroke $line weight=1
        shadow y=8 blur=24 color=$ink/20%
      }
    }
  }
}
```

Write the alpha right after the name, without spaces: a percentage such as `$ink/20%` or `$ink/12.5%`, or a number from 0 to 1 such as `$ink/0.2`. `/1` means 100%, not 1%. `fmt` always writes a percentage. A value out of range, such as `$ink/20` or `$ink/120%`, is an error.

- The alpha multiplies the token's own alpha: if `ink` is `#00000080`, `$ink/50%` has an alpha of about 25%. The color still follows the mode, the theme, and `--mode`.
- It works wherever a color token does: `fill`, `stroke`, text, `span`, and icon colors, gradient stops, `shadow` and `inner-shadow`, instance overrides, page backgrounds, and the value of another color token. Everywhere else, such as in `p` or `opacity`, it is an error. Literal colors take no `/<alpha>`; write `#17251d33` instead.
- `opacity` on the same paint multiplies as well: `fill $ink/20% opacity=0.5` is `$ink/10%`. The same goes for a paint colored by `bind fill = $ink/20%`.
- A token name can't end in a percentage in braces, such as `"x{20%}"`, because the quoted form of a faded token ends that way. Other braces are fine.

Figma can't fade a variable, so the `.fig` holds a generated variable for each token and alpha, with a value for every mode: `$brand/20%` becomes `brand-alpha-20`, and `$brand/12.5%` becomes `brand-alpha-12_5`. Import turns it back into the token with its alpha, unless someone changed the variable in Figma. In a node, it is written in the quoted form, `token="Theme/brand{20%}"`, which means the same as `$brand/20%`.

A page background that uses a token is a plain color in the `.fig`. It no longer follows the variable there, and `build` warns with `PageBackgroundTokenNotExported`. `sync-back` keeps the token as long as the page still has that color. If the color was changed in Figma, the new color replaces the token, with the warning `PageBackgroundTokenReplaced`.

### Bind other fields
To bind a field that has no attribute, write `bind <field> $token` in the body. Put the field in quotes if it contains brackets:

| Field | Token type |
|---|---|
| `visible` | bool |
| `text.content` | string |
| `text.color`, `"text.runs[0].color"` | color |
| `"fills[1].color"`, `"strokes[0].color"`, `"fills[0].stops[1].color"` | color |
| `corner_radius.top_left`, `.top_right`, `.bottom_right`, `.bottom_left` | number |
| `border_top_weight`, `border_right_weight`, `border_bottom_weight`, `border_left_weight` | number |
| `grid_row_gap`, `grid_column_gap` | number |
| `opacity_percent` | number from 0 to 100, as Figma stores it |
| `font_family`, `font_style`, `line_height`, `letter_spacing`, `paragraph_spacing`, `paragraph_indent` | preserved in the `.fig`, but not applied when rendering |

An unknown field has no effect: `check` fails with `unknown-bind-field`, and `render` warns with `UnknownBindField`.

### Shared styles with @ref
| In `styles { }` | On a node |
|---|---|
| `paint name fill=#fff`, or `paint name { fill linear(...) }` | `fill=@name`, `stroke=@name` |
| `text name font="Inter" size=14 ...` (any font attribute from `akort-design docs typography`) | `text-style=@name` |
| `effect name { shadow ... }` | `effect=@name` |
| `grid name { layout-guide ... }` | `grid=@name` |

- Short form: a bare `@name` in the header means `text-style=@name` on text and `fill=@name` elsewhere.
- In a body, use `style fill = @name`, with one of the keys `fill`, `stroke`, `text`, `effect`, or `grid`.
- Style names use dot-kebab-case. Styles also accept `description`, `description-html`, and `docs`.
- A style overrides a fill set directly on the node.

### Theme overrides
A file in `themes/`, applied with `render --theme themes/brand.akd`, replaces token values:

```akd-fragment
use "tokens/base.akd" as t
theme-override dark base="Theme" {
  surface = #000022
  color accent = #22d3ee description="Brand"
}
```

Write `theme-override <mode> base=<collection>` or `theme-override <collection> mode=<mode>`. `collection=` is an alias of `base=`, and `theme` of `theme-override`. The type before a name is optional. Every token must already exist in the collection; an unknown one is an error.

## Components, variants and instances
```akd
design "Buttons" version=1 {
  component "Button" id="button" w=hug h=40
      layout=row items=center gap=8 px=16 radius=8 fill=#2563eb {
    icon "check" id="button.icon" size=16 color=#ffffff
    text "Button" id="button.label" size=14 weight=600 fill=#ffffff
  }
  artboard "Form" id="form" x=300 w=320 h=120 fill=#ffffff {
    instance "button" id="form.save" x=24 y=24 {
      override "button.label" text="Save"
      override "button.icon" visible=false
      override "button" fill=#15803d
    }
  }
}
```

- Component names use PascalCase (`^[A-Z][A-Za-z0-9]*$`), except for [variants](#variants-and-component-sets).
- `instance "button"` refers to the component by id or name. `instance "Save button" component="button"` also names the layer. For an imported component, use `component="alias.button"`.
- An instance inherits its component's size and appearance. `w`, `h`, `fill`, and other attributes in the instance's header override them.
- `opacity` and `radius` in the header replace the component's values; they are not multiplied or combined. This includes the defaults: `opacity=1` makes an instance of a half-transparent component opaque, and `radius=0` makes its corners sharp. Leave the attribute out to inherit.
- A top-level `internal-components { component ... }` block holds components that don't appear on any page. Each file can have one, containing only `component` and `component-set`.
- A component can't contain itself.

### Variants and component sets
```akd-fragment
component-set "Chip" id="chip" w=200 h=32 {
  component "State=Default" id="chip.default" w=80 h=32
      radius=16 fill=#e5e7eb {}
  component "State=Selected" id="chip.selected" x=100 w=80 h=32
      radius=16 fill=#2563eb {}
}
instance "chip" id="filters.active" y=100 { override "State" prop="Selected" }
```

Variants are the components in a set, named `Property=Value, Property=Value`. `check` accepts these names only for direct children of a set; all other component names use PascalCase. An empty key or value, a repeated key, or a stray comma is an error (`variant-name-format`).

Select a variant with `override "State" prop="Selected"` or the shorter `override State="Selected"`. To set several properties at once, use `override variant={State: "Selected", Size: "Small"}`. You can also name the variant directly: `instance "chip.selected"`. If you don't choose a variant, the first one is used. If nothing matches, the first one is also used, with the warning `VariantFallbackToFirst`.

### Instance overrides
Inside an `instance`, write `override "<target>" <change>`, with one change per line.

The target is a layer id (`"button.label"`), the component's own id for its root, or a path such as `"nested-instance-id/layer-id"` for a layer in a nested instance. Layer names don't work. **A target that matches nothing has no effect**: `check` fails with `override-target-not-found`, and `render` warns with `OverrideTargetNotFound`. If the layer exists but isn't shown, because it belongs to another variant or a filled slot, you only get the warning `OverrideTargetNotShown`.

| Change | Effect |
|---|---|
| `text="..."` | replace the text |
| `visible=false` | hide or show the layer |
| `fill=#fff`, `fill=$token`, `fill=none`, `color=$token` | replace all fills; `color=` means `fill=` |
| `{ fill ... fill ... }` | replace all fills, using any paint |
| `stroke=#fff` | replace the stroke paint |
| `stroke-paints { paint ... }` (or `fill ...`), `stroke-paints=[]` | replace the stroke with any paint, or remove it |
| `opacity=0.5` | set the opacity |
| `size=[w, h]` | set the size |
| `icon="name"`, `image="<sha256>"` | replace the icon or image |
| `component="other"` | swap the component of a nested instance |
| `prop=value`, or `<target>=value` | choose a variant |
| `layer { ... }` | change anything else, see below |

### Layer overrides: font, padding, sizing
```akd-fragment
override "card.title" layer {
  font-size=18 font-weight=700 line-height=130% max-lines=2 truncate=true
}
override "card.body" layer { gap=4 pt=8 w=fill h=hug }
```

| Keys in `layer { }` | Value |
|---|---|
| `name`, `locked`, `lock-ratio` | string, bool, bool |
| `w`, `h` | only `fixed`, `hug`, or `fill` (the layer needs a parent with `layout`); for numbers, use `size=[w, h]` |
| `pt`, `pr`, `pb`, `pl`, `gap`, `row-gap` | px |
| `stroke-weight` | px |
| `aspect-ratio` | `[w, h]` or `none` |
| `arc` | same as on `ellipse` |
| `font`, `font-style`, `font-weight`, `font-size`, `italic`, `line-height`, `letter-spacing` | same as on text, except that text uses `size` and `weight` where overrides use **`font-size`** and **`font-weight`** |
| `align`, `align-v`, `list` | same as on text |
| `auto-resize` | `none`, `width-and-height`, `height` |
| `truncate`, `max-lines` | bool; whole number, where 0 removes the limit |
| `link`, `link-to`, `link-new-tab` | same as on text; `link=none` removes the link |
| `export` | `export png scale=2` adds a preset; `export=none` removes all presets |
| `layout-guides` | only `none` |

### Component props
```akd-fragment
component "Badge" id="badge" w=80 h=24 {
  prop "label" type=text default="New"
  prop "tone" type=variant default="Info" options=["Info", "Warning"]
  text "New" id="badge.label" fill=#111827 { prop-ref TEXT_DATA="label" }
}
```

`type` is `boolean` (`bool`, the default), `text` (`string`), `instance-swap`, or `variant`. `default` is a string, number, bool, `null`, list, or object. `options` is a list of strings for `variant`.

`prop-ref <field>="<prop>"` connects a layer to a prop. Fields: `TEXT_DATA`, `VISIBLE`, and `OVERRIDDEN_SYMBOL_ID` (the component of an instance). An instance sets the prop with `override "@prop:label" text="Hot"`, or with `visible=` or `component=`.

If a name matches no prop, `check` fails with `override-property-missing` and `render` warns with `OverridePropertyMissing`. Imported props use Figma ids: `prop "label#1:5"`, `prop-ref TEXT_DATA="1:5"`, `override "@prop:1:5"`. A `default` doesn't change any layer by itself.

### Slots
A slot is a placeholder in a component that each instance can fill with its own layers.

```akd
design "Dialog" version=1 {
  component "Dialog" id="dialog" w=320 h=hug layout=column gap=12 p=16
      radius=12 fill=#ffffff {
    text "Title" id="dialog.title" size=16 weight=600 fill=#111827
    slot "body" {
      rect "Default" id="dialog.default" w=fill h=40 fill=#e5e7eb
    }
  }
  artboard "Screen" id="screen" x=400 w=400 h=300 fill=#9ca3af {
    instance "dialog" id="screen.dialog" x=40 y=40 {
      slot "body" {
        text "Are you sure?" id="screen.dialog.body" fill=#374151
      }
    }
  }
}
```

In the component, `slot "body" { ... }` defines the default content. In an instance, the same block replaces it, and `slot "body"` without braces leaves the slot empty. Setting `slot="body"` on a child of the instance has the same effect as the block, and several children can share a slot this way. An unknown slot, or two `slot` blocks for the same slot in one instance, is an error.

## Guides, exports and annotations
Nothing in this section affects rendering.

### Layout guides (column grid) and rulers
Figma calls these layout grids. For grid layouts that position children, use `layout=grid`; see `akort-design docs layout`.

```akd-fragment
layout-guide columns count=12 margin=16 gutter=24
layout-guide grid size=8 color=#ff00001a
ruler x=432
```

Follow `layout-guide` with `columns`, `rows`, or `grid`:

| Attribute | Value | Default |
|---|---|---|
| `from` | `stretch`, `start`, `center`, `end` | `stretch` |
| `count` | whole number, or `auto` to fit as many as possible | 5 |
| `margin` | px, only with `from=stretch` | 0 |
| `offset` | px, only with `start`, `center`, or `end` | 0 |
| `size` | width of a column or cell, in px | 10 |
| `gutter` | space between columns, in px | 20 |
| `color` | color | `#ff00001a` |
| `visible` | bool | true |

To set a number from a token, use `count-token=$n`, `margin-token`, `offset-token`, `size-token`, or `gutter-token`. `ruler x=` or `ruler y=` adds a single guide line. To share guides, define a `grid` style; see `akort-design docs tokens`.

### Export presets
`export png scale=2 suffix="@2x"`. Presets are stored for Figma's Export section. They don't affect the `render` command, which has its own flags.

Formats: `png`, `jpeg`, `svg`, `pdf`, `mp4`, `gif`, `webm`, `lottie`, `dotlottie`. `jpg` and `webp` aren't supported.

| Attribute | Value | Default |
|---|---|---|
| `scale`, `width`, `height` | set only one, above 0 | `scale=1` |
| `suffix` | string | empty |
| `contents-only` | bool | true |
| `absolute-bounds` | bool | false |
| `color-profile` | `document`, `srgb`, `display-p3-v4`, `cmyk` | `document` |
| `bicubic` | bool | true |
| `quality` | number | |
| `outline-text`, `data-names`, `stroke-masks`, `animated` | bool | for `svg`: true, false, false, false |
| `ids` | `if-needed`, `always` | for `svg`: `if-needed` |
| `print`, `crop-marks` | bool, for PDF | |
| `frame-rate`, `loop-count` | whole number | |
| `frame-rate-ratio` | `[30000, 1001]` | |
| `duration` | number | |
| `background` | `solid`, `transparent`, `grid` | |
| `codec` | `h264`, `av1`, `vp9` | |

The value `unset` (`suffix=unset`) records that a `.fig` doesn't specify the attribute. Import writes it.

### Descriptions and documentation links
Nodes and styles accept `description="Plain text"`, `description-html="<p>...</p>"` (written by import), and `docs="https://..."` or `docs=["https://a", "https://b"]`. Tokens accept only `description`.

### Code Connect
```akd-fragment
code-connect "button" source="src/button.tsx" component="Button" label=react
    props={label=children} {
  prop tone = variant
}
```

Use `code-connect` at the top level, followed by a node id. `source` is required. `label` is `gpui` (default), `react`, `swiftui` (`swift-ui`, `swift_ui`), `compose` (`kotlin-compose`, `kotlin_compose`, `kotlincompose`), or any other text. `props={...}` and `prop` lines in the body are two ways to write the same mapping from design to code.

## Limits
Exceeding a limit is an error that names it, such as `MAX_NODES`. Use `[limits]` in `akdesign.toml` to lower a limit or raise it up to its maximum; larger values are clamped, and 0 is an error. `profile = "large_file"` (or `"default"`) sets all limits at once, like `--large-file` on the command line. If you use both `--large-file` and the manifest, the higher value applies.

### All limits: nodes, files, images, rendering, .fig, MCP
| Key | Default | Maximum |
|---|---|---|
| `max_source_bytes`, one source file | 4 MiB | 32 MiB |
| `max_ast_depth`, nesting | 128 | 256 |
| `max_nodes` | 5,000 | 100,000 |
| `max_artboards` | 64 | 2,048 |
| `max_project_files` | 256 | 4,096 |
| `max_project_total_bytes`, without images | 32 MiB | 256 MiB |
| `max_expanded_instances`, `max_instance_depth` | 10,000 and 32 | 200,000 and 64 |
| `max_image_edge`, `max_render_edge` | 16,384 px | same |
| `max_image_decoded_bytes` | 128 MiB | same |
| `max_render_pixels` | 67,108,864 (CPU: 33,554,432) | same |
| `max_peak_request_bytes` | 512 MiB | same |
| `max_overlap_checks`, `max_overlap_reports` | 100,000 and 500 | 500,000 and 2,000 |
| `default_max_matrix` | 16 | 256 |
| `max_fig_input_bytes`, `max_fig_container_bytes` | 16 MiB and none | 64 MiB and none |
| `max_zip_uncompressed_bytes`, `max_zip_entries` | 64 MiB and 1,024 | 128 MiB and 8,192 |
| `max_kiwi_decompressed_bytes`, `max_zstd_window_bytes` | 64 MiB and 8 MiB | 64 MiB and 16 MiB |
| `max_schema_defs`, `max_node_changes` | 2,048 and 50,000 | 8,192 and 100,000 |
| `max_mcp_request_bytes`, `max_mcp_response_bytes` | 256 KiB and 4 MiB | 1 MiB and 8 MiB |
| `max_inspector_json_bytes`, `max_inspector_depth` | 1 MiB and 16 | same |

Two limits are fixed: 1024 polygon sides, and 16 MiB for an encoded image that isn't a PNG.
