// @vitest-environment jsdom
// The deploy screens in their states, run through axe-core like the follow page (a11y.test.tsx):
// every field labelled, every control a native one with a name and in the tab order. Colour
// contrast is left out because jsdom computes no styles.
import "./test/stub";

import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import axe from "axe-core";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import DeployPage from "./pages/deploy";
import {
  detected,
  detectedMonorepo,
  detectedWeb,
  flowView,
  planned,
  plannedBlocked,
  plannedWithoutDeploy,
} from "./test/deploys";
import { problem, routes } from "./test/stub";

vi.setConfig({ testTimeout: 30_000 });
document.elementFromPoint ??= () => null;
document.elementsFromPoint ??= () => [];

async function violations(root: Element): Promise<string[]> {
  const result = await axe.run(root, {
    rules: { "color-contrast": { enabled: false }, region: { enabled: false } },
  });
  const failed = result.incomplete.flatMap((r) =>
    r.error ? [`${r.id} could not run: ${r.error.message}`] : [],
  );
  return [
    ...failed,
    ...result.violations.flatMap((v) =>
      v.nodes.map((n) => `${v.id}: ${n.target.join(" ")} — ${v.help}`),
    ),
  ];
}

/** Every control native, named, in the tab order; every field with a label. */
function keyboardProblems(root: Element): string[] {
  const out: string[] = [];
  for (const el of root.querySelectorAll(
    "a, button, input, select, textarea, [tabindex], [role='button']",
  )) {
    const labelled =
      el.getAttribute("aria-label") ??
      (el.id ? root.querySelector(`label[for="${el.id}"]`)?.textContent : null) ??
      el.closest("label")?.textContent ??
      el.textContent ??
      "";
    const name = labelled.trim();
    if (el.tagName === "A" && !el.getAttribute("href"))
      out.push(`a link without an address: ${name}`);
    if (
      !["A", "BUTTON", "INPUT", "SELECT", "TEXTAREA"].includes(el.tagName) &&
      el.getAttribute("tabindex") !== "0"
    ) {
      out.push(`not a native control: ${el.outerHTML.slice(0, 80)}`);
    }
    // A tab the selected tab is not: the tabs pattern reaches it by the arrow keys from the
    // selected one, which is in the tab order (checked here; the arrows in the test using tabs).
    const arrowed =
      el.getAttribute("role") === "tab" &&
      [...(el.closest("[role='tablist']")?.querySelectorAll("[role='tab']") ?? [])].some(
        (tab) => tab.getAttribute("tabindex") !== "-1",
      );
    if (el.getAttribute("tabindex") === "-1" && !arrowed) {
      out.push(`out of the tab order: ${name}`);
    }
    if (!name && !(el.tagName === "INPUT" && el.getAttribute("type") === "radio")) {
      out.push(`a control without a name: ${el.outerHTML.slice(0, 80)}`);
    }
  }
  return out;
}

function show() {
  const history = createMemoryHistory();
  history.set({ value: "/deploy/git" });
  return render(() => (
    <main>
      <MemoryRouter history={history}>
        <Route path="/deploy/git" component={DeployPage} />
      </MemoryRouter>
    </main>
  ));
}

async function check(container: Element) {
  expect(await violations(container)).toEqual([]);
  expect(keyboardProblems(container)).toEqual([]);
  expect(container.querySelectorAll("h1")).toHaveLength(1);
}

