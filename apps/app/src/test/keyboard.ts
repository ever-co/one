// The keyboard-only check (spec 007, Accessibility): can someone without a mouse reach and use
// every control on a page? jsdom lays nothing out, so this judges the DOM and focus, not what is
// seen: whether a focused element shows a visible focus ring, and whether the tab order matches the
// visual reading order, need a real browser and are not checked here.
//
// `keyboardViolations` judges a rendered page as a whole:
// 1. `mouse-only`: every shown element that handles clicks (`click`, `dblclick`, `mousedown` or
//    `pointerdown`: a Solid delegated `$$click`, an `onclick` property or attribute) is a native
//    control the keyboard reaches and activates (a button, a link with an `href`, a form control,
//    a `summary`, a label for a control), a custom one (a fitting `role`, in the tab order:
//    `tabindex="0"`, or `-1` inside a roving-tabindex composite, and with a key handler), or a
//    roving-tabindex composite with a key handler of its own (used through its members). Only what
//    is not rendered (`hidden`, `inert`, an inline `display: none` or `visibility: hidden`, a closed
//    `details`) is left out: `aria-hidden` hides an element from assistive technology, not from
//    the mouse.
// 2. `positive-tabindex`: no `tabindex` above 0 (it reorders the tab sequence away from the page's).
// 3. `not-tabbable`: every enabled, visible native control is in the tab order, except in a
//    roving-tabindex composite (`roving-tabindex`), where exactly one member is.
// 4. `focus-does-not-move`: focusing each element in the tab order makes it the active element.
// `popupViolations` opens a dialog or a menu from its trigger by keyboard (or a dialog from a menu
// item) and closes it again.
import { waitFor } from "@solidjs/testing-library";

export type Rule =
  | "mouse-only"
  | "positive-tabindex"
  | "not-tabbable"
  | "roving-tabindex"
  | "focus-does-not-move";

/** Composite widgets that keep one member in the tab order and move among the rest by arrows. */
const COMPOSITES = [
  "tablist",
  "menu",
  "menubar",
  "radiogroup",
  "listbox",
  "grid",
  "treegrid",
  "tree",
  "toolbar",
];
const COMPOSITE = COMPOSITES.map((role) => `[role="${role}"]`).join(", ");

/** Controls the browser puts in the tab order, and activates from the keyboard, by itself. */
const NATIVE =
  'a[href], area[href], button, input:not([type="hidden"]), select, textarea, summary, iframe';
/** Elements a `disabled` attribute (theirs or a fieldset's) takes out of use. */
const FORM_CONTROLS = new Set(["button", "input", "select", "textarea"]);

/** Roles that fit a custom control someone clicks. */
const CONTROL_ROLES = new Set([
  "button",
  "link",
  "checkbox",
  "radio",
  "switch",
  "tab",
  "menuitem",
  "menuitemcheckbox",
  "menuitemradio",
  "option",
  "treeitem",
  "gridcell",
  "row",
  "combobox",
  "slider",
  "spinbutton",
]);

/**
 * A known exception to a rule: the pattern it covers, and why that is not a keyboard barrier. Each
 * is narrow (one markup pattern) and listed in spec 007's Accessibility notes.
 */
export interface Allowance {
  rule: Rule;
  reason: string;
  applies: (el: Element) => boolean;
}

export const ALLOWANCES: Allowance[] = [
  {
    rule: "mouse-only",
    reason:
      "A table row that opens its item on click (the kit's `Tr` with `onClick`) is a larger " +
      "target for the row's opener: a button or link in its first cell, marked " +
      "`data-row-opener`, which opens the same item and is in the tab order.",
    applies: (el) => {
      if (el.localName !== "tr") return false;
      const first = el.querySelector(":scope > td, :scope > th");
      return [...(first?.querySelectorAll("[data-row-opener]") ?? [])].some(
        (opener) =>
          (opener.matches("a[href]") || (opener.localName === "button" && handlesClicks(opener))) &&
          tabbable(opener),
      );
    },
  },
  {
    rule: "focus-does-not-move",
    reason:
      "Kobalte's focus trap puts a visually hidden, tabbable `span[data-focus-trap]` at each end " +
      "of a modal dialog, which hands focus on to the far end: that is how Tab wraps inside the " +
      "dialog. Allowed only when focus lands on another element inside the same dialog.",
    applies: (el) => {
      const dialog = el.closest('[role="dialog"]');
      const active = document.activeElement;
      return el.matches("span[data-focus-trap]") && active !== el && !!dialog?.contains(active);
    },
  },
];

