import { Children, isValidElement, memo, useEffect, useRef, useState, type ReactNode } from "react";
import ReactMarkdown, { defaultUrlTransform, type Components, type UrlTransform } from "react-markdown";
import remarkGfm from "remark-gfm";
import {
  classifyLinkTarget,
  codeSpanWebUrl,
  parseCodeCitation,
  shortenHomeCodePath,
} from "../../shared/session/model/linkTargets";
import { CodeFence, detectLanguage } from "./CodeFence";

function extractNodeText(node: ReactNode): string {
  if (typeof node === "string") return node;
  if (typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(extractNodeText).join("");
  if (isValidElement<{ children?: ReactNode }>(node)) {
    return extractNodeText(node.props.children);
  }
  return "";
}

function MarkdownFence({ children }: { children?: ReactNode }) {
  const firstChild = Children.toArray(children)[0];
  const codeProps = isValidElement<{ className?: string; children?: ReactNode }>(firstChild)
    ? firstChild.props
    : null;
  const rawClass = codeProps?.className ?? "";
  const langMatch = /(?:^|\s)language-([^\s]+)/.exec(rawClass);
  const rawLang = langMatch ? langMatch[1] : null;

  const rawText = codeProps ? extractNodeText(codeProps.children) : extractNodeText(children);
  const codeText = rawText.endsWith("\n") ? rawText.slice(0, -1) : rawText;
  // Cursor cites code as ```12:15:app/components/Todo.tsx.
  const citation = parseCodeCitation(rawLang);
  if (citation) {
    return (
      <CodeFence
        text={codeText}
        language={detectLanguage(codeText, { filePath: citation.path })}
        label={citation.display}
        labelTitle={citation.title}
        variant="prose"
      />
    );
  }

  return <CodeFence text={codeText} language={rawLang} variant="prose" />;
}

/** Serialize a rendered HTML table into a clean GFM pipe table for clipboard copy. */
export function serializeTableToMarkdown(tableEl: HTMLTableElement): string {
  const rows = Array.from(tableEl.querySelectorAll("tr"));
  if (rows.length === 0) return "";

  const matrix = rows.map((tr) =>
    Array.from(tr.querySelectorAll("th, td")).map((cell) =>
      (cell.textContent ?? "").replace(/\s+/g, " ").trim().replace(/\|/g, "\\|"),
    ),
  );
  const colCount = Math.max(...matrix.map((r) => r.length));
  if (colCount === 0) return "";

  const padRow = (cells: string[]) => {
    const padded = Array.from({ length: colCount }, (_, i) => cells[i] ?? "");
    return `| ${padded.join(" | ")} |`;
  };

  const lines: string[] = [padRow(matrix[0])];
  lines.push(`| ${Array.from({ length: colCount }, () => "---").join(" | ")} |`);
  for (let i = 1; i < matrix.length; i++) {
    lines.push(padRow(matrix[i]));
  }
  return lines.join("\n");
}

function MarkdownTable({ children }: { children?: ReactNode }) {
  const tableRef = useRef<HTMLTableElement | null>(null);
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const timerRef = useRef<number | null>(null);

  useEffect(
    () => () => {
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    },
    [],
  );

  const handleCopy = (e: React.MouseEvent<HTMLButtonElement>) => {
    e.stopPropagation();
    const tableEl = tableRef.current;
    const clipboard = navigator?.clipboard;
    if (!tableEl || !clipboard?.writeText) {
      setCopyState("failed");
      return;
    }
    const markdown = serializeTableToMarkdown(tableEl);
    clipboard.writeText(markdown).then(
      () => {
        setCopyState("copied");
        if (timerRef.current !== null) window.clearTimeout(timerRef.current);
        timerRef.current = window.setTimeout(() => setCopyState("idle"), 1600);
      },
      () => {
        setCopyState("failed");
        if (timerRef.current !== null) window.clearTimeout(timerRef.current);
        timerRef.current = window.setTimeout(() => setCopyState("idle"), 2000);
      },
    );
  };

  return (
    <div className="tl-msg__table-wrap">
      <div className="tl-msg__table-actions">
        <button
          type="button"
          className="tl-msg__table-copy"
          aria-label="Copy table"
          onClick={handleCopy}
        >
          {copyState === "copied" ? "Copied" : copyState === "failed" ? "Copy failed" : "Copy table"}
        </button>
        <span className="sr-only" aria-live="polite">
          {copyState === "copied" ? "Table copied to clipboard" : copyState === "failed" ? "Copy failed" : ""}
        </span>
      </div>
      <div className="tl-msg__table-scroll">
        <table ref={tableRef}>{children}</table>
      </div>
    </div>
  );
}

interface MdastNode {
  type: string;
  value?: string;
  url?: string;
  children?: MdastNode[];
}

/**
 * Wraps an inline code span that is one web URL (`https://x.io/`) in a link,
 * so it opens like any other link and the `a` component vets it. Code inside
 * a link already is left alone, and fences are `code` nodes, not `inlineCode`.
 */
function remarkCodeSpanLinks() {
  const visit = (node: MdastNode) => {
    if (!node.children || node.type === "link" || node.type === "linkReference") return;
    node.children = node.children.map((child) => {
      const url = child.type === "inlineCode" && child.value ? codeSpanWebUrl(child.value) : null;
      if (url) return { type: "link", url, children: [child] };
      visit(child);
      return child;
    });
  };
  return (tree: MdastNode) => {
    visit(tree);
  };
}

/**
 * Turns soft line breaks (`\n`) in text nodes into hard `<br>` breaks so
 * multi-line chat messages (e.g. `1\n1\n1`) render on separate lines instead
 * of collapsing into spaces, while leaving code blocks and inline code intact.
 */
function remarkSoftBreaks() {
  const visit = (node: MdastNode) => {
    if (!node.children) return;
    for (let i = 0; i < node.children.length; i += 1) {
      const child = node.children[i];
      if (child.type === "text" && typeof child.value === "string" && /[\r\n]/.test(child.value)) {
        const parts = child.value.split(/\r?\n/);
        const replacement: MdastNode[] = [];
        for (let p = 0; p < parts.length; p += 1) {
          if (parts[p].length > 0) {
            replacement.push({ type: "text", value: parts[p] });
          }
          if (p < parts.length - 1) {
            replacement.push({ type: "break" });
          }
        }
        node.children.splice(i, 1, ...replacement);
        i += replacement.length - 1;
      } else {
        visit(child);
      }
    }
  };
  return (tree: MdastNode) => {
    visit(tree);
  };
}

export const MARKDOWN_PLUGINS = [remarkGfm, remarkCodeSpanLinks];
const MARKDOWN_PLUGINS_WITH_BREAKS = [remarkGfm, remarkCodeSpanLinks, remarkSoftBreaks];

/**
 * Link and image targets reach their components untouched so they can tell a
 * local file from a web address (the default transform blanks `file:` and
 * leaves `/abs/shot.png` to 404 against this host). The components never emit
 * a target that is not http(s) (or mailto for links).
 */
export const markdownUrlTransform: UrlTransform = (url, key) =>
  key === "href" || key === "src" ? url : defaultUrlTransform(url);

function FileRef({ display, title }: { display: string; title: string }) {
  return (
    <span className="tl-file-ref" title={title}>
      {display}
    </span>
  );
}

/** Links and inline code, shared by every markdown surface in the timeline. */
export const MARKDOWN_INLINE_COMPONENTS: Components = {
  a: ({ node: _node, href, children, ...props }) => {
    const target = classifyLinkTarget(href, extractNodeText(children));
    if (target.kind === "web") {
      return (
        <a {...props} href={target.href} target="_blank" rel="noreferrer noopener">
          {children}
        </a>
      );
    }
    // A file on the agent's machine opens from nowhere a viewer is; show its name.
    if (target.kind === "file") return <FileRef display={target.display} title={target.title} />;
    return <>{children}</>;
  },
  img: ({ node: _node, src, alt }) => {
    const source = typeof src === "string" ? src : "";
    // An image the viewer cannot load is named by its file, not its caption.
    const target = classifyLinkTarget(source, "");
    if (target.kind === "web" && /^https?:/i.test(target.href)) {
      return <img src={target.href} alt={alt ?? ""} loading="lazy" />;
    }
    if (target.kind === "file") return <FileRef display={target.display} title={target.title} />;
    return <>{alt}</>;
  },
  code: ({ node: _node, className, children, ...props }) => {
    const short = !className && typeof children === "string" ? shortenHomeCodePath(children) : null;
    return short ? (
      <code {...props} title={children as string}>
        {short}
      </code>
    ) : (
      <code {...props} className={className}>
        {children}
      </code>
    );
  },
};

const MARKDOWN_COMPONENTS: Components = {
  ...MARKDOWN_INLINE_COMPONENTS,
  table: ({ node: _node, children }) => <MarkdownTable>{children}</MarkdownTable>,
  pre: ({ node: _node, children }) => <MarkdownFence>{children}</MarkdownFence>,
};

export const MarkdownBody = memo(function MarkdownBody({
  content,
  preserveLineBreaks = false,
}: {
  content: string;
  preserveLineBreaks?: boolean;
}) {
  return (
    <ReactMarkdown
      remarkPlugins={preserveLineBreaks ? MARKDOWN_PLUGINS_WITH_BREAKS : MARKDOWN_PLUGINS}
      components={MARKDOWN_COMPONENTS}
      urlTransform={markdownUrlTransform}
    >
      {content}
    </ReactMarkdown>
  );
});
