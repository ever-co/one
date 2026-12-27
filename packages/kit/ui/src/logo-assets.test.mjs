// @vitest-environment node
// The two drawings of the Ever One logo and its turn (docs/brand/_ever-logo-lockup.md): the numbers every
// Ever product shares. Plain .mjs, like contrast.test.mjs: it reads files.
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const here = dirname(fileURLToPath(import.meta.url));
const asset = (name) => readFileSync(join(here, "../../../../apps/app/public", name), "utf8");
const tokens = readFileSync(join(here, "../../tokens/src/tokens.css"), "utf8");

describe("the Ever One logo's drawings", () => {
  it("the wordmark's file has the box the logo draws it in, the letters in its middle", () => {
    const svg = asset("ever-one.svg");
    const [left, top, width, height] = (/viewBox="([^"]+)"/.exec(svg)?.[1] ?? "")
      .split(" ")
      .map(Number);
    expect([left, width, height]).toEqual([0, 110.65, 21.5]);
    // The "ever" letters run from 0 to 15.723.
    expect(top + height / 2).toBeCloseTo(15.723 / 2, 1);
  });

  it("the word is outlined: a mask cannot load a font, so the file holds no <text>", () => {
    const svg = asset("ever-one.svg");
    expect(svg).not.toMatch(/<text|font-family/);
    expect(svg.match(/<path /g)).toHaveLength(2);
    // "ever" and the registered sign, then the round letters of "one" on the 14.259 baseline.
    expect(svg).toContain('d="M12.7784 10.1859');
    expect(svg).toMatch(/\b14\.49\b/);
  });

  it("the figure is Ever's star: white, then the gradient", () => {
    const svg = asset("ever-figure.svg");
    expect(svg).toContain('viewBox="0 0 40 42"');
    expect(svg).toContain('d="M0.301305 30.0417');
    expect(svg).toContain('x1="0.807175" y1="7.04867" x2="40.6148" y2="7.78312"');
    expect(svg).toContain('<stop stop-color="#FF1CF7"/><stop offset="1" stop-color="#00F0FF"/>');
    expect(svg).toContain(
      '<use href="#star" fill="#fff"/><use href="#star" fill="url(#gradient)"/>',
    );
  });

  it("the figure turns once in 9 s, and only when motion is allowed", () => {
    const rule = tokens.slice(tokens.indexOf("@utility ever-turn"));
    expect(rule).toMatch(
      /@media \(prefers-reduced-motion: no-preference\) \{\s*animation: ever-turn 9s linear infinite;/,
    );
    expect(rule).toMatch(/@keyframes ever-turn \{\s*to \{\s*transform: rotate\(360deg\);/);
  });
});
