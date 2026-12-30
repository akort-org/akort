# The .akd language

Specification of version 1.2.0. An `.akd` file is a static description of a design, without expressions or loops. All words are lowercase; there is no `Canvas`, `Rect` or `BooleanOp`.

In the tables, a name in brackets, as in `row` (`horizontal`), is an alias that also works. A name marked CSS or Figma is only a comparison and is an error in a file.

Fences: `akd` marks a complete file, `akd-fragment` a part that goes inside a design or a node.

## File header
```akd-fragment
design "Name" version=1 color-profile=srgb { ... }
```

| Attribute of `design` | Value | Default |
|---|---|---|
| `version` | whole number | 1 |
| `color-profile` | `srgb`, `display-p3` | `srgb` |
| `preservation` | path of a `.fig` envelope, written by import | none |

The wrapper is optional: its content may also stand at the top level. A file has at most one `design` block.

### Smallest complete file
```akd
design "Hello" version=1 {
  artboard "Home" id="home" w=320 h=200 fill=#ffffff layout=column gap=8 p=24 {
    text "Hello" id="home.title" size=24 weight=700 line-height=120% fill=#111827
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
| `preservation "path"` | same as the `design` attribute, as a statement | written by import |

### Lexical rules: comments, strings, numbers, colours
- Attributes are `key=value`, separated by spaces or line breaks. Comments: `// line` and `/* block */`. Commas between attributes are errors; commas inside `[ ]` and `( )` are required.
- Strings use double quotes. Escapes: `\"` `\\` `\/` `\b` `\f` `\n` `\r` `\t` `\0` `\xHH` `\uHHHH` `\u{...}`.
- Numbers: `12`, `-4`, `0.5`, `1e3`. A leading dot (`.5`) is an error. Lengths are plain numbers in px, without a unit.
- Booleans: `true`, `false`.
- Colours: `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa` or `rgba(r, g, b, a)` with all four channels from **0 to 1**, not 0 to 255. There are no colour names, `rgb()` or `hsl()`.
- `$name` refers to a token, `@name` to a style. `$` and `@` names use letters, digits, `_`, `-` and `.`.
- If an attribute is repeated, the last value holds; each `fill=` adds a paint.

### Ids
`id="header.title"` is required on every page and node, and unique in the project. Form: dot-kebab-case, `^[a-z][a-z0-9-]*(\.[a-z][a-z0-9-]*)*$`. Ids like `12:34` come from a `.fig` and need `check --lossless`. `fmt --assign-ids` writes missing ids.

## Projects and imports
### File extensions: .akd and .akdesign
`.akd` is the extension. `.akdesign` is its older alias and is read the same way; both may occur in one project. `home.akd` and `home.akdesign` in one directory are an error, and an import must name the extension that exists. The manifest is always `akdesign.toml`.

### Import modules with use
```akd-fragment
use "tokens/base.akd" as t
use "components/chip.akd"
```

- Paths start at the project root, use `/`, and contain no `.` or `..`.
- Without `as`, the alias is the file name without its extension: `chip`. Each alias is unique in its file.
- Names of another module need the alias: `$t.surface`, `@t.panel`, `component="chip.chip"` (or `"chip::chip"`). Names of the same file need none.
- Import cycles are errors.

### Folder layout of a project
With `akdesign.toml` at the root, the folder decides what a module may hold and import:

| Folder | Holds | May import |
|---|---|---|
| `tokens/` | only `tokens` and `styles` | `tokens/` |
| `themes/` | token overrides; only for `--theme FILE`, `check` on such a file fails | `tokens/` |
| `components/` | `component` and `component-set` at the top; no tokens, styles, pages or artboards | `tokens/`, `components/` |
| `screens/` | artboards at the top; no tokens, styles or top-level components | `tokens/`, `components/` |
| `pages/` | anything; a `page` also shows the artboards of the screens that its file imports | all but `themes/` |

File and folder names are kebab-case. Without a manifest, one file is the design and may import from anywhere. For a worked project see `akort-design docs patterns`.

### akdesign.toml manifest
```toml
name = "Shop"
pages = ["pages/home.akd"]

[rules]
spacing_grid = 4

[viewports.phone]
width = 390
height = 844
```

