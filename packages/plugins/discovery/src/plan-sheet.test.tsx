import "./test/stub";

import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterEach, describe, expect, it } from "vitest";
import type { Item, Kind, Plan } from "./model";
import { AdoptFlow, PlanSheet } from "./plan-sheet";
import fixture from "./test/small-server.json";
import { Answer, type Call, calls, problem, routes } from "./test/stub";

const kinds = fixture.kinds as Kind[];
const id = (key: string) => {
  const found = (fixture.items as Item[]).find((i) => i.key === key);
  if (!found) throw new Error(key);
  return found.id;
};

/** The demo place plus a process kept alive by a manager One cannot drive. */
const worker: Item = {
  ...(fixture.items as Item[])[0],
  id: "dsi_worker",
  key: "process:pm2/deploy/worker",
  kind: "process",
  name: "worker",
  state: "running",
  role: { class: "app", product: null, version: null, confidence: 50 },
  attrs: { command: "node worker.js", manager: "pm2" },
  links: [],
  notes: [{ code: "manager.observe_only", level: "info", data: { manager: "pm2" } }],
} as Item;
const items = [...(fixture.items as Item[]), worker];

/** A plan as `POST /v1/discovery/plans` answers it for the stack, the worker and two refusals. */
function fixturePlan(digest = "d1"): Plan {
  return {
    plans: [
      {
        item: "stack:shop",
        item_id: id("stack:shop"),
        kind: "stack",
        name: "shop",
        effect: "none",
        verbs: ["status", "logs", "restart"],
        includes: ["container:shop-app-1", "container:shop-cache-1", "container:shop-db-1"],
        missing: [
          { verb: "start", why: "source_cannot" },
          { verb: "stop", why: "source_cannot" },
        ],
        source_kind: "fixture",
        source_id: "demo-server",
        changes_at_place: "nothing",
      },
      {
        item: "process:pm2/deploy/worker",
        item_id: "dsi_worker",
        kind: "process",
        name: "worker",
        effect: "none",
        verbs: ["status"],
        notes: ["manager.observe_only"],
        missing: [],
        source_kind: "fixture",
        source_id: "demo-server",
        changes_at_place: "nothing",
      },
    ],
    refused: [
      {
        item_id: id("listener:tcp/*:443"),
        item: "listener:tcp/*:443",
        kind: "listener",
        reason: "not_adoptable",
      },
      {
        item_id: id("database:shop-db-1"),
        item: "database:shop-db-1",
        kind: "database",
        reason: "item_gone",
      },
    ],
    digest,
  };
}

afterEach(() => {
  cleanup();
  routes.delete("POST /v1/discovery/plans");
  routes.delete("POST /v1/discovery/adoptions");
  routes.delete("GET /v1/projects");
  routes.delete("GET /v1/resources/environments");
  calls.length = 0;
});

describe("the plan sheet", () => {
  // What may never be adopted is said in the plan's own words (its `detail`), not in a copy of them
  // kept by the page.
  it("says why something may never be adopted in the plan's words", () => {
    const detail = "a part of the host itself (remote access): it is never operated as adopted";
    const plan = fixturePlan();
    plan.refused = [
      {
        item_id: id("unit:backup.service"),
        item: "unit:backup.service",
        kind: "unit",
        reason: "protected",
        detail,
      },
      ...plan.refused,
    ];
    render(() => (
      <PlanSheet
        plan={plan}
        items={items}
        kinds={kinds}
        placeKind="fixture"
        problem={null}
        busy={false}
        reviewing={false}
        onConfirm={() => {}}
        onReview={() => {}}
        onClose={() => {}}
      />
    ));
    const refused = within(screen.getByRole("dialog")).getByRole("list", {
      name: "Cannot be adopted",
    });
    expect(refused.textContent).toContain(`backup — ${detail}`);
    // Control: a refusal without a detail is still worded by the page.
    expect(refused.textContent).toContain("shop-db-1 — It is gone from the place.");
  });

  it("says first that nothing on the server changes, then what each item becomes", () => {
    render(() => (
      <PlanSheet
        plan={fixturePlan()}
        items={items}
        kinds={kinds}
        placeKind="fixture"
        problem={null}
        busy={false}
        reviewing={false}
        onConfirm={() => {}}
        onReview={() => {}}
        onClose={() => {}}
      />
    ));
    const sheet = screen.getByRole("dialog");
    expect(within(sheet).getByRole("heading", { name: "Adopt 2 things" })).toBeTruthy();
    // The sheet's description, read right after its title.
    expect(sheet.getAttribute("aria-describedby")).toBeTruthy();
    const description = document.getElementById(sheet.getAttribute("aria-describedby") ?? "");
    expect(description?.textContent).toBe("Nothing on the server changes.");

    const stack = sheet.querySelector(`[data-plan-item="${id("stack:shop")}"]`) as HTMLElement;
    expect(within(stack).getByLabelText("Name in Ever One")).toHaveProperty("value", "shop");
    expect(stack.querySelector("[data-answers]")?.textContent).toBe("Status, logs, restart");
    expect(stack.textContent).toContain("Not start, stop: this place cannot do that yet.");
    expect(stack.textContent).toContain("shop-app-1, shop-cache-1, shop-db-1");

    const proc = sheet.querySelector('[data-plan-item="dsi_worker"]') as HTMLElement;
    expect(proc.querySelector("[data-answers]")?.textContent).toBe("Status only");
    expect(proc.textContent).toContain("kept running by pm2");

    const refused = within(sheet).getByRole("list", { name: "Cannot be adopted" });
    expect(refused.textContent).toContain(
      "*:443 — Open ports describe other things and are not adopted on their own.",
    );
    expect(refused.textContent).toContain("shop-db-1 — It is gone from the place.");
    expect(within(sheet).getByRole("button", { name: "Adopt 2" })).toHaveProperty(
      "disabled",
      false,
    );
  });

  it("will not adopt under an empty name", async () => {
    render(() => (
      <PlanSheet
        plan={fixturePlan()}
        items={items}
        kinds={kinds}
        placeKind="fixture"
        problem={null}
        busy={false}
        reviewing={false}
        onConfirm={() => {}}
        onReview={() => {}}
        onClose={() => {}}
      />
    ));
    const field = screen.getAllByLabelText("Name in Ever One")[0] as HTMLInputElement;
    fireEvent.input(field, { target: { value: "  " } });
    await waitFor(() => expect(screen.getByText("Give it a name.")).toBeTruthy());
    expect(screen.getByRole("button", { name: "Adopt 2" })).toHaveProperty("disabled", true);
  });
});

