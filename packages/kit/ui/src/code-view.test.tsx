import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CodeView, CopyAsCli, CopyButton, Toaster } from "./index";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

/** A clipboard that records what was written, or refuses. */
function clipboard(refuse = false) {
  const written: string[] = [];
  vi.stubGlobal("navigator", {
    ...navigator,
    clipboard: {
      writeText: (text: string) => {
        if (refuse) return Promise.reject(new Error("denied"));
        written.push(text);
        return Promise.resolve();
      },
    },
  });
  return written;
}

const SPEC = {
  image: "ghcr.io/acme/web:1.4.2",
  port: 8080,
  replicas: 2,
  public: true,
  env: { LOG_LEVEL: "info", EMPTY: null },
  processes: [{ name: "web", command: ["node", "server.js"] }],
  volumes: [],
};

describe("CodeView", () => {
  it("shows a JSON value as a tree that folds", () => {
    const { container } = render(() => <CodeView label="Spec" value={SPEC} />);
    const region = screen.getByRole("region", { name: "Spec" });
    expect(region.textContent).toContain('"image"');
    expect(region.textContent).toContain('"ghcr.io/acme/web:1.4.2"');
    expect(region.textContent).toContain("8080");
    // The root and its branches are `details`; the first two levels start open.
    const nodes = container.querySelectorAll("details");
    expect(nodes.length).toBe(5); // root, env, processes, processes[0], command
    expect(nodes[0]?.open).toBe(true);
    expect(nodes[1]?.open).toBe(true); // env, depth 1
    expect(nodes[3]?.open).toBe(false); // processes[0], depth 2
    // An empty array is one line, not a branch.
    expect(region.textContent).toContain("[]");
  });

  it("collapses and expands every node", () => {
    const { container } = render(() => <CodeView label="Spec" value={SPEC} />);
    const all = () => [...container.querySelectorAll("details")];
    fireEvent.click(screen.getByRole("button", { name: "Collapse all" }));
    expect(all().every((d) => !d.open)).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Expand all" }));
    expect(all().every((d) => d.open)).toBe(true);
  });

  it("copies the whole document, folded or not", async () => {
    const written = clipboard();
    render(() => <CodeView label="Spec" value={SPEC} />);
    fireEvent.click(screen.getByRole("button", { name: "Collapse all" }));
    fireEvent.click(screen.getByRole("button", { name: "Copy spec" }));
    await waitFor(() => expect(written).toHaveLength(1));
    expect(JSON.parse(written[0] ?? "")).toEqual(SPEC);
  });

  it("shows text as it is, with no folding tools", () => {
    render(() => <CodeView label="Output" text={"line one\n  line two"} />);
    expect(screen.getByRole("region", { name: "Output" }).textContent).toBe("line one\n  line two");
    expect(screen.queryByRole("button", { name: "Collapse all" })).toBeNull();
  });

  it("can be scrolled from the keyboard", () => {
    render(() => <CodeView label="Spec" value={SPEC} />);
    expect(screen.getByRole("region", { name: "Spec" }).getAttribute("tabindex")).toBe("0");
  });
});

describe("CopyButton", () => {
  it("copies its value and says so", async () => {
    const written = clipboard();
    render(() => <CopyButton value="res_01HZX" label="resource id" />);
    const button = screen.getByRole("button", { name: "Copy resource id" });
    fireEvent.click(button);
    await waitFor(() => expect(written).toEqual(["res_01HZX"]));
    await waitFor(() => expect(button.textContent).toContain("Copied"));
  });

  it("does not open the row or link it sits in", async () => {
    clipboard();
    const opened = vi.fn();
    render(() => (
      // biome-ignore lint/a11y/noStaticElementInteractions: the test stands in for a clickable row
      // biome-ignore lint/a11y/useKeyWithClickEvents: the test stands in for a clickable row
      <div onClick={opened}>
        <CopyButton value="x" label="id" />
      </div>
    ));
    fireEvent.click(screen.getByRole("button", { name: "Copy id" }));
    await waitFor(() => expect(opened).not.toHaveBeenCalled());
  });

  it("says when the browser refuses the clipboard", async () => {
    clipboard(true);
    render(() => (
      <>
        <CopyButton value="x" label="id" />
        <Toaster />
      </>
    ));
    fireEvent.click(screen.getByRole("button", { name: "Copy id" }));
    await waitFor(() => expect(screen.getByText("Could not copy")).toBeTruthy());
  });
});

describe("CopyAsCli", () => {
  it("shows the command and copies exactly it", async () => {
    const written = clipboard();
    render(() => <CopyAsCli command="ever-one resources delete res_01HZX" />);
    expect(screen.getByText("ever-one resources delete res_01HZX")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Copy command" }));
    await waitFor(() => expect(written).toEqual(["ever-one resources delete res_01HZX"]));
  });
});
