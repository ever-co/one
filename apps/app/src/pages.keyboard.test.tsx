// @vitest-environment jsdom
// The keyboard-only check at page level (spec 007, Accessibility): every routed page (`PAGES`, the
// same pages and fixtures as the axe check), rendered the way the app renders it, is judged by
// `keyboardViolations` (no mouse-only control, no positive tabindex, every visible enabled control
// in the tab order, focus moves to each). Then a representative set of popups is opened and closed
// by keyboard alone: the kit's Dialog, Sheet and DropdownMenu, a Dialog opened from a
// DropdownMenu item, and the shell's command palette.
// What jsdom cannot show (a visible focus ring, a tab order that follows the layout) is not judged.
import "./test/api-stub";

import { afterEach, describe, expect, it } from "vitest";
import { keyboardViolations, popupViolations } from "./test/keyboard";
import { leavePage, named, PAGES, type Page, visit } from "./test/pages";

/** How a failure names the page: its test name and the URL visited. */
const where = (page: Page) => `${page.name} (${page.url ?? page.route.path})`;

// A page's first render compiles its lazy chunk, so a test gets longer than `waitFor` waits.
describe("keyboard-only, every page", { timeout: 30_000 }, () => {
  afterEach(leavePage);

  for (const page of PAGES) {
    it(page.name, () =>
      visit(page, () => {
        expect(keyboardViolations(where(page))).toEqual([]);
      }),
    );
  }
});

/**
 * A popup opened from a button on a page: the page (by name in `PAGES`), the button (its text or
 * `aria-label`), the item of the menu the button opens that opens the popup, if it is opened from
 * a menu, and what it opens. One of each kind the kit has, from pages that show the button.
 */
const POPUPS: {
  page: string;
  button: string;
  item?: string;
  opens: "dialog" | "menu";
  kind: string;
}[] = [
  { page: "webhooks", button: "Search or jump to…", opens: "dialog", kind: "command palette" },
  { page: "webhooks", button: "Account", opens: "menu", kind: "DropdownMenu" },
  { page: "webhooks", button: "Switch team", opens: "menu", kind: "DropdownMenu" },
  { page: "webhooks", button: "Add endpoint", opens: "dialog", kind: "Dialog" },
  { page: "webhooks", button: "https://hooks.acme.test/ever", opens: "dialog", kind: "Sheet" },
  { page: "the team's builds", button: "Build", opens: "dialog", kind: "Sheet" },
  { page: "the jobs", button: "nightly", opens: "dialog", kind: "Sheet" },
  { page: "a resource's jobs", button: "Run a command", opens: "dialog", kind: "Dialog" },
  { page: "team settings, general", button: "Delete team", opens: "dialog", kind: "Dialog" },
  { page: "a project's settings", button: "Delete project", opens: "dialog", kind: "Dialog" },
  { page: "a project's deployments", button: "Deploy", opens: "dialog", kind: "Dialog" },
  {
    page: "a project's resources",
    button: "Import a manifest",
    opens: "dialog",
    kind: "Dialog with a file drop",
  },
  { page: "a project's resources", button: "New resource", opens: "dialog", kind: "Dialog" },
  { page: "the team's servers", button: "Add server", opens: "dialog", kind: "Dialog" },
  {
    page: "the team's servers",
    button: "Actions for box-1",
    item: "Remove",
    opens: "dialog",
    kind: "Dialog from a DropdownMenu item",
  },
  { page: "account settings, API keys", button: "New API key", opens: "dialog", kind: "Dialog" },
  {
    page: "account settings, danger zone",
    button: "Delete my account",
    opens: "dialog",
    kind: "Dialog",
  },
];

/** The button's name: its `aria-label`, or its text without a shortcut hint (`<kbd>`). */
function nameOf(button: HTMLElement): string {
  const label = button.getAttribute("aria-label");
  if (label) return label;
  const text = button.cloneNode(true) as HTMLElement;
  for (const hint of text.querySelectorAll("kbd")) hint.remove();
  return text.textContent?.trim() ?? "";
}

/** The button on the page called `name`. */
function button(container: HTMLElement, name: string): HTMLElement {
  const found = [...container.querySelectorAll<HTMLElement>("button, [role='button']")].find(
    (b) => nameOf(b) === name,
  );
  if (!found) throw new Error(`no button "${name}"`);
  return found;
}

describe("keyboard-only, popups", { timeout: 30_000 }, () => {
  afterEach(leavePage);

  for (const popup of POPUPS) {
    const page = named(popup.page);
    const from = popup.item ? `"${popup.button}" → "${popup.item}"` : `"${popup.button}"`;
    it(`${popup.kind}: ${from} on ${popup.page}`, () =>
      visit(page, async (container) => {
        const trigger = button(container, popup.button);
        expect(await popupViolations(where(page), trigger, popup.opens, popup.item)).toEqual([]);
      }));
  }
});
