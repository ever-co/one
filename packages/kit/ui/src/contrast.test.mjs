// @vitest-environment node
// Colour contrast of the design tokens (spec 007 decision 4; jsdom cannot compute it, so the axe
// check leaves it out and this covers it): every text-on-surface pair the kit uses meets WCAG AA
// for normal text (4.5:1), in light and in dark.
import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

const css = readFileSync(new URL("../../tokens/src/tokens.css", import.meta.url), "utf8");

/** The `--name: #rrggbb;` values of the first block that opens with `selector {`. */
function block(selector) {
  const start = css.indexOf(`${selector} {`);
  if (start < 0) throw new Error(`no ${selector} block in tokens.css`);
  const body = css.slice(start, css.indexOf("\n}", start));
  const out = new Map();
  for (const m of body.matchAll(/--([a-z0-9-]+):\s*(#[0-9a-f]{6}(?:[0-9a-f]{2})?)\s*;/gi))
    out.set(m[1], m[2]);
  return out;
}

/** A colour as it shows on `under`: an `#rrggbbaa` token is composited over it. */
function over(hex, under) {
  if (hex.length === 7) return hex;
  const alpha = Number.parseInt(hex.slice(7, 9), 16) / 255;
  const mix = (i) => {
    const top = Number.parseInt(hex.slice(i, i + 2), 16);
    const bottom = Number.parseInt(under.slice(i, i + 2), 16);
    return Math.round(top * alpha + bottom * (1 - alpha))
      .toString(16)
      .padStart(2, "0");
  };
  return `#${mix(1)}${mix(3)}${mix(5)}`;
}

function luminance(hex) {
  const channel = (i) => {
    const c = Number.parseInt(hex.slice(i, i + 2), 16) / 255;
    return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5);
}

function ratio(a, b) {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

/** Text token → the surface it is set on. */
const PAIRS = [
  ["foreground", "background"],
  ["foreground", "surface"],
  ["card-foreground", "card"],
  ["popover-foreground", "popover"],
  ["muted-foreground", "background"],
  ["muted-foreground", "muted"],
  ["primary-foreground", "primary"],
  ["action-foreground", "action"],
  ["secondary-foreground", "secondary"],
  ["accent-foreground", "accent"],
  ["destructive-foreground", "destructive"],
  // Error text.
  ["destructive", "background"],
  ["destructive", "card"],
];

describe("token contrast", () => {
  for (const [mode, selector] of [
    ["light", ":root"],
    ["dark", ".dark"],
  ]) {
    it(`every text pair meets 4.5:1 in ${mode}`, () => {
      const base = block(":root");
      const tokens = mode === "light" ? base : new Map([...base, ...block(selector)]);
      const failing = PAIRS.flatMap(([text, surface]) => {
        const page = tokens.get("background") ?? "#ffffff";
        const rawA = tokens.get(text);
        const rawB = tokens.get(surface);
        if (!rawA || !rawB) return [];
        // Translucent surfaces sit on the page; translucent text sits on its surface.
        const b = over(rawB, page);
        const a = over(rawA, b);
        const r = ratio(a, b);
        return r < 4.5 ? [`${text} on ${surface}: ${r.toFixed(2)}:1`] : [];
      });
      expect(failing).toEqual([]);
    });
  }
});
