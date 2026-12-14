import { useEffect, useRef } from "react";

const FPS = 8;
const TAU = Math.PI * 2;

// Both canvases use the engraving's 1440 × 576 coordinates, even on a
// high-DPI screen. Only the two small patches of clear sky ever repaint.
function flock(ctx: CanvasRenderingContext2D, seconds: number) {
  ctx.clearRect(0, 0, ctx.canvas.width, ctx.canvas.height);
  ctx.fillStyle = "#1e211e";
  // Start in formation over the birds in the printed image.
  const t = (seconds * 0.6 + 18) % 24;
  ctx.globalAlpha = Math.min(1, t / 1.8, (24 - t) / 1.8);
  for (let i = 0; i < 3; i++) {
    const x = 32 + 6.3 * t + i * 28 + 3 * Math.sin(t * 0.55 + i);
    const y = [82, 92, 65][i] - 0.21 * (t - 15) ** 2;
    // Two wing beats, then a glide. Each bird sets its own cadence.
    const cycle = (seconds * (0.96 + 0.07 * i) + i * 1.135) % 4.8;
    const flap = cycle < 2
      ? Math.cos(TAU * cycle)
      : 0.7 + 0.3 * Math.cos(TAU * (cycle - 2) / 2.8);
    const lift = 1.5 + flap * 8.5;
    const scale = (i === 1 ? 0.82 : 1) * (1 - 0.005 * t);
    ctx.save();
    ctx.translate(Math.round(x), Math.round(y + 3 * Math.sin(t * 0.86 + i) + flap));
    ctx.scale(scale, scale);
    ctx.beginPath();
    // The tail and head stay level between the two wing strokes.
    ctx.moveTo(-10, 4);
    ctx.lineTo(-1, -1);
    ctx.quadraticCurveTo(4, -2, 10, -2);
    ctx.lineTo(14, 0);
    ctx.quadraticCurveTo(7, -1, 4, 2);
    ctx.lineTo(-5, 3);
    ctx.fill();
    ctx.beginPath();
    ctx.moveTo(0, 0);
    ctx.quadraticCurveTo(4, -lift * 0.8 - 1, 14, -lift * 0.55);
    ctx.quadraticCurveTo(8, -lift * 0.38, 4, 1);
    ctx.fill();
    ctx.beginPath();
    ctx.moveTo(3, 0);
    ctx.quadraticCurveTo(-4, -lift - 2, -16, -lift);
    ctx.quadraticCurveTo(-9, -lift * 0.6 + 1, 0, 2);
    ctx.fill();
    ctx.restore();
  }
}

function smoke(ctx: CanvasRenderingContext2D, seconds: number) {
  ctx.clearRect(0, 0, ctx.canvas.width, ctx.canvas.height);
  // Two broken edges with a gap of paper between them. Delay each bend
  // further up the plume so that a puff rises and unfurls downwind.
  const wave = seconds * 1.05;
  for (let i = 0; i < 10; i++) {
    const rim = i < 4 ? -1 : 1;
    const offset = i < 4 ? i - 1.5 : i - 6.5;
    const phase = wave + offset * 0.09;
    const a = 5 * Math.sin(phase);
    const b = 8 * Math.sin(phase - 1.6);
    const c = 9 * Math.sin(phase - 3.5);
    const d = 6 * Math.sin(phase - 5.3);
    const base = 31 + 4 * rim + offset * 1.6;
    const waist = rim * (7 + 4 * Math.cos(phase - 1)) + 2.2 * offset;
    const curl = rim * (11 + 5 * Math.cos(phase - 2.9)) + 2.6 * offset;
    const tip = rim * (5 + 3 * Math.cos(phase - 4)) + 1.6 * offset;
    ctx.beginPath();
    ctx.lineWidth = i % 3 === 0 ? 0.85 : 1.25;
    ctx.setLineDash([11 + i, 1, 1, 2, 17 - i, 1.5, 6, i % 3 === 0 ? 26 : 2]);
    ctx.lineDashOffset = 17 * i - seconds * (13 + 0.45 * i);
    ctx.moveTo(base, 130);
    ctx.bezierCurveTo(base - 5, 103, 56 + a + waist, 109 + rim * 3, 57 + a + waist, 84);
    ctx.bezierCurveTo(58 + a + waist, 62 + b, 86 + b, 33 + b + curl, 116 + b, 53 + b + curl);
    ctx.bezierCurveTo(142 + b, 71 + b + curl, 171 + c + tip, 56, 164 + c + tip, 35);
    ctx.bezierCurveTo(156 + c + tip, 2 + tip * 1.7, 203, 42 + d + tip, 228 + d, 6 + d);
    ctx.stroke();
  }
}

export function Cabin() {
  const illustration = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const root = illustration.current;
    if (!root || !window.IntersectionObserver || !window.matchMedia) return;
    const image = root.querySelector("img");
    if (!image) return;
    const [birds, plume] = root.querySelectorAll("canvas");
    const motion = window.matchMedia("(prefers-reduced-motion: reduce)");
    let visible = false;
    let timer: number | undefined;
    let frame = 0;

    const update = () => {
      if (!visible || motion.matches || document.hidden || !image.complete || !image.naturalWidth) {
        window.clearInterval(timer);
        timer = undefined;
        if (motion.matches) delete root.dataset.painted;
        return;
      }
      if (timer !== undefined) return;
      const sky = birds.getContext("2d");
      const ink = plume.getContext("2d");
      if (!sky || !ink) return;
      const fade = ink.createLinearGradient(31, 130, 230, 0);
      fade.addColorStop(0, "rgba(52, 49, 44, 0.65)");
      fade.addColorStop(0.52, "rgba(52, 49, 44, 0.46)");
      fade.addColorStop(1, "rgba(52, 49, 44, 0)");
      ink.strokeStyle = fade;
      const paint = () => {
        flock(sky, frame / FPS);
        smoke(ink, frame / FPS);
        frame++;
      };
      paint();
      root.dataset.painted = "";
      timer = window.setInterval(paint, 1000 / FPS);
    };

    // The sky occupies the top 37% of the print. Leave the last frame
    // painted when it scrolls away, so re-entry resumes without a jump.
    const observer = new IntersectionObserver(([entry]) => {
      visible = entry.intersectionRatio >= 0.62;
      update();
    }, { threshold: 0.62 });
    observer.observe(root);
    image.addEventListener("load", update);
    motion.addEventListener("change", update);
    document.addEventListener("visibilitychange", update);
    return () => {
      observer.disconnect();
      image.removeEventListener("load", update);
      motion.removeEventListener("change", update);
      document.removeEventListener("visibilitychange", update);
      window.clearInterval(timer);
    };
  }, []);

  return (
    <div className="cabin" ref={illustration} aria-hidden="true">
      <img src="/images/landing/longhouse.webp?v=20261213-1" width="1440" height="576" fetchPriority="high" alt="" />
      <canvas className="cabin-birds" width="256" height="105" />
      <canvas className="cabin-smoke" width="252" height="130" />
    </div>
  );
}
