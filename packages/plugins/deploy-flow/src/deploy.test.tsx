import "./test/stub";

import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import DeployPage from "./pages/deploy";
import {
  detected,
  detectedApi,
  detectedMonorepo,
  detectedWeb,
  flowView,
  planned,
  plannedBlocked,
  plannedWithoutDeploy,
} from "./test/deploys";
import { Answer, calls, problem, routes, signedIn, UNREACHABLE } from "./test/stub";

const DETECT = "POST /v1/deploy-flow/detect";
const PLAN = "POST /v1/deploy-flow/plans";
const CREATE = "POST /v1/deploy-flow/flows";
/** The targets with what each lacks for the flow (`deploy-flow.targets`). */
const TARGETS = "GET /v1/deploy-flow/flows/dfl_1/targets";
const targetsOf = (targets: unknown[]) => ({ flow: "dfl_1", targets });
const SEARCH = "GET /v1/deploy-flow/search";
/** The hosts that search, the workspace's Git connections and one's repositories. */
const HOSTS = "GET /v1/deploy-flow/search/hosts";
const CONNECTIONS = "GET /v1/sources/connections";
const REPOS = "GET /v1/sources/connections/con_1/repos";
/** The flow read again after a plan that detected again. */
const FLOW = "GET /v1/deploy-flow/flows/dfl_1";
/** A value typed for a secret: it may appear in the create's body and nowhere else. */
const SENTINEL = "s3ntinel-typed-value-9f2c";
const ADDRESS = "https://git.example.com/acme/shop";

function show(path = "/deploy/git") {
  const history = createMemoryHistory();
  history.set({ value: path });
  const shown = render(() => (
    <MemoryRouter history={history}>
      <Route path="/deploy/git" component={DeployPage} />
      <Route path="/projects/:p/deploy/git" component={DeployPage} />
      <Route path="/deploy/flows/:id" component={() => <p>following the flow</p>} />
      <Route path="*" component={() => <p>elsewhere</p>} />
    </MemoryRouter>
  ));
  return { ...shown, history };
}

/** Types the repository's address and continues: answers once the settings are on screen. */
async function toSettings(path?: string) {
  const shown = show(path);
  fireEvent.input(await screen.findByLabelText("Repository address or name"), {
    target: { value: ADDRESS },
  });
  fireEvent.click(screen.getByRole("button", { name: "Continue" }));
  await screen.findByRole("heading", { name: "Variables" });
  return shown;
}

const valueField = () => screen.getByLabelText("API_TOKEN's value") as HTMLInputElement;
const typeSecret = (value = SENTINEL) => fireEvent.input(valueField(), { target: { value } });

/** From the settings to the review: answers once the plan is read. */
async function toReview() {
  fireEvent.click(screen.getByRole("button", { name: "Review plan" }));
  await screen.findByRole("heading", { name: "What it will do" });
}

const deployButton = () =>
  screen.getByRole("button", { name: /^(Deploy|Send again|Create, deploy nothing)$/ });
const creates = () =>
  calls.filter((c) => c.method === "POST" && c.path === "/v1/deploy-flow/flows");
const plans = () => calls.filter((c) => c.method === "POST" && c.path === "/v1/deploy-flow/plans");
const keyOf = (n: number) => creates()[n]?.headers["idempotency-key"];

/** Plain assertions (no DOM matcher library here): on the page, its text, and a disabled control. */
const onPage = (el: Element) => expect(document.body.contains(el)).toBe(true);
const textOf = (el: Element) => (el.textContent ?? "").replace(/\s+/g, " ").trim();
const isDisabled = (el: Element) => (el as HTMLButtonElement).disabled;
/** The text `el` is described by (`aria-describedby`), as a screen reader reads it with `el`. */
const describedBy = (el: Element) =>
  (el.getAttribute("aria-describedby") ?? "")
    .split(" ")
    .filter(Boolean)
    .map((id) => textOf(document.getElementById(id) ?? document.createElement("i")))
    .join(" ");

async function as(permissions: string[]) {
  routes.set("GET /v1/auth/me", signedIn(permissions));
  await refreshSession();
}

beforeAll(async () => {
  await as(["deploy-flow:read", "deploy-flow:create"]);
});

beforeEach(() => {
  calls.length = 0;
  routes.set(DETECT, detected());
  routes.set(
    TARGETS,
    targetsOf([{ id: "tgt_1", name: "Main server", health: "healthy", lacks: [] }]),
  );
  routes.set(PLAN, planned());
  routes.set(FLOW, flowView());
  routes.set(
    CREATE,
    new Answer(202, { flow: "dfl_1", status: "running", poll: "/v1/deploy-flow/flows/dfl_1" }),
  );
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  for (const key of [DETECT, TARGETS, PLAN, CREATE, SEARCH, FLOW, HOSTS, CONNECTIONS, REPOS]) {
    routes.delete(key);
  }
});

describe("a value typed for a secret is sent only in the create", () => {
  it("never reaches the address, the browser's storage, a log, the copied command or another request", async () => {
    const logged: string[] = [];
    for (const level of ["log", "info", "warn", "error", "debug", "trace"] as const) {
      vi.spyOn(console, level).mockImplementation((...args: unknown[]) => {
        logged.push(
          args.map((a) => (a instanceof Error ? `${a.message} ${a.stack}` : String(a))).join(" "),
        );
      });
    }
    const copied: string[] = [];
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText: async (text: string) => void copied.push(text) },
    });
    const { history } = await toSettings();
    typeSecret();
    fireEvent.click(screen.getByRole("button", { name: "Copy command" }));
    await waitFor(() => expect(copied).toHaveLength(1));
    await toReview();
    fireEvent.click(screen.getByRole("button", { name: "Copy command" }));
    await waitFor(() => expect(copied).toHaveLength(2));
    fireEvent.click(deployButton());
    await screen.findByText("following the flow");

    // The create carries it, once, under its variable's name; no other request does.
    const carrying = calls.filter((c) => c.raw.includes(SENTINEL) || c.path.includes(SENTINEL));
    expect(carrying.map((c) => `${c.method} ${c.path}`)).toEqual([CREATE]);
    const created = creates()[0]?.body as { values?: unknown; variables?: unknown } | undefined;
    expect(created?.values).toEqual({ API_TOKEN: SENTINEL });
    expect(created?.variables).toEqual({
      API_TOKEN: "given",
    });
    expect(plans()).toHaveLength(1);
    expect(plans()[0]?.raw).not.toContain(SENTINEL);
    // Nowhere else: the address, the storage, the logs, the clipboard, the page left behind.
    expect(history.get()).toBe("/deploy/flows/dfl_1");
    expect(window.location.href).not.toContain(SENTINEL);
    for (const storage of [localStorage, sessionStorage]) {
      for (let i = 0; i < storage.length; i += 1) {
        const key = storage.key(i) ?? "";
        expect(`${key}=${storage.getItem(key)}`).not.toContain(SENTINEL);
      }
    }
    expect(logged.join("\n")).not.toContain(SENTINEL);
    expect(copied.join("\n")).not.toContain(SENTINEL);
    expect(copied[1]).toContain("--var API_TOKEN=-");
    expect(document.body.innerHTML).not.toContain(SENTINEL);
  });

  it("drops what was typed when the session ends at the create", async () => {
    try {
      await toSettings();
      typeSecret();
      await toReview();
      routes.set(CREATE, problem(401, "unauthenticated", "the session ended"));
      fireEvent.click(deployButton());
      await screen.findByText(
        /Your session ended: nothing was created, and the values you typed were dropped/,
      );
      // Deploying again (signed in again elsewhere) never sends the dropped value as missing: the
      // review says so at once, and Deploy waits for it (a directory picked again, a plan read
      // late, and the bottom bar).
      await as(["deploy-flow:read", "deploy-flow:create"]);
      routes.set(CREATE, new Answer(202, { flow: "dfl_1", status: "running", poll: "" }));
      onPage(screen.getByText(/No value for API_TOKEN: type it in the settings/));
      expect(isDisabled(deployButton())).toBe(true);
      fireEvent.click(deployButton());
      expect(creates()).toHaveLength(1);
      fireEvent.click(screen.getByRole("button", { name: "Change settings" }));
      await screen.findByRole("heading", { name: "Variables" });
      expect(valueField().value).toBe("");
      expect(isDisabled(screen.getByRole("button", { name: "Review plan" }))).toBe(true);
      expect(document.body.innerHTML).not.toContain(SENTINEL);
    } finally {
      await as(["deploy-flow:read", "deploy-flow:create"]);
    }
  });

  it("drops what was typed when the person goes back to the repository", async () => {
    await toSettings();
    typeSecret();
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    fireEvent.input(await screen.findByLabelText("Repository address or name"), {
      target: { value: ADDRESS },
    });
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    await screen.findByRole("heading", { name: "Variables" });
    expect(valueField().value).toBe("");
  });
});

