import "./test/stub";

import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import FollowPage from "./pages/follow";
import {
  canceled,
  canceledDuringDeploy,
  deployed,
  diagnosed,
  failedInDeploy,
  flowOf,
  nothingDeployed,
  settledUndo,
  step,
  undone,
  undoneAll,
  undoneNone,
} from "./test/flows";
import {
  Answer,
  calls,
  closeStream,
  listening,
  live,
  openStream,
  problem,
  routes,
  signedIn,
  UNREACHABLE,
} from "./test/stub";

const GET = "GET /v1/deploy-flow/flows/dfl_1";
const POST = "POST /v1/deploy-flow/flows";
/** The workspace's topic: an event on it makes the page read the flow again. */
const TOPIC = "deploy-flow:ws_1";

function show(path = "/deploy/flows/dfl_1") {
  const history = createMemoryHistory();
  history.set({ value: path });
  const shown = render(() => (
    <MemoryRouter history={history}>
      <Route path="/deploy/flows/:id" component={FollowPage} />
      <Route path="*" component={() => <p>elsewhere</p>} />
    </MemoryRouter>
  ));
  return { ...shown, history };
}

const stateOf = (seq: number) =>
  document.querySelector(`[data-step="${seq}"]`)?.getAttribute("data-state") ?? null;
const reads = () =>
  calls.filter((c) => c.method === "GET" && c.path === "/v1/deploy-flow/flows/dfl_1");
/** Only the timers: promises and the fetch stub run as they do. */
const FAKE: Parameters<typeof vi.useFakeTimers>[0] = {
  toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval"],
};

/** One event on the topic, once the page's stream listens (it opens 50 ms after the page subscribes). */
async function event() {
  await waitFor(() => expect(listening()).toBeGreaterThan(0));
  expect(live(TOPIC)).toBeGreaterThan(0);
}

async function as(permissions: string[], account = "acc_1") {
  routes.set("GET /v1/auth/me", signedIn(permissions, account));
  await refreshSession();
}

beforeAll(async () => {
  await as(["deploy-flow:read", "deploy-flow:create"]);
});

beforeEach(() => {
  calls.length = 0;
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  routes.delete(GET);
  routes.delete(POST);
  routes.delete("GET /v1/deploy-flow/flows/dfl_2");
});