/** The element, for a failure message: its markup, on one line, cut at 160 characters. */
export function outer(el: Element | null): string {
  if (!el) return "(nothing)";
  const html = el.outerHTML.replace(/\s+/g, " ");
  return html.length > 160 ? `${html.slice(0, 159)}…` : html;
}

/** Just the element's start tag, for where focus went (the whole `body` would fill a screen). */
function tag(el: Element | null): string {
  if (!el) return "(nothing)";
  const start = el.outerHTML.replace(/\s+/g, " ").match(/^<[^>]*>/)?.[0] ?? el.localName;
  return start.length > 100 ? `${start.slice(0, 99)}…` : start;
}

/** Solid delegates events: a handler is a `$$event` property on the element. */
function handler(el: Element, event: string): boolean {
  const own = el as unknown as Record<string, unknown>;
  return (
    typeof own[`$$${event}`] === "function" ||
    typeof own[`on${event}`] === "function" ||
    el.hasAttribute(`on${event}`)
  );
}

/** What a mouse does that the keyboard has to be able to do too. */
const POINTER_EVENTS = ["click", "dblclick", "mousedown", "pointerdown"];

function handlesClicks(el: Element): boolean {
  return POINTER_EVENTS.some((event) => handler(el, event));
}

function handlesKeys(el: Element): boolean {
  return handler(el, "keydown") || handler(el, "keyup");
}

/** The parsed `tabindex`, or null when it has none (or one that does not parse). */
function tabindex(el: Element): number | null {
  const value = el.getAttribute("tabindex");
  if (value === null) return null;
  const parsed = Number.parseInt(value, 10);
  return Number.isNaN(parsed) ? null : parsed;
}

function disabled(el: Element): boolean {
  return (
    FORM_CONTROLS.has(el.localName) &&
    (el.hasAttribute("disabled") || el.closest("fieldset[disabled]") !== null)
  );
}

/**
 * Not rendered, so not clicked: under `hidden` or `inert`, an inline `display: none` or
 * `visibility: hidden`, or inside a closed `details` (but its summary).
 */
function unrendered(el: Element): boolean {
  for (let node: Element | null = el; node; node = node.parentElement) {
    if (node.hasAttribute("hidden") || node.hasAttribute("inert")) return true;
    const style = (node as HTMLElement).style;
    if (style && (style.display === "none" || style.visibility === "hidden")) return true;
    if (node !== el && node.localName === "details" && !node.hasAttribute("open")) {
      const summary = node.querySelector(":scope > summary");
      if (!summary?.contains(el)) return true;
    }
  }
  return false;
}

/**
 * Left out of the tab-order rules: not rendered, or under `aria-hidden="true"` (hidden from
 * assistive technology, so rightly kept out of the tab order too).
 */
function hidden(el: Element): boolean {
  return unrendered(el) || el.closest('[aria-hidden="true"]') !== null;
}

/** In the tab order: shown, enabled, and native or given a `tabindex` of 0. */
function tabbable(el: Element): boolean {
  if (hidden(el) || disabled(el)) return false;
  const index = tabindex(el);
  return index === null ? el.matches(NATIVE) : index >= 0;
}

/** The roving-tabindex composite `el` belongs to, if any (not counting `el` itself). */
function compositeOf(el: Element): Element | null {
  return el.parentElement?.closest(COMPOSITE) ?? null;
}

/** A control the keyboard reaches and activates: see rule 1 at the top. */
function activatable(el: Element): boolean {
  // A disabled control takes no clicks either; one out of the tab order is `not-tabbable`'s.
  if (el.matches(NATIVE) || disabled(el)) return true;
  if (el.localName === "label") {
    const label = el as HTMLLabelElement;
    if (label.control ?? label.querySelector(NATIVE)) return true;
  }
  // A roving-tabindex composite is used through its members (one in the tab order, rule 3, and its
  // key handler moves among them); its own pointer handlers serve them (Kobalte's keep a press on
  // the list's own scroll area from taking focus away).
  if (el.matches(COMPOSITE) && handlesKeys(el)) return true;
  const role = el.getAttribute("role");
  if (!role || !CONTROL_ROLES.has(role)) return false;
  const index = tabindex(el);
  const composite = compositeOf(el);
  if (composite) {
    // A member the composite moves to by arrow keys: the keys may be handled by the composite.
    return index !== null && (handlesKeys(el) || handlesKeys(composite));
  }
  return index === 0 && handlesKeys(el);
}

