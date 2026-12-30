# Working .akd patterns

Complete recipes to copy and change. Save a block, then check and render it:

```sh
akort-design check card.akd
akort-design render card.akd -o card.png
```

## Card with auto-layout

Save as `card.akd`. The card has a fixed width and hugs its content; the children fill the width.

```akd
design "Invoice card" version=1 {
  artboard "Canvas" id="canvas" w=480 h=400 fill=#eef0f4 layout=column justify=center items=center {
    frame "Card" id="card" w=360 h=hug layout=column gap=20 p=24 radius=20 fill=#ffffff {
      stroke #101828 opacity=0.06 weight=1 align=inside
      shadow y=1 blur=2 color=#1018280f
      shadow y=12 blur=32 spread=-8 color=#10182826

      frame "Header" id="card.header" w=fill h=hug layout=row gap=12 items=center {
        frame "Badge" id="card.badge" w=44 h=44 radius=12 fill=#eef2ff layout=row justify=center items=center {
          icon "file-text" id="card.badge.icon" size=22 color=#4f46e5
        }
        frame "Titles" id="card.titles" w=fill h=hug layout=column gap=4 {
          text "Invoice 1042" id="card.title" w=fill h=hug font="Inter" weight=600 size=16 line-height=24px color=#101828
          text "Studio Norra" id="card.client" w=fill h=hug font="Inter" size=14 line-height=20px color=#667085
        }
        frame "Status" id="card.status" w=hug h=hug layout=row px=12 py=4 radius=9999 fill=#ecfdf3 {
          text "Paid" id="card.status.label" w=hug h=hug font="Inter" weight=500 size=12 line-height=16px color=#067647
        }
      }

      text "$2,480.00" id="card.amount" w=fill h=hug font="Inter" weight=600 size=36 line-height=44px letter-spacing=-2% color=#101828
      rect "Divider" id="card.divider" w=fill h=1 fill=#eaecf0

      frame "Footer" id="card.footer" w=fill h=hug layout=row justify=between items=center {
        text "Received 12 March" id="card.date" w=hug h=hug font="Inter" size=14 line-height=20px color=#667085
        frame "Button" id="card.button" w=hug h=44 layout=row gap=8 items=center px=16 radius=12 fill=#101828 {
          text "View" id="card.button.label" w=hug h=hug font="Inter" weight=500 size=14 line-height=20px color=#ffffff
          icon "arrow-right" id="card.button.icon" size=16 color=#ffffff
        }
      }
    }
  }
}
```

- `w=fill` takes the free space, `h=hug` fits the content, a number is fixed.
- `justify` places children along the layout direction, `items` across it.
- `Titles` fills the row, so it pushes `Status` to the right edge.
- Two shadows look softer than one: a thin one for the edge, a wide one for depth.

## Multi-file project

```text
akdesign.toml
tokens/theme.akd
components/button.akd
screens/home.akd
```

```toml file=akdesign.toml
name = "harbor"
```

```akd file=tokens/theme.akd
design "Theme" version=1 {
  tokens "Theme" {
    color bg          = #f6f5f1
    color surface     = #ffffff
    color ink         = #1c2a26
    color muted       = #66736e
    color brand       = #14532d
    color brand.soft  = #dcebe0
    color on.brand    = #ffffff
    space gutter      = 20
    radius card       = 20
    radius control    = 12
  }
  styles {
    text "title" font="Inter" weight=600 size=28 line-height=34px letter-spacing=-2%
    text "body" font="Inter" size=15 line-height=22px
    text "label" font="Inter" weight=600 size=15 line-height=20px
  }
}
```

```akd file=components/button.akd
use "tokens/theme.akd" as theme

design "Button" version=1 {
  component "Button" id="button" w=hug h=48 layout=row gap=8 px=20 justify=center items=center radius=$theme.control fill=$theme.brand {
    text "Button" id="label" w=hug h=hug text-style=@theme.label color=$theme.on.brand
  }
}
```

