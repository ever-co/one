import { render } from "@solidjs/testing-library";
import { describe, expect, it } from "vitest";
import { Logo } from "./index";

// The Ever lockup (docs/brand/_ever-logo-lockup.md): the numbers every Ever product shares.
// The two drawings and the turn are pinned in logo-assets.test.mjs.
describe("Logo", () => {
  it("is the Ever lockup, named Ever One: the figure, 8 px, the wordmark", () => {
    const { container } = render(() => <Logo />);
    const logo = container.querySelector("[data-logo='ever-one']");
    expect(logo?.getAttribute("class")).toContain("items-center");
    expect(logo?.getAttribute("class")).toContain("gap-2");
    const [figure, wordmark] = [...(logo?.children ?? [])];
    expect(logo?.children).toHaveLength(2);
    // The figure is decoration and turns; the wordmark carries the name.
    expect(figure?.getAttribute("src")).toBe("/ever-figure.svg");
    expect(figure?.getAttribute("alt")).toBe("");
    expect(figure?.getAttribute("width")).toBe("32");
    expect(figure?.getAttribute("height")).toBe("32");
    expect(figure?.getAttribute("class")).toContain("size-8");
    expect(figure?.getAttribute("class")).toContain("ever-turn");
    expect(wordmark?.getAttribute("role")).toBe("img");
    expect(wordmark?.getAttribute("aria-label")).toBe("Ever One");
    expect(container.querySelectorAll("[role='img']")).toHaveLength(1);
  });

  it("draws the wordmark at one unit = one pixel, as a mask over the text colour", () => {
    const { container } = render(() => <Logo />);
    const wordmark = container.querySelector<HTMLElement>("[data-logo-part='wordmark']");
    expect(wordmark?.getAttribute("class")).toContain("bg-current");
    expect(wordmark?.style.width).toBe("110.65px");
    expect(wordmark?.style.height).toBe("21.5px");
    expect(wordmark?.getAttribute("style")).toContain("url(/ever-one.svg)");
  });

  it("shows the turning figure alone where the shell has room for a mark only", () => {
    const { container } = render(() => <Logo compact />);
    const mark = container.querySelector("[data-logo='ever-figure']");
    const figure = mark?.querySelector("img");
    expect(mark?.children).toHaveLength(1);
    expect(figure?.getAttribute("src")).toBe("/ever-figure.svg");
    expect(figure?.getAttribute("width")).toBe("28");
    expect(figure?.getAttribute("class")).toContain("size-7");
    expect(figure?.getAttribute("alt")).toBe("");
    expect(figure?.getAttribute("class")).toContain("ever-turn");
    expect(container.querySelector("[role='img']")).toBeNull();
  });
});