describe("adopting", () => {
  const adoptions = () =>
    calls.filter((c) => c.method === "POST" && c.path === "/v1/discovery/adoptions");

  it("sends the plan's digest, and asks to review when the place changed", async () => {
    let round = 0;
    routes.set("POST /v1/discovery/plans", () => fixturePlan(`d${++round}`));
    let answer: Answer = problem(409, "plan_changed", "the items changed since this plan was made");
    routes.set("POST /v1/discovery/adoptions", () => answer);
    let done: boolean | null = null;
    render(() => (
      <AdoptFlow
        ids={[id("stack:shop"), "dsi_worker", id("listener:tcp/*:443")]}
        items={items}
        kinds={kinds}
        placeKind="fixture"
        onDone={(adopted) => {
          done = adopted;
        }}
      />
    ));
    const confirm = await screen.findByRole("button", { name: "Adopt 2" });
    expect((calls.find((c) => c.path === "/v1/discovery/plans") as Call).body).toEqual({
      items: [id("stack:shop"), "dsi_worker", id("listener:tcp/*:443")],
    });
    fireEvent.click(confirm);
    await screen.findByText(/changed since this plan was made\. Review the new plan/);
    // Only what was planned is sent (a refused item would refuse the whole request), with the digest.
    expect(adoptions()[0]?.body).toEqual({ items: [id("stack:shop"), "dsi_worker"], digest: "d1" });
    expect(done).toBeNull();

    // Review: a new plan, then adopting it works.
    answer = new Answer(201, { adoptions: [{ id: "adp_1" }, { id: "adp_2" }] });
    fireEvent.click(screen.getByRole("button", { name: "Review again" }));
    const again = await screen.findByRole("button", { name: "Adopt 2" });
    expect(calls.filter((c) => c.path === "/v1/discovery/plans")).toHaveLength(2);
    fireEvent.click(again);
    await waitFor(() => expect(done).toBe(true));
    expect(adoptions()[1]?.body).toEqual({ items: [id("stack:shop"), "dsi_worker"], digest: "d2" });
  });

  // A project deleted while the adoption was made is not a changed plan, so the sheet says what
  // happened and offers no review (another plan would fail the same way).
  it("says the project was deleted, and offers no review of the plan", async () => {
    routes.set("POST /v1/discovery/plans", () => fixturePlan());
    routes.set("POST /v1/discovery/adoptions", () =>
      problem(
        409,
        "project_gone",
        "the project `imported` or its environment `staging` was deleted while the adoption was being made",
      ),
    );
    let done: boolean | null = null;
    render(() => (
      <AdoptFlow
        ids={[id("stack:shop"), "dsi_worker"]}
        items={items}
        kinds={kinds}
        placeKind="fixture"
        onDone={(adopted) => {
          done = adopted;
        }}
      />
    ));
    fireEvent.click(await screen.findByRole("button", { name: "Adopt 2" }));
    await screen.findByText(
      "The project or environment was deleted while the adoption was being made, so nothing was adopted. Choose where the resources go and adopt again.",
    );
    expect(screen.queryByText(/Review the new plan/)).toBeNull();
    expect(screen.queryByRole("button", { name: "Review again" })).toBeNull();
    expect(done).toBeNull();
    // No new plan was asked for (the test above is the control: a changed plan offers one).
    expect(calls.filter((c) => c.path === "/v1/discovery/plans")).toHaveLength(1);
  });

  it("sends a changed name, and keeps a refusal in the sheet", async () => {
    routes.set("POST /v1/discovery/plans", () => fixturePlan());
    routes.set("POST /v1/discovery/adoptions", () =>
      problem(409, "adoption_refused", "cannot adopt stack:shop (already_adopted)"),
    );
    render(() => (
      <AdoptFlow
        ids={[id("stack:shop"), "dsi_worker"]}
        items={items}
        kinds={kinds}
        placeKind="fixture"
        onDone={() => {}}
      />
    ));
    await screen.findByRole("button", { name: "Adopt 2" });
    const field = screen.getAllByLabelText("Name in Ever One")[1] as HTMLInputElement;
    fireEvent.input(field, { target: { value: "queue worker" } });
    fireEvent.click(screen.getByRole("button", { name: "Adopt 2" }));
    await screen.findByText(/Cannot adopt stack:shop \(already_adopted\)/);
    expect(adoptions()[0]?.body).toEqual({
      items: [id("stack:shop"), "dsi_worker"],
      digest: "d1",
      names: { dsi_worker: "queue worker" },
    });
    expect(screen.getByRole("button", { name: "Review again" })).toBeTruthy();
  });
});

