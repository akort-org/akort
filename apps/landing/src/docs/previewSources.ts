// Shared by the render script and the tests; not part of the site.
import { createHash } from "node:crypto";
import type { DocContent } from "./markdown";
import type { DocPreview } from "./previews";

export interface PreviewSource {
  readonly file: string;
  readonly text: string;
}

/** The files of one example, taken from the code blocks of its section. */
export function previewSources(content: DocContent, preview: DocPreview): readonly PreviewSource[] {
  const section = content.sections.find(({ id }) => id === preview.section);
  if (!section) throw new Error(`No section #${preview.section} on ${preview.path}`);
  const code = section.blocks.filter((block) => block.type === "code");
  const project = code.flatMap(({ file, text }) => (file ? [{ file, text }] : []));
  if (project.length > 0) {
    if (!project.some(({ file }) => file === preview.entry)) throw new Error(`No block file=${preview.entry}`);
    return project;
  }
  const designs = code.filter(({ language }) => language === "akd");
  if (designs.length !== 1) throw new Error(`#${preview.section} has ${designs.length} complete designs, not 1`);
  return [{ file: preview.entry, text: designs[0]!.text }];
}

export function sourcesHash(sources: readonly PreviewSource[]): string {
  return createHash("sha256").update(JSON.stringify(sources.map(({ file, text }) => [file, text]))).digest("hex");
}
