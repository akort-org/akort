# akort-design documentation

`akort-design` checks, renders, and converts UI designs written as plain-text `.akd` files. This documentation ships inside the binary, so it always matches the version you have installed.

## Topics

Run `akort-design docs` for the cheat sheet below and a list of topics. To read specific topics, name one or more of them:

```sh
akort-design docs layout effects tokens
```

- `quickstart`: create, check, and render your first design
- `header`: the file header, projects, and `use`
- `nodes`: pages, artboards, and every node type
- `layout`: sizing, rows, columns, and grids
- `typography`: fonts, line height, spans, and lists
- `paints`: colors, gradients, and images
- `strokes`: weight, alignment, dashes, and corners
- `effects`: shadows, blurs, glass, noise, and texture
- `tokens`: variables, modes, and shared styles
- `components`: variants, instances, overrides, and slots
- `exports`: export presets and guides
- `cli`: commands, flags, caches, exit codes, and the MCP server
- `patterns`: complete designs you can copy
- `troubleshooting`: error messages, causes, and fixes

Use `language` for the full language reference, or `all` for every document. To search the docs instead:

```sh
akort-design docs --search line-height
```

Search returns the five best-matching sections.

## Quickstart

Save this as `hello.akd`:

```akd
design "Hello" version=1 {
  tokens "Theme" {
    color bg    = #eef2ef
    color ink   = #17251d
    color muted = #5b6b61
    color brand = #166534
  }

  artboard "Hello" id="hello" w=400 h=240 fill=$bg
      layout=column justify=center items=center {
    frame "Card" id="card" w=320 h=hug radius=20 fill=#ffffff
        layout=row gap=16 p=20 items=center {
      shadow y=8 blur=24 spread=-6 color=#17251d26
      frame "Badge" id="card.badge" w=48 h=48 radius=12 fill=$brand
          layout=row justify=center items=center {
        icon "check" id="card.icon" size=24 color=#ffffff
      }
      frame "Copy" id="card.copy" w=fill h=hug layout=column gap=4 {
        text "It works" id="card.title" w=fill h=hug
            font="Inter" weight=600 size=18 line-height=24px color=$ink
        text "Your first design in plain text" id="card.body" w=fill h=hug
            font="Inter" size=14 line-height=20px color=$muted
      }
    }
  }
}
```

Check the file for errors:

```sh
akort-design check hello.akd
```

```text
OK `hello.akd`: 0 errors, 0 warnings, 0 info
```

Render it to a PNG:

```sh
akort-design render hello.akd -o hello.png
```

Then inspect a pixel to see which node drew it:

```sh
akort-design inspect-at hello.akd --x 84 --y 120
```

```text
pixel (84, 120) point (84, 120) #e2ece6ff | 400x240 @1x | backend cpu | cache hit
[0] Icon "check" id=card.icon occ=hello/card/card.badge/card.icon
  source: hello.akd:16:9
  world: [72, 108, 96, 132]  local: [0, 0, 24, 24]
  opacity: 1  blend: PassThrough
  fills: #ffffffff
  ancestors: Canvas "Page 1" > Frame "Hello" > Frame "Card" > Frame "Badge"
... more nodes lie below (use --depth all to show all)
```

The topmost node at (84, 120) is the check icon, defined on line 16 of `hello.akd`. The `backend` and `cache` values depend on your machine and on earlier renders.

## Cheat sheet

### File and project

```akd-fragment
design "Name" version=1 { ... }          // one per file; wraps the content
use "tokens/theme.akd" as theme          // above design; root-relative path
```

A project is a directory with an `akdesign.toml` (minimum: `name = "app"`) and `tokens/`, `components/`, `screens/`, and `pages/`. Prefix imported names with the alias: `$theme.ink`, `@theme.body`, `component="button.primary"`.

### Nodes

`keyword "Name" id="dot.kebab-id" key=value ... { children and paint lines }`. Ids must be unique. Later siblings are drawn on top. Attributes can span several lines.

- Containers: `page` `section` `artboard` `frame` `group` `component` `component-set` `boolean op=union`
- Shapes: `rect` `ellipse` `line` `polygon sides=6` `star points=5` `vector path="M0 0 L9 9"`
- Content: `text "Words"` `icon "check" size=20 color=$ink` `instance`; for photos, use `fill image` in a `rect`
- Any node: `x= y= rotation= opacity=0.5 visible=false blend=multiply`; frames: `clip=true`