```akd file=screens/home.akd
use "tokens/theme.akd" as theme
use "components/button.akd" as button

design "Home" version=1 {
  artboard "Home" id="home" w=390 h=320 fill=$theme.bg layout=column gap=24 px=$theme.gutter py=32 {
    frame "Intro" id="intro" w=fill h=hug layout=column gap=8 {
      text "Good morning, Mina" id="intro.title" w=fill h=hug text-style=@theme.title color=$theme.ink
      text "Two sailings leave from your harbor today." id="intro.body" w=fill h=hug text-style=@theme.body color=$theme.muted
    }

    frame "Trip" id="trip" w=fill h=hug layout=column gap=20 p=20 radius=$theme.card fill=$theme.surface {
      frame "Route" id="trip.route" w=fill h=hug layout=row gap=16 items=center {
        frame "Badge" id="trip.badge" w=48 h=48 radius=$theme.control fill=$theme.brand.soft layout=row justify=center items=center {
          icon "telescope" id="trip.icon" size=24 color=$theme.brand
        }
        frame "Names" id="trip.names" w=fill h=hug layout=column gap=4 {
          text "Vaxholm to Sandhamn" id="trip.name" w=fill h=hug text-style=@theme.label color=$theme.ink
          text "Departs 10:40, pier 4" id="trip.time" w=fill h=hug text-style=@theme.body color=$theme.muted
        }
      }
      instance "Book" id="trip.book" component="button.button" w=fill {
        override "label" text="Reserve a seat"
      }
    }
  }
}
```

```sh
akort-design --root . check screens/home.akd
akort-design --root . render screens/home.akd -o home.png
akort-design --root . build screens/home.akd -o home.fig
```

- Paths in `use` start at the project root, not at the file that contains them.
- An alias prefixes everything from its file: `$theme.brand`, `@theme.title`, `component="button.button"`.
- `component` is the alias and then the component's id.

## Light and dark modes

Save as `modes.akd`. The first mode is the default. Colors in the design come from tokens only, so one switch changes them all.

```akd
design "Focus timer" version=1 {
  tokens "Theme" modes=[light, dark] {
    color bg        = #f4f2ee dark=#12110f
    color surface   = #ffffff dark=#1d1b18
    color line      = #e7e2d9 dark=#322e28
    color ink       = #211d17 dark=#f5f1ea
    color muted     = #766e62 dark=#a39a8c
    color accent    = #c2410c dark=#fb923c
    color on.accent = #ffffff dark=#2a1204
    color track     = #f0ebe2 dark=#2b2722
  }

  artboard "Timer" id="timer" w=400 h=400 fill=$bg layout=column justify=center items=center {
    frame "Panel" id="panel" w=320 h=hug layout=column gap=24 p=24 radius=24 fill=$surface {
      stroke $line weight=1 align=inside

      frame "Top" id="top" w=fill h=hug layout=row justify=between items=center {
        text "Deep work" id="top.title" w=hug h=hug font="Inter" weight=600 size=16 line-height=24px color=$ink
        icon "moon" id="top.icon" size=20 color=$muted
      }

      frame "Clock" id="clock" w=fill h=hug layout=column gap=4 {
        text "16:40" id="clock.time" w=fill h=hug font="Inter" weight=600 size=64 line-height=72px letter-spacing=-2% color=$ink
        text "of 25 minutes left" id="clock.note" w=fill h=hug font="Inter" size=14 line-height=20px color=$muted
      }

      frame "Track" id="track" w=fill h=8 radius=4 fill=$track clip=true {
        rect "Progress" id="track.progress" w=92 h=8 radius=4 fill=$accent
      }

      frame "Pause" id="pause" w=fill h=48 radius=12 fill=$accent layout=row gap=8 justify=center items=center {
        icon "pause" id="pause.icon" size=18 color=$on.accent
        text "Pause" id="pause.label" w=hug h=hug font="Inter" weight=600 size=15 line-height=20px color=$on.accent
      }
    }
  }
}
```

```sh
akort-design render modes.akd --mode Theme=dark -o dark.png
akort-design render modes.akd --all-modes -o modes
```

`--all-modes` writes one picture per mode into the directory `modes`.

## Variants and instance overrides

Save as `variants.akd`. A `component-set` groups the variants of one component. An instance names the variant by its id and changes single layers with `override "layer-id" ...`.