describe("the steps follow the topic, and the poll when the stream is down", () => {
  it("shows a step change within 2 s of an event on the topic, and reads nothing more while live", async () => {
    vi.useFakeTimers(FAKE);
    let deploy = "running";
    routes.set(GET, () =>
      flowOf({
        steps: [step(1, "create_project", "shop", "done"), step(2, "deploy", "shop", deploy)],
      }),
    );
    show();
    await vi.advanceTimersByTimeAsync(100);
    expect(openStream()).toBeGreaterThan(0);
    await vi.advanceTimersByTimeAsync(10);
    expect(stateOf(2)).toBe("running");
    const before = reads().length;
    deploy = "done";
    // Control: live, and no event: past the poll's 5 s nothing is read again.
    await vi.advanceTimersByTimeAsync(6_000);
    expect(stateOf(2)).toBe("running");
    expect(reads().length).toBe(before);
    expect(live(TOPIC)).toBeGreaterThan(0);
    await vi.advanceTimersByTimeAsync(2_000);
    expect(stateOf(2)).toBe("done");
    expect(reads().length).toBe(before + 1);
  });

  it("with the stream closed, the 5 s poll shows the change, and not before", async () => {
    vi.useFakeTimers(FAKE);
    let deploy = "running";
    routes.set(GET, () =>
      flowOf({
        steps: [step(1, "create_project", "shop", "done"), step(2, "deploy", "shop", deploy)],
      }),
    );
    show();
    await vi.advanceTimersByTimeAsync(100);
    closeStream();
    expect(stateOf(2)).toBe("running");
    deploy = "done";
    await vi.advanceTimersByTimeAsync(4_800);
    expect(stateOf(2)).toBe("running");
    await vi.advanceTimersByTimeAsync(400);
    expect(stateOf(2)).toBe("done");
  });

  it("stops reading once the flow has ended", async () => {
    vi.useFakeTimers(FAKE);
    routes.set(GET, () => deployed());
    show();
    await vi.advanceTimersByTimeAsync(100);
    closeStream();
    const before = reads().length;
    await vi.advanceTimersByTimeAsync(12_000);
    expect(reads().length).toBe(before);
    // The control: a running flow is read every 5 s.
    cleanup();
    routes.set(GET, () => flowOf());
    show();
    await vi.advanceTimersByTimeAsync(100);
    closeStream();
    const running = reads().length;
    await vi.advanceTimersByTimeAsync(10_100);
    expect(reads().length).toBe(running + 2);
  });

  it("a flow that ends before the stream opens is seen to end once the stream is live", async () => {
    vi.useFakeTimers(FAKE);
    routes.set(GET, () => flowOf());
    show();
    await vi.advanceTimersByTimeAsync(10);
    expect(stateOf(3)).toBe("running");
    // It ends before the page's stream opens: a stream that opens replays nothing.
    routes.set(GET, () => deployed());
    const before = reads().length;
    await vi.advanceTimersByTimeAsync(100);
    expect(openStream()).toBeGreaterThan(0);
    await vi.advanceTimersByTimeAsync(10);
    await screen.findByRole("heading", { name: "Deployed" });
    expect(reads().length).toBe(before + 1);
    // Ended: read no more, live or not.
    await vi.advanceTimersByTimeAsync(12_000);
    expect(reads().length).toBe(before + 1);
  });

  it("stops polling once reading the flow is refused", async () => {
    vi.useFakeTimers(FAKE);
    let refuse = false;
    routes.set(GET, () =>
      refuse ? problem(403, "forbidden", "missing permission deploy-flow:read") : flowOf(),
    );
    show();
    await vi.advanceTimersByTimeAsync(100);
    closeStream();
    refuse = true;
    await vi.advanceTimersByTimeAsync(5_100);
    await screen.findByText(/You no longer have the permission deploy-flow:read/);
    const refused = reads().length;
    await vi.advanceTimersByTimeAsync(15_000);
    expect(reads().length).toBe(refused);
  });

  // The stream turning live reads the flow once, except where there is nothing to see: the flow
  // ended, it was never read, or reading it was refused.
  it("a flow that ended is not read again when the stream turns live", async () => {
    vi.useFakeTimers(FAKE);
    routes.set(GET, () => deployed());
    show();
    await vi.advanceTimersByTimeAsync(10);
    await screen.findByRole("heading", { name: "Deployed" });
    const before = reads().length;
    await vi.advanceTimersByTimeAsync(100);
    expect(openStream()).toBeGreaterThan(0);
    await vi.advanceTimersByTimeAsync(10);
    expect(reads().length).toBe(before);
  });

  it("a flow never read is not read again when the stream turns live: it has its Try again", async () => {
    vi.useFakeTimers(FAKE);
    routes.set(GET, () => problem(404, "not-found", "no deploy flow dfl_1"));
    show();
    await vi.advanceTimersByTimeAsync(10);
    await screen.findByRole("heading", { name: "No such deploy flow" });
    const before = reads().length;
    await vi.advanceTimersByTimeAsync(100);
    expect(openStream()).toBeGreaterThan(0);
    await vi.advanceTimersByTimeAsync(10);
    expect(reads().length).toBe(before);
  });

  it("a flow whose reading was refused is not read again when the stream turns live", async () => {
    vi.useFakeTimers(FAKE);
    let refuse = false;
    routes.set(GET, () =>
      refuse ? problem(403, "forbidden", "missing permission deploy-flow:read") : flowOf(),
    );
    show();
    await vi.advanceTimersByTimeAsync(100);
    closeStream();
    refuse = true;
    await vi.advanceTimersByTimeAsync(5_100);
    await screen.findByText(/You no longer have the permission deploy-flow:read/);
    const refused = reads().length;
    // Past the stream's longest wait before it reconnects (30 s): it is connecting again.
    await vi.advanceTimersByTimeAsync(31_000);
    expect(reads().length).toBe(refused);
    expect(openStream()).toBeGreaterThan(0);
    await vi.advanceTimersByTimeAsync(10);
    expect(reads().length).toBe(refused);
    // The running flow it last read stays on screen, under the refusal.
    expect(stateOf(3)).toBe("running");
  });

  it("does not poll a flow detected or planned: it waits for someone to confirm it", async () => {
    vi.useFakeTimers(FAKE);
    routes.set(GET, () => flowOf({ status: "planned", steps: [] }));
    show();
    await vi.advanceTimersByTimeAsync(100);
    closeStream();
    const before = reads().length;
    await vi.advanceTimersByTimeAsync(12_000);
    expect(reads().length).toBe(before);
  });
});