describe("where adopted things go", () => {
  const adoptions = () =>
    calls.filter((c) => c.method === "POST" && c.path === "/v1/discovery/adoptions");

  const flow = (ids: string[]) =>
    render(() => (
      <AdoptFlow ids={ids} items={items} kinds={kinds} placeKind="fixture" onDone={() => {}} />
    ));

  it("shows the default, Imported and production, and sends nothing more for it", async () => {
    routes.set("GET /v1/projects", { projects: [{ slug: "ops", name: "ops" }], registry: null });
    routes.set("POST /v1/discovery/plans", () => fixturePlan());
    routes.set("POST /v1/discovery/adoptions", () => new Answer(201, { adoptions: [] }));
    flow([id("stack:shop"), "dsi_worker"]);
    const project = (await screen.findByLabelText("Project")) as HTMLSelectElement;
    expect(project.value).toBe("");
    expect(project.selectedOptions[0]?.textContent).toBe("Imported (the default, made if missing)");
    const environment = screen.getByLabelText("Environment") as HTMLSelectElement;
    expect(environment.value).toBe("production");
    expect([...environment.options].map((o) => o.value)).toEqual([
      "production",
      "preview",
      "development",
    ]);
    fireEvent.click(screen.getByRole("button", { name: "Adopt 2" }));
    await waitFor(() => expect(adoptions()).toHaveLength(1));
    expect(adoptions()[0]?.body).toEqual({ items: [id("stack:shop"), "dsi_worker"], digest: "d1" });
  });

  it("sends the project and environment picked, from the project's own environments", async () => {
    routes.set("GET /v1/projects", {
      projects: [
        { slug: "imported", name: "imported" },
        { slug: "ops", name: "Operations" },
      ],
      registry: null,
    });
    routes.set("GET /v1/resources/environments", (call: Call) =>
      call.path.includes("project=ops")
        ? [{ name: "production" }, { name: "staging" }, { name: "development" }]
        : [],
    );
    routes.set("POST /v1/discovery/plans", () => fixturePlan());
    routes.set("POST /v1/discovery/adoptions", () => new Answer(201, { adoptions: [] }));
    flow([id("stack:shop"), "dsi_worker"]);
    const project = (await screen.findByLabelText("Project")) as HTMLSelectElement;
    await waitFor(() => expect(project.options.length).toBe(2));
    // The default stands for "imported": it is not listed twice.
    expect([...project.options].map((o) => o.textContent)).toEqual([
      "Imported (the default, made if missing)",
      "Operations",
    ]);
    fireEvent.change(project, { target: { value: "ops" } });
    const environment = screen.getByLabelText("Environment") as HTMLSelectElement;
    await waitFor(() =>
      expect([...environment.options].map((o) => o.value)).toEqual([
        "production",
        "staging",
        "development",
      ]),
    );
    fireEvent.change(environment, { target: { value: "staging" } });
    fireEvent.click(screen.getByRole("button", { name: "Adopt 2" }));
    await waitFor(() => expect(adoptions()).toHaveLength(1));
    expect(adoptions()[0]?.body).toEqual({
      items: [id("stack:shop"), "dsi_worker"],
      digest: "d1",
      project: "ops",
      environment: "staging",
    });
  });

  it("offers the default only when the team's projects cannot be read", async () => {
    routes.set("GET /v1/projects", () => problem(403, "forbidden", "projects:read"));
    routes.set("POST /v1/discovery/plans", () => fixturePlan());
    flow([id("stack:shop")]);
    await screen.findByText(/Your role cannot list the team's projects: they go to Imported/);
    expect((screen.getByLabelText("Project") as HTMLSelectElement).options).toHaveLength(1);
  });
});