/** The radio buttons sharing a name are one stop in the tab order; anything else is its own. */
function stop(el: Element): Element | string {
  const name = el.getAttribute("name");
  return el.matches('input[type="radio"]') && name ? `radio:${name}` : el;
}

/**
 * What stops a page in `root` from being used by keyboard alone (rules 1–4 at the top), as
 * `where: rule: what: markup`. Focus moves while it runs; it leaves nothing focused.
 */
export function keyboardViolations(where: string, root: ParentNode = document): string[] {
  const found: string[] = [];
  const flag = (rule: Rule, el: Element, what: string) => {
    if (ALLOWANCES.some((a) => a.rule === rule && a.applies(el))) return;
    found.push(`${where}: ${rule}: ${what}: ${outer(el)}`);
  };

  for (const el of root.querySelectorAll("*")) {
    const index = tabindex(el);
    if (index !== null && index > 0) {
      flag("positive-tabindex", el, `tabindex="${index}" reorders the tab sequence`);
    }
    if (unrendered(el)) continue;
    if (handlesClicks(el) && !activatable(el)) {
      flag("mouse-only", el, "handles clicks, but the keyboard cannot reach or activate it");
    }
    if (hidden(el)) continue;
    if (el.matches(NATIVE) && !disabled(el) && !compositeOf(el) && !tabbable(el)) {
      flag("not-tabbable", el, `an enabled control out of the tab order (tabindex="${index}")`);
    }
  }

  for (const composite of root.querySelectorAll(COMPOSITE)) {
    if (hidden(composite)) continue;
    const members = [...composite.querySelectorAll(`${NATIVE}, [tabindex]`)].filter(
      (m) => compositeOf(m) === composite && !hidden(m) && !disabled(m),
    );
    if (members.length === 0) continue;
    const stops = new Set(members.filter(tabbable).map(stop));
    if (tabbable(composite)) stops.add(composite);
    if (stops.size !== 1) {
      flag(
        "roving-tabindex",
        composite,
        `${stops.size} of its ${members.length} members are in the tab order, not exactly one`,
      );
    }
  }

  // Rule 4: each stop in the tab order takes focus. Focusing one may change the page (a tab
  // selects itself, say), so each is checked again just before.
  const stops = [...root.querySelectorAll(`${NATIVE}, [tabindex]`)].filter(tabbable);
  for (const el of stops) {
    if (!el.isConnected || !tabbable(el)) continue;
    (el as HTMLElement).focus();
    if (document.activeElement !== el) {
      flag("focus-does-not-move", el, `focusing it left focus on ${tag(document.activeElement)}`);
    }
  }
  (document.activeElement as HTMLElement | null)?.blur?.();
  return found;
}

const CODES: Record<string, string> = { Enter: "Enter", " ": "Space", Escape: "Escape" };

/** The key gives a native control a click: Enter a button or a link, Space a button or a box. */
function clicks(key: string, el: Element): boolean {
  if (key === "Enter") {
    return el.matches(
      'button, a[href], area[href], summary, input[type="button"], input[type="submit"], input[type="reset"], input[type="image"]',
    );
  }
  if (key === " ") {
    return el.matches(
      'button, summary, input[type="button"], input[type="submit"], input[type="reset"], input[type="image"], input[type="checkbox"], input[type="radio"]',
    );
  }
  return false;
}

/**
 * Presses `key` on `target` (the focused element) as a browser does: `keydown`; the click the key
 * gives a native control, unless a handler prevented it (Enter on keydown, Space on keyup); and
 * `keyup`.
 */
export function press(key: string, target: Element = document.activeElement ?? document.body) {
  const init = { key, code: CODES[key] ?? key, bubbles: true, cancelable: true, composed: true };
  const down = target.dispatchEvent(new KeyboardEvent("keydown", init));
  if (down && key === "Enter" && clicks(key, target)) (target as HTMLElement).click();
  const up = target.dispatchEvent(new KeyboardEvent("keyup", init));
  if (down && up && key === " " && clicks(key, target)) (target as HTMLElement).click();
}

