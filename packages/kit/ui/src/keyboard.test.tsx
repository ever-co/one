// @vitest-environment jsdom
// The kit's part of the keyboard-only check (spec 007, Accessibility): a dialog or sheet opened by
// state from a button hands focus back to that button when it closes, and the switch is a native
// control the keyboard reaches and flips. The page-level check is `pages.keyboard.test.tsx`.
import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { createSignal, type JSX } from "solid-js";
import { afterEach, describe, expect, it } from "vitest";
import { Button, Dialog, DropdownMenu, Sheet, Switch } from "./index";

afterEach(cleanup);

type Overlay = (props: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  children?: JSX.Element;
}) => JSX.Element;

describe.each([
  ["Dialog", Dialog],
  ["Sheet", Sheet],
] as [string, Overlay][])("%s", (_, Overlay) => {
  it("returns focus to the button that opened it when Escape closes it", async () => {
    const [open, setOpen] = createSignal(false);
    render(() => (
      <main>
        <Button>Before</Button>
        <Button onClick={() => setOpen(true)}>Open</Button>
        <Overlay open={open()} onOpenChange={setOpen} title="Details">
          <Button>Inside</Button>
        </Overlay>
      </main>
    ));
    const opener = screen.getByRole("button", { name: "Open" });
    opener.focus();
    fireEvent.click(opener);
    const dialog = await screen.findByRole("dialog");
    await waitFor(() => expect(dialog.contains(document.activeElement)).toBe(true));
    fireEvent.keyDown(document.activeElement ?? dialog, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(opener));
  });

  it("leaves focus alone when what opened it is gone", async () => {
    const [open, setOpen] = createSignal(false);
    const [shown, setShown] = createSignal(true);
    render(() => (
      <main>
        {shown() && <Button onClick={() => setOpen(true)}>Open</Button>}
        <Overlay open={open()} onOpenChange={setOpen} title="Details">
          <Button>Inside</Button>
        </Overlay>
      </main>
    ));
    const opener = screen.getByRole("button", { name: "Open" });
    opener.focus();
    fireEvent.click(opener);
    await screen.findByRole("dialog");
    setShown(false);
    setOpen(false);
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    // Kobalte hands focus back after a tick: wait for it, then focus is on the page, nowhere else.
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(opener.isConnected).toBe(false);
    expect(document.activeElement).toBe(document.body);
  });
});

describe("a Dialog opened from a DropdownMenu item", () => {
  it("returns focus to the menu's trigger, since the item went with the menu", async () => {
    const [open, setOpen] = createSignal(false);
    render(() => (
      <main>
        <DropdownMenu
          label="More actions"
          trigger="…"
          items={[
            { label: "Rename", onSelect: () => {} },
            { label: "Remove", onSelect: () => setOpen(true) },
          ]}
        />
        <Dialog open={open()} onOpenChange={setOpen} title="Remove it?">
          <Button>Cancel</Button>
        </Dialog>
      </main>
    ));
    const trigger = screen.getByRole("button", { name: "More actions" });
    trigger.focus();
    fireEvent.keyDown(trigger, { key: "Enter" });
    const item = await screen.findByRole("menuitem", { name: "Remove" });
    item.focus();
    fireEvent.keyDown(item, { key: "Enter" });
    const dialog = await screen.findByRole("dialog");
    // The menu goes from the page (the open dialog only hides it from the accessibility tree at
    // first), and a tick later hands focus to its trigger, which the dialog's focus trap takes back.
    await waitFor(() => expect(document.querySelector('[role="menu"]')).toBeNull());
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(dialog.contains(document.activeElement)).toBe(true);
    fireEvent.keyDown(document.activeElement ?? dialog, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(trigger));
  });
});

describe("Switch", () => {
  it("is a native switch in the tab order, named by its label", () => {
    render(() => <Switch checked={false} onChange={() => {}} label="Live tail" />);
    const control = screen.getByRole("switch", { name: "Live tail" });
    expect(control.localName).toBe("input");
    expect(control.getAttribute("tabindex")).toBeNull();
    // Its state is the native one; no `aria-checked` to fall out of step with it.
    expect((control as HTMLInputElement).checked).toBe(false);
    expect(control.hasAttribute("aria-checked")).toBe(false);
  });

  it("flips from the keyboard's click or a click on its label, and shows what the page says", () => {
    const [on, setOn] = createSignal(false);
    const asked: boolean[] = [];
    render(() => (
      <Switch
        checked={on()}
        onChange={(next) => {
          asked.push(next);
          if (asked.length === 1) setOn(next);
        }}
        label="Live tail"
      />
    ));
    const control = screen.getByRole("switch") as HTMLInputElement;
    // Space on a focused checkbox is a click on it.
    control.click();
    expect(asked).toEqual([true]);
    expect(control.checked).toBe(true);
    // The page refuses the second flip: the switch keeps showing on.
    fireEvent.click(screen.getByText("Live tail"));
    expect(asked).toEqual([true, false]);
    expect(control.checked).toBe(true);
  });

  it("takes no flip while disabled", () => {
    const asked: boolean[] = [];
    render(() => (
      <Switch checked={false} onChange={(next) => asked.push(next)} label="Live tail" disabled />
    ));
    const control = screen.getByRole("switch") as HTMLInputElement;
    expect(control.disabled).toBe(true);
    control.click();
    expect(asked).toEqual([]);
  });
});
