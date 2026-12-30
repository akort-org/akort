import { Fragment, useRef, type ReactNode } from "react";
import { CopyChip } from "../CopyChip";
import { highlight } from "./highlight";
import type { Block, Inline } from "./markdown";
import { DOC_TOPICS } from "./pages";
import { Preview } from "./Preview";
import type { DocPreview } from "./previews";

const COPY_LABELS = {
  idle: "Copy",
  copied: "Copied",
  failed: "Press Ctrl+C",
  copiedAnnounce: "Copied to clipboard",
  failedAnnounce: "Copy failed. The code is selected; press Ctrl+C or Cmd+C to copy it.",
} as const;

const LANGUAGE_LABELS: Readonly<Record<string, string>> = {
  akd: ".akd",
  "akd-fragment": ".akd fragment",
  bash: "Terminal",
  sh: "Terminal",
  toml: "TOML",
  json: "JSON",
};

/** `akort-design docs layout` in the text links to the same part of these pages. */
function topicHref(code: string): string | undefined {
  const topic = /^akort-design docs ([a-z]+)$/.exec(code)?.[1];
  return topic === undefined ? undefined : DOC_TOPICS[topic];
}

export function DocInline({ nodes }: { nodes: readonly Inline[] }): ReactNode {
  return nodes.map((node, index) => {
    switch (node.type) {
      case "text":
        return node.text;
      case "code": {
        const href = topicHref(node.text);
        const code = <code key={index}>{node.text}</code>;
        return href ? (
          <a key={index} href={href}>
            {code}
          </a>
        ) : (
          code
        );
      }
      case "strong":
        return (
          <strong key={index}>
            <DocInline nodes={node.children} />
          </strong>
        );
      case "link":
        return (
          <a key={index} href={node.href}>
            <DocInline nodes={node.children} />
          </a>
        );
    }
  });
}

function CodeText({ language, text }: { language: string; text: string }): ReactNode {
  return highlight(language, text).map((token, index) =>
    typeof token === "string" ? (
      token
    ) : (
      <span key={index} className={`tok-${token.type}`}>
        {token.text}
      </span>
    ),
  );
}

function CodeBlock({ language, file, text }: { language: string; file?: string; text: string }) {
  const codeRef = useRef<HTMLElement | null>(null);
  const label = file ?? LANGUAGE_LABELS[language];
  return (
    <div className="docs-code">
      {/* Plain "text" fences are messages and schemas, not something to paste. */}
      {label === undefined ? null : (
        <div className="docs-code-bar">
          <span className="mono">{label}</span>
          <CopyChip
            text={text}
            labels={{ ...COPY_LABELS, idleAriaLabel: `Copy code: ${label}` }}
            selectRef={codeRef}
            className="copy-btn--quiet"
          />
        </div>
      )}
      <pre>
        <code ref={codeRef}>
          <CodeText language={language} text={text} />
        </code>
      </pre>
    </div>
  );
}

function ListItem({ nodes, linkTopics }: { nodes: readonly Inline[]; linkTopics: boolean }) {
  const [first, ...rest] = nodes;
  const href = linkTopics && first?.type === "code" ? DOC_TOPICS[first.text] : undefined;
  if (!href || first?.type !== "code") return <DocInline nodes={nodes} />;
  return (
    <>
      <a href={href}>
        <code>{first.text}</code>
      </a>
      <DocInline nodes={rest} />
    </>
  );
}

export function DocBlocks({
  blocks,
  linkTopics = false,
  previews = [],
}: {
  blocks: readonly Block[];
  linkTopics?: boolean;
  previews?: readonly DocPreview[];
}) {
  return blocks.map((block, index) => {
    switch (block.type) {
      case "heading":
        return (
          <h3 key={block.id} id={block.id}>
            <a href={`#${block.id}`} className="docs-anchor">
              <DocInline nodes={block.children} />
            </a>
          </h3>
        );
      case "paragraph":
        return (
          <p key={index}>
            <DocInline nodes={block.children} />
          </p>
        );
      case "list":
        return (
          <ul key={index}>
            {block.items.map((item, itemIndex) => (
              <li key={itemIndex}>
                <ListItem nodes={item} linkTopics={linkTopics} />
              </li>
            ))}
          </ul>
        );
      case "table":
        return (
          <div key={index} className="docs-table">
            <table>
              <thead>
                <tr>
                  {block.head.map((cell, cellIndex) => (
                    <th key={cellIndex} scope="col">
                      <DocInline nodes={cell} />
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {block.rows.map((row, rowIndex) => (
                  <tr key={rowIndex}>
                    {row.map((cell, cellIndex) => (
                      <td key={cellIndex}>
                        <DocInline nodes={cell} />
                      </td>
                    ))}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        );
      case "code":
        return (
          <Fragment key={index}>
            <CodeBlock language={block.language} file={block.file} text={block.text} />
            {previews
              .filter((preview) => block.text.includes(preview.after))
              .map((preview) => (
                <Preview key={preview.entry} preview={preview} />
              ))}
          </Fragment>
        );
    }
  });
}
