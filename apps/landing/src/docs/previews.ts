// The pictures of the examples. scripts/render-design-doc-previews.mjs makes them from the code in the documents and
// runs this file as it is, so it must stay free of imports other than types.
import type { DocPath } from "./pages";

export interface DocPreviewImage {
  /** File in public/design/docs. */
  readonly file: string;
  /** Size of the design; the file has twice as many pixels each way. */
  readonly width: number;
  readonly height: number;
  readonly alt: string;
  /** Shown above the picture when a preview has more than one. */
  readonly label?: string;
  readonly node?: string;
  readonly mode?: string;
}

export interface DocPreview {
  readonly path: DocPath;
  /** Anchor of the `##` section whose code is drawn. */
  readonly section: string;
  /** The preview follows the one code block of the section that contains this text. */
  readonly after: string;
  /** File to render. Its code is the only `akd` block of the section, or the block with `file=` and this name. */
  readonly entry: string;
  readonly images: readonly DocPreviewImage[];
}

export const PREVIEW_VERSION = "1.5.0";
export const PREVIEW_SCALE = 2;
export const PREVIEW_URL = "/design/docs/";

export const DOC_PREVIEWS: readonly DocPreview[] = [
  {
    path: "/design/docs",
    section: "quickstart",
    after: "akort-design render hello.akd -o hello.png",
    entry: "hello.akd",
    images: [
      {
        file: "hello.webp",
        width: 400,
        height: 240,
        alt: "A white card with a green check badge, the title It works, and the line Your first design in plain text.",
      },
    ],
  },
  {
    path: "/design/docs/patterns",
    section: "card-with-auto-layout",
    after: 'design "Invoice card"',
    entry: "card.akd",
    images: [
      {
        file: "card.webp",
        width: 480,
        height: 400,
        alt: "An invoice card: Invoice 1042 for Studio Norra, a green Paid label, the amount $2,480.00, and a View button.",
      },
    ],
  },
  {
    path: "/design/docs/patterns",
    section: "multi-file-project",
    after: "render screens/home.akd -o home.png",
    entry: "screens/home.akd",
    images: [
      {
        file: "harbor-home.webp",
        width: 390,
        height: 320,
        alt: "A phone screen: Good morning, Mina, a trip card from Vaxholm to Sandhamn, and a Reserve a seat button.",
      },
    ],
  },
  {
    path: "/design/docs/patterns",
    section: "light-and-dark-modes",
    after: "render modes.akd --mode Theme=dark",
    entry: "modes.akd",
    images: [
      {
        file: "modes-light.webp",
        width: 400,
        height: 400,
        label: "light",
        alt: "The focus timer in light mode: 16:40 of 25 minutes left on a white panel, with a dark orange Pause button.",
      },
      {
        file: "modes-dark.webp",
        width: 400,
        height: 400,
        label: "dark",
        mode: "Theme=dark",
        alt: "The same focus timer in dark mode: a near-black panel, light text, and a bright orange Pause button.",
      },
    ],
  },
  {
    path: "/design/docs/patterns",
    section: "variants-and-instance-overrides",
    after: "render variants.akd --node access",
    entry: "variants.akd",
    images: [
      {
        file: "variants-access.webp",
        width: 440,
        height: 400,
        node: "access",
        alt: "A Who can edit panel with two members, Ines Moreau and Tomas Keller, and the buttons Save access and Cancel.",
      },
    ],
  },
  {
    path: "/design/docs/patterns",
    section: "glass-card",
    after: 'design "Night charge"',
    entry: "glass.akd",
    images: [
      {
        file: "glass.webp",
        width: 480,
        height: 480,
        alt: "A frosted glass card over a sunset: Charging at home, 82%, full by 06:30. The sun behind it is blurred.",
      },
    ],
  },
  {
    path: "/design/docs/patterns",
    section: "debugging-a-render",
    after: 'design "Checkout"',
    entry: "bug.akd",
    images: [
      {
        file: "bug.webp",
        width: 360,
        height: 200,
        alt: "The checkout screen with the bug: a white layer washes out the blue Pay now button.",
      },
    ],
  },
];
