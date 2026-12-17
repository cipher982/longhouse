import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import path from "node:path";
import { defineConfig, type Plugin } from "vite";

// Builds the iOS transcript document (web/src/embeds/ios-transcript) into one
// self-contained, unminified HTML file: ios/Resources/Transcript/transcript.html.
// The app loads it with loadHTMLString and a Runtime Host base URL, so it can
// fetch nothing of its own: every script and style is inlined here. The file
// is checked in like the OpenAPI SDK, so iOS builds never need bun.
//
//   bun run build:ios-transcript            regenerate the checked-in file
//   make validate-ios-transcript            fail when it is stale

const embedRoot = path.resolve(import.meta.dirname, "src/embeds/ios-transcript");
export const transcriptOutDir = path.resolve(import.meta.dirname, "../ios/Resources/Transcript");
export const transcriptFileName = "transcript.html";

/// The palette marker the app replaces with TranscriptPalette.cssRootBlock.
/// It must reach the output verbatim, as the first thing in the first style.
export const rootBlockMarker = "/* __LH_ROOT_BLOCK__ */";

/// The document shows transcript text an agent may have read off any web page,
/// on the Runtime Host's origin with the session cookie in its jar. Only its
/// own script runs (by hash; no inline handlers, no eval), it opens no
/// connections, and it loads images only: the host's media (the origin is not
/// known when the file is built, and a prewarmed document has none) and the
/// composer's data: thumbnails. Styles stay inline because the app splices its
/// palette into the stylesheet at runtime.
export function contentSecurityPolicy(scriptHash: string): string {
  return [
    "default-src 'none'",
    `script-src '${scriptHash}'`,
    "style-src 'unsafe-inline'",
    "img-src https: http: data: lh-media:",
    "connect-src 'none'",
    "base-uri 'none'",
    "form-action 'none'",
  ].join("; ");
}

function inlineIntoSingleHtml(): Plugin {
  return {
    name: "ios-transcript-single-file",
    enforce: "post",
    generateBundle(_options, bundle) {
      const html = Object.values(bundle).find((entry) => entry.type === "asset" && entry.fileName.endsWith(".html"));
      if (!html || html.type !== "asset") throw new Error("ios-transcript: no HTML entry in the bundle");
      let document = String(html.source);
      // The stylesheet goes in verbatim, not through Vite's CSS pipeline: the
      // app splices its palette in at the marker with a plain string replace.
      const css = readFileSync(path.join(embedRoot, "transcript.css"), "utf8").trim();
      if (!css.startsWith(rootBlockMarker)) {
        throw new Error(`ios-transcript: transcript.css must start with ${rootBlockMarker}`);
      }
      const mathCss = readFileSync(path.join(import.meta.dirname, "src/shared/math/math.css"), "utf8").trim();
      // A function replacement: `$&` and friends in the source stay literal.
      document = document.replace("</head>", () => `  <style>\n${css}\n\n${mathCss}\n  </style>\n</head>`);
      const scripts: string[] = [];
      for (const [fileName, entry] of Object.entries(bundle)) {
        if (entry === html) continue;
        if (entry.type !== "chunk") {
          throw new Error(`ios-transcript: unexpected asset ${fileName}; the document must stay self-contained`);
        }
        const escaped = fileName.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
        document = document.replace(new RegExp(`\\s*<script[^>]*src="[^"]*${escaped}"[^>]*></script>`), "");
        // Classic, not module: the document ran as one synchronous script at
        // the end of <body>, and WebKit calls its globals after didFinish.
        const script = `\n${entry.code.trim()}\n  `;
        // The policy pins this text by hash, so the HTML parser and the app's
        // palette splice must both leave it exactly as written.
        if (/[\r\0]/.test(script) || /<\/script/i.test(script) || script.includes(rootBlockMarker)) {
          throw new Error(`ios-transcript: ${fileName} cannot be inlined byte-for-byte`);
        }
        scripts.push(script);
        document = document.replace("</body>", () => `  <script>${script}</script>\n</body>`);
        delete bundle[fileName];
      }
      if (scripts.length !== 1) throw new Error(`ios-transcript: expected one script, got ${scripts.length}`);
      // The hash covers the script element's text exactly as written above.
      const hash = `sha256-${createHash("sha256").update(scripts[0], "utf8").digest("base64")}`;
      const meta = `<meta http-equiv="Content-Security-Policy" content="${contentSecurityPolicy(hash)}">`;
      const charset = '<meta charset="utf-8">';
      if (!document.includes(charset)) throw new Error("ios-transcript: index.html must declare its charset first");
      // First after the charset, so the policy covers everything that follows.
      document = document.replace(charset, () => `${charset}\n  ${meta}`);
      html.fileName = transcriptFileName;
      html.source = document;
    },
  };
}

export default defineConfig({
  root: embedRoot,
  base: "./",
  logLevel: "warn",
  plugins: [inlineIntoSingleHtml()],
  build: {
    outDir: transcriptOutDir,
    emptyOutDir: true,
    minify: false,
    cssMinify: false,
    modulePreload: false,
    sourcemap: false,
    assetsInlineLimit: Number.MAX_SAFE_INTEGER,
    rolldownOptions: {
      input: path.join(embedRoot, "index.html"),
      output: {
        // One classic script: no imports survive bundling, so an IIFE keeps
        // every helper out of the page's global scope.
        format: "iife",
      },
    },
  },
});
