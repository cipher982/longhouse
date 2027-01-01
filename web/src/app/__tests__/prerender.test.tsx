import { readFileSync } from "node:fs";
import path from "node:path";
import { render, screen } from "@testing-library/react";
import { renderToString } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { AfterHydration } from "@/features/marketing/AfterHydration";
import { PageMetaCollectorContext, usePageMeta, type CollectedPageMeta } from "@/shared/hooks/usePageMeta";
// @ts-expect-error plain .mjs shared with web/scripts/prerender.mjs
import { buildPage, chunkAssets, NOT_FOUND_ROUTE, sitemapRoutes } from "../../../scripts/prerender-page.mjs";
import { renderRoute } from "../prerender";

const SHELL = `<!doctype html>
<html lang="en">
  <head>
    <title>Shell</title>
    <meta
      name="description"
      content="shell description"
    />
    <meta property="og:title" content="Shell" />
    <meta property="og:description" content="shell description" />
    <meta property="og:url" content="https://longhouse.ai" />
    <meta name="twitter:title" content="Shell" />
    <meta name="twitter:description" content="shell description" />
  </head>
  <body>
    <div id="react-root"></div>
  </body>
</html>`;

const SITEMAP = readFileSync(path.resolve(import.meta.dirname, "../../../public/sitemap.xml"), "utf8");
const ROUTES: Array<{ origin: string; pathname: string }> = sitemapRoutes(SITEMAP);

describe("prerender page assembly", () => {
  it("gives each route its own title, description, canonical and OpenGraph tags", () => {
    const page = buildPage(
      SHELL,
      { origin: "https://longhouse.ai", pathname: "/docs/cli" },
      { html: "<h1>CLI</h1>", meta: { title: 'CLI "reference"', description: "Every <command>." } },
    );

    expect(page).toContain('<title>CLI &quot;reference&quot;</title>');
    expect(page).toContain('<meta name="description" content="Every &lt;command&gt;." />');
    expect(page).toContain('<meta property="og:title" content="CLI &quot;reference&quot;" />');
    expect(page).toContain('<meta property="og:url" content="https://longhouse.ai/docs/cli" />');
    expect(page).toContain('<meta name="twitter:description" content="Every &lt;command&gt;." />');
    expect(page).toContain('<link rel="canonical" href="https://longhouse.ai/docs/cli" />');
    expect(page).toContain('<div id="react-root" data-ui-effects="on"><h1>CLI</h1></div>');
    expect(page).toContain('<html lang="en" class="public-page-scroll">');
    expect(page).not.toContain("shell description");
  });

  it("marks the root the way the page's own effects setting will", () => {
    const route = { origin: "https://longhouse.ai", pathname: "/blog" };
    const meta = { title: "t", description: "d" };

    expect(buildPage(SHELL, route, { html: "", meta: { ...meta, uiEffects: false } })).toContain('data-ui-effects="off"');
    expect(buildPage(SHELL, route, { html: "", meta: { ...meta, uiEffects: true } })).toContain('data-ui-effects="on"');
    expect(buildPage(SHELL, route, { html: "", meta })).toContain('data-ui-effects="on"');
  });

  it("links a lazy route's chunk and CSS, but nothing the shell already loads", () => {
    const shell = SHELL.replace("</head>", '<script type="module" src="/assets/index-1.js"></script>\n</head>');
    const manifest = {
      "index.html": { file: "assets/index-1.js", isEntry: true },
      "src/docs.tsx": { file: "assets/docs-2.js", isDynamicEntry: true, imports: ["index.html", "_shared-3.js"], css: ["assets/docs-2.css"] },
      "_shared-3.js": { file: "assets/shared-3.js" },
    };
    const assets = chunkAssets(manifest, ["src/docs.tsx"], shell);
    expect(assets).toEqual({ scripts: ["/assets/docs-2.js", "/assets/shared-3.js"], styles: ["/assets/docs-2.css"] });

    const page = buildPage(shell, { origin: "https://longhouse.ai", pathname: "/docs" }, { html: "", meta: { title: "t", description: "d" } }, assets);
    expect(page).toContain('<link rel="modulepreload" crossorigin href="/assets/docs-2.js">');
    expect(page).toContain('<link rel="stylesheet" crossorigin href="/assets/docs-2.css">');

    expect(() => chunkAssets(manifest, ["src/missing.tsx"], shell)).toThrow(/not a lazily loaded chunk/);
    expect(() => chunkAssets(manifest, ["_shared-3.js"], shell)).toThrow(/not a lazily loaded chunk/);
  });

  it("keeps the not-found page out of the index: no canonical link, a noindex tag", () => {
    expect(NOT_FOUND_ROUTE.pathname).toBe("/404");
    const page = buildPage(SHELL, NOT_FOUND_ROUTE, { html: "<h1>Page not found</h1>", meta: { title: "t", description: "d" } });

    expect(page).toContain('<meta name="robots" content="noindex" />');
    expect(page).not.toContain('rel="canonical"');
    expect(SITEMAP).not.toContain("/404");
  });

  it("refuses a page that never set its own title", () => {
    expect(() =>
      buildPage(SHELL, { origin: "https://longhouse.ai", pathname: "/nope" }, { html: "", meta: {} }),
    ).toThrow(/sets no title/);
  });

  it("refuses a shell it cannot fill in", () => {
    expect(() =>
      buildPage(
        SHELL.replace('<meta property="og:url" content="https://longhouse.ai" />', ""),
        { origin: "https://longhouse.ai", pathname: "/" },
        { html: "", meta: { title: "t", description: "d" } },
      ),
    ).toThrow(/no og:url/);
  });

  it("collects the page's own title and description while rendering", () => {
    function Page() {
      usePageMeta({ title: "T", description: "D" });
      return null;
    }
    const meta: CollectedPageMeta = {};
    renderToString(
      <PageMetaCollectorContext.Provider value={meta}>
        <Page />
      </PageMetaCollectorContext.Provider>,
    );
    expect(meta).toEqual({ title: "T", description: "D" });
  });

  it("shows the fallback in server HTML and the section in a client render", () => {
    const tree = (
      <AfterHydration fallback={<p>placeholder</p>}>
        <p>demo</p>
      </AfterHydration>
    );
    expect(renderToString(tree)).toContain("placeholder");
    expect(renderToString(tree)).not.toContain("demo");
    render(tree);
    expect(screen.getByText("demo")).toBeInTheDocument();
  });
});

