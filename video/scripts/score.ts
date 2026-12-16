// Original 120 bpm score. Sample-locked drums, glass plucks and short tape
// echoes. No samples, voice service, or music library needed.
import type { Edit } from "../src/portfolio/edits";
import { edits, fps } from "../src/portfolio/edits";
import { transfers, flightFrames, type Transfer } from "../src/portfolio/transfer";

export function score(id: Edit, privateReplay = false): Buffer {
  const rate = 48000;
  const duration = edits[id].seconds;
  const mix = new Float32Array(rate * duration);
  let seed = 12;
  const noise = () => (seed = (Math.imul(seed, 1664525) + 1013904223) | 0) / 2147483648;
  const wave = (cycles: number) => Math.sin(2 * Math.PI * cycles);
  const note = (midi: number) => 440 * 2 ** ((midi - 69) / 12);
  function tap(time: number, length: number, sample: (s: number) => number) {
    const base = Math.round(time * rate);
    const n = Math.min(mix.length - base, Math.floor(length * rate));
    for (let i = 0; i < n; i++) {
      mix[base + i] += sample(i / rate) * Math.min(1, i / 80, (n - i) / 400);
    }
  }
  const fast = id === "Relay" || id === "WebRelay" || id === "Desk" || id === "Signal";
  const roots = id === "Pocket" ? [38, 41, 36, 34] : [33, 29, 36, 31];
  const melody = [0, 7, 12, 14, 7, 12, 19, 16, 14, 12, 7, 0, 12, 16, 19, 14];
  for (let bar = 0; bar < duration / 2; bar++) {
    const t = bar * 2;
    const root = roots[bar % roots.length];
    const last = t === duration - 2;
    const quiet = !fast && (bar % 8 === 0 || bar % 8 === 7);
    for (const step of last ? [0] : quiet ? [0, 6] : fast ? [0, 4, 7, 10, 12] : [0, 6, 10]) {
      tap(t + step / 8, 0.39, (s) => 0.54 * wave(49 * s + 2.35 * (1 - Math.exp(-43 * s))) * Math.exp(-12 * s));
    }
    for (const step of last ? [0] : [0, 3, 6, 8, 11, 14]) {
      const f = note(root + (step === 11 ? 12 : 0));
      tap(
        t + step / 8,
        last ? 1.55 : 0.34,
        (s) => (0.29 * wave(f * s) + 0.1 * wave(2 * f * s) + 0.045 * wave(f * 3 * s)) * Math.exp(-(last ? 2.2 : 8) * s),
      );
    }
    if (!quiet && !last) {
      for (const step of [4, 12])
        tap(t + step / 8, 0.24, (s) => (0.25 * noise() + 0.16 * wave(s * 188)) * Math.exp(-19 * s));
      let previous = 0;
      for (let i = 0; i < 16; i += fast ? 1 : 2) {
        tap(t + i / 8 + (i % 2) * 0.012, 0.08, (s) => {
          const x = noise(),
            diff = x - previous;
          previous = x;
          return diff * (i % 4 === 2 ? 0.08 : 0.033) * Math.exp(-65 * s);
        });
      }
    }
    for (const step of last ? [0, 2, 4] : quiet ? [0, 6] : [0, 3, 6, 10, 12, 14]) {
      const offset = last ? [0, 7, 12][step / 2] : melody[((bar * 3 + step / 2) | 0) % melody.length];
      const f = note(root + 24 + offset);
      for (let echo = 0; echo < 4; echo++) {
        tap(
          t + step / 8 + echo * 0.375,
          1.2,
          (s) =>
            0.14 *
            0.33 ** echo *
            (wave(s * f + 0.23 * wave(s * 2 * f) * Math.exp(-16 * s)) + 0.3 * wave(s * 2.005 * f)) *
            Math.exp(-5.3 * s),
        );
      }
    }
    if (!last && (fast || bar % 2)) {
      let v = 0;
      tap(t + 1.58, 0.66, (s) => (v = 0.77 * v + 0.23 * noise()) * 0.24 * Math.exp(-Math.abs(s - 0.42) * 10));
    }
  }
  if (!privateReplay && id in transfers) {
    const send = transfers[id as Transfer].send / fps;
    const travel = flightFrames / fps;
    tap(send, 0.12, (s) => 0.23 * wave(740 * s) * Math.exp(-37 * s));
    tap(send, travel, (s) => 0.045 * wave(260 * s + 220 * s * s) * Math.sin((Math.PI * s) / travel) ** 2);
    tap(send + travel, 0.6, (s) => 0.21 * (wave(880 * s) + 0.35 * wave(1320 * s)) * Math.exp(-9 * s));
  }
  const data = Buffer.alloc(44 + mix.length * 2);
  data.write("RIFF");
  data.writeUInt32LE(data.length - 8, 4);
  data.write("WAVEfmt ", 8);
  data.writeUInt32LE(16, 16);
  data.writeUInt16LE(1, 20);
  data.writeUInt16LE(1, 22);
  data.writeUInt32LE(rate, 24);
  data.writeUInt32LE(rate * 2, 28);
  data.writeUInt16LE(2, 32);
  data.writeUInt16LE(16, 34);
  data.write("data", 36);
  data.writeUInt32LE(data.length - 44, 40);
  mix.forEach((x, i) =>
    data.writeInt16LE(Math.round(28000 * Math.tanh(x * 1.45) * Math.min(1, (mix.length - i) / rate / 0.55)), 44 + i * 2),
  );
  return data;
}