async function toSettings() {
  const shown = show();
  fireEvent.input(await screen.findByLabelText("Repository address or name"), {
    target: { value: "https://git.example.com/acme/shop" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Continue" }));
  await screen.findByRole("heading", { name: "Variables" });
  fireEvent.input(screen.getByLabelText("API_TOKEN's value"), { target: { value: "x" } });
  return shown;
}

beforeAll(async () => {
  document.documentElement.lang = "en";
  await refreshSession();
});

beforeEach(() => {
  routes.set("POST /v1/deploy-flow/detect", detected());
  routes.set("GET /v1/deploy-flow/flows/dfl_1/targets", {
    flow: "dfl_1",
    targets: [{ id: "tgt_1", name: "Main server", health: "healthy", lacks: [] }],
  });
});

afterEach(() => {
  cleanup();
  for (const key of [
    "POST /v1/deploy-flow/detect",
    "GET /v1/deploy-flow/flows/dfl_1/targets",
    "POST /v1/deploy-flow/plans",
    "POST /v1/deploy-flow/flows",
    "GET /v1/deploy-flow/search",
    "GET /v1/deploy-flow/flows/dfl_1",
    "GET /v1/deploy-flow/search/hosts",
    "GET /v1/sources/connections",
    "GET /v1/sources/connections/con_1/repos",
  ]) {
    routes.delete(key);
  }
});

describe("the deploy screens, accessible in every state", () => {
  it("the repository, with search results: no axe violation, every control on the keyboard", async () => {
    routes.set("GET /v1/deploy-flow/search", {
      repositories: [
        { repository: "fake:acme/shop", owner: "acme", name: "shop", default_branch: "main" },
      ],
    });
    const { container } = show();
    fireEvent.input(await screen.findByLabelText("Repository address or name"), {
      target: { value: "shop" },
    });
    await screen.findByRole("table", { name: "Public repositories" });
    await check(container);
  });

  it("the repository, with your repositories and the host searched: no axe violation, every control on the keyboard", async () => {
    routes.set("GET /v1/sources/connections", [
      { id: "con_1", host: "fake", kind: "token", label: "acme", status: "ok" },
      { id: "con_2", host: "forge", kind: "token", label: "team", status: "ok" },
    ]);
    routes.set("GET /v1/sources/connections/con_1/repos", [
      { owner: "acme", name: "private-shop", default_branch: "main", private: true },
    ]);
    routes.set("GET /v1/deploy-flow/search/hosts", {
      hosts: [
        { id: "fake", label: "Fake Git" },
        { id: "forge", label: "Example Forge" },
      ],
    });
    const { container } = show();
    await screen.findByLabelText("Git host to search");
    await check(container);
    // The tabs: the selected one in the tab order, the other reached by an arrow key.
    const first = screen.getByRole("tab", { name: "Address or search" });
    first.focus();
    fireEvent.keyDown(first, { key: "ArrowRight" });
    expect(document.activeElement).toBe(screen.getByRole("tab", { name: "Your repositories" }));
    fireEvent.click(await screen.findByRole("tab", { name: "Your repositories" }));
    await screen.findByRole("table", { name: "Your repositories" });
    await check(container);
  });

  it("the repository, with a failed search: no axe violation", async () => {
    routes.set("GET /v1/deploy-flow/search", problem(500, "internal_error", "the search broke"));
    const { container } = show();
    fireEvent.input(await screen.findByLabelText("Repository address or name"), {
      target: { value: "shop" },
    });
    await screen.findByRole("button", { name: "Try again" });
    await check(container);
  });

  it("the settings: no axe violation, every field labelled", async () => {
    const { container } = await toSettings();
    await screen.findByLabelText("Target");
    await check(container);
  });

  const reviews: [string, unknown, string][] = [
    ["a plan that deploys", planned(), "What it will do"],
    ["a blocked plan", plannedBlocked(), "Blockers"],
    ["a plan that deploys nothing", plannedWithoutDeploy(), "This plan deploys nothing"],
  ];
  for (const [label, answer, heading] of reviews) {
    it(`the review of ${label}: no axe violation, every control on the keyboard`, async () => {
      routes.set("POST /v1/deploy-flow/plans", answer);
      const { container } = await toSettings();
      fireEvent.click(screen.getByRole("button", { name: "Review plan" }));
      await screen.findAllByText(heading);
      await check(container);
    });
  }

  // The review in its other states.
  it("the review with a refusal said in its banner: no axe violation", async () => {
    routes.set("POST /v1/deploy-flow/plans", planned());
    routes.set(
      "POST /v1/deploy-flow/flows",
      problem(403, "forbidden", "missing deploy-flow:create"),
    );
    const { container } = await toSettings();
    fireEvent.click(screen.getByRole("button", { name: "Review plan" }));
    fireEvent.click(await screen.findByRole("button", { name: "Deploy" }));
    await screen.findByText(/takes the permission deploy-flow:create/);
    await check(container);
  });

  it("the repository with a refusal said: no axe violation", async () => {
    routes.set("POST /v1/deploy-flow/detect", problem(503, "host_unavailable", "no answer"));
    const { container } = show();
    fireEvent.input(await screen.findByLabelText("Repository address or name"), {
      target: { value: "https://git.example.com/acme/shop" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    await screen.findByText(/The Git host did not answer/);
    await check(container);
  });

  it("the settings with no place to run it: no axe violation", async () => {
    routes.set("GET /v1/deploy-flow/flows/dfl_1/targets", { flow: "dfl_1", targets: [] });
    const { container } = await toSettings();
    await screen.findByText("No place to run this yet");
    await check(container);
  });

  it("the settings of a monorepo, its directories and the blockers in the summary: no axe violation", async () => {
    routes.set("POST /v1/deploy-flow/detect", detectedMonorepo());
    const shown = show();
    fireEvent.input(await screen.findByLabelText("Repository address or name"), {
      target: { value: "https://git.example.com/acme/shop" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    await screen.findByRole("list", { name: "Blockers found" });
    await screen.findByLabelText("Target");
    await check(shown.container);
  });

  // The review that waits for a typed value, and where the keyboard's focus lands when it opens.
  it("the review that says a value is missing: no axe violation, and its fix takes the focus when the review opens", async () => {
    routes.set("POST /v1/deploy-flow/detect", detectedMonorepo());
    routes.set("POST /v1/deploy-flow/plans", planned());
    // The directory picked brings a variable to type, and nothing is typed for it yet.
    routes.set("GET /v1/deploy-flow/flows/dfl_1", flowView(detectedWeb(), { root: "apps/web" }));
    const shown = show();
    fireEvent.input(await screen.findByLabelText("Repository address or name"), {
      target: { value: "https://git.example.com/acme/shop" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    fireEvent.click(await screen.findByRole("radio", { name: /apps\/web/ }));
    fireEvent.click(screen.getByRole("button", { name: "Review plan" }));
    const said = await screen.findByText(/No value for API_TOKEN: type it in the settings/);
    // A warning, so `role="status"`: announced politely.
    const alert = said.closest('[role="status"]') as HTMLElement | null;
    expect(alert).not.toBeNull();
    // Its button by its place, not by its name: jsdom drops the space before an `sr-only` span
    // when it computes a name (happy-dom and browsers keep it), and deploy.test.tsx pins the name.
    const fix = within(alert as HTMLElement).getByRole("button");
    expect((fix.textContent ?? "").replace(/\s+/g, " ").trim()).toBe("Change it for API_TOKEN");
    // The review's first control, so the keyboard's focus lands on it, never on the page's body.
    await waitFor(() => expect(document.activeElement).toBe(fix));
    await check(shown.container);
  });
});
