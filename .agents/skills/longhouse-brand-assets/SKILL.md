---
name: longhouse-brand-assets
description: Work on Longhouse logos, icons, and derivative assets across menu bar, panel, web, and packaging surfaces without drifting geometry or padding.
---

# Longhouse brand assets

Use this when touching logo or icon files, render scripts, or per-surface derivatives.

## Rule: source assets are geometry contracts

- A raw source icon has zero padding, unless the file is explicitly a padded surface asset.
- Each derivative adds its own inset for its own surface. Do not bake menu bar, panel, favicon or app-icon padding into the upstream source.
- If an icon looks smaller than its neighbors, suspect transparent margins first.

## Paths

| What | Path |
|---|---|
| Master logo art | `web/branding/longhouse-logo-master.svg` |
| Menu bar status item (monochrome, edge to edge) | `desktop/LonghouseMenuBarHarness/Sources/LonghouseMenuBarCore/Resources/LonghouseMenuIcon.png` |
| Panel severity icons | same folder: `LonghousePanelIconGreen.png`, `...Yellow.png`, `...Red.png`, `...Gray.png` |
| Render scripts | `web/scripts/generate-icons.mjs`, `web/scripts/generate-icons.sh` |

## Two different menu bar surfaces

- **Status item** in the menu bar: the dedicated monochrome asset, edge to edge, no baked margin. Attention is handled separately from panel branding.
- **Opened panel header**: severity-toned logo derivatives, with an inset where the larger circular badge needs optical balance.

"Make the icon green, yellow or red" is ambiguous between these. Ask which one, because they are different assets and different product decisions.

## Rendering

Edit the full woodcut in `web/branding/longhouse-logo-master.svg` and the small drawing in `web/branding/longhouse-micro.svg`. Keep the silhouette as the first path in each. The renderer uses it to add a light outline for dark backgrounds.

Run `bash web/scripts/generate-icons.sh` with Bun, librsvg and libwebp installed. It writes the public logo, avatar, favicon, home screen icons, widget, Mac menu and panel images. The Mac packager builds AppIcon.icns from favicon-512.png. The menu stencil uses the small drawing with transparent cutouts. The attention image keeps the outline so the colored dot can render without template tinting.

Refresh the social card with `bun scripts/generate/generate-og-image.mjs`. Refresh product screenshots with `make landing-screenshots` and bump their image versions. Check both the full and small drawings on light and dark backgrounds.

## Check

1. Regenerate twice and check that the second run leaves the files unchanged.
2. Check the public pages, docs, account pages and app navigation at actual size.
3. After landing, run `make menubar-harness MODE=test`. Its Swift test checks that the menu stencil reaches every edge of the 36 px bitmap.
4. Refresh the installed Mac app with `make dogfood-refresh` and deploy the iPhone build with `make phone-deploy`.
