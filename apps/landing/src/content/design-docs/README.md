# akort-design documentation

`akort-design` checks, renders and converts UI designs written as `.akd` text. These documents are part of the binary.

## Topics

`akort-design docs` prints the cheat sheet below and a list of topics. Name one or more topics to read them in one call:

```sh
akort-design docs layout effects tokens
```

- `quickstart`: from an empty file to a picture
- `header`: file header, projects and `use`
- `nodes`: pages, artboards and every kind of node
- `layout`: sizing, rows, columns and grids
- `typography`: fonts, line height, spans and lists
- `paints`: colors, gradients and images
- `strokes`: weight, position, dashes and corners
- `effects`: shadows, blurs, glass, noise and texture
- `tokens`: variables, modes and shared styles
- `components`: variants, instances, overrides and slots
- `exports`: export presets and guides
- `cli`: commands, flags, caches, exit codes and the MCP server
- `patterns`: complete designs to copy
- `troubleshooting`: messages, their causes and fixes

`language` prints the whole language reference and `all` prints every document. To find a word instead of a topic:

```sh
akort-design docs --search line-height
```

It shows the 5 sections that match best.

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

  artboard "Hello" id="hello" w=400 h=240 fill=$bg layout=column justify=center items=center {
    frame "Card" id="card" w=320 h=hug layout=row gap=16 p=20 items=center radius=20 fill=#ffffff {
      shadow y=8 blur=24 spread=-6 color=#17251d26
      frame "Badge" id="card.badge" w=48 h=48 radius=12 fill=$brand layout=row justify=center items=center {
        icon "check" id="card.icon" size=24 color=#ffffff
      }
      frame "Copy" id="card.copy" w=fill h=hug layout=column gap=4 {
        text "It works" id="card.title" w=fill h=hug font="Inter" weight=600 size=18 line-height=24px color=$ink
        text "Your first design in plain text" id="card.body" w=fill h=hug font="Inter" size=14 line-height=20px color=$muted
      }
    }
  }
}
```

Check it, draw it, then ask what lies at a point:

```sh
akort-design check hello.akd
akort-design render hello.akd -o hello.png
akort-design inspect-at hello.akd --x 84 --y 120
```

`check` prints `0 errors`. `inspect-at` names the front layer at the point, here the icon, with its line in the file.

## Cheat sheet

### File and project

```akd-fragment
design "Name" version=1 { ... }          // one per file; holds all below
use "tokens/theme.akd" as theme          // above design; path from the project root
```

A project is a folder with `akdesign.toml` (minimal: `name = "app"`) and `tokens/`, `components/`, `screens/`, `pages/`. The alias prefixes names: `$theme.ink`, `@theme.body`, `component="button.primary"`.

### Nodes

`keyword "Name" id="dot.kebab-id" key=value ... { children and paint lines }`. Ids are unique. Later siblings lie in front.

- Containers: `page` `section` `artboard` `frame` `group` `component` `component-set` `boolean op=union`
- Shapes: `rect` `ellipse` `line` `polygon sides=6` `star points=5` `vector path="M0 0 L9 9"`
- Content: `text "Words"` `icon "check" size=20 color=$ink` `instance`; pictures: a `fill image` in a `rect`
- Any node: `x= y= rotation= opacity=0.5 visible=false blend=multiply`; frames: `clip=true`

### Size and layout

```akd-fragment
w=fill h=hug  w=320  min-w=200 max-w=480         // fill parent, hug content, or px
layout=row|column  gap=12  wrap=true row-gap=12
p=16  px=16 py=8  pt= pr= pb= pl=  padding=[8, 16, 8, 16]    // top right bottom left
justify=start|center|end|between                 // along the layout direction
items=start|center|end|stretch                   // across it
layout=grid cols=[1fr, 1fr] rows=[auto] gap=16 row-gap=16
position=absolute x=8 y=8                        // leaves the parent's layout
```

`x` and `y` count only in a parent without `layout`, or with `position=absolute`.

### Text

```akd-fragment
text "Title" id="t" w=fill h=hug font="Inter" weight=600 size=20 line-height=28px color=$ink
line-height=28px | 140% | auto                   // a bare number is an ERROR
letter-spacing=-2%  align=left|center|right  case=upper  decoration=underline
auto-resize=truncate max-lines=2                 // "\n" breaks a line
```

### Fill, stroke, effects

```akd-fragment
fill=#1d4ed8  fill=#1d4ed880  fill=$brand        // attribute; alpha comes last
radius=12  radius=[12, 12, 0, 0]                 // from top left, clockwise; 9999 = pill
stroke=$line stroke-width=1 stroke-align=inside
rect "Box" id="box" w=80 h=80 {                  // lines inside { }, back to front
  fill linear(#ff7a59 0, $brand 1)               // left to right
  fill linear(#000000 0, #ffffff 1) transform=[0, 1, 0, -1, 0, 1]    // top to bottom
  fill radial(#ffffff 0, #ffffff00 1) opacity=0.5
  fill image "assets/<sha256>.png" scale=fill    // or fit, crop, tile
  stroke $line weight=2 align=inside dash=[4, 4]
  shadow y=8 blur=24 spread=-4 color=#00000033   // hex or rgba(), no $token
  inner-shadow y=1 blur=2 color=#ffffff80
  blur radius=8
  backdrop-blur radius=24                        // needs a see-through fill
}
```

An image is a file `assets/<sha256>.<ext>`, named by the SHA-256 of its bytes (`sha256sum photo.png`).

### Tokens, modes, styles

```akd-fragment
tokens "Theme" modes=[light, dark] {             // first mode = default
  color ink = #111827 dark=#f9fafb
  space gutter = 16
  radius card = 12
}
styles { text "body" font="Inter" size=15 line-height=22px }
```

Use `color=$ink`, `p=$gutter`, `radius=$card`, `text-style=@body`.

### Components

```akd-fragment
component "Button" id="button" w=hug h=44 layout=row px=16 items=center fill=$brand {
  text "Label" id="label" w=hug h=hug font="Inter" size=14 color=#ffffff
}
instance "Save" id="save" component="button" w=fill {
  override "label" text="Save"                   // or visible=false, fill=#111827
  override "glyph" component="icon-check"        // swap; nested layer: "glyph/dot"
}
```

Component names are PascalCase. An instance names a variant of a `component-set` by the variant's id.

### Commands

```sh
akort-design check a.akd                         # errors and lint; `lint` gives details
akort-design render a.akd --node card -s 2 -o card.png
akort-design render a.akd --mode Theme=dark -o dark.png
akort-design inspect-at a.akd --x 40 --y 80 --depth all
akort-design icons arrow                         # find an icon name
akort-design fmt a.akd --assign-ids              # format, add missing ids
akort-design build a.akd -o a.fig                # .fig for Figma
akort-design import a.fig -o a.akd
akort-design --root . check screens/home.akd     # a file of a project
```
