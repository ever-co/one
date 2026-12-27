import type { NavItem } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { createSignal } from "solid-js";
import { render } from "solid-js/web";
import { describe, expect, it } from "vitest";
import { NavBlock } from "./nav";

function mount(item: NavItem, collapsed = false) {
  const host = document.createElement("div");
  const history = createMemoryHistory();
  const dispose = render(
    () => (
      <MemoryRouter history={history}>
        <Route
          path="*"
          component={() => (
            <NavBlock
              parts={[{ section: null, items: [item] }]}
              collapsed={collapsed}
              projectId={null}
              current={null}
            />
          )}
        />
      </MemoryRouter>
    ),
    host,
  );
  return { host, dispose };
}

const link = (host: HTMLElement) => host.querySelector("a") as HTMLAnchorElement;

describe("a nav item's badge", () => {
  it("shows the count beside the label, names it, and follows it", () => {
    const [count, setCount] = createSignal<number | undefined>(2);
    const { host, dispose } = mount({
      label: "Approvals",
      href: "/approvals",
      group: "workspace",
      badge: count,
    });
    expect(link(host).textContent).toBe("Approvals2");
    expect(link(host).getAttribute("aria-label")).toBe("Approvals, 2");

    // Nothing waiting: no badge, and the link's name is its label again.
    setCount(0);
    expect(link(host).textContent).toBe("Approvals");
    expect(link(host).getAttribute("aria-label")).toBeNull();
    setCount(undefined);
    expect(link(host).textContent).toBe("Approvals");
    dispose();
  });

  it("is a dot on the icon rail, and in the link's name", () => {
    const Icon = (props: { class?: string }) => <svg class={props.class} />;
    const { host, dispose } = mount(
      { label: "Approvals", href: "/approvals", group: "workspace", icon: Icon, badge: () => 3 },
      true,
    );
    expect(link(host).getAttribute("aria-label")).toBe("Approvals, 3");
    expect(host.querySelector("span.rounded-full")).not.toBeNull();
    dispose();
  });
});