describe("the settings screen", () => {
  it("blocks the review while a required variable is empty, and says which", async () => {
    await toSettings();
    expect(textOf(screen.getByRole("status"))).toContain("1 required variable is empty: API_TOKEN");
    expect(isDisabled(screen.getByRole("button", { name: "Review plan" }))).toBe(true);
    typeSecret("x");
    expect(screen.queryByRole("status")).toBeNull();
    expect(isDisabled(screen.getByRole("button", { name: "Review plan" }))).toBe(false);
  });

  it("offers each variable every source, the app's own default where it has one", async () => {
    await toSettings();
    const options = (name: string) =>
      [
        ...(screen.getByLabelText(`Where ${name}'s value comes from`) as HTMLSelectElement).options,
      ].map((o) => `${o.value}${o.selected ? "*" : ""}`);
    expect(options("API_TOKEN")).toEqual(["given*", "generated"]);
    expect(options("DEBUG")).toEqual(["given", "generated", "default*"]);
    expect(options("DATABASE_URL")).toEqual(["given", "generated", "reference*"]);
    // A secret typed here is a password field the browser does not fill or keep.
    expect(valueField().type).toBe("password");
    expect(valueField().autocomplete).toBe("new-password");
  });

  it("sends only what changed, and the project fixed by the page", async () => {
    await toSettings("/projects/prj_shop/deploy/git");
    typeSecret("x");
    expect(screen.getByLabelText("Project").hasAttribute("readonly")).toBe(true);
    fireEvent.change(screen.getByLabelText("Where DEBUG's value comes from"), {
      target: { value: "generated" },
    });
    fireEvent.change(screen.getByLabelText("The app's name"), { target: { value: "shop-web" } });
    fireEvent.change(await screen.findByLabelText("Target"), { target: { value: "tgt_1" } });
    await toReview();
    expect(plans()[0]?.body).toEqual({
      flow: "dfl_1",
      surface: "console",
      target: "tgt_1",
      project: "prj_shop",
      name: "shop-web",
      variables: { API_TOKEN: "given", DEBUG: "generated" },
    });
    expect(textOf(screen.getByText(/^ever-one deploy/))).toContain(
      "ever-one deploy fake:acme/shop --target tgt_1 --project prj_shop --name shop-web --var API_TOKEN=- --generate DEBUG",
    );
  });

  it("says where there is no place to run it, and how to add one", async () => {
    routes.set(TARGETS, targetsOf([]));
    await toSettings();
    onPage(await screen.findByText("No place to run this yet"));
    expect(screen.getByRole("link", { name: "Attach a server" }).getAttribute("href")).toBe(
      "/infrastructure/servers",
    );
  });

  it("offers no unreachable target", async () => {
    routes.set(
      TARGETS,
      targetsOf([
        { id: "tgt_1", name: "Main server", health: "healthy", lacks: [] },
        { id: "tgt_2", name: "Old server", health: "unreachable", lacks: [] },
      ]),
    );
    await toSettings();
    const option = (await screen.findByRole("option", {
      name: "Old server (unreachable)",
    })) as HTMLOptionElement;
    expect(option.disabled).toBe(true);
  });
});

describe("every incompatible target disabled with its reason before it is chosen", () => {
  const NO_INGRESS = {
    item: "public_ingress",
    ok: false,
    why: "the target has no public address: the app is reached inside the network only",
  };
  const option = (name: string) => screen.getByRole("option", { name }) as HTMLOptionElement;

  it("a target that lacks what this deploy needs is not offered, and says why", async () => {
    routes.set(
      TARGETS,
      targetsOf([
        { id: "tgt_1", name: "Main server", health: "healthy", lacks: [] },
        { id: "tgt_2", name: "Inside box", health: "healthy", lacks: [NO_INGRESS] },
      ]),
    );
    await toSettings();
    await screen.findByRole("option", { name: "Inside box (no public address)" });
    expect(option("Inside box (no public address)").disabled).toBe(true);
    expect(option("Main server").disabled).toBe(false);
    expect(textOf(screen.getByRole("list", { name: "Targets that cannot run this" }))).toBe(
      `Inside box: ${NO_INGRESS.why}`,
    );
    // The flow's own answer: what each target lacks for this deploy.
    expect(calls.some((c) => c.path === "/v1/deploy-flow/flows/dfl_1/targets")).toBe(true);
  });

  it("the target picked stays chosen and offered when the next reading finds it lacking, and says what it lacks", async () => {
    // Picked while it lacked nothing; the plan reads the repository again for it, and that
    // reading needs what it lacks (a directory picked brings an app with a port, say).
    let lacks: unknown[] = [];
    routes.set(TARGETS, () =>
      targetsOf([
        { id: "tgt_1", name: "Main server", health: "healthy", lacks },
        { id: "tgt_2", name: "Other server", health: "healthy", lacks: [] },
      ]),
    );
    routes.set(
      FLOW,
      flowView(
        detected({ compatibility: { target: "tgt_1", checked: true, items: [NO_INGRESS] } }),
        { target: "tgt_1" },
      ),
    );
    await toSettings();
    typeSecret("x");
    await screen.findByRole("option", { name: "Main server" });
    fireEvent.change(screen.getByLabelText("Target"), { target: { value: "tgt_1" } });
    lacks = [NO_INGRESS];
    await toReview();
    fireEvent.click(screen.getByRole("button", { name: "Change settings" }));
    await screen.findByRole("option", { name: "Main server (no public address)" });
    expect(option("Main server (no public address)").disabled).toBe(false);
    expect((screen.getByLabelText("Target") as HTMLSelectElement).value).toBe("tgt_1");
    expect(screen.queryByRole("list", { name: "Targets that cannot run this" })).toBeNull();
    expect(textOf(screen.getByRole("list", { name: "What this target lacks" }))).toContain(
      "the target has no public address",
    );
    // Read with the select.
    expect(describedBy(screen.getByLabelText("Target"))).toContain(
      "the target has no public address",
    );
  });

  it("a target that does not build, while something else does, is offered and says so once picked", async () => {
    const BUILT_ELSEWHERE = {
      item: "build",
      ok: true,
      why: "the target does not build: the image is built on the workspace's builders, and pulled here",
    };
    routes.set(
      TARGETS,
      targetsOf([
        { id: "tgt_1", name: "Main server", health: "healthy", lacks: [] },
        { id: "tgt_2", name: "Plain box", health: "healthy", lacks: [], notes: [BUILT_ELSEWHERE] },
      ]),
    );
    await toSettings();
    await screen.findByRole("option", { name: "Plain box" });
    expect(option("Plain box").disabled).toBe(false);
    expect(screen.queryByRole("list", { name: "Targets that cannot run this" })).toBeNull();
    expect(screen.queryByText(BUILT_ELSEWHERE.why)).toBeNull();
    expect(screen.getByLabelText("Target").getAttribute("aria-describedby")).toBeNull();
    fireEvent.change(screen.getByLabelText("Target"), { target: { value: "tgt_2" } });
    onPage(screen.getByText(BUILT_ELSEWHERE.why));
    // The note is read with the select.
    expect(describedBy(screen.getByLabelText("Target"))).toBe(BUILT_ELSEWHERE.why);
  });
});