| Key | Meaning | Default |
|---|---|---|
| `name` | document name, not empty | required |
| `color_profile` | `"Srgb"` or `"DisplayP3"`, spelt so; wins over `color-profile=` in the files | |
| `pages` | order of the pages, by path, id or name | |
| `rules.max_artboards_per_screen` | artboards in one `screens/` file, at least 1 | 1 |
| `rules.require_tokens` | plain colours in `screens/` are errors | false |
| `rules.spacing_grid` | grid step of the lint rule `consistent-spacing`, above 0 | lint default |
| `rules.min_duplicate_nodes` | smallest subtree that lint reports as a duplicate | 4 |
| `rules.allow_orphan_assets` | unused files in `assets/` are warnings, not errors | false |
| `[viewports.NAME]` | `width` and `height` required; `scale`, `name` optional; for `--all-viewports` | `scale` 1 |
| `[limits]` | see [Limits](#limits) | |
| `[parity]` | `targets` for the `parity` command | |
| `page_root_order`, `child_order` | layer order, written by import | |
| `default_mode`, `rules.strict_ids`, `rules.forbid_placeholder_names`, `rules.max_matrix` | read, but without effect on `check` and `render` in 1.2.0; `max_matrix = 0` is an error | |

Unknown keys are ignored without a message, except in `[limits]`, where they are errors.

## Pages and nodes
```akd-fragment
keyword "Name" id="kebab.id" key=value ... { children and directives }
```

The name is optional and the body too. Later siblings lie on top of earlier ones.

### Page
`page "Name" id="page.home" bg=#f5f5f5 { ... }`. Attributes: `id` and `bg` (aliases `background`, `fill`), a literal colour. A page holds only nodes. Without a `page`, top-level nodes go on an implicit "Page 1".

### Node keywords
| Keyword | Is | The string after it is |
|---|---|---|
| `artboard` | a frame that is a screen; counts towards `max_artboards` | name |
| `frame` | container: box, auto layout, clipping (CSS `div`) | name |
| `group` | container without a look of its own | name |
| `section` | labelled area on a page | name |
| `component`, `component-set`, `instance` | see `akort-design docs components` | name; for `instance` the component, unless `component=` is given |
| `rect`, `rounded-rect` | rectangle; both take `radius` | name |
| `ellipse` | ellipse, circle, arc, ring | name |
| `line` | straight line of width `w` | name |
| `polygon`, `star` | regular shapes | name |
| `vector`, `boolean` | paths and combined shapes | name |
| `text`, `text-path` | see `akort-design docs typography` | **the text itself** |
| `icon` | bundled icon | **icon name** |
| `image` | picture | **asset**, unless `src=` is given |
| `slice` | marks an area for export; draws nothing, takes no fill, stroke, effect, style or child | name |

`page` and `slot` are not nodes: `slot "name" { ... }` stands in a body, see `akort-design docs components`.

Lint and `check` reject placeholder names such as "Rectangle 1" and "Frame 12".

### Attributes of every node
| Attribute | Value | Default |
|---|---|---|
| `id` | string, required | |
| `name` | string; replaces the positional name | |
| `visible` | bool | true |
| `locked` | bool, for the editor only | false |
| `opacity` | 0 to 1, or `$token` (see the warning below) | 1 |
| `blend`, `mask` | see `akort-design docs paints` | `pass-through`, none |
| `clip` (alias `clips`; CSS `overflow: hidden`) | bool; children are **not** clipped by default | false |
| `mode` | `"Collection:mode"`, see `akort-design docs tokens` | |
| `slot` | name of the slot that this child of an instance fills | |
| `description`, `description-html`, `docs` | see `akort-design docs exports` | |

Position, size and rotation: `akort-design docs layout`. Fills: `docs paints`. Strokes and `radius`: `docs strokes`.

**Avoid `opacity=$token` in 1.2.0.** The default `render` goes through a compiled `.fig` and reads the token as a percentage (0.5 is 0.5 %), while `render --direct` reads it as a fraction (0.5 is 50 %). Write a number instead.

### Body directives
A body holds child nodes and these directives, in any order:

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
| `x`, `y` | px from the top left corner of the parent, y down; default 0. Ignored for children in the flow of an auto layout |
| `rotation` (alias `rotate`), `flip-x`, `flip-y` | degrees clockwise about the centre of the box; bool, mirror left-right, top-bottom |
| `transform` | `[m00, m01, x, m10, m11, y]`, an affine matrix that replaces `x` and `y`; `[1, 0, 40, 0, 1, 20]` is x=40 y=20 |

`x` and `y` take no `$token`.

### Size: w, h, fill, hug
| Attribute | Value |
|---|---|
| `w`, `h` | px, `$token`, `fill` (CSS `100%`, `flex: 1`) or `hug` (CSS `fit-content`) |
| `size` | px or `$token` for both sides. On `text` and `text-path` it is the **font size** |
| `width`, `height` | px only; set the number and leave `fill` or `hug` as it is |
| `min-w`, `max-w`, `min-h`, `max-h` | px or `$token` |
| `aspect-ratio` | `[16, 9]`, both above 0; where one side fills its parent, the other follows |
| `lock-ratio` | bool; only for resizing by hand, changes no layout |

`fill` works only inside a parent with `layout`. Elsewhere the side keeps its number, which is 0 if none was given. Default size: 0.

### Auto layout (flexbox)
```akd-fragment
frame "Bar" id="bar" w=fill h=hug layout=row justify=between items=center gap=12 px=16 py=8 { ... }
```

| Attribute | CSS name | Values | Default |
|---|---|---|---|
| `layout` | `flex-direction`, `display` | `row` (`horizontal`), `column` (`col`, `vertical`), `grid`, `none` | `none` |
| `gap` | `gap` | px or `$token`; negative overlaps; no effect with `justify=between` | 0 |
| `row-gap` (`counter-gap`) | `row-gap` | px or `$token`; gap between wrapped lines or grid rows | `gap` |
| `justify` | `justify-content` | `start`, `center`, `end`, `between` (`space-between`), `around` (`space-around`), `evenly` (`space-evenly`) | `start` |
| `items` (`align-items`) | `align-items` | `start`, `center`, `end`, `stretch`, `baseline`, `between` (`space-between`) | `start` |
| `align-content` | `align-content` | same words as `items`; for wrapped lines and grids | `start` |
| `wrap` | `flex-wrap` | bool | false |
| `reverse-z` | | bool; first child on top | false |
| `strokes-in-layout` | `box-sizing` | bool; strokes take up space | false |

`gap` and padding do nothing until `layout` is set. `items=between` only spreads wrapped lines; within a line it is `start`.

### Padding
`p` sets all sides, `px` and `py` left/right and top/bottom, `pt`, `pr`, `pb`, `pl` one side; each takes px or a `$token`. `padding=[top, right, bottom, left]` takes exactly four numbers. There is no margin: use `gap` or a frame with padding.

### Children of an auto layout: grow, align-self, absolute
| Attribute | Value |
|---|---|
| `grow` | number, CSS `flex-grow`; `w=fill` in a row is `grow=1` |
| `align-self` | words of `items` |
| `position` | `absolute` takes the child out of the flow and uses `x` and `y`; `auto` (`relative`) is the default. `absolute=true` is the same |

### Grid
```akd-fragment
frame "Stats" id="stats" w=400 h=200 layout=grid cols=[1fr, 1fr, 80] rows=[1fr, 1fr] gap=8 row-gap=16 {
  rect "Wide" id="stats.wide" w=fill h=fill grid-row=1 grid-col=1 col-span=2 fill=#dbeafe
  rect "Side" id="stats.side" w=fill h=fill grid-row=1 grid-col=3 row-span=2 fill=#bfdbfe
}
```

| Attribute | Value |
|---|---|
| `cols` (`grid-cols`), `rows` (`grid-rows`) | list of tracks: `120` or `120px`, `1fr` (any number with the unit `fr`), `auto`, `hug` |
| `grid-row`, `grid-col` | cell, counted from **1**; without it the child takes the next free cell |
| `row-span`, `col-span` | at least 1 |
| `grid-align-x`, `grid-align-y` | `start`, `center`, `end`, `stretch` inside the cell |

`gap` is the gap between columns, `row-gap` between rows.

### Constraints (pinning)
`constraints-h=` and `constraints-v=`, or both as `constraints=[h, v]`. They say how a child without auto layout follows its parent when an instance is resized: `min` (left or top, the default), `center`, `max` (right or bottom), `stretch` (both sides), `scale`.

## Fills
```akd-fragment
rect "Card" id="card" w=200 h=100 fill=#ffffff
rect "Hero" id="hero" w=200 h=100 {
  fill linear(#3b82f6 0, #1e3a8a 1)
  fill #00000033 blend=multiply
}
```

The short form `fill=` takes a colour, `$token` or `@style`. Gradients, images and attributes need the directive `fill` in the body. Fills stack: the **last one is on top**. A shape without a fill is transparent. On shapes `color=` is an alias of `fill=`. `fill=none` exists only on `text` and in overrides; elsewhere leave the fill out.

### Paint kinds and attributes
The same paints work after `fill` and `stroke` and in styles.

| Paint | Form |
|---|---|
| solid | `fill #ff0000`, `fill $brand`, `fill solid color=#ff0000`, `fill solid token="brand"` |
| gradient | `fill linear(...)`, `radial(...)`, `angular(...)`, `diamond(...)` |
| image | `fill image "<sha256>"` |
| pattern | `fill pattern "node-id"` |
| video | `fill video "<asset>" poster="<asset>"`; kept, not drawn |
| other | `fill custom "KIND" kiwi("<base64>")`, or `{ ... }` or `null` as payload; written by import, not drawn |

| Attribute of every paint | Value | Default |
|---|---|---|
| `opacity` | 0 to 1; **ignored on a `$token` colour**, whose own alpha wins (with a warning) | 1 |
| `visible` | bool | true |
| `blend` | blend mode, see [below](#blend-modes-and-masks) | `normal` |

### Gradients
```akd-fragment
fill linear(#3b82f6 0, #a855f7 0.5, #ec4899 1)
fill linear(#ffffff 0, #000000 1) transform=[0, 1, 0, -1, 0, 1]
fill radial(#fde68a 0, #fde68a00 1) opacity=0.8
```

- A stop is `colour position`, with the position from 0 to 1, not in percent. Token stops: `$brand 0`, `$brand #3b82f6 0`, or `#3b82f6 token="brand" 0`.
- `linear` (CSS `linear-gradient`) runs left to right; `transform=[0, 1, 0, -1, 0, 1]` makes it run top to bottom. There is no angle attribute.
- `radial` starts in the centre and ends at the middle of each side. `diamond` has the same reach.
- `angular` (CSS `conic-gradient`) starts at 3 o'clock and runs clockwise.
- `transform=[a, b, c, d, e, f]` maps the box, 0 to 1 on both axes, into the gradient: position = `a*x + b*y + c` for `linear`.
- `interpolation`: `default`, `oklab`, `oklch`, `hsl`, `srgb-linear`; `hue`: `shorter`, `longer`, `increasing`, `decreasing`. Both are stored for the `.fig`; the renderer of 1.2.0 ignores them.

### Image fills
`fill image "<sha256>" scale=fill`. The asset is a file `assets/<sha256>.png`, `.jpg`, `.jpeg` or `.webp`, named by the SHA-256 of its content. Write the hash alone or the path. Any other name is an error in `check`.

| Attribute | Value | Default |
|---|---|---|
| `scale` | `fill` (CSS `cover`), `fit` (CSS `contain`), `crop`, `tile` | `fill` |
| `transform` | for `crop`: the part of the image shown, as shares of it; `[0.5, 0, 0.5, 0, 1, 0]` is the right half | whole image, stretched |
| `scaling-factor` | for `tile`: size of a tile, 1 is one px per image px | 1 |
| `rotation` | degrees; only quarter turns are drawn, in PNG only | 0 |
| `filters` | `[exposure, contrast, saturation, temperature, tint, highlights, shadows]`; 0 changes nothing, -1 saturation is grey | all 0 |

### Pattern fills
`fill pattern "tile" tile=grid scale=1 spacing=[0, 0] align-x=start align-y=start` repeats the node with that id. `tile`: `grid`, `horizontal-hexagonal`, `vertical-hexagonal`. `spacing` is a share of the tile size. `align-x`, `align-y`: `start`, `center`, `end`.

## Strokes
```akd-fragment
rect "Field" id="field" w=200 h=40 stroke=#d1d5db stroke-width=1 stroke-align=inside
rect "Dashed" id="dashed" w=200 h=40 {
  stroke #3b82f6 weight=2 align=center cap=round join=round dash=[6, 4]
}
```

A stroke is what CSS calls `border` or `outline`. The short form in the header: `stroke=` (colour, `$token` or `@style`), `stroke-width=` (alias `stroke-weight`; px or `$token`) and `stroke-align=`. A width without a colour is black.

### Stroke attributes: align, cap, join, dash
The directive is `stroke <paint> key=value ...`. The paint is any paint of `akort-design docs paints`, and its attributes (`opacity`, `visible`, `blend`, ...) work too. Strokes stack, the last on top.

| Attribute | Value | Default |
|---|---|---|
| `weight` (alias `width`) | px | 1 |
| `align` | `inside`, `center`, `outside` | `inside` |
| `cap` (CSS `stroke-linecap`) | `none` (CSS `butt`), `round`, `square`, `line-arrow`, `triangle-arrow`, `triangle-filled`, `diamond`, `circle` | `none` |
| `join` (CSS `stroke-linejoin`) | `miter`, `bevel`, `round` | `miter` |
| `miter` | miter limit | 4 |
| `dash` (CSS `stroke-dasharray`) | `[on, off, ...]` in px | solid |

A `line` draws its stroke on its upper side, whatever `align` says. For a stroke centred on a line use a `vector` with `align=center`. Arrow heads at one end only: `vertex` rows, see `akort-design docs nodes`.

### Border on individual sides
`stroke-weights=[top, right, bottom, left]` in the header, together with a stroke colour: `stroke=#e5e7eb stroke-weights=[0, 0, 1, 0]` is a `border-bottom`. For frames, artboards, sections, rects, images, components and instances.

### Variable width strokes
`width-point <position> ascent=1 descent=1 segment=0`, one line per point; position 0 to 1 along the stroke. `ascent` and `descent` are the reach to either side, in stroke weights: 0.5 is an even stroke, 0 a pointed end. `segment` is a whole number that import writes. Above 1024 points the stroke is drawn even, with a warning.

```akd-fragment
vector "Swoosh" id="swoosh" w=180 h=1 path="M 0 0 L 180 0" {
  stroke #111827 weight=12 align=center
  width-point 0 ascent=0 descent=0
  width-point 0.5 ascent=0.5 descent=0.5
  width-point 1 ascent=0 descent=0
}
```

### Dynamic, wavering strokes
`dynamic-stroke frequency=1 wiggle=0 smoothen=0 seed=1` draws the stroke as if by hand (the values shown for the first three are the defaults; without `wiggle` nothing moves). `wiggle` is measured in stroke weights and capped at 1024. `stroke-seed 1` sets the seed on its own; `seed=` is the short way. Seeds are whole numbers of 64 bits.

## Corners
`radius=12`, `radius=$card` or `radius=[top-left, top-right, bottom-right, bottom-left]` (CSS `border-radius`). Works on frames, artboards, sections, rects, images, components, instances; `polygon` and `star` use the first value. `rect` rounds as well as `rounded-rect`. For a pill, use half the height or more.

### Corner smoothing (squircle)
`corner-smoothing=0.6` (0 to 1, default 0) is Figma's corner smoothing; 0.6 is the iOS look. Values above 1, or too large for the room beside the corner, are cut.

## Blend modes and masks
### Blend modes
`blend=` on a node (default `pass-through`), a paint or an effect (default `normal`). CSS name: `mix-blend-mode`.

`pass-through`, `normal`, `darken`, `multiply`, `linear-burn` (plus darker), `color-burn`, `lighten`, `screen`, `linear-dodge` (plus lighter), `color-dodge`, `overlay`, `soft-light`, `hard-light`, `difference`, `exclusion`, `hue`, `saturation`, `color`, `luminosity`.

### Masks and clipping
```akd-fragment
group "Avatar" id="avatar" w=80 h=80 {
  ellipse "Shape" id="avatar.shape" w=80 h=80 fill=#000000 mask=alpha
  rect "Photo" id="avatar.photo" w=80 h=80 fill=#3b82f6
}
```

A mask cuts the **later siblings** in its parent, so put it first. The mask itself is not drawn.

Header form: `mask=alpha` (or `true`), `mask=vector` (outline only), `mask=luminance` (brightness), `mask=false`. Body form: `mask`, which is `alpha`, or `mask vector` and so on.

To clip children to a box, use `clip=true` on the frame instead.

## Effects
Effects are directives in the body of a node or an `effect` style; there is no short form such as `shadow=`. Apply a shared one with `effect=@name`, see `akort-design docs tokens`.

| Figma or CSS name | Word here |
|---|---|
| `drop-shadow`, `box-shadow`, drop shadow | `shadow` |
| inner shadow, `box-shadow: inset` | `inner-shadow` |
| `layer-blur`, `filter: blur()` | `blur` |
| `background-blur`, `backdrop-filter: blur()` | `backdrop-blur` |
| progressive blur | `blur` or `backdrop-blur` with `start-radius` |
| noise, grain | `noise mono`, `noise duo`, `noise multi` |
| texture | `texture` |
| glass, liquid glass | `glass` |

Every effect also takes `visible` (bool, default true) and `blend` (a blend mode, default `normal`). Colours in effects are literals; `$token` is not accepted there.

### Drop shadow and inner shadow
`shadow x=0 y=4 blur=12 spread=0 color=#00000026`

| Attribute | Value | Default |
|---|---|---|
| `x`, `y` | offset in px | 0 |
| `blur` (alias `radius`) | px, up to 16384 | 0 |
| `spread` | px | 0 |
| `color` | colour with alpha | opaque black |
| `behind` | bool, for `shadow`: also show the shadow through a transparent node | false |

`inner-shadow` takes the same attributes; `behind` has no effect there.

```akd-fragment
rect "Card" id="card" w=160 h=80 radius=12 fill=#ffffff {
  shadow y=1 blur=2 color=#0000000f
  shadow y=8 blur=24 spread=-4 color=#00000026
  inner-shadow y=1 color=#ffffffcc
}
```

### Layer blur and background blur
`blur 8` blurs the node, `backdrop-blur 20` what lies behind it. The number after the word is the radius in px; `radius=8` is the same. A radius above 16384 is drawn as 16384. A background blur shows only through a fill that is not opaque.

### Progressive blur
`blur 24 start-radius=0 start=[0.5, 0] end=[0.5, 1]`, and the same for `backdrop-blur`. Stating any of the three makes the blur progressive: it grows from `start-radius` (default 0) at `start` (default `[0.5, 0]`) to the number after the word, or `radius=`, at `end` (default `[0.5, 1]`). Points are shares of the box, 0 to 1.

### Noise
`noise duo size=2 density=0.4 color=#000000 secondary-color=#ff0000 seed=7`. The kind is required and comes first.

| Attribute | Kinds | Value | Default |
|---|---|---|---|
| `size` | all | grain size: a number or `[x, y]`, above 0 | 1 |
| `density` | all | 0 to 1 | 0.5 |
| `color` | `mono`, `duo` (accepted on `multi`) | colour | black |
| `secondary-color` | `duo` | colour | red |
| `opacity` | `multi` | 0 to 1 | 1 |
| `seed` | all | whole number, 32 bits | 0 |

Noise is drawn on what the node paints, so the node needs a fill. Renders report `NoiseEffectApproximated`: the grain in Figma depends on the graphics card.

### Texture
`texture size=2 radius=4 clip=true seed=3` roughens the node.

| Attribute | Value | Default |
|---|---|---|
| `size` | number or `[x, y]`, above 0 | 1 |
| `radius` | strength in px, 0 to 512; 0 draws nothing | 4 |
| `clip` | bool; stay inside the shape | true |
| `seed` | whole number, 32 bits | 0 |

At most 16 textures on a node are drawn.

### Glass
`glass depth=20 refraction=0.8 light=0.5 angle=45 dispersion=0.5 frost=0`

| Attribute | Meaning | Default |
|---|---|---|
| `depth` | depth of the glass edge, px | 20 |
| `refraction` | strength of the bending | 0.8 |
| `light` | strength of the highlight | 0.5 |
| `angle` | direction of the light, degrees | 45 |
| `dispersion` | colour fringes | 0.5 |
| `frost` | blur of the background, px | 0 |
| `bevel`, `reflection` | extra rim and reflection; drawn approximately, with a warning | 0 |

Glass bends what lies behind the node. Give the node a transparent fill and place something under it. SVG export has no glass, noise, texture or background blur and says so.

### Raw effects: effect-exotic
`effect-exotic "KIND" kiwi("<base64>")`, or `{ ... }` or `null` as payload. Import writes it for effects without a word of their own. Do not write it by hand.

## Text
```akd-fragment
text "Sign in" id="title" font="Inter" size=20 weight=600 line-height=28px fill=#111827
```

The string is the content; `name=` gives the layer a name, `content=` replaces the string. `\n` starts a new line. Text without a colour is black; `fill=none` makes it invisible.

### line-height needs a unit
**`line-height` takes `24px`, `150%` or `auto`. A bare number is an error**: `line-height=24` and `line-height=1.5` both fail. For the CSS value `1.5` write `150%`. Default: `auto`.

### Font, size, weight, spacing
These work on `text`, `text-path`, `span` and in `text` styles.

| Attribute | CSS or Figma name | Value | Default |
|---|---|---|---|
| `font` | `font-family` | string | `"Inter"` |
| `size` | `font-size` | px; on a node also `$token` | 14 |
| `weight` | `font-weight` | whole number such as 700 | 400 |
| `italic` | `font-style: italic` | bool | false |
| `font-style` | style name in Figma | string such as `"Bold"` | `"Regular"` |
| `line-height` | `line-height` | `24px`, `150%`, `auto` | `auto` |
| `letter-spacing` | `letter-spacing`, tracking | px as a bare number, or `-2%` of the size | 0 |
| `color` | `color` | colour or `$token` | black |
| `color-token` | | `$token` or `"token"` | |
| `case` | `text-transform` | `original`, `upper`, `lower`, `title`, `small-caps`, `small-caps-forced` | `original` |
| `leading-trim` | `text-box-trim` | `none`, `cap-height` | `none` |
| `axes` | `font-variation-settings` | `{wght=650, slnt=-4}`, tags of four letters | |
| `opentype` | `font-feature-settings` | `{tnum=1, ss01=1}` | |

On a text, `fill=` and `color=` mean the same paint: use one. Different values are an error. Gradients go in the body: `fill linear(...)`.

`font-size`, `font-weight` and `font-family` are not attributes; the first two exist only in `override ... layer { }`.

### Text box: align, auto-resize, truncate
| Attribute | Value | Default |
|---|---|---|
| `align` (CSS `text-align`) | `left`, `center`, `right`, `justified` (`justify`) | `left` |
| `align-v` (CSS `vertical-align`) | `top`, `center`, `bottom` | `top` |
| `auto-resize` | see below | `none` |
| `max-lines` (CSS `line-clamp`) | whole number; later lines are not drawn, with an ellipsis only if `auto-resize` truncates | |
| `paragraph-spacing`, `paragraph-indent` | px | 0 |
| `hanging-punctuation` | bool; kept, not laid out anew | false |

| `auto-resize` | Box |
|---|---|
| `none` | fixed `w` and `h`; a text that states neither takes the size of its content |
| `width-and-height` | grows with the text, one line per paragraph |
| `height` | fixed `w`, wraps, grows downwards |
| `truncate` | fixed box, cut with an ellipsis (CSS `text-overflow: ellipsis`) |
| `height-truncate`, `width-and-height-truncate` | grow up to `max-lines`, `max-w` or `max-h`, then an ellipsis |

A paragraph in an auto layout is `w=fill auto-resize=height`.

### Underline and strikethrough
| Attribute | Value | Default |
|---|---|---|
| `decoration` (CSS `text-decoration`) | `none`, `underline`, `strikethrough` | `none` |
| `decoration-style` | `solid`, `dotted`, `wavy` | `solid` |
| `decoration-color` | colour | the text's |
| `decoration-thickness`, `underline-offset` | px as a bare number, or `10%` of the size | from the font |
| `skip-ink` | bool; kept, but the line is drawn without gaps | |

### Rich text with span
```akd-fragment
text "Read the " id="note" size=16 line-height=150% fill=#111827 {
  span "terms" weight=700 color=#2563eb link="https://example.com"
  span " first."
}
```

- `span "text"` **appends** its text to the content and starts from the style of the node. This is the form to use.
- `span start=0 end=4 ...` styles a range of the existing text, in UTF-8 bytes, `end` not included. It starts from the **defaults** (Inter, 14 px), so state font, size and colour again.

### Links
`link="https://..."` for a URL, `link-to="node-or-page-id"` for a place in the design, not both. `link-new-tab=true` needs one of them. `link=none` removes the link in a span. On `text`, `text-path` and `span`.

### Lists, bullets and numbering
`list=unordered`, `list=ordered` or `list=none` for all lines, or one entry per line with an optional level from 1: `list=[ordered, unordered 2, none]`. The last entry holds for the lines after it. More entries than lines are an error.

### Text on a path
`text-path "Around the bend" id="curve" w=200 h=80 path="M 0 80 C 40 0 160 0 200 80" size=16 fill=#111827`. It takes the text attributes and `path`.

## Icons and images
### Icon
`icon "check" id="ok" size=20 color=#16a34a`. The string, or `icon="check"`, is a bundled name; list them with `akort-design icons [query]`. `check` does not report an unknown name; `render` draws nothing and warns `UnknownIconName`. `color=` and `fill=` are the same here, default black.

### Image
`image "<sha256>" id="photo" w=320 h=200`, or `image "Photo" id="photo" src="assets/<sha256>.png" ...` (`asset=` is the same as `src=`). The picture covers the box. The file lies in `assets/`, named by the SHA-256 of its content. For `fit`, `crop`, `tile` or filters use a `rect` with an image fill, see `akort-design docs paints`.

## Vectors and booleans
### Ellipse, arc, line, polygon, star
| Keyword | Attribute | Value | Default |
|---|---|---|---|
| `ellipse` | `arc` | `[start, end, inner]`; angles in **radians**, clockwise from 3 o'clock; `inner` 0 to 1 is the hole | whole ellipse |
| `line` | `w` | length; use `rotation=` to turn it | |
| `polygon` | `sides` (alias `points`) | up to 1024 | 3 |
| `star` | `points` (alias `sides`) | up to 1024 | 5 |
| `star` | `inner-radius` | 0 to 1 | 0.382 |

Half a ring: `ellipse "Gauge" id="gauge" w=80 h=80 arc=[3.1416, 6.2832, 0.7] fill=#3b82f6`.

### Vector path
`vector "Tick" id="tick" w=24 h=24 path="M 4 12 L 10 18 L 20 6"` takes SVG path data, absolute or relative, in px of the node. `winding=evenodd` (or `odd`) punches holes; every other value is non-zero, the default. `check` passes broken path data; `render` rejects it.

### Vertex: caps and corners of single points
```akd-fragment
vector "Arrow" id="arrow" w=100 h=40 path="M 0 0 L 50 40 L 100 0" {
  stroke #111827 weight=2 align=center
  vertex first cap=round
  vertex 1 radius=8
  vertex last cap=line-arrow join=round
}
```

`vertex <n>` counts from 0; `first` and `last` work too. Attributes: `cap`, `join` (words of `akort-design docs strokes`) and `radius`, at least 0. The `path` must be in the header. One row per vertex.

### Boolean operations
`boolean "Ring" id="ring" op=subtract w=40 h=40 fill=#111827 { shapes }`. `op` is `union` (default), `subtract` (the first shape minus the later ones), `intersect` or `exclude`. The result uses the fill and stroke of the `boolean`; those of the shapes inside are not drawn.

### Geometry written by import
Import writes these to keep a `.fig` exact. Do not write them by hand; delete them when you change `path`.

| Attribute | Content |
|---|---|
| `paths`, `path-windings` | several paths and a winding rule for each |
| `outline`, `outlines` | the path before its corners are rounded |
| `stroke-path`, `stroke-paths` | centre lines of strokes |
| `baked-stroke-path`, `baked-stroke-paths`, `baked-stroke-windings` | finished outlines of strokes |
| `vector-network-blob`, `fill-geometry-blobs`, `stroke-geometry-blobs` | numbers of binary blobs in the envelope |
| `matrix` | digits of a rotation; must agree with `rotation` and the flips |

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
  artboard "Shop" id="shop" w=320 h=200 fill=$surface layout=column p=$pad.md gap=8 {
    frame "Card" id="shop.card" w=fill h=hug layout=column p=$pad.md radius=$card fill=@panel effect=@raised {
      text "Hello" id="shop.card.title" text-style=@body color=$text.primary
    }
  }
}
```

A token is a Figma variable, a `tokens` block a collection.

### Token types
`<type> <name> = <default value> <mode>=<value> ...`

| Type | Value |
|---|---|
| `color` | colour |
| `float` (alias `number`) | number |
| `space`, `radius`, `size` | number; the word records what it is for |
| `string` (alias `text`) | string |
| `bool` (alias `boolean`) | `true`, `false` |

Token names are dot-kebab-case. A value may be another token: `$name` in the same collection, `$Other.name` or `alias("Other", "name")` in another one.

After the values, on the same token: `description="..."`, `scopes=[...]`, and the names in code `code-web="--surface"`, `code-android="..."`, `code-ios="..."`.

Scopes, which say where Figma offers the variable: `all`, `text-content`, `corner-radius`, `width-height`, `gap`, `all-fills`, `frame-fill`, `shape-fill`, `text-fill`, `stroke`, `stroke-width`, `effect-size`, `effect-color`, `opacity`, `font-style`, `font-family`, `font-size`, `line-height`, `letter-spacing`, `paragraph-spacing`, `paragraph-indent`, `font-variations`, `transform`, `color-opacity`.

### Modes: light and dark
- `modes=[light, dark]` declares them; `default=light` picks the default, otherwise the first. The value after `=` belongs to the default mode.
- A key that is no declared mode adds one: a typo such as `drak=#000` makes a new mode.
- A missing value falls back to the default mode, with a warning.
- Render a mode with `--mode Theme=dark`.
- Pin a mode on a node and its children: `mode="Theme:dark"` in the header, or `mode Theme = dark` in the body. An unknown mode is an error.

### Use a token with $ref
`fill=$surface`, or `$Theme.surface` with the collection, or `$t.surface` with an import alias (`akort-design docs header`). These attributes accept a `$token`:

`fill`, `stroke`, `color`, `color-token`, `opacity`, `radius`, `stroke-width`, `w`, `h`, `size`, `min-w`, `max-w`, `min-h`, `max-h`, `gap`, `row-gap`, `p`, `px`, `py`, `pt`, `pr`, `pb`, `pl`, and paints and gradient stops in a body.

All others take literals, among them `x`, `y`, `weight`, `line-height`, `padding`, `rotation`, colours of effects and the background of a page. An unknown token is an error. So is a token of another type where a colour is needed (`must resolve to Color`). Elsewhere, as in `w` or `gap`, a token of the wrong type has no effect and no message.

### Bind other fields
`bind <field> $token` in the body. Fields that no attribute covers need quotes if they contain brackets:

| Field | Token type |
|---|---|
| `visible` | bool |
| `text.content` | string |
| `text.color`, `"text.runs[0].color"` | color |
| `"fills[1].color"`, `"strokes[0].color"`, `"fills[0].stops[1].color"` | color |
| `corner_radius.top_left`, `.top_right`, `.bottom_right`, `.bottom_left` | number |
| `border_top_weight`, `border_right_weight`, `border_bottom_weight`, `border_left_weight` | number |
| `grid_row_gap`, `grid_column_gap` | number |
| `font_family`, `font_style`, `line_height`, `letter_spacing`, `paragraph_spacing`, `paragraph_indent` | kept for the `.fig`, not applied by the renderer |

An unknown field is kept without a message and does nothing.

### Shared styles with @ref
| In `styles { }` | Use on a node |
|---|---|
| `paint name fill=#fff`, or `paint name { fill linear(...) }` | `fill=@name`, `stroke=@name` |
| `text name font="Inter" size=14 ...` (all font attributes of `akort-design docs typography`) | `text-style=@name` |
| `effect name { shadow ... }` | `effect=@name` |
| `grid name { layout-guide ... }` | `grid=@name` |

- Short form: a bare `@name` in the header is `text-style=@name` on texts and `fill=@name` elsewhere.
- In a body: `style fill = @name`, with the keys `fill`, `stroke`, `text`, `effect`, `grid`.
- Style names are dot-kebab-case. A style also takes `description`, `description-html` and `docs`.
- A style wins over a fill that the node states itself.

### Theme overrides
A file in `themes/`, used with `render --theme themes/brand.akd`, gives tokens other values:

```akd-fragment
use "tokens/base.akd" as t
theme-override dark base="Theme" {
  surface = #000022
  color accent = #22d3ee description="Brand"
}
```

`theme-override <mode> base=<collection>` or `theme-override <collection> mode=<mode>`; `collection=` is an alias of `base=`, `theme` of `theme-override`. The type before a name is optional. The tokens must exist in the collection; an unknown one is an error.

## Components, variants and instances
```akd
design "Buttons" version=1 {
  component "Button" id="button" w=hug h=40 layout=row items=center gap=8 px=16 radius=8 fill=#2563eb {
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

- Component names are PascalCase (`^[A-Z][A-Za-z0-9]*$`), see [variants](#variants-and-component-sets) for the exception.
- `instance "button"` names the component by id or name. `instance "Save button" component="button"` also gives the layer a name. Imported: `component="alias.button"`.
- An instance takes the size and look of its component. `w`, `h`, `fill` and the other attributes of its header replace them.
- `internal-components { component ... }` at the top level holds components that appear on no page. One block per file; only `component` and `component-set`.
- Components may not contain themselves.

### Variants and component sets
```akd-fragment
component-set "Chip" id="chip" w=200 h=32 {
  component "State=Default" id="chip.default" w=80 h=32 radius=16 fill=#e5e7eb {}
  component "State=Selected" id="chip.selected" x=100 w=80 h=32 radius=16 fill=#2563eb {}
}
instance "chip" id="filters.active" y=100 { override "State" prop="Selected" }
```

**Plain `check` rejects these variant names** (`must be PascalCase`) in 1.2.0, although the choice needs them. Use `check --lossless` for files with variants; `render` and `build` accept them.

Variants are the components in a set, named `Property=Value, Property=Value`. Choose one with `override "State" prop="Selected"`, the shorter `override State="Selected"`, several at once with `override variant={State: "Selected", Size: "Small"}`, or name the variant itself: `instance "chip.selected"`. Without a choice the first one is used; without a match too, with the warning `VariantFallbackToFirst`.

### Instance overrides
`override "<target>" <change>`, one change per line, inside the `instance`.

Target: the id of a layer (`"button.label"`), the id of the component for its root, or for layers of a nested instance the path `"nested-instance-id/layer-id"`. Layer names do not work. **A target that matches nothing is ignored without a message.**

| Change | Effect |
|---|---|
| `text="..."` | replace the text |
| `visible=false` | hide or show |
| `fill=#fff`, `fill=$token`, `fill=none` | replace all fills |
| `{ fill ... fill ... }` | replace all fills, with any paint |
| `stroke=#fff` | replace the stroke paint |
| `stroke-paints { paint ... }` (or `fill ...`), `stroke-paints=[]` | the same with any paint; remove |
| `opacity=0.5` | |
| `size=[w, h]` | |
| `icon="name"`, `image="<sha256>"` | |
| `component="other"` | swap the component of a nested instance |
| `prop=value`, or `<target>=value` | choose a variant |
| `layer { ... }` | everything else, below |

### Layer overrides: font, padding, sizing
```akd-fragment
override "card.title" layer { font-size=18 font-weight=700 line-height=130% max-lines=2 truncate=true }
override "card.body" layer { gap=4 pt=8 w=fill h=hug }
```

| Keys in `layer { }` | Value |
|---|---|
| `name`, `locked`, `lock-ratio` | string, bool, bool |
| `w`, `h` | only `fixed`, `hug`, `fill` (the layer needs a parent with `layout`); numbers go in `size=[w, h]` |
| `pt`, `pr`, `pb`, `pl`, `gap`, `row-gap` | px |
| `stroke-weight` | px |
| `aspect-ratio` | `[w, h]` or `none` |
| `arc` | as on `ellipse` |
| `font`, `font-style`, `font-weight`, `font-size`, `italic`, `line-height`, `letter-spacing` | as on text; note **`font-size`** and **`font-weight`** here, `size` and `weight` there |
| `align`, `align-v`, `list` | as on text |
| `auto-resize` | `none`, `width-and-height`, `height` |
| `truncate`, `max-lines` | bool; whole number, 0 removes the limit |
| `link`, `link-to`, `link-new-tab` | as on text; `link=none` removes |
| `export` | `export png scale=2` adds a preset, `export=none` removes all |
| `layout-guides` | only `none` |

### Component props
```akd-fragment
component "Badge" id="badge" w=80 h=24 {
  prop "label" type=text default="New"
  prop "tone" type=variant default="Info" options=["Info", "Warning"]
  text "New" id="badge.label" fill=#111827 { prop-ref TEXT_DATA="label" }
}
```

`type` is `boolean` (`bool`, the default), `text` (`string`), `instance-swap` or `variant`. `default` is a string, number, bool, `null`, list or object. `options` is a list of strings for `variant`.

`prop-ref <field>="<prop>"` ties a layer to a prop. Fields: `TEXT_DATA`, `VISIBLE`, `OVERRIDDEN_SYMBOL_ID` (the component of an instance). The instance sets it with `override "@prop:label" text="Hot"`, or `visible=` or `component=`.

**Prefer plain layer overrides in 1.2.0.** Overrides by prop name work with `render --direct`, but the default `render` drops them without a message. They work in both when the prop is named with a Figma id, as import does: `prop "label#1:5"`, `prop-ref TEXT_DATA="1:5"`, `override "@prop:1:5"`. A `default` changes no layer by itself.

### Slots
A slot is a place in a component that an instance fills with its own layers.

```akd
design "Dialog" version=1 {
  component "Dialog" id="dialog" w=320 h=hug layout=column gap=12 p=16 radius=12 fill=#ffffff {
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

In the component, `slot "body" { ... }` holds the default content. In the instance it replaces that content; `slot "body"` without braces empties it. `slot="body"` on a child of the instance does the same as the block. Several children may name the same slot this way. An unknown slot, or two `slot` blocks for one slot in the same instance, is an error.

## Guides, exports and annotations
Nothing here changes what is drawn.

### Layout guides (column grid) and rulers
Figma calls them layout grids. Real grids are `layout=grid`, see `akort-design docs layout`.

```akd-fragment
layout-guide columns count=12 margin=16 gutter=24
layout-guide grid size=8 color=#ff00001a
ruler x=432
```

`layout-guide` is followed by `columns`, `rows` or `grid`:

| Attribute | Value | Default |
|---|---|---|
| `from` | `stretch`, `start`, `center`, `end` | `stretch` |
| `count` | whole number, or `auto` for as many as fit | 5 |
| `margin` | px, only with `from=stretch` | 0 |
| `offset` | px, only with the other three | 0 |
| `size` | px, width of a column or cell | 10 |
| `gutter` | px between columns | 20 |
| `color` | colour | `#ff00001a` |
| `visible` | bool | true |

`count-token=$n`, `margin-token`, `offset-token`, `size-token` and `gutter-token` tie a number to a token. `ruler x=` or `ruler y=` is one line. Guides can be shared as a `grid` style, see `akort-design docs tokens`.

### Export presets
`export png scale=2 suffix="@2x"`. A preset is stored for Figma's Export section; the `render` command has its own flags.

Formats: `png`, `jpeg`, `svg`, `pdf`, `mp4`, `gif`, `webm`, `lottie`, `dotlottie`. There is no `jpg` or `webp`.

| Attribute | Value | Default |
|---|---|---|
| `scale`, `width`, `height` | one of the three, above 0 | `scale=1` |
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

`unset` as a value (`suffix=unset`) says that a `.fig` does not state the attribute; import writes it.

### Descriptions and documentation links
On nodes and styles: `description="Plain text"`, `description-html="<p>...</p>"` (written by import) and `docs="https://..."` or `docs=["https://a", "https://b"]`. On tokens only `description`.

### Code Connect
```akd-fragment
code-connect "button" source="src/button.tsx" component="Button" label=react props={label=children} {
  prop tone = variant
}
```

At the top level, after `code-connect` the id of a node. `source` is required. `label`: `gpui` (default), `react`, `swiftui` (`swift-ui`, `swift_ui`), `compose` (`kotlin-compose`, `kotlin_compose`, `kotlincompose`), or any other text. `props={...}` and `prop` lines in the body are the same map from design to code.

## Limits
An exceeded limit is an error that names it, for example `MAX_NODES`. `[limits]` in `akdesign.toml` lowers or raises limits up to the ceiling; larger values are cut, 0 is an error. `profile = "large_file"` (or `"default"`) sets a whole set, like `--large-file` on the command line. The higher value of `--large-file` and the manifest holds.

### All limits: nodes, files, images, rendering, .fig, MCP
| Key | Default | Ceiling |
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

Fixed: 1024 polygon sides, and 16 MiB for an encoded image that is not a PNG.
