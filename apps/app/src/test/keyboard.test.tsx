// @vitest-environment jsdom
// The keyboard-only check itself (`./keyboard`), on small pieces of markup: each rule finds what it
// is for and passes what is fine, so a page passing it means something.
import { cleanup, render } from "@solidjs/testing-library";
import type { JSX } from "solid-js";
import { afterEach, describe, expect, it } from "vitest";
import { keyboardViolations, press } from "./keyboard";

afterEach(cleanup);

/** The rules broken in what `markup` renders, one per finding. */
function rules(markup: () => JSX.Element): string[] {
  render(markup);
  return keyboardViolations("here").map((v) => v.split(": ")[1] ?? v);
}

const noop = () => {};

describe("the keyboard-only check", () => {
  it("passes native controls and a full custom one", () => {
    expect(
      rules(() => (
        <main>
          <button type="button" onClick={noop}>
            Save
          </button>
          <a href="/x" onClick={noop}>
            Go
          </a>
          <input aria-label="Name" onClick={noop} />
          {/* biome-ignore lint/a11y: a click on a label is its control's, which keys reach */}
          <label onClick={noop}>
            <input type="checkbox" /> Remember
          </label>
          {/* biome-ignore lint/a11y/useSemanticElements: the custom control under test */}
          <div role="button" tabIndex={0} onClick={noop} onKeyDown={noop}>
            Custom
          </div>
        </main>
      )),
    ).toEqual([]);
  });

  it("finds a control only a mouse can use", () => {
    expect(
      rules(() => (
        <main>
          {/* biome-ignore lint/a11y: the barrier under test */}
          <div onClick={noop}>Open</div>
          {/* biome-ignore lint/a11y: the barrier under test (no key handler) */}
          <span role="button" tabIndex={0} onClick={noop}>
            No keys
          </span>
          {/* biome-ignore lint/a11y: the barrier under test */}
          <a onClick={noop}>No href</a>
        </main>
      )),
    ).toEqual(["mouse-only", "mouse-only", "mouse-only"]);
  });

  it("counts a double click, a mouse down and a pointer down as clicks", () => {
    const pressed = document.createElement("div");
    pressed.setAttribute("onmousedown", "void 0");
    const pointed = document.createElement("div");
    pointed.onpointerdown = noop;
    expect(
      rules(() => (
        <main>
          {/* biome-ignore lint/a11y: the barrier under test */}
          <div onDblClick={noop}>Twice</div>
          <div onPointerDown={noop}>Drag</div>
          {/* biome-ignore lint/a11y: the barrier under test */}
          <div onMouseDown={noop}>Press</div>
          {pressed}
          {pointed}
          <button type="button" onPointerDown={noop} onDblClick={noop}>
            Native
          </button>
        </main>
      )),
    ).toEqual(["mouse-only", "mouse-only", "mouse-only", "mouse-only", "mouse-only"]);
  });

  it("passes a composite's own pointer handler when it handles keys, as Kobalte's lists do", () => {
    expect(
      rules(() => (
        <main>
          <div role="tablist" onMouseDown={noop} onKeyDown={noop}>
            <button type="button" role="tab" tabindex="0">
              One
            </button>
            <button type="button" role="tab" tabindex="-1">
              Two
            </button>
          </div>
          <div role="tablist" onMouseDown={noop}>
            <button type="button" role="tab" tabindex="0" onKeyDown={noop}>
              No keys on the list
            </button>
          </div>
        </main>
      )),
    ).toEqual(["mouse-only"]);
  });

  it("finds a mouse-only control that is shown but hidden from assistive technology", () => {
    expect(
      rules(() => (
        <main>
          <svg aria-hidden="true" onClick={noop} />
          <div aria-hidden="true">
            {/* biome-ignore lint/a11y: the barrier under test */}
            <div onClick={noop}>Seen, not announced</div>
          </div>
        </main>
      )),
    ).toEqual(["mouse-only", "mouse-only"]);
  });

  it("finds a positive tabindex, and a control taken out of the tab order", () => {
    expect(
      rules(() => (
        <main>
          <button type="button" tabindex="2">
            First
          </button>
          <button type="button" tabindex="-1">
            Skipped
          </button>
        </main>
      )),
    ).toEqual(["positive-tabindex", "not-tabbable"]);
  });

  it("leaves out what is hidden or disabled", () => {
    expect(
      rules(() => (
        <main>
          <div hidden>
            <button type="button" tabindex="-1">
              Hidden
            </button>
          </div>
          <div inert>
            {/* biome-ignore lint/a11y: inert, so not judged */}
            <div onClick={noop}>Inert</div>
          </div>
          <div style={{ visibility: "hidden" }}>
            {/* biome-ignore lint/a11y: not shown, so not judged */}
            <div onClick={noop}>Invisible</div>
          </div>
          <div aria-hidden="true">
            <button type="button" tabindex="-1">
              Out of the tab order with the rest of what assistive technology does not see
            </button>
          </div>
          <div style={{ display: "none" }}>
            <input aria-label="Gone" tabindex="-1" />
          </div>
          <button type="button" tabindex="-1" disabled>
            Disabled
          </button>
        </main>
      )),
    ).toEqual([]);
  });

  it("wants exactly one stop in a roving-tabindex composite", () => {
    expect(
      rules(() => (
        <main>
          <div role="tablist">
            <button type="button" role="tab">
              One
            </button>
            <button type="button" role="tab">
              Two
            </button>
          </div>
          <div role="tablist">
            <button type="button" role="tab" tabindex="0">
              Three
            </button>
            <button type="button" role="tab" tabindex="-1">
              Four
            </button>
          </div>
          <div role="radiogroup" aria-label="Size">
            <input type="radio" name="size" aria-label="Small" />
            <input type="radio" name="size" aria-label="Large" />
          </div>
        </main>
      )),
    ).toEqual(["roving-tabindex"]);
  });

  it("passes a table row whose first cell holds its opener, and only that", () => {
    expect(
      rules(() => (
        <table>
          <tbody>
            <tr onClick={noop}>
              <td>
                <button type="button" data-row-opener onClick={noop}>
                  Open
                </button>
              </td>
            </tr>
            <tr onClick={noop}>
              <td>
                <a href="/item" data-row-opener>
                  Open
                </a>
              </td>
            </tr>
            <tr onClick={noop}>
              <td>Nothing to tab to</td>
            </tr>
            <tr onClick={noop}>
              <td>
                <button type="button" onClick={noop}>
                  Something else, not marked as the opener
                </button>
              </td>
            </tr>
            <tr onClick={noop}>
              <td>Not the first cell</td>
              <td>
                <button type="button" data-row-opener onClick={noop}>
                  Open
                </button>
              </td>
            </tr>
          </tbody>
        </table>
      )),
    ).toEqual(["mouse-only", "mouse-only", "mouse-only"]);
  });

  it("finds an element that will not keep focus", () => {
    let other!: HTMLButtonElement;
    expect(
      rules(() => (
        <main>
          <button type="button" ref={other}>
            Other
          </button>
          <input aria-label="Slippery" onFocus={() => other.focus()} />
        </main>
      )),
    ).toEqual(["focus-does-not-move"]);
    expect(document.activeElement).toBe(document.body);
  });
});

describe("a key press", () => {
  it("clicks a button on Enter unless a handler prevented it", () => {
    const clicks: string[] = [];
    render(() => (
      <main>
        <button type="button" onClick={() => clicks.push("plain")}>
          Plain
        </button>
        <button
          type="button"
          onKeyDown={(e) => e.preventDefault()}
          onClick={() => clicks.push("prevented")}
        >
          Prevented
        </button>
      </main>
    ));
    for (const button of document.querySelectorAll("button")) press("Enter", button);
    expect(clicks).toEqual(["plain"]);
  });
});
