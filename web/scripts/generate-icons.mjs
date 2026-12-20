import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

process.chdir(fileURLToPath(new URL("../", import.meta.url)));
const desktop = "../desktop/LonghouseMenuBarHarness/Sources/LonghouseMenuBarCore/Resources";
const ios = "../ios/Resources/Assets.xcassets";
const master = readFileSync("branding/longhouse-logo-master.svg", "utf8").trim();
const micro = readFileSync("branding/longhouse-micro.svg", "utf8").trim();
const ink = "#142722";
const paper = "#fffaf0";
const appBackground = "#f9f6e9";

function svg(viewBox, content) {
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="${viewBox}">${content}</svg>`;
}

function inner(drawing) {
  return drawing.slice(drawing.indexOf(">") + 1, -6);
}

// The first path is the silhouette. Stroke a copy behind it so the keyline
// never eats into the face or changes its markings.
function outlined(drawing, viewBox, width, fill) {
  const silhouette = inner(drawing).match(/^<path [^>]+\/>/)?.[0];
  if (!silhouette) throw new Error("The first path must outline the face");
  const halo = silhouette.replace(ink, fill).replace("/>", ` stroke="${paper}" stroke-width="${width}" stroke-linejoin="round"/>`);
  return svg(viewBox, halo + inner(drawing));
}

function plate(drawing, ground, inset, radius = 0) {
  const size = 1024 - 2 * inset;
  const background = ground ? `<rect width="1024" height="1024" rx="${radius}" fill="${ground}"/>` : "";
  return svg("0 0 1024 1024", background + drawing.replace("<svg ", `<svg x="${inset}" y="${inset}" width="${size}" height="${size}" `));
}

function png(path, drawing, pixels) {
  const side = String(pixels);
  execFileSync("rsvg-convert", ["-w", side, "-h", side, "-o", path], { input: drawing });
}

// ICO directory entries point directly at the same PNGs served to modern tabs.
function favicon() {
  const sizes = [16, 32];
  const images = sizes.map(size => readFileSync(`public/favicon-${size}.png`));
  const header = Buffer.alloc(6 + 16 * images.length);
  header.writeUInt16LE(1, 2);
  header.writeUInt16LE(images.length, 4);
  let offset = header.length;
  images.forEach((data, index) => {
    const entry = 6 + 16 * index;
    header[entry] = header[entry + 1] = sizes[index];
    header.writeUInt16LE(1, entry + 4);
    header.writeUInt16LE(32, entry + 6);
    header.writeUInt32LE(data.length, entry + 8);
    header.writeUInt32LE(offset, entry + 12);
    offset += data.length;
  });
  writeFileSync("public/favicon.ico", Buffer.concat([header, ...images]));
}

const dark = outlined(master, "36 61 1186 1144", 56, paper);
const tab = outlined(micro, "-.7 -.7 17.4 17.4", 1.4, ink);
writeFileSync("public/longhouse-logo.svg", master + "\n");
writeFileSync("branding/longhouse-logo-dark.svg", dark + "\n");
writeFileSync("branding/longhouse-micro-dark.svg", tab + "\n");
png("public/longhouse-logo.png", plate(master, null, 0), 512);
png("public/longhouse-avatar.png", plate(master, "#f9f7ee", 120), 512);
execFileSync("cwebp", ["-quiet", "-lossless", "-metadata", "none", "public/longhouse-avatar.png", "-o", "public/longhouse-avatar.webp"]);
for (const size of [16, 32]) png(`public/favicon-${size}.png`, plate(tab, null, 0), size);
favicon();

const app = plate(master, appBackground, 112);
png("public/apple-touch-icon.png", app, 180);
const appIcons = `${ios}/AppIcon.appiconset`;
png(`${appIcons}/app-icon-1024.png`, app, 1024);
// Compensate for the outline in the wider viewBox so the face stays the same size.
const outlinedInset = 92;
png(`${appIcons}/app-icon-dark.png`, plate(dark, null, outlinedInset), 1024);
const grayscale = dark.replaceAll(ink, "#202020").replaceAll(paper, "#fafafa");
png(`${appIcons}/app-icon-tinted.png`, plate(grayscale, "#000000", outlinedInset), 1024);
writeFileSync(`${ios}/LonghouseMascot.imageset/longhouse-mascot.svg`, dark + "\n");
writeFileSync(`${ios}/LonghouseMicro.imageset/longhouse-micro.svg`, tab + "\n");

// macOS packages this transparent, rounded tile into AppIcon.icns.
png("public/favicon-512.png", plate(plate(master, appBackground, 112, 224), null, 100), 512);
const mask = inner(micro).replaceAll(ink, "white").replaceAll(paper, "black");
const stencil = svg("0 0 16 16", `<mask id="mark" maskUnits="userSpaceOnUse" x="0" y="0" width="16" height="16">${mask}</mask><rect width="16" height="16" fill="#000" mask="url(#mark)"/>`);
png(`${desktop}/LonghouseMenuIcon.png`, stencil, 36);
png(`${desktop}/LonghouseMenuAttentionIcon.png`, tab, 36);
const tones = { Green: "#226144", Yellow: "#99600d", Red: "#a03222", Gray: "#465250" };
for (const [name, color] of Object.entries(tones)) {
  png(`${desktop}/LonghousePanelIcon${name}.png`, plate(dark.replaceAll(ink, color), null, 82), 72);
}
