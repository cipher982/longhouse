import { buildUrl } from "@/shared/api/base";
import { fetchWithAuth } from "@/shared/auth/authFetch";
import { createRoot } from "react-dom/client";
import { SyntaxHighlighter, emberPrismTheme, resolveHighlightLanguage } from "./syntaxHighlighter";
import { useParams } from "react-router";
import { FilePreviewError, previewFile } from "../../shared/session/filePreview";
import "../../shared/session/filePreview.css";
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
import { useImageLightbox } from "@/shared/ui/ImageLightbox";
import { renderMathContent } from "@/shared/math/render";
import { extractMath, remarkMath } from "@/shared/math/markdownMath";
import "@/shared/math/math.css";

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
        label={<FileRef raw={citation.title} display={citation.display} title={citation.title} />}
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

export const MARKDOWN_PLUGINS = [remarkGfm, remarkCodeSpanLinks];

/**
 * Link and image targets reach their components untouched so they can tell a
 * local file from a web address (the default transform blanks `file:` and
 * leaves `/abs/shot.png` to 404 against this host). The components never emit
 * a target that is not http(s) (or mailto for links).
 */
export const markdownUrlTransform: UrlTransform = (url, key) =>
  key === "href" || key === "src" ? url : defaultUrlTransform(url);

/**
 * An image in an agent's reply. A plain click (or Enter) opens it full screen,
 * even when the image sits inside a link; a modified click keeps the browser's
 * own behaviour. No wrapping element, so it stays valid inside a link.
 */
function MarkdownImage({ src, alt }: { src: string; alt: string }) {
  const { open, lightbox } = useImageLightbox();
  return (
    <>
      <img
        className="tl-md-image"
        src={src}
        alt={alt}
        loading="lazy"
        role="button"
        tabIndex={0}
        aria-label={alt ? `View ${alt}` : "View image"}
        onClick={(event) => {
          if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
          event.preventDefault();
          event.stopPropagation();
          open(src, alt || "Image");
        }}
        onKeyDown={(event) => {
          if (event.key !== "Enter" && event.key !== " ") return;
          event.preventDefault();
          open(src, alt || "Image");
        }}
      />
      {lightbox}
    </>
  );
}

async function parsePreviewError(response: Response): Promise<FilePreviewError> {
  try {
    const body = await response.json();
    const detail = body?.detail;
    if (detail && typeof detail === "object") {
      const message = typeof detail.message === "string" && detail.message.trim() ? detail.message.trim() : "";
      const code = typeof detail.code === "string" ? detail.code : undefined;
      if (message) return new FilePreviewError(message, code);
    }
    if (typeof detail === "string" && detail.trim()) {
      return new FilePreviewError(detail.trim());
    }
  } catch {
    // Non-JSON response body; fall back to status-based message below.
  }
  if (response.status === 503) return new FilePreviewError("Source machine is offline or timed out.");
  if (response.status === 429) return new FilePreviewError("Too many file previews right now. Wait a moment and try again.");
  if (response.status === 403) return new FilePreviewError("Not allowed to preview files from that machine.");
  if (response.status === 404) return new FilePreviewError("This file is unavailable on the session machine.");
  if (response.status === 424) return new FilePreviewError("File transfer failed. Try again.");
  return new FilePreviewError("Couldn’t open this file.");
}

async function loadPreview(session: string, path: string, signal: AbortSignal) {
  const response = await fetchWithAuth(
    buildUrl(`/timeline/sessions/${encodeURIComponent(session)}/preview-file`),
    { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ path }), signal },
  );
  if (!response.ok) throw await parsePreviewError(response);
  if (response.headers.get("content-type") !== "application/octet-stream") {
    throw new FilePreviewError("Unexpected response while opening this file.");
  }
  let blob: Blob;
  try {
    blob = await response.blob();
  } catch {
    throw new FilePreviewError("Download was interrupted before the full file arrived. Try again.");
  }
  const length = response.headers.get("content-length");
  if (length && Number(length) !== blob.size) {
    throw new FilePreviewError("Download was interrupted before the full file arrived. Try again.");
  }
  return blob;
}

function markdownFile(body: HTMLElement, text: string) {
  const root = createRoot(body);
  root.render(<ReactMarkdown remarkPlugins={[remarkGfm]} skipHtml components={{
    img: ({ alt }) => <span>{alt}</span>,
    a: ({ href, children }) => /^https?:/i.test(href ?? "") ?
      <a href={href} target="_blank" rel="noreferrer noopener">{children}</a> : <span>{children}</span>,
  }}>{text}</ReactMarkdown>);
  return () => root.unmount();
}

