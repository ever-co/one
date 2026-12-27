import "./test/stub";

import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import ImportPage, { POLL_MS, POLL_READS } from "./pages/import";
import { blocker, importView, planDoc } from "./test/fixtures";
import {
  Answer,
  calls,
  callsTo,
  connect,
  drop,
  forgetStreams,
  live,
  problem,
  routes,
  signedIn,
} from "./test/stub";

/** A test that ticks the poll to its bound: 120 reads take more than vitest's 5 s when loaded. */
const TICKS_TIMEOUT = 60_000;

/** How long `opened` waits for the page's stream (the client opens it 50 ms after subscribing). */
const STREAM_OPENS_WITHIN_MS = 3_000;

/**
 * Once the page's stream is open (it opens on a timer the test does not fake), `change` acts on it:
 * `waitFor` cannot wait for it while the intervals are faked, so this waits in real time. A stream
 * that never opens fails the test here. Streams an earlier page opened are forgotten after each
 * test (`forgetStreams`), so the stream acted on is this test's page's own.
 */
async function opened(change: () => number) {
  const until = Date.now() + STREAM_OPENS_WITHIN_MS;
  while (change() === 0) {
    if (Date.now() > until) {
      throw new Error(`the page's stream did not open within ${STREAM_OPENS_WITHIN_MS} ms`);
    }
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

const FILE = '{"name":"web","build":{"command":"npm run build"}}';
const fileImport = (over: Record<string, unknown> = {}) =>
  importView({
    id: "aim_f",
    source_kind: "project_file",
    file_name: "project.json",
    connection: null,
    plan: planDoc({
      source: { kind: "project_file", file_name: "project.json" },
      variables: [],
    }),
    ...over,
  });

function show(url: string) {
  const history = createMemoryHistory();
  history.set({ value: url });
  render(() => (
    <MemoryRouter history={history}>
      <Route path="/accounts/imports/new" component={ImportPage} />
      <Route path="/accounts/imports/:id" component={ImportPage} />
      <Route path="/accounts" component={() => <p>The accounts list</p>} />
    </MemoryRouter>
  ));
  return history;
}

/** Plans `FILE` from `/accounts/imports/new`, which then opens the import. */
async function planTheFile() {
  const plan = await screen.findByRole("button", { name: "Plan the import" });
  fireEvent.input(screen.getByLabelText("File name"), { target: { value: "project.json" } });
  fireEvent.input(screen.getByLabelText("Or paste it"), { target: { value: FILE } });
  fireEvent.click(plan);
}

const planned = (id: string) =>
  new Answer(201, { ...planDoc({ variables: [] }), import: id, state: "planned" });

/** The same member in another team. */
function inAnotherTeam(permissions: string[]) {
  const me = signedIn(permissions);
  return { ...me, workspace: { ...me.workspace, id: "ws_2", name: "Other", slug: "other" } };
}

beforeEach(async () => {
  routes.set("GET /v1/auth/me", signedIn(["accounts:read", "accounts:import"]));
  await refreshSession();
});

afterEach(() => {
  cleanup();
  forgetStreams();
  calls.length = 0;
  for (const key of [...routes.keys()]) if (key !== "GET /v1/auth/me") routes.delete(key);
});

describe("importing a project file", () => {
  it("plans the pasted file, opens the import, and sends the file again with the apply", async () => {
    routes.set(
      "POST /v1/accounts/imports",
      new Answer(201, { ...planDoc({ variables: [] }), import: "aim_f", state: "planned" }),
    );
    routes.set("GET /v1/accounts/imports/aim_f", fileImport());
    routes.set(
      "POST /v1/accounts/imports/aim_f/apply",
      new Answer(202, { import: "aim_f", state: "applying", flow: "dfl_f" }),
    );
    const history = show("/accounts/imports/new");
    const plan = (await screen.findByRole("button", {
      name: "Plan the import",
    })) as HTMLButtonElement;
    expect(plan.disabled).toBe(true);
    fireEvent.input(screen.getByLabelText("File name"), { target: { value: "project.json" } });
    fireEvent.input(screen.getByLabelText("Or paste it"), { target: { value: FILE } });
    fireEvent.click(plan);
    await waitFor(() => expect(history.get()).toBe("/accounts/imports/aim_f"));
    const planned = callsTo("POST", "/v1/accounts/imports")[0]?.body as
      | { file: { name: string; content_base64: string } }
      | undefined;
    const file = planned?.file;
    if (!file) throw new Error("no file was planned");
    expect(file.name).toBe("project.json");
    expect(atob(file.content_base64)).toBe(FILE);
    const go = (await screen.findByRole("button", {
      name: "Import and deploy",
    })) as HTMLButtonElement;
    expect(go.disabled).toBe(false);
    fireEvent.click(go);
    await screen.findByRole("link", { name: "Follow the deployment" });
    const apply = callsTo("POST", "/v1/accounts/imports/aim_f/apply")[0]?.body as
      | { file: unknown }
      | undefined;
    expect(apply?.file).toEqual(file);
  });

  it("a refused plan gives the keyboard back to its button", async () => {
    routes.set(
      "POST /v1/accounts/imports",
      problem(422, "invalid", "the source cannot be imported: the project has no repository"),
    );
    show("/accounts/imports/new");
    const plan = await screen.findByRole("button", { name: "Plan the import" });
    fireEvent.input(screen.getByLabelText("File name"), { target: { value: "project.json" } });
    fireEvent.input(screen.getByLabelText("Or paste it"), { target: { value: FILE } });
    fireEvent.click(plan);
    expect(await screen.findByText(/the project has no repository/)).toBeTruthy();
    // The button was disabled while it waited; the focus comes back to it.
    await waitFor(() => expect(document.activeElement).toBe(plan));
  });

  it("refuses the form to a member who may not import, with a way back (as ?connect=1 is refused)", async () => {
    routes.set("GET /v1/auth/me", signedIn(["accounts:read"]));
    await refreshSession();
    show("/accounts/imports/new");
    expect(
      await screen.findByRole("heading", { level: 1, name: "You don't have access" }),
    ).toBeTruthy();
    expect(screen.getByText(/can't import a project file/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Plan the import" })).toBeNull();
    expect(screen.queryByLabelText("Or paste it")).toBeNull();
    const back = screen.getByRole("link", { name: "Back to connected accounts" });
    expect(back.getAttribute("href")).toBe("/accounts");
    expect(callsTo("POST", "/v1/accounts/imports")).toHaveLength(0);
  });

  it("after a reload asks for the file again before it can apply", async () => {
    routes.set("GET /v1/accounts/imports/aim_g", fileImport({ id: "aim_g" }));
    show("/accounts/imports/aim_g");
    const go = (await screen.findByRole("button", {
      name: "Import and deploy",
    })) as HTMLButtonElement;
    expect(go.disabled).toBe(true);
    expect(screen.getByText(/Give the project file again/)).toBeTruthy();
    expect(screen.getByText(/this tab no longer has it/)).toBeTruthy();
  });

  it("keeps the file only while its page is open: back on it later, it is asked again", async () => {
    routes.set("POST /v1/accounts/imports", planned("aim_f"));
    routes.set("GET /v1/accounts/imports/aim_f", fileImport());
    const history = show("/accounts/imports/new");
    await planTheFile();
    await waitFor(() => expect(history.get()).toBe("/accounts/imports/aim_f"));
    // Control: on the page the file was given for, it is held, so the apply can go.
    const go = (await screen.findByRole("button", {
      name: "Import and deploy",
    })) as HTMLButtonElement;
    expect(go.disabled).toBe(false);
    history.set({ value: "/accounts" });
    expect(await screen.findByText("The accounts list")).toBeTruthy();
    history.set({ value: "/accounts/imports/aim_f" });
    expect(await screen.findByText(/this tab no longer has it/)).toBeTruthy();
    expect(
      (screen.getByRole("button", { name: "Import and deploy" }) as HTMLButtonElement).disabled,
    ).toBe(true);
  });

  it("drops the file when the team is switched", async () => {
    routes.set("POST /v1/accounts/imports", planned("aim_f"));
    routes.set("GET /v1/accounts/imports/aim_f", fileImport());
    const history = show("/accounts/imports/new");
    await planTheFile();
    await waitFor(() => expect(history.get()).toBe("/accounts/imports/aim_f"));
    await screen.findByRole("button", { name: "Import and deploy" });
    expect(screen.queryByText(/this tab no longer has it/)).toBeNull();
    routes.set("GET /v1/auth/me", inAnotherTeam(["accounts:read", "accounts:import"]));
    await refreshSession();
    expect(await screen.findByText(/this tab no longer has it/)).toBeTruthy();
  });

  it("a plan answered after the person left leaves them where they went, and holds no file", async () => {
    let answer: (value: unknown) => void = () => {};
    routes.set("POST /v1/accounts/imports", () => new Promise((resolve) => (answer = resolve)));
    routes.set("GET /v1/accounts/imports/aim_f", fileImport());
    const history = show("/accounts/imports/new");
    await planTheFile();
    await waitFor(() => expect(callsTo("POST", "/v1/accounts/imports")).toHaveLength(1));
    history.set({ value: "/accounts" });
    expect(await screen.findByText("The accounts list")).toBeTruthy();
    answer(planned("aim_f"));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(history.get()).toBe("/accounts");
    expect(screen.getByText("The accounts list")).toBeTruthy();
    // The import is there to open, and asks for its file.
    history.set({ value: "/accounts/imports/aim_f" });
    expect(await screen.findByText(/this tab no longer has it/)).toBeTruthy();
  });
});

describe("an import's page", () => {
  it("shows an applying import's state and its deployment, without an apply", async () => {
    routes.set("GET /v1/accounts/imports/aim_1", importView({ state: "applying", flow: "dfl_1" }));
    show("/accounts/imports/aim_1");
    const follow = await screen.findByRole("link", { name: "Follow the deployment" });
    expect(follow.getAttribute("href")).toBe("/deploy/flows/dfl_1");
    expect(screen.queryByRole("button", { name: "Import and deploy" })).toBeNull();
    expect(screen.getAllByText("Importing").length).toBeGreaterThan(0);
  });

  it("keeps the keyboard's place: on the button after a refused apply, then on the deployment", async () => {
    let tries = 0;
    routes.set("GET /v1/accounts/imports/aim_1", importView({ plan: planDoc({ variables: [] }) }));
    routes.set("POST /v1/accounts/imports/aim_1/apply", () => {
      tries += 1;
      return tries === 1
        ? problem(503, "deploy_unavailable", "the deploy flow is not reachable")
        : new Answer(202, { import: "aim_1", state: "applying", flow: "dfl_1" });
    });
    show("/accounts/imports/aim_1");
    const go = await screen.findByRole("button", { name: "Import and deploy" });
    fireEvent.click(go);
    expect(await screen.findByText(/the deploy flow is not reachable/)).toBeTruthy();
    // The button was disabled while it waited; the focus comes back to it.
    await waitFor(() => expect(document.activeElement).toBe(go));
    fireEvent.click(go);
    const follow = await screen.findByRole("link", { name: "Follow the deployment" });
    await waitFor(() => expect(document.activeElement).toBe(follow));
  });

  it("a blocked apply puts the focus on why, its button disabled", async () => {
    routes.set("GET /v1/accounts/imports/aim_1", importView({ plan: planDoc({ variables: [] }) }));
    routes.set("POST /v1/accounts/imports/aim_1/apply", () => {
      // The plan read again lists the blocker.
      routes.set(
        "GET /v1/accounts/imports/aim_1",
        importView({ plan: planDoc({ variables: [], findings: [blocker], blocked: true }) }),
      );
      return problem(409, "plan_blocked", "a blocker is listed");
    });
    show("/accounts/imports/aim_1");
    const go = (await screen.findByRole("button", {
      name: "Import and deploy",
    })) as HTMLButtonElement;
    fireEvent.click(go);
    const why = await screen.findByText(/Not applied: a blocker is listed/);
    await waitFor(() => expect(go.disabled).toBe(true));
    expect(why.closest("[data-import-problem]")).toBe(document.activeElement);
  });

  it("shows a member who may not import the plan read-only: no apply, no value fields, and who may import", async () => {
    routes.set("GET /v1/accounts/imports/aim_1", importView());
    routes.set("GET /v1/auth/me", signedIn(["accounts:read"]));
    await refreshSession();
    show("/accounts/imports/aim_1");
    // The plan is there to read, its variables and what each needs among it.
    const variables = await screen.findByRole("region", { name: "Variables" });
    expect(within(variables).getByText("DATABASE_URL")).toBeTruthy();
    expect(screen.getByRole("region", { name: "What One will create" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Import and deploy" })).toBeNull();
    expect(screen.queryAllByRole("button", { name: /^Generate/ })).toHaveLength(0);
    expect(document.querySelectorAll("input, textarea")).toHaveLength(0);
    expect(screen.getByText(/accounts:import/)).toBeTruthy();
    cleanup();
    // Control: who may import sees the apply and a value field per variable, as before.
    routes.set("GET /v1/auth/me", signedIn(["accounts:read", "accounts:import"]));
    await refreshSession();
    show("/accounts/imports/aim_1");
    expect(await screen.findByRole("button", { name: "Import and deploy" })).toBeTruthy();
    expect(screen.getByLabelText(/^DATABASE_URL/)).toBeTruthy();
    expect(screen.queryByText(/accounts:import/)).toBeNull();
  });

  it("asks a member who may not import for no project file either", async () => {
    routes.set("GET /v1/accounts/imports/aim_g", fileImport({ id: "aim_g" }));
    routes.set("GET /v1/auth/me", signedIn(["accounts:read"]));
    await refreshSession();
    show("/accounts/imports/aim_g");
    expect(await screen.findByText(/accounts:import/)).toBeTruthy();
    expect(screen.queryByText(/Give the project file again/)).toBeNull();
    expect(screen.queryByRole("region", { name: "The project file" })).toBeNull();
    expect(document.querySelectorAll("input, textarea")).toHaveLength(0);
  });

  it("an apply that stopped part way says who finishes it, and with which command", async () => {
    routes.set("GET /v1/accounts/imports/aim_1", importView({ state: "applying", flow: null }));
    show("/accounts/imports/aim_1");
    const line = await screen.findByText(/Whoever applied it finishes it/);
    expect(line.closest("[data-import-result]")).toBeTruthy();
    expect(within(line).getByText("ever-one import project aim_1")).toBeTruthy();
    // Nothing the console cannot do: no key to send again.
    expect(screen.queryByText(/same key/)).toBeNull();
  });

  it("follows the import after its apply: a later read's state wins, and the poll stops", async () => {
    // Only the interval is faked: the stream stub never opens, so the page polls while it applies.
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    try {
      const plan = planDoc({ variables: [] });
      routes.set("GET /v1/accounts/imports/aim_1", importView({ plan }));
      routes.set("POST /v1/accounts/imports/aim_1/apply", () => {
        routes.set(
          "GET /v1/accounts/imports/aim_1",
          importView({ state: "applying", flow: "dfl_1", plan }),
        );
        return new Answer(202, { import: "aim_1", state: "applying", flow: "dfl_1" });
      });
      show("/accounts/imports/aim_1");
      fireEvent.click(await screen.findByRole("button", { name: "Import and deploy" }));
      await screen.findByRole("link", { name: "Follow the deployment" });
      // The page reads the import once applied.
      await waitFor(() => expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(2));
      expect(screen.getAllByText("Importing").length).toBeGreaterThan(0);
      // The deploy flow ends: the next read says so.
      routes.set(
        "GET /v1/accounts/imports/aim_1",
        importView({ state: "applied", flow: "dfl_1", plan }),
      );
      vi.advanceTimersByTime(POLL_MS);
      await waitFor(() => expect(screen.getAllByText("Imported").length).toBeGreaterThan(0));
      expect(screen.queryByText("Importing")).toBeNull();
      expect(screen.getByRole("link", { name: "Follow the deployment" })).toBeTruthy();
      // Settled: the poll stops.
      const reads = callsTo("GET", "/v1/accounts/imports/aim_1").length;
      vi.advanceTimersByTime(POLL_MS * 3);
      expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(reads);
    } finally {
      vi.useRealTimers();
    }
  });

  it("forgets the typed values once a read says another member applied it", async () => {
    routes.set("GET /v1/accounts/imports/aim_1", importView());
    show("/accounts/imports/aim_1");
    const value = (await screen.findByLabelText(/^DATABASE_URL/)) as HTMLInputElement;
    fireEvent.input(value, { target: { value: "postgres://x" } });
    expect(value.value).toBe("postgres://x");
    // Someone else applied it: the live read says so.
    routes.set("GET /v1/accounts/imports/aim_1", importView({ state: "applying", flow: "dfl_9" }));
    await waitFor(() => expect(live("accounts:ws_1")).toBeGreaterThan(0));
    expect(await screen.findByRole("link", { name: "Follow the deployment" })).toBeTruthy();
    const after = screen.getByLabelText(/^DATABASE_URL/) as HTMLInputElement;
    expect(after.disabled).toBe(true);
    expect(after.value).toBe("");
  });

  it("an apply refused as the import is taken reads it again and keeps no value", async () => {
    routes.set("GET /v1/accounts/imports/aim_1", importView());
    routes.set("POST /v1/accounts/imports/aim_1/apply", () => {
      // Another member's apply took it first.
      routes.set(
        "GET /v1/accounts/imports/aim_1",
        importView({ state: "applying", flow: "dfl_9" }),
      );
      return problem(409, "import_state", "the import is applying");
    });
    show("/accounts/imports/aim_1");
    fireEvent.input(await screen.findByLabelText(/^DATABASE_URL/), {
      target: { value: "postgres://x" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Import and deploy" }));
    expect(await screen.findByText(/the import is applying/)).toBeTruthy();
    await waitFor(() => expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(2));
    expect(await screen.findByRole("link", { name: "Follow the deployment" })).toBeTruthy();
    expect((screen.getByLabelText(/^DATABASE_URL/) as HTMLInputElement).value).toBe("");
  });

  it("never says the apply stopped part way while this page's own apply is on its way", async () => {
    const plan = planDoc({ variables: [] });
    routes.set("GET /v1/accounts/imports/aim_1", importView({ plan }));
    let answer: (value: unknown) => void = () => {};
    routes.set("POST /v1/accounts/imports/aim_1/apply", () => {
      // The server takes the import before it makes the deployment: read meanwhile, it is
      // applying without a flow.
      routes.set(
        "GET /v1/accounts/imports/aim_1",
        importView({ state: "applying", flow: null, plan }),
      );
      return new Promise((resolve) => (answer = resolve));
    });
    show("/accounts/imports/aim_1");
    fireEvent.click(await screen.findByRole("button", { name: "Import and deploy" }));
    await waitFor(() =>
      expect(callsTo("POST", "/v1/accounts/imports/aim_1/apply")).toHaveLength(1),
    );
    await waitFor(() => expect(live("accounts:ws_1")).toBeGreaterThan(0));
    await waitFor(() => expect(screen.getAllByText("Importing").length).toBeGreaterThan(0));
    expect(screen.queryByText(/Whoever applied it finishes it/)).toBeNull();
    routes.set(
      "GET /v1/accounts/imports/aim_1",
      importView({ state: "applying", flow: "dfl_1", plan }),
    );
    answer(new Answer(202, { import: "aim_1", state: "applying", flow: "dfl_1" }));
    expect(await screen.findByRole("link", { name: "Follow the deployment" })).toBeTruthy();
    expect(screen.queryByText(/Whoever applied it finishes it/)).toBeNull();
  });

  it(
    "with the stream down, reads a stopped apply for a while, then offers to read it again",
    async () => {
      vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
      try {
        routes.set("GET /v1/accounts/imports/aim_1", importView({ state: "applying", flow: null }));
        show("/accounts/imports/aim_1");
        expect(await screen.findByText(/Whoever applied it finishes it/)).toBeTruthy();
        await waitFor(() => expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1));
        // One tick at a time, each read sent before the next tick (as time passes in a browser).
        const tick = async (n: number) => {
          for (let i = 0; i < n; i += 1) await vi.advanceTimersByTimeAsync(POLL_MS);
        };
        await tick(POLL_READS);
        await waitFor(() =>
          expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1 + POLL_READS),
        );
        // Bounded: no read after the last, and a way to read it again.
        await tick(3);
        const again = await screen.findByRole("button", { name: "Read it again" });
        expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1 + POLL_READS);
        fireEvent.click(again);
        await waitFor(() =>
          expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(2 + POLL_READS),
        );
        // It follows the import again.
        await tick(1);
        await waitFor(() =>
          expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(3 + POLL_READS),
        );
      } finally {
        vi.useRealTimers();
      }
    },
    TICKS_TIMEOUT,
  );

  it("with the stream down, follows a failed import, which a retried flow can still apply", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    try {
      routes.set("GET /v1/accounts/imports/aim_1", importView({ state: "failed", flow: "dfl_1" }));
      show("/accounts/imports/aim_1");
      expect(await screen.findAllByText("Failed")).toBeTruthy();
      await waitFor(() => expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1));
      // The flow is retried and succeeds.
      routes.set("GET /v1/accounts/imports/aim_1", importView({ state: "applied", flow: "dfl_1" }));
      vi.advanceTimersByTime(POLL_MS);
      await waitFor(() => expect(screen.getAllByText("Imported").length).toBeGreaterThan(0));
      // Applied is the end: the poll stops.
      const reads = callsTo("GET", "/v1/accounts/imports/aim_1").length;
      vi.advanceTimersByTime(POLL_MS * 3);
      expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(reads);
    } finally {
      vi.useRealTimers();
    }
  });

  it(
    "with the stream down and failing again as it is tried, still stops after its reads in one state",
    async () => {
      vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
      try {
        routes.set("GET /v1/accounts/imports/aim_1", importView({ state: "applying", flow: null }));
        show("/accounts/imports/aim_1");
        expect(await screen.findByText(/Whoever applied it finishes it/)).toBeTruthy();
        await waitFor(() => expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1));
        const tick = async (n: number) => {
          for (let i = 0; i < n; i += 1) await vi.advanceTimersByTimeAsync(POLL_MS);
        };
        await tick(POLL_READS / 2);
        // The stream, tried again, fails again: from connecting to offline, down all along. The
        // reads in this state go on counting.
        await waitFor(() => expect(drop()).toBeGreaterThan(0));
        await tick(POLL_READS / 2);
        await waitFor(() =>
          expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1 + POLL_READS),
        );
        await tick(3);
        expect(await screen.findByRole("button", { name: "Read it again" })).toBeTruthy();
        expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1 + POLL_READS);
      } finally {
        vi.useRealTimers();
      }
    },
    TICKS_TIMEOUT,
  );

  it(
    "with the stream coming and going faster than its reads, reads while it is down, and still stops",
    async () => {
      vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
      try {
        routes.set("GET /v1/accounts/imports/aim_1", importView({ state: "applying", flow: null }));
        show("/accounts/imports/aim_1");
        expect(await screen.findByText(/Whoever applied it finishes it/)).toBeTruthy();
        await waitFor(() => expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1));
        await opened(drop);
        // Up for a moment between two ticks, down again at each: every tick reads.
        const flap = async () => {
          await vi.advanceTimersByTimeAsync(POLL_MS - 1000);
          connect();
          await vi.advanceTimersByTimeAsync(500);
          drop();
          await vi.advanceTimersByTimeAsync(500);
        };
        for (let i = 0; i < POLL_READS; i += 1) await flap();
        await waitFor(() =>
          expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1 + POLL_READS),
        );
        // Bounded all the same: no read after the last, and a way to read it again.
        for (let i = 0; i < 3; i += 1) await flap();
        expect(await screen.findByRole("button", { name: "Read it again" })).toBeTruthy();
        expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1 + POLL_READS);
      } finally {
        vi.useRealTimers();
      }
    },
    TICKS_TIMEOUT,
  );

  it("control: with the stream live at a tick, the tick reads nothing", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    try {
      routes.set("GET /v1/accounts/imports/aim_1", importView({ state: "applying", flow: null }));
      show("/accounts/imports/aim_1");
      expect(await screen.findByText(/Whoever applied it finishes it/)).toBeTruthy();
      await waitFor(() => expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1));
      await opened(connect);
      await vi.advanceTimersByTimeAsync(POLL_MS * 3);
      expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1);
      // Down again: the next tick reads.
      drop();
      await vi.advanceTimersByTimeAsync(POLL_MS);
      await waitFor(() => expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(2));
    } finally {
      vi.useRealTimers();
    }
  });

  it("control: the stream a page before it left open is not taken for this page's own", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    try {
      routes.set("GET /v1/accounts/imports/aim_1", importView({ state: "applying", flow: null }));
      show("/accounts/imports/aim_1");
      expect(await screen.findByText(/Whoever applied it finishes it/)).toBeTruthy();
      await opened(connect);
      // The page goes and another comes at once, as between two tests: until the client re-opens
      // its stream, 50 ms on, the stream open is the first page's.
      cleanup();
      forgetStreams();
      calls.length = 0;
      show("/accounts/imports/aim_1");
      await opened(connect);
      // Past the re-open, this page's stream is still live: its ticks read nothing.
      await new Promise((resolve) => setTimeout(resolve, 300));
      await waitFor(() => expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1));
      await vi.advanceTimersByTimeAsync(POLL_MS * 3);
      expect(callsTo("GET", "/v1/accounts/imports/aim_1")).toHaveLength(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("an import that is not the team's is not found", async () => {
    routes.set("GET /v1/accounts/imports/aim_x", problem(404, "not_found", "no such import"));
    show("/accounts/imports/aim_x");
    expect(await screen.findByText("No such import")).toBeTruthy();
  });
});