```akd
design "Team access" version=1 {
  component "IconPlus" id="icon-plus" w=16 h=16 {
    icon "plus" id="icon-plus.glyph" size=16 color=#ffffff
  }
  component "IconCheck" id="icon-check" x=40 w=16 h=16 {
    icon "check" id="icon-check.glyph" size=16 color=#ffffff
  }

  component-set "Button" id="button" y=60 w=hug h=hug layout=row gap=16 {
    component "Primary" id="button.primary" w=hug h=44 layout=row gap=8 px=16 justify=center items=center radius=12 fill=#5b21b6 {
      instance "Glyph" id="glyph" component="icon-plus"
      text "Button" id="label" w=hug h=hug font="Inter" weight=600 size=14 line-height=20px color=#ffffff
    }
    component "Quiet" id="button.quiet" w=hug h=44 layout=row px=16 justify=center items=center radius=12 fill=#ede9fe {
      text "Button" id="quiet-label" w=hug h=hug font="Inter" weight=600 size=14 line-height=20px color=#4c1d95
    }
  }

  component "MemberRow" id="member" y=140 w=360 h=hug layout=row gap=12 py=12 items=center {
    frame "Avatar" id="avatar" w=40 h=40 radius=20 fill=#ddd6fe layout=row justify=center items=center {
      text "AB" id="initials" w=hug h=hug font="Inter" weight=600 size=14 line-height=20px color=#2e1065
    }
    frame "Names" id="names" w=fill h=hug layout=column gap=4 {
      text "Name" id="name" w=fill h=hug font="Inter" weight=600 size=15 line-height=20px color=#1e1b2e
      text "Role" id="role" w=fill h=hug font="Inter" size=13 line-height=16px color=#6b6780
    }
    text "Owner" id="tag" w=hug h=hug font="Inter" weight=500 size=13 line-height=16px color=#5b21b6
  }

  artboard "Access" id="access" x=440 w=440 h=400 fill=#f5f3ff layout=column justify=center items=center {
    frame "Panel" id="panel" w=392 h=hug layout=column gap=8 p=24 radius=20 fill=#ffffff {
      text "Who can edit" id="panel.title" w=fill h=hug font="Inter" weight=600 size=20 line-height=28px letter-spacing=-1% color=#1e1b2e

      instance "Ines" id="row.ines" component="member" w=fill {
        override "initials" text="IM"
        override "name" text="Ines Moreau"
        override "role" text="Product design"
      }
      instance "Tomas" id="row.tomas" component="member" w=fill {
        override "avatar" fill=#fde68a
        override "initials" text="TK"
        override "name" text="Tomas Keller"
        override "role" text="Engineering"
        override "tag" visible=false
      }

      frame "Actions" id="actions" w=fill h=hug layout=row gap=12 pt=12 {
        instance "Save" id="actions.save" component="button.primary" {
          override "label" text="Save access"
          override "glyph" component="icon-check"
        }
        instance "Cancel" id="actions.cancel" component="button.quiet" {
          override "quiet-label" text="Cancel"
        }
      }
    }
  }
}
```

```sh
akort-design render variants.akd --node access -o access.png
```

- `text`, `visible`, `fill` and `component` (a swap) are the commonest overrides.
- Reach a layer inside a nested instance with a path: `override "glyph/icon-plus.glyph" ...`.
- `check` wants PascalCase component names. Figma's `tone=quiet` names pass only with `check --lossless`; there an instance of the set picks its variant with `override "tone" = "quiet"`.

## Glass card

Find the icon name first. Without a match, the command suggests the closest names.

```sh
akort-design icons zap
```

Save as `glass.akd`. The glass is a nearly clear fill, a `backdrop-blur`, a light edge and a soft shadow.