describe("how a flow ended", () => {
  it("a deploy: the address as a link, the commit and the project", async () => {
    routes.set(GET, deployed());
    show();
    const card = await screen.findByRole("heading", { name: "Deployed" });
    const link = screen.getByRole("link", { name: /shop\.example\.com/ });
    expect(link.getAttribute("href")).toBe("https://shop.example.com");
    expect(link.getAttribute("rel")).toBe("noreferrer");
    expect(card.closest("[data-ending]")?.textContent).toContain("c2c2c2c2c2c2");
    expect(screen.getByRole("link", { name: "Open project" }).getAttribute("href")).toBe(
      "/projects/shop",
    );
  });

  it("nothing deployed is said, and never as deployed", async () => {
    routes.set(GET, nothingDeployed());
    show();
    await screen.findByRole("heading", { name: "Created, nothing deployed" });
    expect(document.body.textContent).toContain("this installation has no builder yet");
    expect(screen.queryByRole("heading", { name: "Deployed" })).toBeNull();
    expect(screen.queryByRole("link", { name: /https?:/ })).toBeNull();
  });

  it("an address that is not a web address is never a link", async () => {
    const flow = deployed();
    (flow.result as Record<string, unknown>).address = "javascript:alert(1)";
    routes.set(GET, flow);
    show();
    await screen.findByRole("heading", { name: "Deployed" });
    expect(screen.queryByRole("link", { name: /javascript/ })).toBeNull();
    expect(document.body.textContent).toContain("No address yet: the app has no public route.");
  });

  it("a deploy without an address says why once", async () => {
    const flow = deployed();
    Object.assign(flow.result as Record<string, unknown>, {
      address: null,
      address_reason: "edge_unavailable",
    });
    routes.set(GET, flow);
    show();
    const card = (await screen.findByRole("heading", { name: "Deployed" })).closest(
      "[data-ending]",
    ) as HTMLElement;
    expect(card.textContent).toContain(
      "No address yet: the edge that gives an address is not installed here.",
    );
    expect(card.textContent?.match(/address yet/gi)).toHaveLength(1);
  });

  it("a failed deploy: the diagnosis card and its next button", async () => {
    routes.set(GET, diagnosed("fix_variable"));
    show();
    const card = (await screen.findByRole("heading", { name: "The deploy failed" })).closest(
      "[data-ending]",
    ) as HTMLElement;
    expect(card.textContent).toContain("DATABASE_URL is not set");
    expect(card.textContent).toContain("Set DATABASE_URL on the app");
    expect(card.textContent).toContain("a deploy that began is never taken back");
    const next = within(card).getByRole("link", { name: "Set the variable" });
    expect(next.getAttribute("href")).toBe("/projects/shop/variables");
  });

  it("each next goes where it says", async () => {
    for (const [next, name, href] of [
      ["change_port", "Change the port", "/r/res_1/processes"],
      ["increase_memory", "Give it more memory", "/r/res_1/processes"],
    ] as const) {
      routes.set(GET, diagnosed(next));
      show();
      const link = await screen.findByRole("link", { name });
      expect(link.getAttribute("href")).toBe(href);
      cleanup();
    }
    routes.set(GET, diagnosed("ask_operator"));
    show();
    const docs = await screen.findByRole("link", { name: /Who to ask/ });
    expect(docs.getAttribute("href")).toContain("platform/deploy-from-git");
    expect(docs.getAttribute("target")).toBe("_blank");
  });

  it("a diagnosis shows no log lines: the server sends none with it", async () => {
    routes.set(GET, diagnosed("retry", { last_lines: ["error: listen EADDRINUSE"] }));
    show();
    await screen.findByRole("heading", { name: "The deploy failed" });
    expect(document.body.textContent).not.toContain("listen EADDRINUSE");
    expect(screen.queryByText("Last lines")).toBeNull();
  });

  it("retry: a random key per attempt; a refusal reads the flow again and lasts one reading", async () => {
    routes.set(GET, diagnosed("retry"));
    let answer: unknown = problem(403, "forbidden", "missing permission deploy-flow:create");
    routes.set(POST, () => answer);
    show();
    const retry = await screen.findByRole("button", { name: "Retry" });
    const before = reads().length;
    fireEvent.click(retry);
    await screen.findByText(/You can't retry this flow/);
    const first = calls.filter((c) => c.method === "POST");
    expect(first).toHaveLength(1);
    expect(first[0]?.body).toEqual({ flow: "dfl_1" });
    // The refusal read the flow again, and is said with that reading.
    expect(reads().length).toBe(before + 1);
    // The reading after it clears the banner: the flow, as read, is what the page says.
    await event();
    await waitFor(() => expect(screen.queryByText(/You can't retry this flow/)).toBeNull());
    answer = new Answer(202, {
      flow: "dfl_1",
      status: "applying",
      poll: "/v1/deploy-flow/flows/dfl_1",
    });
    routes.set(GET, flowOf());
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByRole("heading", { name: "Steps" });
    await waitFor(() => expect(screen.queryByText("The deploy failed")).toBeNull());
    const keys = calls.filter((c) => c.method === "POST").map((c) => c.headers["idempotency-key"]);
    expect(keys).toHaveLength(2);
    expect(keys[0]).toMatch(/^[0-9a-f-]{36}$/);
    expect(keys[1]).not.toBe(keys[0]);
  });

  it("a retry of a flow no longer failed is refused as a create (400): read again, and said", async () => {
    routes.set(GET, diagnosed("retry"));
    routes.set(POST, () => {
      // It was retried elsewhere meanwhile: it runs again.
      routes.set(GET, flowOf());
      return problem(
        400,
        "invalid_input",
        "`plan_hash` is required: create the plan you confirmed (deploy-flow.plan answers it)",
      );
    });
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
    await screen.findByText("It is not failed any more: the page shows where it is now.");
    expect(screen.getByText("Deploying")).toBeTruthy();
    expect(document.body.textContent).not.toContain("plan_hash");
  });

  it("the flow-state answer: read again, and said from the new reading", async () => {
    routes.set(GET, diagnosed("retry"));
    routes.set(POST, () => {
      routes.set(GET, deployed());
      return problem(409, "flow_state", "the flow is not failed");
    });
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
    await screen.findByText("It is not failed any more: the page shows where it is now.");
    expect(screen.getByRole("heading", { name: "Deployed" })).toBeTruthy();
  });

  it("a refused retry whose reading again fails is said in the page's words, never the server's", async () => {
    for (const refusal of [
      problem(
        400,
        "invalid_input",
        "`plan_hash` is required: create the plan you confirmed (deploy-flow.plan answers it)",
      ),
      problem(409, "flow_state", "the flow is not failed"),
    ]) {
      cleanup();
      routes.set(GET, diagnosed("retry"));
      routes.set(POST, () => {
        routes.set(GET, problem(500, "internal", "the database did not answer"));
        return refusal;
      });
      show();
      fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
      await screen.findByText(
        "The retry was refused: the flow may not be failed any more, and reading it again failed, so this page cannot say where it is. Reload the page to see.",
      );
      expect(document.body.textContent).not.toMatch(/plan_hash|the flow is not failed/);
      // The last reading stays, said to be the last.
      expect(screen.getByRole("heading", { name: "The deploy failed" })).toBeTruthy();
      expect(document.body.textContent).toContain("What is shown is the last reading.");
    }
  });

  it("a retry that needs values again names them, and where to retry with them", async () => {
    routes.set(GET, diagnosed("retry"));
    routes.set(
      POST,
      problem(400, "invalid_input", "a value is needed for: API_TOKEN, SESSION_KEY"),
    );
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
    await screen.findByText(
      /A retry needs values for API_TOKEN, SESSION_KEY again, so nothing was retried/,
    );
    const docs = screen.getByRole("link", { name: /How to retry with values/ });
    expect(docs.getAttribute("href")).toContain("platform/deploy-from-git#retry-with-values");
    expect(docs.getAttribute("target")).toBe("_blank");
  });

  it("an unanswered retry reads the flow again: still failed, or started", async () => {
    routes.set(GET, diagnosed("retry"));
    routes.set(POST, () => UNREACHABLE);
    show();
    const before = reads().length;
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
    await screen.findByText(
      "The retry was not answered, and the flow still reads failed: retry it again.",
    );
    expect(reads().length).toBe(before + 1);
    // It did start: the reading after the next unanswered retry says so.
    routes.set(POST, () => {
      routes.set(GET, flowOf());
      return UNREACHABLE;
    });
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByText("It is not failed any more: the page shows where it is now.");
  });

  it("another flow's page starts from nothing: no banner and no spinning retry from the first", async () => {
    routes.set(GET, diagnosed("retry"));
    routes.set("GET /v1/deploy-flow/flows/dfl_2", { ...diagnosed("retry"), id: "dfl_2" });
    let answer: (value: unknown) => void = () => {};
    routes.set(POST, () => new Promise((resolve) => (answer = resolve)));
    const { history } = show();
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Retry" }).getAttribute("aria-busy")).toBe("true"),
    );
    // The first flow's retry is still in flight when the page moves to another flow.
    history.set({ value: "/deploy/flows/dfl_2" });
    await screen.findByText("Flow dfl_2");
    expect(screen.getByRole("button", { name: "Retry" }).getAttribute("aria-busy")).toBeNull();
    answer(problem(403, "forbidden", "missing permission deploy-flow:create"));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(screen.queryByText(/You can't retry this flow/)).toBeNull();
    // Nor with the second flow's next reading.
    const before = calls.filter((c) => c.path === "/v1/deploy-flow/flows/dfl_2").length;
    await event();
    await waitFor(() =>
      expect(calls.filter((c) => c.path === "/v1/deploy-flow/flows/dfl_2").length).toBe(before + 1),
    );
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(screen.queryByText(/You can't retry this flow/)).toBeNull();
    expect(screen.getByText("Flow dfl_2")).toBeTruthy();
  });

  it("only the person who started it is offered a retry", async () => {
    await as(["deploy-flow:read", "deploy-flow:create"], "acc_2");
    try {
      routes.set(GET, diagnosed("retry"));
      show();
      await screen.findByText("Only the person who started it can retry it.");
      expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
    } finally {
      await as(["deploy-flow:read", "deploy-flow:create"]);
    }
  });

  it("failed before its deploy: what was taken back and what was kept, and why", async () => {
    routes.set(GET, undone());
    show();
    const card = (
      await screen.findByRole("heading", {
        name: "Failed, and part of what it made was taken back",
      })
    ).closest("[data-ending]") as HTMLElement;
    const removed = screen.getByRole("list", { name: "Taken back" });
    expect(removed.textContent).toContain("The project prj_1");
    const kept = screen.getByRole("list", { name: "Kept" });
    expect(kept.textContent).toContain("The connection con_1: the workspace's public connection");
    // Something it made is kept: the page never says all it had made was taken back.
    expect(card.textContent).toContain(
      "It failed before its deploy began, so part of what it had made was taken back; the rest is kept, each for the reason shown.",
    );
    expect(card.textContent).not.toContain("so what it had made was taken back");
    expect(document.body.textContent).toContain("permission missing: resources:create");
    expect(screen.getByRole("button", { name: "Retry" })).toBeTruthy();
  });

  it("failed before its deploy, all it made taken back: says so", async () => {
    routes.set(GET, undoneAll());
    show();
    const card = (
      await screen.findByRole("heading", { name: "Failed, and what it made was taken back" })
    ).closest("[data-ending]") as HTMLElement;
    expect(card.textContent).toContain(
      "It failed before its deploy began, so what it had made was taken back.",
    );
    expect(screen.queryByRole("list", { name: "Kept" })).toBeNull();
  });

  it("a removal that failed on its last attempt is kept: the page never says it was taken back", async () => {
    routes.set(GET, undoneNone());
    show();
    const card = (await screen.findByRole("heading", { name: "Failed" })).closest(
      "[data-ending]",
    ) as HTMLElement;
    expect(card.textContent).toContain(
      "It failed before its deploy began, but nothing it made was taken back: each is kept, for the reason shown.",
    );
    expect(card.textContent).not.toMatch(/had to be taken back|what it had made was taken back/);
    expect(within(card).getByRole("list", { name: "Kept" }).textContent).toContain(
      "The project prj_1: the service is unavailable",
    );
    expect(within(card).queryByRole("list", { name: "Taken back" })).toBeNull();
  });

  it("canceled before its deploy: what was taken back", async () => {
    routes.set(GET, canceled());
    show();
    await screen.findByRole("heading", { name: "Canceled" });
    expect(document.body.textContent).toContain(
      "It was canceled before its deploy began, so what it had made was taken back.",
    );
    expect(screen.getByRole("list", { name: "Taken back" }).textContent).toContain("prj_1");
    expect(stateOf(1)).toBe("undone");
  });

  it("canceled during its deploy: nothing was taken back, and it never says it was", async () => {
    routes.set(GET, canceledDuringDeploy());
    show();
    const card = (await screen.findByRole("heading", { name: "Canceled" })).closest(
      "[data-ending]",
    ) as HTMLElement;
    expect(card.textContent).toContain(
      "It was canceled after its deploy began, so nothing was taken back: what it made stays.",
    );
    expect(card.textContent).not.toMatch(/removed|what it had made was taken back/);
    expect(screen.queryByRole("list", { name: "Taken back" })).toBeNull();
  });

  it("a deploy that failed without a diagnosis: nothing was taken back, and a retry", async () => {
    routes.set(GET, failedInDeploy());
    show();
    const card = (await screen.findByRole("heading", { name: "Failed" })).closest(
      "[data-ending]",
    ) as HTMLElement;
    expect(card.textContent).toContain(
      "Deploy shop failed: the deployment did not go live in time",
    );
    expect(card.textContent).toContain(
      "It failed after its deploy began, so nothing was taken back: what it made stays.",
    );
    expect(card.textContent).not.toMatch(/removed|what it had made was taken back/);
    expect(
      screen.queryByRole("heading", { name: "Failed, and what it made was taken back" }),
    ).toBeNull();
    expect(within(card).getByRole("button", { name: "Retry" })).toBeTruthy();
  });

  it("a flow the prune settled: its clean-up did not finish, and it never says it deployed", async () => {
    routes.set(GET, settledUndo());
    show();
    const card = (
      await screen.findByRole("heading", { name: "Failed, and its clean-up did not finish" })
    ).closest("[data-ending]") as HTMLElement;
    expect(card.textContent).toContain(
      "Its clean-up did not finish: some of what it made may remain.",
    );
    expect(card.textContent).toContain("the create program is gone");
    expect(screen.queryByRole("heading", { name: "The deploy failed" })).toBeNull();
    expect(within(card).getByRole("button", { name: "Retry" })).toBeTruthy();
  });

  it("a flow never confirmed says nothing was created", async () => {
    routes.set(GET, flowOf({ status: "planned", steps: [] }));
    show();
    await screen.findByText(/was planned and never confirmed: nothing was created/);
  });

  it("a status the page does not know is said so, never as a flow never confirmed", async () => {
    routes.set(GET, flowOf({ status: "pausing" }));
    show();
    await screen.findByText(/This flow's status is "pausing", which this page does not know/);
    expect(document.body.textContent).not.toMatch(/never confirmed/);
  });
});

describe("when the flow cannot be read", () => {
  it("a missing permission names the action and the permission", async () => {
    routes.set(GET, problem(403, "forbidden", "missing permission deploy-flow:read"));
    show();
    await screen.findByRole("heading", { name: "You can't follow this flow" });
    expect(document.body.textContent).toContain("deploy-flow:read");
    expect(document.body.textContent).toContain("deploy-flow.get");
  });

  it("a session that ended says so, and that the flow goes on", async () => {
    routes.set(GET, problem(401, "unauthenticated", "sign in"));
    try {
      show();
      await screen.findByRole("heading", { name: "Your session ended" });
      expect(document.body.textContent).toContain("nothing was stopped");
    } finally {
      // A 401 ends the session everywhere: sign in again for the tests after this one.
      await as(["deploy-flow:read", "deploy-flow:create"]);
    }
  });

  it("a flow that is not there", async () => {
    show("/deploy/flows/dfl_none");
    await screen.findByRole("heading", { name: "No such deploy flow" });
  });

  it("a reading that fails keeps the last one on screen, said", async () => {
    let fail = false;
    routes.set(GET, () => (fail ? problem(503, "unavailable", "the server is busy") : flowOf()));
    show();
    await screen.findByRole("heading", { name: "Steps" });
    fail = true;
    await event();
    await screen.findByText(/What is shown is the last reading/);
    expect(stateOf(3)).toBe("running");
    // The next good reading clears it.
    fail = false;
    await event();
    await waitFor(() => expect(screen.queryByText(/What is shown is the last reading/)).toBeNull());
  });
});
