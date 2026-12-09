/** Tiny time-based easing helpers for clock-driven animation. */

export const clamp01 = (v: number): number => Math.min(1, Math.max(0, v));