```akd
design "Night charge" version=1 {
  styles {
    text "display" font="Inter" weight=600 size=72 line-height=80px letter-spacing=-4%
    text "title" font="Inter" weight=600 size=16 line-height=24px
    text "body" font="Inter" size=14 line-height=20px
  }

  artboard "Charge" id="charge" w=480 h=480 clip=true {
    fill #0b1f3a
    fill linear(#0b1f3a 0, #14506b 0.55, #e58a5b 1) transform=[0, 1, 0, -1, 0, 1]
    ellipse "Sun" id="sun" x=296 y=48 w=160 h=160 {
      fill linear(#ffd9a0 0, #ff7a59 1) transform=[0, 1, 0, -1, 0, 1]
    }

    frame "Glass" id="glass" x=64 y=112 w=352 h=hug layout=column gap=24 p=24 radius=24 {
      fill linear(#ffffff3d 0, #ffffff14 1) transform=[0, 1, 0, -1, 0, 1]
      stroke #ffffff opacity=0.35 weight=1 align=inside
      backdrop-blur radius=32
      shadow y=24 blur=48 spread=-12 color=#04122680

      frame "Header" id="glass.header" w=fill h=hug layout=row gap=12 items=center {
        frame "Badge" id="glass.badge" w=40 h=40 radius=12 fill=#ffffff2e layout=row justify=center items=center {
          icon "zap" id="glass.icon" size=20 color=#ffffff
        }
        text "Charging at home" id="glass.title" w=fill h=hug text-style=@title color=#ffffff
      }

      frame "Level" id="glass.level" w=fill h=hug layout=column gap=4 {
        text "82%" id="glass.value" w=fill h=hug text-style=@display color=#ffffff
        text "Full by 06:30, on the night rate" id="glass.note" w=fill h=hug text-style=@body color=#ffffffd9
      }

      frame "Track" id="glass.track" w=fill h=8 radius=4 fill=#ffffff33 clip=true {
        rect "Progress" id="glass.progress" w=249 h=8 radius=4 fill=#ffffff
      }
    }
  }
}
```

- Later siblings lie in front, so the glass comes after what it blurs.
- `check` warns that `Glass` and `Sun` overlap. Here that is the point.
- Gradients run left to right; `transform=[0, 1, 0, -1, 0, 1]` turns them top to bottom.

## Debugging a render

Save as `bug.akd`. The blue button renders pale, and its own fill is right.

```akd
design "Checkout" version=1 {
  artboard "Checkout" id="checkout" w=360 h=200 fill=#ffffff {
    text "Total $48.00" id="total" x=24 y=24 w=312 h=32 font="Inter" weight=600 size=24 line-height=32px color=#0f172a
    frame "Pay button" id="pay" x=24 y=120 w=312 h=48 radius=12 fill=#1d4ed8 layout=row justify=center items=center {
      text "Pay now" id="pay.label" w=hug h=hug font="Inter" weight=600 size=16 line-height=24px color=#ffffff
    }
    rect "Fade" id="fade" y=80 w=360 h=120 fill=#ffffffb3
  }
}
```

Ask what lies at a point of the button. Hits are listed front to back; `...` marks lines left out here.

```sh
akort-design inspect-at bug.akd --x 60 --y 144 --depth all
```

```text
pixel (60, 144) point (60, 144) #bccaf3ff | 360x200 @1x | ...
[0] Rectangle "Fade" id=fade occ=checkout/fade
  source: bug.akd:7:5
  world: [0, 80, 360, 200]  local: [0, 0, 360, 120]
  fills: #ffffffff [opacity=0.702]
  ...
[1] Frame "Pay button" id=pay occ=checkout/pay
  source: bug.akd:4:5
  world: [24, 120, 336, 168]  local: [0, 0, 312, 48]
  fills: #1d4ed8ff
  ...
[2] Frame "Checkout" id=checkout
  ...
```

The pixel is `#bccaf3`, not `#1d4ed8`: hit 0, a white layer at 70% opacity, lies over the button. Its `source` is line 7. Move that line above the button, and the button is in front again.

```sh
akort-design lint bug.akd
akort-design inspect-at bug.akd --x 60 --y 144 --depth all --json
akort-design inspect-at bug.akd --x 60 --y 144 --depth all -o hits
```

- `lint` finds this one too: `Fade` and `Pay button` overlap.
- `--json` prints every value for a script or an agent.
- `-o hits` writes the area around the point and a picture of each hit.
- Without `--depth all`, only the front hit is listed.
- `world` is left, top, right, bottom in the picture. If the layer you expect is no hit, compare the point with its box, then look for a clip or `visible=false`.
