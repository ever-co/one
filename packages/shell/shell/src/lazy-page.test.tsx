import { type Component, createResource, createRoot, lazy } from "solid-js";
import { render } from "solid-js/web";
import { describe, expect, it, vi } from "vitest";
import { withPageFallback } from "./lazy-page";

/** A module the test delivers when it wants to. */
function chunk() {
  let resolve!: (module: { default: Component }) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<{ default: Component }>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function mount(Page: Component) {
  const host = document.createElement("div");
  const dispose = render(() => <Page />, host);
  return { host, dispose };
}

const spinner = (host: HTMLElement) => host.querySelector("svg.animate-spin");

describe("withPageFallback", () => {
  it("returns an eager page unchanged", () => {
    const Page = () => <p>Sign in</p>;
    expect(withPageFallback(Page)).toBe(Page);
  });

  it("shows the loading state until the page's chunk arrives, and keeps preload", async () => {
    const module = chunk();
    const Page = withPageFallback(lazy(() => module.promise));
    expect(typeof Page.preload).toBe("function");
    const { host, dispose } = mount(Page);
    expect(spinner(host)).not.toBeNull();

    module.resolve({ default: () => <p>Deployments</p> });
    await vi.waitFor(() => expect(host.textContent).toBe("Deployments"));
    expect(spinner(host)).toBeNull();
    dispose();

    // Loaded once: the next visit renders straight away.
    const again = mount(Page);
    expect(again.host.textContent).toBe("Deployments");
    again.dispose();
  });

  it("offers a reload when the chunk cannot be fetched", async () => {
    const module = chunk();
    const { host, dispose } = mount(withPageFallback(lazy(() => module.promise)));
    module.reject(new TypeError("Failed to fetch dynamically imported module"));
    await vi.waitFor(() => expect(host.textContent).toContain("This page didn't load"));
    expect(host.querySelector("button")?.textContent).toBe("Reload");
    dispose();
  });

  it("is not a Suspense boundary: a page's re-fetch keeps the page on screen", async () => {
    let refetch!: () => void;
    let answer = 0;
    const pending: ((value: number) => void)[] = [];
    function Counter() {
      const [count, controls] = createResource(
        () =>
          new Promise<number>((resolve) => {
            pending.push(resolve);
          }),
      );
      refetch = () => void controls.refetch();
      return <p>count {count() ?? "…"}</p>;
    }
    const module = chunk();
    const { host, dispose } = mount(withPageFallback(lazy(() => module.promise)));
    module.resolve({ default: Counter });
    await vi.waitFor(() => expect(pending).toHaveLength(1));
    pending[0]?.(++answer);
    await vi.waitFor(() => expect(host.textContent).toBe("count 1"));

    createRoot(() => refetch());
    await vi.waitFor(() => expect(pending).toHaveLength(2));
    // Still the page (with its last data), not the fallback.
    expect(host.textContent).toBe("count 1");
    expect(spinner(host)).toBeNull();
    pending[1]?.(++answer);
    await vi.waitFor(() => expect(host.textContent).toBe("count 2"));
    dispose();
  });
});