describe("the repository screen", () => {
  it("searches a name after the last key and fills the field with the repository picked", async () => {
    routes.set(SEARCH, () => ({
      repositories: [
        { repository: "fake:acme/shop", owner: "acme", name: "shop", default_branch: "main" },
      ],
    }));
    show();
    const field = (await screen.findByLabelText("Repository address or name")) as HTMLInputElement;
    fireEvent.input(field, { target: { value: "sh" } });
    fireEvent.input(field, { target: { value: "shop" } });
    const results = await screen.findByRole("table", { name: "Public repositories" });
    // One search, for what was typed last.
    expect(
      calls.filter((c) => c.path.startsWith("/v1/deploy-flow/search?")).map((c) => c.path),
    ).toEqual(["/v1/deploy-flow/search?query=shop"]);
    fireEvent.click(within(results).getByRole("button", { name: /acme\/shop/ }));
    expect(field.value).toBe("fake:acme/shop");
  });

  const searchStates: [string, unknown, RegExp][] = [
    ["nothing matches", { repositories: [] }, /Nothing public matches/],
    [
      "the host limits reads",
      problem(429, "search_rate_limited", "slow down"),
      /limits reads without an account/,
    ],
    [
      "no host searches",
      problem(501, "host_unsupported", "no search"),
      /No Git host here searches/,
    ],
  ];
  for (const [label, answer, said] of searchStates) {
    it(`says when ${label}`, async () => {
      routes.set(SEARCH, answer);
      show();
      fireEvent.input(await screen.findByLabelText("Repository address or name"), {
        target: { value: "shop" },
      });
      onPage(await screen.findByText(said));
    });
  }

  const refusals: [string, unknown, RegExp][] = [
    ["not found or private", detected({ found: false }), /Not found, or private/],
    [
      "the permission is missing",
      problem(403, "forbidden", "no"),
      /deploy-flow:read \(the action deploy-flow\.detect\)/,
    ],
    [
      "too many reads",
      problem(429, "detect_rate_limited", "slow"),
      /Too many repositories read this minute/,
    ],
    ["Ever One is not reached", UNREACHABLE, /Ever One could not be reached: nothing was read/],
  ];
  for (const [label, answer, said] of refusals) {
    it(`says when ${label}, and stays on the repository`, async () => {
      routes.set(DETECT, answer);
      show();
      fireEvent.input(await screen.findByLabelText("Repository address or name"), {
        target: { value: ADDRESS },
      });
      fireEvent.click(screen.getByRole("button", { name: "Continue" }));
      onPage(await screen.findByText(said));
      expect(screen.queryByRole("heading", { name: "Variables" })).toBeNull();
    });
  }

  it("takes the keyboard's focus to each step it opens, never leaving it on a control that is gone", async () => {
    /** The control focus is on, when it is one of the step's own. */
    const focused = () => {
      const active = document.activeElement as HTMLElement | null;
      const step = screen.getByRole("list", { name: "Steps" }).nextElementSibling;
      return active && active !== document.body && step?.contains(active) ? active : null;
    };
    // The plan read is held, so the review opens before its plan shows.
    let release: (answer: unknown) => void = () => {};
    routes.set(
      PLAN,
      new Promise((resolve) => {
        release = resolve;
      }),
    );
    await toSettings();
    // "Continue" is gone with the repository: focus is on the settings' first control.
    await waitFor(() => expect(focused()?.matches("input, select, button")).toBe(true));
    typeSecret("x");
    // "Review plan" is gone too, and the plan is still being read: no control yet, then the first.
    fireEvent.click(screen.getByRole("button", { name: "Review plan" }));
    expect(focused()).toBeNull();
    release(planned());
    await screen.findByRole("heading", { name: "What it will do" });
    await waitFor(() => expect(focused()?.matches("button, a[href]")).toBe(true));
    // Back to the repository from the settings: its field.
    fireEvent.click(screen.getByRole("button", { name: "Change settings" }));
    await screen.findByRole("heading", { name: "Variables" });
    await waitFor(() => expect(focused()?.matches("input, select, button")).toBe(true));
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    await waitFor(() => expect(document.activeElement?.id).toBe("repository"));
  });

  it("never takes the focus from where the person put it while the plan is read", async () => {
    let release: (answer: unknown) => void = () => {};
    routes.set(
      PLAN,
      new Promise((resolve) => {
        release = resolve;
      }),
    );
    await toSettings();
    typeSecret("x");
    fireEvent.click(screen.getByRole("button", { name: "Review plan" }));
    // While the plan is read, the person moves on to the docs link.
    const docs = screen.getByRole("link", { name: /Docs/ });
    docs.focus();
    release(planned());
    await screen.findByRole("heading", { name: "What it will do" });
    await screen.findByRole("button", { name: "Change settings" });
    expect(document.activeElement).toBe(docs);
  });

  it("its docs link opens the docs' section on these screens", async () => {
    show();
    const docs = await screen.findByRole("link", { name: /Docs/ });
    expect(docs.getAttribute("href")).toContain("platform/deploy-from-git#deploying-a-repository");
  });
});