describe("prerendered routes", () => {
  it.each(ROUTES.map((route) => route.pathname))("%s renders its own page", async (pathname) => {
    const { html, meta } = await renderRoute(pathname);

    expect(meta.title, `${pathname} sets no title`).toBeTruthy();
    expect(meta.description, `${pathname} sets no description`).toBeTruthy();
    expect(html).toContain("<h1");
    expect(html).not.toContain("Something went wrong");
  });

  it("exposes the sample-only trial to command-line readers before signup", async () => {
    const { html } = await renderRoute("/docs/quickstart");
    const trial = html.indexOf("curl -fsSL https://longhouse.ai/try.sh | bash");
    expect(trial).toBeGreaterThan(-1);
    expect(html.indexOf("Sign up for Hosted")).toBeGreaterThan(trial);
    expect(html).toContain("Tighten sliding-window rate limiter on auth routes");
    expect(html).toContain("longhouse uninstall --dry-run");
  });

  it("links both tasks from the homepage and explains the limits of imported history", async () => {
    const home = await renderRoute("/");
    const search = await renderRoute("/docs/search");
    const phone = await renderRoute("/docs/remote-control");

    expect(home.html).toContain('href="/docs/search"');
    expect(home.html).toContain('href="/docs/remote-control"');
    expect(search.meta.title).toContain("Search Claude Code and Codex session history");
    expect(search.html).toContain("curl -fsSL https://longhouse.ai/try.sh | bash");
    expect(search.html).toContain("Tighten sliding-window rate limiter on auth routes");
    expect(search.html).toContain("Imported sessions are read-only");
    expect(phone.meta.title).toContain("Control Claude Code and Codex from your phone");
    expect(phone.html).toContain("longhouse claude");
    expect(phone.html).toContain("longhouse codex");
    expect(phone.html).toContain("cannot send instructions to them");
  });

  it("keeps the agent guide linked to public pages and the inspectable demo", () => {
    const guide = readFileSync(path.resolve(import.meta.dirname, "../../../public/llms.txt"), "utf8");
    const pages = new Set(ROUTES.map(({ pathname }) => pathname));
    const links = Array.from(guide.matchAll(/\]\(https:\/\/longhouse\.ai([^)]*)\)/g), ([, path]) => path.split("#")[0]);
    expect(links).toEqual(expect.arrayContaining(["/docs/search", "/docs/remote-control", "/try.sh"]));
    for (const link of links) {
      if (link !== "/try.sh") expect(pages.has(link), link).toBe(true);
    }
  });

  it("an unknown path renders the not-found page, not the landing page", async () => {
    const { html, meta } = await renderRoute(NOT_FOUND_ROUTE.pathname);

    expect(meta.title).toBe("Page not found - Longhouse");
    expect(html).toContain("Page not found");
    expect(html).toContain('href="/docs"');
    expect(html).toContain('href="https://longhouse.ai/signup"');
    expect(html).not.toContain('id="landing-install"');
  });

  it("the blog and landing page turn app effects off", async () => {
    expect((await renderRoute("/blog")).meta.uiEffects).toBe(false);
    expect((await renderRoute("/")).meta.uiEffects).toBe(false);
  });

  it("the integrations page documents the providers it names and counts them", async () => {
    const { html, meta } = await renderRoute("/docs/integrations");

    expect(html).toContain("Eight supported agents");
    expect(meta.description).toContain("eight");
    for (const name of ["Claude Code", "Codex CLI", "Cursor Agent", "OpenCode", "Pi Agent", "Oh My Pi", "Antigravity CLI", "Grok Build"]) {
      expect(html).toContain(name);
    }
  });

  it("prerenders the phone workflow and setup before archive search and agent capabilities", async () => {
    const { html } = await renderRoute("/");

    expect(html).toContain("<h1>Longhouse</h1>");
    expect(html).toContain("Search your coding sessions across agents and computers.");
    expect(html).toContain('href="#execution"');
    expect(html).toContain('href="#live-demo"');
    expect(html).toContain("longhouse claude");
    expect(html).toContain("longhouse codex");
    expect(html).toContain("Search across agents");
    expect(html).toContain("<mark>flaky</mark>");
    expect(html.indexOf("<h1>Longhouse</h1>")).toBeLessThan(html.indexOf('id="execution"'));
    expect(html.indexOf('id="execution"')).toBeLessThan(html.indexOf("Search across agents"));
    expect(html).toContain('src="/images/landing/longhouse.webp');
    expect(html).not.toContain('src="/src/');
    expect(html).toContain("Join the free beta");
    expect(html).toContain("LONGHOUSEBETA");
    expect(html).toContain("https://longhouse.ai/signup");
    expect(html).toContain('<h2>How it works</h2>');
    expect(html).toContain("Sign up for Hosted");
    expect(html).toContain("verify your email and choose your address. Hosted is $20/month.");
    expect(html).not.toMatch(/free alpha|free during|no card required|switch to paid/i);
    expect(html).toContain("Mac app (Apple silicon, macOS 14+)");
    expect(html).toContain("On your computer");
    expect(html).toContain("On your phone");
    expect(html).toContain("releases/latest/download/Longhouse-macos-arm64.dmg");
    expect(html).not.toContain('href="/download/macos"');
    expect(html).toContain("Supported agents");
    // Support is generated from the provider contract, so the static page carries it.
    expect(html).toContain("landing-provider-capability");
    expect(html).not.toMatch(/Certification status|data-certification/);
    // Demos mount after hydration, so no demo chrome and no streaming instructions in the HTML.
    expect(html).not.toContain("Starting a disposable Linux sandbox");
    expect(html).not.toMatch(/\$RC\(|<template id="B:/);
  });
});