### Size and layout

```akd-fragment
w=fill h=hug  w=320  min-w=200 max-w=480   // fill parent, hug content, or px
layout=row|column  gap=12  wrap=true row-gap=12
p=16  px=16 py=8  pt= pr= pb= pl=
padding=[8, 16, 8, 16]                     // top, right, bottom, left
justify=start|center|end|between           // main axis
items=start|center|end|stretch             // cross axis
layout=grid cols=[1fr, 1fr] rows=[auto] gap=16 row-gap=16
position=absolute x=8 y=8                  // removed from auto layout
```

`x` and `y` only apply when the parent has no `layout`, or with `position=absolute`.

### Text

```akd-fragment
text "Title" id="t" w=fill h=hug
    font="Inter" weight=600 size=20 line-height=28px color=$ink
line-height=28px | 140% | auto             // a bare number is an ERROR
letter-spacing=-2%  align=left|center|right  case=upper  decoration=underline
auto-resize=truncate max-lines=2           // "\n" starts a new line
```

### Fill, stroke, effects

```akd-fragment
fill=#1d4ed8  fill=#1d4ed880  fill=$brand  // #rrggbbaa: alpha comes last
radius=12  radius=[12, 12, 0, 0]           // clockwise from top left
radius=9999                                // pill
stroke=$line stroke-width=1 stroke-align=inside
rect "Box" id="box" w=80 h=80 {            // paints stack back to front
  fill linear(#ff7a59 0, $brand 1)         // left to right; below: downward
  fill linear(#000000 0, #ffffff 1) angle=180deg
  fill radial(#ffffff 0, #ffffff00 1) opacity=0.5
  fill image "assets/<sha256>.png" scale=fill    // or fit, crop, tile
  stroke $line weight=2 align=inside dash=[4, 4]
  shadow y=8 blur=24 spread=-4 color=$ink/20%    // $token/alpha: any color
  inner-shadow y=1 blur=2 color=#ffffff80
  blur radius=8
  backdrop-blur radius=24                  // needs a translucent fill
}
```

Store images as `assets/<sha256>.<ext>`, named after the SHA-256 of the file (`sha256sum photo.png`).

### Tokens, modes, styles

```akd-fragment
tokens "Theme" modes=[light, dark] {             // first mode = default
  color ink = #111827 dark=#f9fafb
  space gutter = 16
  radius card = 12
}
styles {
  text "body" font="Inter" size=15 line-height=22px
  paint "edge" { fill linear(#ffffff80 0, #ffffff14 1) }
}
```

Use `color=$ink`, `p=$gutter`, `radius=$card`, `text-style=@body`, `stroke=@edge`.

### Components

```akd-fragment
component "Button" id="button" w=hug h=44
    layout=row px=16 items=center fill=$brand {
  text "Label" id="label" w=hug h=hug font="Inter" size=14 color=#ffffff
}
instance "Save" id="save" component="button" w=fill {
  override "label" text="Save"             // or visible=false, fill=#111827
  override "glyph" component="icon-check"  // swap; nested: "glyph/dot"
}
```

Component names are PascalCase. To use a variant from a `component-set`, pass the variant's id to the instance.

### When to reuse

- **States are variants, content is overrides.** Tabs need 2 variants, `On` and `Off`, plus an overridden icon and label; not 8 variants.
- **Repeated shapes:** instances of a small nested `component` if they scale with their container. Use `fill pattern "tile-id"` only if tiles keep their size and a resize should add more.
- **Repeated paints:** one `paint` style, used as `fill=@name` or `stroke=@name`. Stroke width and alignment stay on the node.

### Commands

```sh
akort-design check a.akd            # errors and lint findings
akort-design lint a.akd --all       # every finding, style hints too
akort-design render a.akd --node card -s 2 -o card.png
akort-design render a.akd --mode Theme=dark -o dark.png
akort-design inspect-at a.akd --x 40 --y 80 --depth all
akort-design icons arrow            # search icon names
akort-design fmt a.akd --assign-ids # format, add missing ids
akort-design build a.akd -o a.fig   # .fig for Figma
akort-design import a.fig -o a.akd
akort-design --root . check screens/home.akd  # one project file
```