function highlightFile(body: HTMLElement, text: string, path: string, [first, last]: number[]) {
  if (text.length > 20000 || /\.(md|txt)$/i.test(path)) return;
  const language = resolveHighlightLanguage(detectLanguage(text, { filePath: path }));
  if (!language) return;
  const root = createRoot(body);
  root.render(
    <SyntaxHighlighter
      language={language}
      style={emberPrismTheme}
      showLineNumbers
      wrapLines
      lineProps={(line) => ({
        style: { display: "block", background: line >= first && line <= last ? "#70511f" : undefined },
        ...(line === first ? { ref: (el: HTMLElement | null) => { el?.scrollIntoView({ block: "center" }); } } : {}),
      })}
    >{text}</SyntaxHighlighter>,
  );
  return () => root.unmount();
}

function FileRef({ display, title, raw, inline }: { display: string; title: string; raw: string; inline?: boolean }) {
  const [blob, setImage] = useState<Blob>();
  const [image, setUrl] = useState<string>();
  useEffect(() => {
    if (!blob) return;
    const src = URL.createObjectURL(blob);
    setUrl(src);
    return () => URL.revokeObjectURL(src);
  }, [blob]);
  const { sessionId } = useParams();
  return (
    <button type="button" className="tl-file-ref" title={title} onClick={(event) => {
      event.preventDefault();
      event.stopPropagation();
      void previewFile(raw, sessionId ?? "", loadPreview, { inlineImage: inline ? setImage : undefined, highlight: highlightFile, markdown: markdownFile });
    }}>
      {image ? <img className="tl-md-image" src={image} alt={display} /> : display}
    </button>
  );
}

/** Links, inline code and math, shared by every markdown surface in the timeline. */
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
    if (target.kind === "file") return <FileRef raw={href ?? ""} display={target.display} title={target.title} />;
    return <>{children}</>;
  },
  img: ({ node: _node, src, alt }) => {
    const source = typeof src === "string" ? src : "";
    // An image the viewer cannot load is named by its file, not its caption.
    const target = classifyLinkTarget(source, "");
    if (target.kind === "web" && /^https?:/i.test(target.href)) {
      return <MarkdownImage src={target.href} alt={alt ?? ""} />;
    }
    if (target.kind === "file") return <FileRef inline key={source} raw={source} display={target.display} title={target.title} />;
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
  span: ({ node: _node, ...props }) => {
    const tex = (props as Record<string, unknown>)["data-math-tex"];
    if (typeof tex === "string") {
      const display = (props as Record<string, unknown>)["data-math-display"] === "true";
      return display ? (
        <span
          className="lh-math-block"
          dangerouslySetInnerHTML={{ __html: renderMathContent(tex, true) }}
        />
      ) : (
        <span
          className="lh-math"
          dangerouslySetInnerHTML={{ __html: renderMathContent(tex, false) }}
        />
      );
    }
    return <span {...props} />;
  },
  div: ({ node: _node, ...props }) => {
    const tex = (props as Record<string, unknown>)["data-math-tex"];
    if (typeof tex === "string") {
      return (
        <div
          className="lh-math-block"
          dangerouslySetInnerHTML={{ __html: renderMathContent(tex, true) }}
        />
      );
    }
    return <div {...props} />;
  },
};

const MARKDOWN_COMPONENTS: Components = {
  ...MARKDOWN_INLINE_COMPONENTS,
  table: ({ node: _node, children }) => <MarkdownTable>{children}</MarkdownTable>,
  pre: ({ node: _node, children }) => <MarkdownFence>{children}</MarkdownFence>,
};

export const MarkdownBody = memo(function MarkdownBody({
  content,
}: {
  content: string;
}) {
  const extracted = extractMath(content);
  const plugins = extracted.math.length
    ? [remarkGfm, remarkMath(extracted.math), remarkCodeSpanLinks]
    : MARKDOWN_PLUGINS;
  return (
    <ReactMarkdown
      remarkPlugins={plugins}
      components={MARKDOWN_COMPONENTS}
      urlTransform={markdownUrlTransform}
    >
      {extracted.markdown}
    </ReactMarkdown>
  );
});