describe("the plan review", () => {
  it("lists what it will do, what it will not, and deploys into the follow page", async () => {
    const { history } = await toSettings();
    typeSecret("x");
    await toReview();
    const willNot = screen.getByRole("list", { name: "Will not do" });
    expect(textOf(willNot)).toContain("DEBUG: left to the app's own default");
    expect(textOf(willNot)).toContain("Copy data from anywhere");
    onPage(screen.getByText("API_TOKEN"));
    expect(screen.queryByText("This plan deploys nothing")).toBeNull();
    fireEvent.click(deployButton());
    await screen.findByText("following the flow");
    expect(history.get()).toBe("/deploy/flows/dfl_1");
    expect(creates()[0]?.body).toMatchObject({ flow: "dfl_1", plan_hash: "a".repeat(64) });
  });

  it("says a plan deploys nothing before the person confirms", async () => {
    routes.set(PLAN, plannedWithoutDeploy());
    await toSettings();
    typeSecret("x");
    await toReview();
    onPage(screen.getByText("This plan deploys nothing"));
    onPage(screen.getByText(/nothing runs: this installation has no builder yet/));
    expect(textOf(deployButton())).toContain("Create, deploy nothing");
  });

  it("blocked: Deploy is disabled, and the blocker's fix opens its part of the settings", async () => {
    routes.set(
      PLAN,
      planned({
        blocked: true,
        findings: [
          {
            code: "port.missing",
            level: "blocker",
            subject: "shop",
            fix: "Say which port the app listens on.",
            next: "pick_port",
          },
        ],
      }),
    );
    await toSettings();
    typeSecret("x");
    await toReview();
    expect(isDisabled(deployButton())).toBe(true);
    onPage(screen.getByText("A blocker stands: fix it first."));
    fireEvent.click(
      within(screen.getByRole("list", { name: "Blockers" })).getByRole("button", {
        name: "Change it for port.missing (shop)",
      }),
    );
    await screen.findByRole("heading", { name: "Variables" });
    await waitFor(() => expect(document.activeElement?.id).toBe("port"));
  });

  it("name taken: its fix opens the names, and the new name is planned", async () => {
    let read = 0;
    routes.set(PLAN, () => (read++ === 0 ? plannedBlocked() : planned()));
    await toSettings();
    typeSecret("x");
    await toReview();
    onPage(screen.getByText(/An app named shop exists in production/));
    expect(isDisabled(deployButton())).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Change it for name.taken (shop)" }));
    await screen.findByRole("heading", { name: "Names" });
    await waitFor(() => expect(document.activeElement?.id).toBe("project"));
    fireEvent.change(screen.getByLabelText("The app's name"), { target: { value: "shop-2" } });
    // What was typed survives the trip to the settings and back.
    expect(valueField().value).toBe("x");
    await toReview();
    expect(plans()[1]?.body).toMatchObject({ name: "shop-2" });
    expect(isDisabled(deployButton())).toBe(false);
  });

  it("permission missing: a create refused says which permission, and creates nothing", async () => {
    routes.set(CREATE, problem(403, "forbidden", "missing deploy-flow:create"));
    await toSettings();
    typeSecret("x");
    await toReview();
    fireEvent.click(deployButton());
    onPage(
      await screen.findByText(
        /takes the permission deploy-flow:create \(the action deploy-flow\.create\)/,
      ),
    );
    expect(screen.queryByText("following the flow")).toBeNull();
  });

  it("permission missing: a plan refused says which permission", async () => {
    routes.set(PLAN, problem(403, "forbidden", "missing deploy-flow:read"));
    await toSettings();
    typeSecret("x");
    fireEvent.click(screen.getByRole("button", { name: "Review plan" }));
    onPage(await screen.findByText(/the action deploy-flow\.plan/));
  });

  it("an unanswered create is sent again under the same key, and makes one flow", async () => {
    let answered = false;
    routes.set(CREATE, () => {
      if (answered) return new Answer(202, { flow: "dfl_1", status: "running", poll: "" });
      answered = true;
      return UNREACHABLE;
    });
    await toSettings();
    typeSecret("x");
    await toReview();
    fireEvent.click(deployButton());
    onPage(await screen.findByText(/The create was not answered: the flow may have been created/));
    expect(screen.getByRole("link", { name: "Look at the flow" }).getAttribute("href")).toBe(
      "/deploy/flows/dfl_1",
    );
    expect(textOf(deployButton())).toContain("Send again");
    fireEvent.click(deployButton());
    await screen.findByText("following the flow");
    expect(creates()).toHaveLength(2);
    expect(keyOf(0)).toMatch(/^[0-9a-f-]{36}$/);
    expect(keyOf(1)).toBe(keyOf(0));
  });

  it("each reading of the plan is a new attempt with a random key, and an answer's banner is cleared by the next reading", async () => {
    let create = 0;
    routes.set(CREATE, () =>
      create++ === 0
        ? UNREACHABLE
        : create === 2
          ? problem(409, "plan_changed", "the plan changed")
          : new Answer(202, { flow: "dfl_1", status: "running", poll: "" }),
    );
    await toSettings();
    typeSecret("x");
    await toReview();
    fireEvent.click(deployButton());
    await screen.findByText(/The create was not answered/);
    fireEvent.click(deployButton());
    // The plan changed: it is read again, and the not-answered banner and its re-send are gone.
    onPage(await screen.findByText(/The plan changed since you read it: review it again/));
    await waitFor(() => expect(plans()).toHaveLength(2));
    expect(screen.queryByText(/The create was not answered/)).toBeNull();
    expect(textOf(deployButton())).toContain("Deploy");
    fireEvent.click(deployButton());
    await screen.findByText("following the flow");
    // The first attempt was sent twice under one key; the reading after the change is a new one.
    expect(keyOf(1)).toBe(keyOf(0));
    expect(keyOf(2)).toMatch(/^[0-9a-f-]{36}$/);
    expect(keyOf(2)).not.toBe(keyOf(0));
  });

  it("a plan-changed banner belongs to the reading after it, and a later reading clears it", async () => {
    let create = 0;
    routes.set(CREATE, () =>
      create++ === 0
        ? problem(409, "plan_changed", "the plan changed")
        : problem(403, "forbidden", "missing deploy-flow:create"),
    );
    await toSettings();
    typeSecret("x");
    await toReview();
    fireEvent.click(deployButton());
    onPage(await screen.findByText(/The plan changed since you read it/));
    // Leaving the review and coming back is a new reading: the banner does not follow.
    fireEvent.click(screen.getByRole("button", { name: "Change settings" }));
    await toReview();
    expect(screen.queryByText(/The plan changed since you read it/)).toBeNull();
  });

  it("a plan-changed banner waits for the plan read after it: never beside the plan it refused", async () => {
    routes.set(CREATE, problem(409, "plan_changed", "the plan changed"));
    await toSettings();
    typeSecret("x");
    await toReview();
    // The plan read after the refusal is held in flight.
    let release: (answer: unknown) => void = () => {};
    routes.set(
      PLAN,
      new Promise((resolve) => {
        release = resolve;
      }),
    );
    fireEvent.click(deployButton());
    await waitFor(() => expect(plans().length).toBe(2));
    // The plan on screen is the one the create refused: the banner is not said beside it.
    expect(screen.queryByText(/The plan changed since you read it/)).toBeNull();
    release(planned());
    onPage(await screen.findByText(/The plan changed since you read it/));
  });

  it("a key that answered another request is replaced, and nothing was created", async () => {
    let create = 0;
    routes.set(CREATE, () =>
      create++ === 0
        ? problem(409, "idempotency_mismatch", "another request")
        : new Answer(202, { flow: "dfl_1", status: "running", poll: "" }),
    );
    await toSettings();
    typeSecret("x");
    await toReview();
    fireEvent.click(deployButton());
    onPage(
      await screen.findByText(/This attempt's key answered another request: nothing was created/),
    );
    fireEvent.click(deployButton());
    await screen.findByText("following the flow");
    expect(keyOf(1)).not.toBe(keyOf(0));
  });

  it("a flow created already is followed, not created again", async () => {
    routes.set(CREATE, problem(409, "flow_state", "the flow was created"));
    await toSettings();
    typeSecret("x");
    await toReview();
    fireEvent.click(deployButton());
    expect((await screen.findByRole("link", { name: "Follow it" })).getAttribute("href")).toBe(
      "/deploy/flows/dfl_1",
    );
  });

  it("a blocker that stands now is planned again and said", async () => {
    let read = 0;
    routes.set(PLAN, () => (read++ === 0 ? planned() : plannedBlocked()));
    routes.set(CREATE, problem(422, "plan_blocked", "a blocker"));
    await toSettings();
    typeSecret("x");
    await toReview();
    fireEvent.click(deployButton());
    onPage(await screen.findByText(/A blocker stands now: nothing was created/));
    expect(isDisabled(deployButton())).toBe(true);
  });
});

describe("the settings follow the repository and the flow", () => {
  it("a new repository starts from its own detection, with nothing chosen for the last one", async () => {
    await toSettings();
    typeSecret("x");
    fireEvent.change(screen.getByLabelText("Branch, tag or commit"), { target: { value: "dev" } });
    fireEvent.change(screen.getByLabelText("Start"), { target: { value: "node a.js" } });
    fireEvent.change(screen.getByLabelText("The port the app listens on"), {
      target: { value: "4000" },
    });
    fireEvent.change(screen.getByLabelText("The app's name"), { target: { value: "shop-a" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Database" }), {
      target: { value: "none" },
    });
    fireEvent.change(await screen.findByLabelText("Target"), { target: { value: "tgt_1" } });
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    routes.set(
      DETECT,
      detected({
        source: {
          host: "fake",
          repo: "acme/blog",
          connection: null,
          default_branch: "main",
          ref: "main",
          ref_kind: "branch",
        },
        branches: ["main"],
        plan: { install: "npm ci", start: "node blog.js" },
      }),
    );
    fireEvent.input(await screen.findByLabelText("Repository address or name"), {
      target: { value: "https://git.example.com/acme/blog" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    await screen.findByRole("heading", { name: "Variables" });
    const value = (label: string) => (screen.getByLabelText(label) as HTMLInputElement).value;
    expect(value("Start")).toBe("node blog.js");
    expect(value("Branch, tag or commit")).toBe("main");
    expect(value("The port the app listens on")).toBe("3000");
    expect(value("The app's name")).toBe("");
    expect((screen.getByRole("combobox", { name: "Database" }) as HTMLSelectElement).value).toBe(
      "create",
    );
    expect(((await screen.findByLabelText("Target")) as HTMLSelectElement).value).toBe("");
    typeSecret("y");
    await toReview();
    expect(plans().at(-1)?.body).toEqual({
      flow: "dfl_1",
      surface: "console",
      variables: { API_TOKEN: "given" },
    });
  });

  it("a directory picked in a monorepo brings its own detection, so the deploy can be finished here", async () => {
    routes.set(DETECT, detectedMonorepo());
    routes.set(FLOW, flowView(detectedWeb(), { root: "apps/web" }));
    let read = 0;
    routes.set(PLAN, () =>
      read++ === 0
        ? planned({
            blocked: true,
            findings: [
              {
                code: "variables.required",
                level: "blocker",
                subject: "API_TOKEN",
                fix: "Give API_TOKEN a value.",
                next: "set_variable",
              },
            ],
          })
        : planned(),
    );
    await toSettings();
    onPage(screen.getByText("It names no variable."));
    fireEvent.click(screen.getByRole("radio", { name: /apps\/web/ }));
    await toReview();
    expect(plans()[0]?.body).toMatchObject({ root: "apps/web" });
    // The directory's own detection asks for API_TOKEN, so the plan is read once more with it, as
    // Deploy would send it; the flow holds the directory now, so that plan does not detect again.
    expect(plans()).toHaveLength(2);
    expect(plans()[1]?.body).not.toHaveProperty("root");
    expect(plans()[1]?.body).toMatchObject({ variables: { API_TOKEN: "given" } });
    // Nothing is typed for it yet: Deploy waits, and says where to type it.
    onPage(screen.getByText(/No value for API_TOKEN: type it in the settings/));
    expect(isDisabled(deployButton())).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Change it for API_TOKEN" }));
    await screen.findByRole("heading", { name: "Variables" });
    // The directory's own detection: the database the plan creates, and the variable to give.
    expect((screen.getByRole("combobox", { name: "Database" }) as HTMLSelectElement).value).toBe(
      "create",
    );
    expect(valueField().value).toBe("");
    expect(isDisabled(screen.getByRole("button", { name: "Review plan" }))).toBe(true);
    typeSecret();
    await toReview();
    // The flow holds the directory: the next plan does not detect again either, and the copied
    // command still gives it.
    expect(plans()).toHaveLength(3);
    expect(plans()[2]?.body).not.toHaveProperty("root");
    expect(textOf(screen.getByText(/^ever-one deploy/))).toContain("--root apps/web");
    expect(isDisabled(deployButton())).toBe(false);
    fireEvent.click(deployButton());
    await screen.findByText("following the flow");
    expect(creates()[0]?.body).toMatchObject({ values: { API_TOKEN: SENTINEL } });
    expect(calls.filter((c) => c.path === "/v1/deploy-flow/flows/dfl_1")).toHaveLength(1);
  });

  it("the target chosen says what it lacks for this deploy, once a plan read it", async () => {
    routes.set(
      FLOW,
      flowView(
        detected({
          compatibility: {
            target: "tgt_1",
            checked: true,
            items: [
              {
                item: "public_ingress",
                ok: false,
                why: "the target has no public address: the app is reached inside the network only",
              },
            ],
          },
        }),
        { target: "tgt_1" },
      ),
    );
    await toSettings();
    typeSecret("x");
    fireEvent.change(await screen.findByLabelText("Target"), { target: { value: "tgt_1" } });
    await toReview();
    fireEvent.click(screen.getByRole("button", { name: "Change settings" }));
    const lacks = await screen.findByRole("list", { name: "What this target lacks" });
    expect(textOf(lacks)).toContain("the target has no public address");
  });

  it("every link to connect a Git host on the repository screen opens the sources' Git connections", async () => {
    routes.set(DETECT, detected({ found: false }));
    show();
    const field = await screen.findByLabelText("Repository address or name");
    fireEvent.input(field, { target: { value: ADDRESS } });
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    const href = async (name: string) =>
      (await screen.findByRole("link", { name })).getAttribute("href");
    expect(await href("Connect a Git host")).toBe("/settings/git");
    routes.set(DETECT, problem(503, "host_unavailable", "no answer"));
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    await screen.findByText(/The Git host did not answer, or limits reads/);
    expect(await href("Connect a Git host")).toBe("/settings/git");
    routes.set(SEARCH, { repositories: [] });
    fireEvent.input(field, { target: { value: "shop" } });
    expect(await href("connect a Git host")).toBe("/settings/git");
    routes.set(SEARCH, problem(429, "search_rate_limited", "slow down"));
    fireEvent.input(field, { target: { value: "shop2" } });
    expect(await href("Connect your account")).toBe("/settings/git");
  });

  it("the settings' and the review's links to connect a Git host open the sources' Git connections", async () => {
    routes.set(
      PLAN,
      planned({
        findings: [
          {
            code: "source.rate_limited",
            level: "warning",
            subject: "fake",
            fix: "Connect your account on the host.",
            next: "connect_git",
          },
        ],
      }),
    );
    await toSettings();
    expect(screen.getByRole("link", { name: "Connect the Git host" }).getAttribute("href")).toBe(
      "/settings/git",
    );
    typeSecret("x");
    await toReview();
    expect(screen.getByRole("link", { name: /^Connect a Git host/ }).getAttribute("href")).toBe(
      "/settings/git",
    );
  });

  it("the database part says what the database gives the app, and what asked for it", async () => {
    await toSettings();
    const part = screen.getByRole("region", { name: "Database" });
    expect(textOf(part)).toContain("It gives the app DATABASE_URL, once attached.");
    expect(textOf(part)).toContain("Asked for by pg.");
    fireEvent.change(screen.getByRole("combobox", { name: "Database" }), {
      target: { value: "none" },
    });
    expect(textOf(part)).not.toContain("It gives the app");
  });

  it("the summary lists the detection's blockers before any plan is read", async () => {
    routes.set(DETECT, detectedMonorepo());
    await toSettings();
    expect(textOf(screen.getByRole("list", { name: "Blockers found" }))).toContain(
      "detect.several_roots: Several directories can be deployed: pick one.",
    );
  });

  it("on a phone each part folds away behind a button, and opens unfolded again", async () => {
    await toSettings();
    typeSecret("x");
    const fold = screen.getByRole("button", { name: "Fold Port" });
    expect(fold.getAttribute("aria-expanded")).toBe("true");
    expect(fold.getAttribute("aria-controls")).toBe("part-port-body");
    fireEvent.click(fold);
    expect(fold.getAttribute("aria-expanded")).toBe("false");
    expect(textOf(fold)).toBe("Show Port");
    expect(document.getElementById("part-port-body")?.className).toContain("max-sm:hidden");
    // Under 640 px only: wider, the button is hidden and the part shows.
    expect(fold.className).toContain("sm:hidden");
    await toReview();
    fireEvent.click(screen.getByRole("button", { name: "Change settings" }));
    await screen.findByRole("heading", { name: "Port" });
    expect(screen.getByRole("button", { name: "Fold Port" }).getAttribute("aria-expanded")).toBe(
      "true",
    );
  });

  it("found in the browser check: the columns follow the page's own width, which the assistant narrows, never the window's", async () => {
    await toSettings();
    // A window breakpoint (lg: is 1024 px) put the summary beside the settings with the assistant
    // open too, which left the settings a sliver about 90 px wide.
    const byWindow = (e: Element | null | undefined) =>
      [...(e?.classList ?? [])].filter((t) => /^(sm|md|lg|xl|2xl):/.test(t));
    const summary = screen.getByRole("complementary", { name: "Summary" });
    const columns = summary.parentElement;
    const bar = screen.getByRole("button", { name: "Review plan" }).closest(".sticky");
    const row = document.getElementById("source-API_TOKEN")?.closest('[class*="grid-cols"]');
    const page = document.querySelector(".max-w-5xl");
    for (const e of [columns, summary, bar, row, page]) {
      expect(e).not.toBeNull();
      expect(byWindow(e)).toEqual([]);
    }
    expect(columns?.className).toContain("@4xl/main:grid-cols-[minmax(0,1fr)_18rem]");
    expect(row?.className).toContain("@xl/main:grid-cols-[14rem_minmax(0,1fr)]");
  });
});

describe("edge cases of the three screens", () => {
  it("with no directory picked none shows picked, and the repository's own can be picked", async () => {
    routes.set(DETECT, detectedMonorepo(["", "apps/api"]));
    const own = detectedMonorepo(["", "apps/api"]);
    own.detection.root = "";
    routes.set(FLOW, flowView(own, { root: "" }));
    await toSettings();
    const radios = screen.getAllByRole("radio") as HTMLInputElement[];
    expect(radios.map((r) => r.checked)).toEqual([false, false]);
    fireEvent.click(screen.getByRole("radio", { name: /^\// }));
    await toReview();
    expect(plans()[0]?.body).toMatchObject({ root: "" });
    expect(textOf(screen.getByText(/^ever-one deploy/))).toContain("--root .");
  });

  it("the values typed are dropped when the session ends while the plan is read", async () => {
    try {
      await toSettings();
      typeSecret();
      await toReview();
      routes.set(CREATE, problem(409, "plan_changed", "the plan changed"));
      routes.set(PLAN, problem(401, "unauthenticated", "the session ended"));
      fireEvent.click(deployButton());
      onPage(await screen.findByText("The plan was not read again"));
      fireEvent.click(screen.getByRole("button", { name: "Change settings" }));
      await screen.findByRole("heading", { name: "Variables" });
      expect(valueField().value).toBe("");
      expect(document.body.innerHTML).not.toContain(SENTINEL);
    } finally {
      await as(["deploy-flow:read", "deploy-flow:create"]);
    }
  });

  it("a variable named constructor or __proto__ has no value until one is typed, and is sent by its name", async () => {
    routes.set(
      DETECT,
      detected({
        variables: [
          { name: "constructor", required: true, has_default: false, secret_like: false },
          { name: "__proto__", required: true, has_default: false, secret_like: false },
        ],
        wants: [],
      }),
    );
    await toSettings();
    const field = (name: string) => screen.getByLabelText(`${name}'s value`) as HTMLInputElement;
    expect(field("constructor").value).toBe("");
    expect(textOf(screen.getByRole("status"))).toContain(
      "2 required variables are empty: constructor, __proto__",
    );
    fireEvent.input(field("constructor"), { target: { value: "c-value" } });
    fireEvent.input(field("__proto__"), { target: { value: "p-value" } });
    await toReview();
    fireEvent.click(deployButton());
    await screen.findByText("following the flow");
    expect(creates()[0]?.raw).toContain('"variables":{"constructor":"given","__proto__":"given"}');
    expect(creates()[0]?.raw).toContain('"values":{"constructor":"c-value","__proto__":"p-value"}');
  });

  it("the search's live region says its state in words, never the list", async () => {
    routes.set(SEARCH, {
      repositories: [
        { repository: "fake:acme/shop", owner: "acme", name: "shop", default_branch: "main" },
      ],
    });
    show();
    fireEvent.input(await screen.findByLabelText("Repository address or name"), {
      target: { value: "shop" },
    });
    const results = await screen.findByRole("table", { name: "Public repositories" });
    expect(results.closest("[aria-live]")).toBeNull();
    expect(textOf(screen.getByTestId("search-said"))).toBe("1 public repository found");
  });

  it("each finding's button names the finding it changes", async () => {
    routes.set(
      PLAN,
      planned({
        blocked: true,
        findings: [
          {
            code: "port.missing",
            level: "blocker",
            subject: "shop",
            fix: "Say the port.",
            next: "pick_port",
          },
          {
            code: "name.taken",
            level: "blocker",
            subject: "shop",
            fix: "Pick another.",
            next: "change_name",
          },
        ],
      }),
    );
    await toSettings();
    typeSecret("x");
    await toReview();
    // Each name as a screen reader says it: the words shown, then the finding.
    expect(screen.getAllByRole("button", { name: /^Change it/ })).toEqual([
      screen.getByRole("button", { name: "Change it for port.missing (shop)" }),
      screen.getByRole("button", { name: "Change it for name.taken (shop)" }),
    ]);
  });

  const createRefusals: [string, unknown, RegExp][] = [
    [
      "the Git host did not answer the plan read again",
      problem(503, "host_unavailable", "no answer"),
      /The Git host did not answer when the plan was checked again: nothing was created/,
    ],
    [
      "too much was read this minute",
      problem(429, "detect_rate_limited", "slow down"),
      /Too many repositories read or planned this minute: nothing was created/,
    ],
  ];
  for (const [label, answer, said] of createRefusals) {
    it(`a create refused because ${label} says that nothing was created, with no re-send`, async () => {
      routes.set(CREATE, answer);
      await toSettings();
      typeSecret("x");
      await toReview();
      fireEvent.click(deployButton());
      onPage(await screen.findByText(said));
      expect(screen.queryByText(/The create was not answered/)).toBeNull();
      expect(textOf(deployButton())).toBe("Deploy");
    });
  }

  it("a choice the plan would not get keeps the review closed, and says what to do", async () => {
    await toSettings();
    typeSecret("x");
    const review = () => screen.getByRole("button", { name: "Review plan" });
    const left = () => textOf(screen.getByRole("list", { name: "Still to choose" }));
    fireEvent.change(screen.getByLabelText("Where DEBUG's value comes from"), {
      target: { value: "given" },
    });
    expect(left()).toContain('DEBUG is set to "Type a value" and nothing is typed');
    expect(isDisabled(review())).toBe(true);
    fireEvent.input(screen.getByLabelText("DEBUG's value"), { target: { value: "1" } });
    expect(screen.queryByRole("list", { name: "Still to choose" })).toBeNull();
    fireEvent.change(screen.getByRole("combobox", { name: "Address" }), {
      target: { value: "custom" },
    });
    expect(left()).toContain("Type your domain's host name, or pick a generated address.");
    fireEvent.change(screen.getByLabelText("Host name"), { target: { value: "shop.example.com" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Database" }), {
      target: { value: "existing" },
    });
    expect(left()).toContain("Type the existing database's id, or pick another database choice.");
    expect(isDisabled(review())).toBe(true);
    fireEvent.change(screen.getByLabelText("The database's id"), { target: { value: "res_db1" } });
    expect(isDisabled(review())).toBe(false);
  });

  it("an image is run as it is: no branch, directory, build or push", async () => {
    routes.set(
      DETECT,
      detected({
        kind: "image",
        framework: null,
        builder: null,
        source: { image: "registry.example.com/acme/app:1", pinned: false },
        branches: [],
        plan: {},
        roots: [],
        variables: [],
        wants: [],
      }),
    );
    await toSettings();
    onPage(screen.getByText(/An image, registry\.example\.com\/acme\/app:1: it runs as it is/));
    for (const part of ["Branch", "Directory", "Build and start", "Push to deploy"]) {
      expect(screen.queryByRole("heading", { name: part })).toBeNull();
    }
  });

  it("push to deploy is off and said for a tag, which never moves, until a branch is picked", async () => {
    routes.set(
      DETECT,
      detected({
        source: {
          host: "fake",
          repo: "acme/shop",
          connection: "con_1",
          default_branch: "main",
          ref: "v1.0",
          ref_kind: "tag",
        },
      }),
    );
    await toSettings();
    const push = screen.getByRole("region", { name: "Push to deploy" });
    expect(textOf(push)).toContain("Off: a tag never moves, so no push deploys it.");
    expect(within(push).queryByRole("checkbox")).toBeNull();
    fireEvent.change(screen.getByLabelText("Branch, tag or commit"), { target: { value: "main" } });
    expect(within(push).getByRole("checkbox")).toBeTruthy();
  });
});

describe("a directory picked again, a plan read late, and the bottom bar", () => {
  /** The flow read again, as many times as it was. */
  const reads = () => calls.filter((c) => c.path === "/v1/deploy-flow/flows/dfl_1");

  it("a value typed for a variable the new directory does not name is not sent, and one for a variable it names still is", async () => {
    routes.set(DETECT, detectedMonorepo());
    routes.set(FLOW, flowView(detectedWeb(), { root: "apps/web" }));
    await toSettings();
    fireEvent.click(screen.getByRole("radio", { name: /apps\/web/ }));
    await toReview();
    fireEvent.click(screen.getByRole("button", { name: "Change settings" }));
    await screen.findByRole("heading", { name: "Variables" });
    // apps/web names API_TOKEN and an optional DEBUG: a value typed for each.
    typeSecret();
    fireEvent.change(screen.getByLabelText("Where DEBUG's value comes from"), {
      target: { value: "given" },
    });
    fireEvent.input(screen.getByLabelText("DEBUG's value"), { target: { value: "debug-on" } });
    // Then apps/api, which names API_TOKEN and no DEBUG.
    routes.set(FLOW, flowView(detectedApi(), { root: "apps/api" }));
    fireEvent.click(screen.getByRole("radio", { name: /apps\/api/ }));
    await toReview();
    expect(reads()).toHaveLength(2);
    expect(isDisabled(deployButton())).toBe(false);
    fireEvent.click(deployButton());
    await screen.findByText("following the flow");
    const created = creates()[0]?.body as { values?: unknown; variables?: unknown } | undefined;
    // Sent, DEBUG would be refused (409 plan_changed, then 400 on every Deploy after it).
    expect(created?.values).toEqual({ API_TOKEN: SENTINEL });
    expect(created?.variables).toEqual({ API_TOKEN: "given" });
    // The plan asked with the directory gave DEBUG; the one read after the new detection, which
    // Deploy sent, does not.
    expect(plans().at(-2)?.body).toMatchObject({
      root: "apps/api",
      variables: { API_TOKEN: "given", DEBUG: "given" },
    });
    expect(plans().at(-1)?.body).toEqual({
      flow: "dfl_1",
      surface: "console",
      variables: { API_TOKEN: "given" },
    });
  });

  it("a plan read again for a repository the person left puts nothing on the one read since", async () => {
    // The flow keeps the port it found, 3000, though it was asked 4000: each plan detects again.
    routes.set(FLOW, flowView(detected(), { port: 4000 }));
    await toSettings();
    typeSecret("x");
    fireEvent.change(screen.getByLabelText("The port the app listens on"), {
      target: { value: "4000" },
    });
    await toReview();
    expect(reads()).toHaveLength(1);
    // The create finds the plan changed, so it is read again; the flow's answer waits this time.
    let answer: (view: unknown) => void = () => {};
    routes.set(
      FLOW,
      () =>
        new Promise((resolve) => {
          answer = resolve;
        }),
    );
    routes.set(CREATE, problem(409, "plan_changed", "the plan changed"));
    fireEvent.click(deployButton());
    await waitFor(() => expect(reads()).toHaveLength(2));
    // Meanwhile the person goes back and reads another repository, a flow of its own.
    fireEvent.click(screen.getByRole("button", { name: "Change settings" }));
    await screen.findByRole("heading", { name: "Variables" });
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    routes.set(DETECT, {
      ...detected({
        source: {
          host: "fake",
          repo: "acme/blog",
          connection: null,
          default_branch: "main",
          ref: "main",
          ref_kind: "branch",
        },
        plan: { install: "npm ci", start: "node blog.js" },
      }),
      flow: "dfl_2",
    });
    fireEvent.input(await screen.findByLabelText("Repository address or name"), {
      target: { value: "https://git.example.com/acme/blog" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    await screen.findByRole("heading", { name: "Variables" });
    const start = () => (screen.getByLabelText("Start") as HTMLInputElement).value;
    expect(start()).toBe("node blog.js");
    // The first repository's flow answers now: its detection stays off the second's settings.
    answer(flowView(detected(), { port: 4000 }));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(start()).toBe("node blog.js");
    expect(textOf(screen.getByText(/^ever-one deploy/))).toContain("fake:acme/blog");
  });

  it("the settings' bottom bar takes back each of the shell's paddings, so it spans the main column", async () => {
    await toSettings();
    const bar = screen.getByRole("button", { name: "Review plan" }).closest(".sticky");
    // The shell pads the main column px-4, @sm/main:px-6 and @3xl/main:px-8.
    for (const token of [
      "-mx-4",
      "px-4",
      "@sm/main:-mx-6",
      "@sm/main:px-6",
      "@3xl/main:-mx-8",
      "@3xl/main:px-8",
    ]) {
      expect([...(bar?.classList ?? [])]).toContain(token);
    }
  });
});

describe("each part names the files that decided it, and Detected's builder changes", () => {
  /** The chips listed under `label` in the part headed `part`, each as its text. */
  const chips = (part: string, label: string) =>
    within(within(screen.getByRole("region", { name: part })).getByRole("list", { name: label }))
      .getAllByRole("listitem")
      .map(textOf);

  it("the port part names the file its port came from, and each other part its own", async () => {
    await toSettings();
    expect(chips("Port", "What decided the port")).toEqual([
      "index.js: port 3000: the app's own listen call",
    ]);
    expect(chips("Build and start", "What decided the build and start")).toEqual([
      "package.json: package manager npm",
    ]);
    expect(chips("Variables", "What named the variables")).toEqual([
      ".env.example: variable names: 3",
    ]);
    expect(chips("Database", "What asked for the database")).toEqual([
      "package.json: database postgres: the dependency pg",
    ]);
    // The kind, and a file the reading skipped, stay under Detected; no chip is shown twice.
    expect(chips("Detected", "What decided it")).toEqual([
      "package.json: kind app: a node manifest",
      ".nvmrc: skipped: larger than 262144 bytes",
    ]);
  });

  it("a builder changed on Detected is the plan's builder and Copy as CLI's, and its port follows", async () => {
    await toSettings();
    const part = screen.getByRole("region", { name: "Detected" });
    const change = within(part).getByRole("button", { name: "Change how it is built" });
    expect(change.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(change);
    expect(change.getAttribute("aria-expanded")).toBe("true");
    const how = within(part).getByLabelText("How it is built") as HTMLSelectElement;
    // The builders the detection lists, the one its rules decided said so: no Dockerfile here.
    expect([...how.options].map((o) => [o.value, o.text])).toEqual([
      ["detect", "Detected from its language (detected)"],
      ["static", "As a static site"],
    ]);
    fireEvent.change(how, { target: { value: "static" } });
    // The detection's builder until the plan reads it again.
    expect(textOf(part)).toContain("built by detect");
    expect(textOf(part)).not.toContain("built by static");
    expect(textOf(screen.getByText(/^ever-one deploy/))).toContain("--builder static");
    // The plan detects again with it: the flow then holds a static site on the static server's port.
    routes.set(
      FLOW,
      flowView(
        detected({ kind: "static", builder: "static", detected_builder: "detect", port: 8080 }),
        { builder: "static" },
      ),
    );
    typeSecret();
    await toReview();
    expect(plans()[0]?.body).toMatchObject({ builder: "static" });
    fireEvent.click(screen.getByRole("button", { name: "Change settings" }));
    expect(
      ((await screen.findByLabelText("The port the app listens on")) as HTMLInputElement).value,
    ).toBe("8080");
    expect((screen.getByLabelText("How it is built") as HTMLSelectElement).value).toBe("static");
    expect(textOf(screen.getByRole("region", { name: "Detected" }))).toContain("built by static");
    expect(textOf(screen.getByText(/^ever-one deploy/))).toContain("--builder static");
  });

  it("a builder asked that the directory refuses shows, not offered, and the detected one can be picked back", async () => {
    await toSettings();
    let part = screen.getByRole("region", { name: "Detected" });
    fireEvent.click(within(part).getByRole("button", { name: "Change how it is built" }));
    fireEvent.change(within(part).getByLabelText("How it is built"), {
      target: { value: "static" },
    });
    // The plan reads the flow again with `static`, which the directory refuses there (a commit
    // since, say): the detection is the rules' own, offered alone.
    routes.set(
      FLOW,
      flowView(detected({ builder: "detect", builders: ["detect"] }), { builder: "static" }),
    );
    typeSecret();
    await toReview();
    fireEvent.click(screen.getByRole("button", { name: "Change settings" }));
    await screen.findByRole("heading", { name: "Variables" });
    // Offered alone, yet "Change" shows: the one asked shows, not offered, and the detected one
    // can be picked back.
    part = screen.getByRole("region", { name: "Detected" });
    within(part).getByRole("button", { name: "Change how it is built" });
    const how = within(part).getByLabelText("How it is built") as HTMLSelectElement;
    expect([...how.options].map((o) => [o.value, o.text, o.disabled])).toEqual([
      ["static", "As a static site (not offered here)", true],
      ["detect", "Detected from its language (detected)", false],
    ]);
    expect(how.value).toBe("static");
    fireEvent.change(how, { target: { value: "detect" } });
    typeSecret();
    await toReview();
    expect(plans()).toHaveLength(2);
    expect(plans()[1]?.body).toMatchObject({ builder: "detect" });
  });

  it("an image, a stack and an unknown layout offer no other builder", async () => {
    for (const over of [
      {
        kind: "image",
        builder: "image",
        builders: [],
        source: { image: "registry.example.com/a:1" },
      },
      { kind: "stack", builder: "stack", builders: [] },
      { builders: undefined },
    ]) {
      routes.set(DETECT, detected(over));
      await toSettings();
      const part = screen.getByRole("region", { name: "Detected" });
      expect(within(part).queryByRole("button", { name: "Change how it is built" })).toBeNull();
      cleanup();
    }
  });

  it("a flow recorded before the detection said each file's part shows its files under Detected", async () => {
    routes.set(
      DETECT,
      detected({ evidence: [{ file: "package.json", decided: "node, express" }] }),
    );
    await toSettings();
    expect(chips("Detected", "What decided it")).toEqual(["package.json: node, express"]);
    const port = screen.getByRole("region", { name: "Port" });
    expect(within(port).queryByRole("list", { name: "What decided the port" })).toBeNull();
  });
});

describe("your repositories, the host searched, and a search retried", () => {
  const SHOP = {
    repository: "fake:acme/shop",
    owner: "acme",
    name: "shop",
    default_branch: "main",
  };
  const connections = () =>
    routes.set(CONNECTIONS, [
      { id: "con_1", host: "fake", kind: "token", label: "acme", status: "ok" },
      // A public-only connection reads no repository of its own: it is not listed.
      { id: "con_pub", host: "fake", kind: "none", label: "public", status: "ok" },
    ]);
  const called = (prefix: string) =>
    calls.filter((c) => c.path.startsWith(prefix)).map((c) => c.path);

  it("without a Git connection that reads repositories there is no 'Your repositories'", async () => {
    routes.set(CONNECTIONS, [
      { id: "con_pub", host: "fake", kind: "none", label: "public", status: "ok" },
    ]);
    show();
    await screen.findByLabelText("Repository address or name");
    await waitFor(() =>
      expect(called("/v1/sources/connections")).toEqual(["/v1/sources/connections"]),
    );
    expect(screen.queryByRole("tab", { name: "Your repositories" })).toBeNull();
  });

  it("a private repository of a connection is detected through it, and push to deploy is on", async () => {
    connections();
    routes.set(REPOS, [
      { owner: "acme", name: "private-shop", default_branch: "main", private: true },
      { owner: "acme", name: "docs", default_branch: "trunk", private: false },
    ]);
    routes.set(
      DETECT,
      detected({
        source: {
          host: "fake",
          repo: "acme/private-shop",
          connection: "con_1",
          visibility: "private",
          default_branch: "main",
          ref: "main",
          ref_kind: "branch",
          commit: "c1".repeat(20),
        },
      }),
    );
    show();
    fireEvent.click(await screen.findByRole("tab", { name: "Your repositories" }));
    const table = await screen.findByRole("table", { name: "Your repositories" });
    const rows = within(table).getAllByRole("row").slice(1).map(textOf);
    expect(rows[0]).toContain("acme/private-shop");
    expect(rows[0]).toContain("private");
    expect(rows[1]).toContain("public");
    // One connection reads repositories: nothing to pick.
    expect(screen.queryByLabelText("Connection")).toBeNull();
    fireEvent.click(within(table).getByRole("button", { name: "Deploy acme/private-shop" }));
    await screen.findByRole("heading", { name: "Variables" });
    const detects = calls.filter((c) => c.method === "POST" && c.path === "/v1/deploy-flow/detect");
    expect(detects.map((c) => c.body)).toEqual([
      { repository: "fake:acme/private-shop", surface: "console", connection: "con_1" },
    ]);
    const push = screen.getByRole("checkbox", {
      name: "Deploy every push to the branch",
    }) as HTMLInputElement;
    expect(push.checked).toBe(true);
  });

  it("the filter asks the connection for the repositories named so", async () => {
    connections();
    routes.set(REPOS, []);
    show();
    fireEvent.click(await screen.findByRole("tab", { name: "Your repositories" }));
    onPage(await screen.findByText("This connection reads no repository."));
    fireEvent.input(screen.getByLabelText("Filter by name"), { target: { value: "shop" } });
    await screen.findByText("No repository of this connection matches.");
    expect(called("/v1/sources/connections/con_1/repos")).toEqual([
      "/v1/sources/connections/con_1/repos",
      "/v1/sources/connections/con_1/repos?query=shop",
    ]);
  });

  it("the search's host select lists the hosts that search, and searches the one picked", async () => {
    routes.set(HOSTS, {
      hosts: [
        { id: "fake", label: "Fake Git" },
        { id: "forge", label: "Example Forge" },
      ],
    });
    routes.set(SEARCH, { repositories: [SHOP] });
    show();
    const select = (await screen.findByLabelText("Git host to search")) as HTMLSelectElement;
    expect([...select.options].map((o) => o.textContent)).toEqual(["Fake Git", "Example Forge"]);
    expect(select.value).toBe("fake");
    fireEvent.change(select, { target: { value: "forge" } });
    fireEvent.input(screen.getByLabelText("Repository address or name"), {
      target: { value: "shop" },
    });
    await screen.findByRole("table", { name: "Public repositories" });
    expect(called("/v1/deploy-flow/search?")).toEqual([
      "/v1/deploy-flow/search?query=shop&host=forge",
    ]);
  });

  it("with one host that searches there is nothing to pick", async () => {
    routes.set(HOSTS, { hosts: [{ id: "fake", label: "Fake Git" }] });
    show();
    await screen.findByLabelText("Repository address or name");
    await waitFor(() => expect(called("/v1/deploy-flow/search/hosts")).toHaveLength(1));
    expect(screen.queryByLabelText("Git host to search")).toBeNull();
  });

  it("the search's results are a table: the repository (owner and name), its default branch and visibility", async () => {
    routes.set(SEARCH, { repositories: [SHOP] });
    show();
    fireEvent.input(await screen.findByLabelText("Repository address or name"), {
      target: { value: "shop" },
    });
    const table = await screen.findByRole("table", { name: "Public repositories" });
    expect(within(table).getAllByRole("columnheader").map(textOf)).toEqual([
      "Repository",
      "Default branch",
      "Visibility",
    ]);
    expect(
      within(within(table).getAllByRole("row")[1] as HTMLElement)
        .getAllByRole("cell")
        .map(textOf),
    ).toEqual(["acme/shop", "main", "public"]);
  });

  it("a failed search is retried from its problem state", async () => {
    let answers = 0;
    routes.set(SEARCH, () => {
      answers += 1;
      return answers === 1
        ? problem(500, "internal_error", "the search broke")
        : { repositories: [SHOP] };
    });
    show();
    fireEvent.input(await screen.findByLabelText("Repository address or name"), {
      target: { value: "shop" },
    });
    fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
    await screen.findByRole("table", { name: "Public repositories" });
    expect(called("/v1/deploy-flow/search?")).toEqual([
      "/v1/deploy-flow/search?query=shop",
      "/v1/deploy-flow/search?query=shop",
    ]);
  });
});