/** Waits for `ready`, up to `timeout`; false when it never came. */
async function until(ready: () => boolean, timeout = 3000): Promise<boolean> {
  try {
    await waitFor(
      () => {
        if (!ready()) throw new Error("not yet");
      },
      { timeout },
    );
    return true;
  } catch {
    return false;
  }
}

/**
 * Presses Enter on the focused element, as what opens a `role` popup: the new, shown `role` element
 * once focus has moved inside it, or what went wrong (`on` names what Enter was pressed on).
 */
async function enterOpens(role: "dialog" | "menu", on = ""): Promise<Element | string> {
  const query = `[role="${role}"]`;
  const before = new Set(document.querySelectorAll(query));
  press("Enter");
  let popup: Element | undefined;
  const opened = await until(() => {
    popup = [...document.querySelectorAll(query)].find((p) => !before.has(p) && !hidden(p));
    return popup !== undefined;
  });
  if (!opened || !popup) return `Enter${on} opened no ${role}`;
  const open = popup;
  if (!(await until(() => open.contains(document.activeElement)))) {
    return `focus stayed outside the ${role}, on ${tag(document.activeElement)}`;
  }
  return open;
}

/** Lets what a popup does a tick after it closes (Kobalte hands focus on then) happen. */
const tick = () => new Promise((resolve) => setTimeout(resolve, 10));

/**
 * Opens a popup from `trigger` by keyboard and closes it again, as someone without a mouse does:
 * focus the trigger and press Enter; a new `role` element (`dialog` or `menu`) opens and focus
 * moves inside it; Escape closes it, and focus returns to the trigger. With `item`, the trigger
 * opens a menu, ArrowDown moves to the menu item called `item`, and Enter on it opens the `role`
 * popup (a dialog the menu's action asks for); the menu goes, and focus still returns to the
 * menu's trigger when the popup closes. Returns the first step that failed, as
 * `where: popup: what: trigger markup`, or nothing. An open dialog's content is judged by
 * `keyboardViolations` too (a menu's items are reached by arrows, which that check does not walk).
 */
export async function popupViolations(
  where: string,
  trigger: HTMLElement,
  role: "dialog" | "menu",
  item?: string,
): Promise<string[]> {
  const fail = (what: string) => [`${where}: popup: ${what}: ${outer(trigger)}`];
  trigger.focus();
  if (document.activeElement !== trigger) return fail("the trigger cannot take focus");
  let popup: Element | string;
  if (item === undefined) {
    popup = await enterOpens(role);
  } else {
    const menu = await enterOpens("menu");
    if (typeof menu === "string") return fail(menu);
    const items = [...menu.querySelectorAll('[role^="menuitem"]')];
    const wanted = items.find((i) => i.textContent?.trim() === item);
    if (!wanted) return fail(`the menu has no item "${item}"`);
    for (let i = 0; i < items.length && document.activeElement !== wanted; i++) press("ArrowDown");
    if (document.activeElement !== wanted) return fail(`ArrowDown never reached "${item}"`);
    popup = await enterOpens(role, ` on "${item}"`);
    if (typeof popup !== "string") {
      if (!(await until(() => !menu.isConnected))) {
        return fail(`the menu stayed on the page under the ${role}`);
      }
      await tick();
      if (!popup.contains(document.activeElement)) {
        return fail(
          `focus left the ${role} as the menu closed, for ${tag(document.activeElement)}`,
        );
      }
    }
  }
  if (typeof popup === "string") return fail(popup);
  const open = popup;
  const focused = document.activeElement as HTMLElement;
  const inside = role === "dialog" ? keyboardViolations(`${where}, in the dialog`, open) : [];
  focused.focus();
  press("Escape");
  if (!(await until(() => !open.isConnected || hidden(open)))) {
    return [...inside, ...fail(`Escape did not close the ${role}`)];
  }
  if (!(await until(() => document.activeElement === trigger))) {
    return [
      ...inside,
      ...fail(`focus went to ${tag(document.activeElement)}, not back to the trigger`),
    ];
  }
  return inside;
}
