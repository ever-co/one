/**
 * Where focus goes when a kit dialog closes. Kobalte returns it to the dialog's own
 * `Dialog.Trigger`, but the kit's `Dialog` and `Sheet` are opened by state, from any button, so
 * they have none: focus fell to the page's `body`, and someone on a keyboard had to tab from the
 * top of the page again. This remembers what opened the dialog (what had focus as it opened:
 * Kobalte asks before it moves focus inside) and returns focus there as it closes, when that
 * element is still on the page; when it is gone, focus is left where Kobalte puts it. Pass both
 * handlers to `Dialog.Content`.
 *
 * A dialog opened from a menu item (a `DropdownMenu` action) is remembered as opened by the menu's
 * trigger, since the item goes with the menu as it closes.
 */
export function returnFocus(): {
  onOpenAutoFocus: () => void;
  onCloseAutoFocus: (event: Event) => void;
} {
  let opener: HTMLElement | null = null;
  return {
    onOpenAutoFocus: () => {
      opener = openerOf(document.activeElement);
    },
    onCloseAutoFocus: (event) => {
      const target = opener;
      opener = null;
      // Kobalte found focus already moved on, to something outside the dialog: leave it there.
      if (event.defaultPrevented && document.activeElement !== document.body) return;
      if (!target?.isConnected) return;
      event.preventDefault();
      target.focus({ preventScroll: true });
    },
  };
}

const MENU = '[role="menu"]';

/**
 * What opened a dialog, from what had focus as it opened: that element, or, inside a menu, what
 * opened the menu (through each submenu to the outermost menu's trigger). Null for the `body`, or
 * a menu whose trigger cannot be found.
 */
function openerOf(active: Element | null): HTMLElement | null {
  let el = active;
  for (let menu = el?.closest(MENU); el && menu; menu = el?.closest(MENU)) {
    const trigger = triggerOf(menu);
    el = trigger && !menu.contains(trigger) ? trigger : null;
  }
  return el instanceof HTMLElement && el !== el.ownerDocument.body ? el : null;
}

/**
 * The element that opened `menu`: what the menu is labelled by (Kobalte labels a menu with its
 * trigger), or else what names the menu in its `aria-controls`.
 */
function triggerOf(menu: Element): Element | null {
  const doc = menu.ownerDocument;
  for (const id of menu.getAttribute("aria-labelledby")?.split(/\s+/) ?? []) {
    const label = id ? doc.getElementById(id) : null;
    if (label) return label;
  }
  if (!menu.id) return null;
  return (
    [...doc.querySelectorAll("[aria-controls]")].find((el) =>
      el.getAttribute("aria-controls")?.split(/\s+/).includes(menu.id),
    ) ?? null
  );
}
