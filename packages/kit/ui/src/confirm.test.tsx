// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { createSignal } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Button, ConfirmByName, EmptyState } from "./index";

afterEach(cleanup);

function Harness(props: { onConfirm: () => Promise<boolean | undefined> | boolean | undefined }) {
  const [open, setOpen] = createSignal(false);
  return (
    <main>
      <Button onClick={() => setOpen(true)}>Delete web</Button>
      <ConfirmByName
        open={open()}
        onOpenChange={setOpen}
        title="Delete web?"
        name="web"
        cli="ever-one resources delete res_1"
        onConfirm={props.onConfirm}
      >
        <p>It can be restored for 7 days.</p>
      </ConfirmByName>
    </main>
  );
}

const typeName = (text: string) =>
  fireEvent.input(screen.getByRole("textbox"), { target: { value: text } });

describe("ConfirmByName", () => {
  it("does nothing until the exact name is typed", async () => {
    const onConfirm = vi.fn(() => true);
    render(() => <Harness onConfirm={onConfirm} />);
    fireEvent.click(screen.getByRole("button", { name: "Delete web" }));
    const confirm = await screen.findByRole("button", { name: "Delete" });
    expect(confirm).toHaveProperty("disabled", true);
    // Known-good control below: the same click with the name typed does confirm.
    typeName("wEb");
    expect(confirm).toHaveProperty("disabled", true);
    typeName("web-2");
    expect(confirm).toHaveProperty("disabled", true);
    // Enter in the field submits the form: it must not confirm either.
    fireEvent.submit(screen.getByRole("textbox").closest("form") as HTMLFormElement);
    expect(onConfirm).not.toHaveBeenCalled();
    typeName("web");
    expect(confirm).toHaveProperty("disabled", false);
    fireEvent.click(confirm);
    await waitFor(() => expect(onConfirm).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("confirms with Enter once the name matches", async () => {
    const onConfirm = vi.fn(() => true);
    render(() => <Harness onConfirm={onConfirm} />);
    fireEvent.click(screen.getByRole("button", { name: "Delete web" }));
    await screen.findByRole("dialog");
    typeName("web");
    fireEvent.submit(screen.getByRole("textbox").closest("form") as HTMLFormElement);
    await waitFor(() => expect(onConfirm).toHaveBeenCalledTimes(1));
  });

  it("stays open when the action reports it failed", async () => {
    const onConfirm = vi.fn(async () => false);
    render(() => <Harness onConfirm={onConfirm} />);
    fireEvent.click(screen.getByRole("button", { name: "Delete web" }));
    await screen.findByRole("dialog");
    typeName("web");
    fireEvent.click(screen.getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(onConfirm).toHaveBeenCalledTimes(1));
    expect(screen.getByRole("dialog")).toBeTruthy();
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Delete" })).toHaveProperty("disabled", false),
    );
  });

  it("forgets what was typed when it opens again", async () => {
    render(() => <Harness onConfirm={() => true} />);
    const opener = screen.getByRole("button", { name: "Delete web" });
    fireEvent.click(opener);
    await screen.findByRole("dialog");
    typeName("web");
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    fireEvent.click(opener);
    await screen.findByRole("dialog");
    expect(screen.getByRole("textbox")).toHaveProperty("value", "");
    expect(screen.getByRole("button", { name: "Delete" })).toHaveProperty("disabled", true);
  });

  it("says what happens and shows the same action as a command", async () => {
    render(() => <Harness onConfirm={() => true} />);
    fireEvent.click(screen.getByRole("button", { name: "Delete web" }));
    await screen.findByRole("dialog");
    expect(screen.getByText("It can be restored for 7 days.")).toBeTruthy();
    expect(screen.getByText("ever-one resources delete res_1")).toBeTruthy();
    expect(screen.getByLabelText(/Type web to confirm/)).toBe(screen.getByRole("textbox"));
  });
});

describe("EmptyState", () => {
  it("offers the first step three ways: a button, a command and the docs", () => {
    render(() => (
      <EmptyState
        title="No resources yet"
        description="Apps and databases appear here."
        action={<Button>New resource</Button>}
        local="ever-one resources create --project shop --env production --kind app web"
        docs={{ page: "platform/resources" }}
      />
    ));
    expect(screen.getByRole("button", { name: "New resource" })).toBeTruthy();
    expect(
      screen.getByText("ever-one resources create --project shop --env production --kind app web"),
    ).toBeTruthy();
    const docs = screen.getByRole("link", { name: /Read the docs/ });
    expect(docs.getAttribute("href")).toBe("https://one-docs.ever.co/platform/resources");
    expect(docs.getAttribute("rel")).toBe("noreferrer");
  });

  it("stays a plain message without them", () => {
    const { container } = render(() => <EmptyState title="Nothing here" />);
    expect(container.querySelector("a")).toBeNull();
    expect(container.querySelector("button")).toBeNull();
  });
});
