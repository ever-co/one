// @vitest-environment jsdom
// Jobs in the console (spec 040): the workspace's Jobs page, a resource's Jobs tab with its runs
// and a command run once, and a server's Tasks section with its host tasks. What starts or stops
// something is shown to who the server lets do it, and sends what the server takes.
import "./test/api-stub";

import jobs from "@ever-one/plugin-jobs";
import {
  can,
  type ResourceRef,
  refreshSession,
  type ServerRef,
  tabsFor,
} from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import axe from "axe-core";
import type { Component } from "solid-js";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

vi.setConfig({ testTimeout: 30_000 });
const SLOW = { timeout: 15_000 };
const WEB = "res_01JC0000000000000000000001";
const TAB = `/v1/jobs?resource=${WEB}`;
const RUNS = `/v1/jobs/runs?resource=${WEB}`;
const TASKS = "/v1/jobs/servers/srv_1/tasks";

const web: ResourceRef = {
  id: WEB,
  project_id: "prj_1",
  environment_id: "env_prod",
  environment: "production",
  kind: "app",
  name: "web",
  spec: {},
  labels: {},
  status: { phase: "running" },
};
const server: ServerRef = { id: "srv_1", runner: "byo:srv_1", name: "box-1", status: "online" };

/** Each request the pages send, with its body; answers for what a test changes. */
const sent: { method: string; path: string; body: unknown }[] = [];
const answers = new Map<string, unknown>();
const writes = () => sent.filter((r) => r.method !== "GET");
const reads = (path: string) => sent.filter((r) => r.method === "GET" && r.path === path);
const fetchFixtures = globalThis.fetch;
const session = stub.fixtures["/v1/auth/me"];

function json(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": status < 400 ? "application/json" : "application/problem+json" },
  });
}

const problem = (status: number, detail: string) =>
  new stub.Answer(status, { type: "urn:ever-one:problem", title: "Refused", status, detail });

/** A fixture, as a test changes it. */
const fixture = <T,>(path: string) => structuredClone(stub.fixtures[path]) as T;
type Row = Record<string, unknown> & { id: string; name: string };
const job = (id: string) => fixture<Row>(`/v1/jobs/${id}`);

/** Signs in with all rights but these. */
async function without(...missing: string[]) {
  stub.fixtures["/v1/auth/me"] = {
    ...stub.me,
    workspace: {
      ...stub.me.workspace,
      permissions: stub.me.workspace.permissions.filter((p) => !missing.includes(p)),
    },
  };
  await refreshSession();
}

let history = createMemoryHistory();

function mount(url: string, component: Component) {
  history = createMemoryHistory();
  history.set({ value: url });
  return render(() => (
    <MemoryRouter history={history}>
      <Route path={url.split("?")[0] as string} component={component} />
      <Route path="*rest" component={() => <p>elsewhere</p>} />
    </MemoryRouter>
  ));
}

const showPage = (url = "/jobs") => mount(url, jobs.routes?.[0]?.component as Component);

function showTab(resource = web) {
  const Tab = jobs.resourceTabs?.[0]?.component as Component<{
    resource: ResourceRef;
    project: string;
    refetch: () => void;
  }>;
  return mount("/tab", () => <Tab resource={resource} project="acme-site" refetch={() => {}} />);
}

function showServer() {
  const Tasks = jobs.serverSections?.[0]?.component as Component<{ server: ServerRef }>;
  return mount("/server", () => <Tasks server={server} />);
}

const button = (name: string | RegExp) => screen.findByRole("button", { name }, SLOW);

/** Opens a row's menu and gives what it offers. */
async function menuOf(name: string) {
  await waitFor(() => expect(screen.queryByRole("menu")).toBeNull(), SLOW);
  const trigger = await button(`Actions for ${name}`);
  trigger.focus();
  fireEvent.keyDown(trigger, { key: "Enter" });
  const menu = await screen.findByRole("menu", undefined, SLOW);
  return within(menu)
    .getAllByRole("menuitem")
    .map((item) => item.textContent?.trim());
}

async function choose(name: string, item: string) {
  await menuOf(name);
  const entry = screen.getByRole("menuitem", { name: item });
  fireEvent.pointerDown(entry, { pointerType: "mouse" });
  fireEvent.pointerUp(entry, { pointerType: "mouse" });
  fireEvent.click(entry);
}

const type = (label: string | RegExp, value: string) =>
  fireEvent.input(screen.getByLabelText(label), { target: { value } });

/** axe's faults in one panel or dialog; the page walk sees pages without them open. */
async function faults(within: HTMLElement): Promise<string[]> {
  // The two rules that need what jsdom lacks are left out, as in the page walk.
  const result = await axe.run(within, {
    rules: {
      "color-contrast": { enabled: false },
      "label-content-name-mismatch": { enabled: false },
    },
  });
  return result.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(" ")}`));
}

/** An answer that is still on its way: the test decides when it comes. */
function later(key: string) {
  let give: (body: unknown) => void = () => {};
  answers.set(
    key,
    new Promise<Response>((resolve) => {
      give = (body) => resolve(json(200, body));
    }),
  );
  return (body: unknown) => give(body);
}

beforeAll(async () => {
  stub.signedOut = false;
  await refreshSession();
  await Promise.all(
    [...(jobs.routes ?? []), ...(jobs.resourceTabs ?? []), ...(jobs.serverSections ?? [])].map(
      (r) => (r.component as { preload?: () => Promise<unknown> }).preload?.(),
    ),
  );
}, 120_000);

beforeEach(() => {
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const method = init?.method ?? "GET";
    const url = new URL(String(input), "http://localhost");
    const path = url.pathname + url.search;
    sent.push({ method, path, body: init?.body ? JSON.parse(String(init.body)) : undefined });
    const answer = answers.get(`${method} ${path}`);
    if (answer instanceof Promise) return answer;
    if (answer !== undefined) {
      return answer instanceof stub.Answer ? json(answer.status, answer.body) : json(200, answer);
    }
    if (method !== "GET") return json(200, {});
    return fetchFixtures(input, init);
  }) as typeof fetch;
});

afterEach(async () => {
  cleanup();
  globalThis.fetch = fetchFixtures;
  sent.splice(0);
  answers.clear();
  stub.unmatched.splice(0);
  if (stub.fixtures["/v1/auth/me"] !== session) {
    stub.fixtures["/v1/auth/me"] = session;
    await refreshSession();
  }
});

describe("who sees jobs", () => {
  it("offers the page, the tab and the section to who may read jobs, and to nobody else", async () => {
    const places = () => [
      tabsFor([jobs], web, can).map((t) => t.id),
      (jobs.nav ?? []).filter((n) => !n.permission || can(n.permission)).map((n) => n.href),
      (jobs.serverSections ?? [])
        .filter((s) => !s.permission || can(s.permission))
        .map((s) => s.id),
    ];
    expect(places()).toEqual([["jobs"], ["/jobs"], ["tasks"]]);
    await without("jobs:read");
    expect(places()).toEqual([[], [], []]);
  });

  it("puts the tab on the kinds that can have jobs", () => {
    const tab = (kind: string) => tabsFor([jobs], { ...web, kind }, can).length;
    expect([tab("app"), tab("stack"), tab("job"), tab("database")]).toEqual([1, 1, 1, 0]);
  });
});

describe("the workspace's jobs", () => {
  it("lists the jobs of resources and servers, and links a resource's", async () => {
    showPage();
    expect(await button("nightly")).toBeTruthy();
    expect(screen.getByText("0 2 * * * (Europe/Berlin)")).toBeTruthy();
    expect(screen.getByText("Failing, 2 in a row")).toBeTruthy();
    expect(screen.getAllByText(/Server task of/)).toHaveLength(2);
    expect(screen.getByText(/Host task of/)).toBeTruthy();
    expect(screen.getAllByRole("link", { name: WEB })[0]?.getAttribute("href")).toBe(
      `/r/${WEB}/jobs`,
    );
  });

  it("filters by state in the address, and says when a filter finds nothing", async () => {
    showPage();
    await button("nightly");
    fireEvent.change(screen.getByLabelText("Show"), { target: { value: "failing" } });
    await waitFor(() => expect(screen.queryByRole("button", { name: "nightly" })).toBeNull(), SLOW);
    expect(await button("cleanup")).toBeTruthy();
    expect(history.get()).toBe("/jobs?state=failing");
    expect(reads("/v1/jobs?state=failing")).toHaveLength(1);

    fireEvent.change(screen.getByLabelText("Show"), { target: { value: "suspended" } });
    expect(await screen.findByText("No suspended jobs", undefined, SLOW)).toBeTruthy();
  });

  it("says what a job is when there is none", async () => {
    answers.set("GET /v1/jobs", { jobs: [], next: null });
    showPage();
    expect(await screen.findByText("No jobs yet", undefined, SLOW)).toBeTruthy();
    expect(screen.getByText(/written in a resource's spec/)).toBeTruthy();
  });

  it("shows that it loads, and nothing else until it has", async () => {
    let answer: (r: Response) => void = () => {};
    answers.set(
      "GET /v1/jobs",
      new Promise<Response>((resolve) => {
        answer = resolve;
      }),
    );
    showPage();
    expect(await screen.findByRole("heading", { name: "Jobs" }, SLOW)).toBeTruthy();
    expect(screen.queryByText("No jobs yet")).toBeNull();
    expect(screen.queryByRole("table")).toBeNull();
    answer(json(200, stub.fixtures["/v1/jobs"]));
    expect(await button("nightly")).toBeTruthy();
    expect(screen.getByRole("table")).toBeTruthy();
  });

  it("shows why the jobs could not be read, and reads them again", async () => {
    answers.set("GET /v1/jobs", problem(500, "the database is away"));
    showPage();
    const again = await button(/try again|retry/i);
    expect(screen.queryByText("No jobs yet")).toBeNull();
    answers.delete("GET /v1/jobs");
    fireEvent.click(again);
    expect(await button("nightly")).toBeTruthy();
  });

  it("loads a long list a page at a time, in the filter it is in", async () => {
    const rows = (from: number, count: number) =>
      Array.from({ length: count }, (_, i) => {
        const n = String(from - i).padStart(3, "0");
        return { ...job("job_nightly"), id: `job_${n}`, name: `sync-${n}` };
      });
    answers.set("GET /v1/jobs?state=failing", { jobs: rows(60, 25), next: "job_036" });
    answers.set("GET /v1/jobs?state=failing&before=job_036", {
      jobs: rows(35, 25),
      next: "job_011",
    });
    answers.set("GET /v1/jobs?state=failing&before=job_011", { jobs: rows(10, 10), next: null });
    showPage("/jobs?state=failing");
    await button("sync-060");
    const names = () => screen.getAllByRole("button", { name: /^sync-/ }).map((b) => b.textContent);
    expect(names()).toHaveLength(25);

    fireEvent.click(await button("Load more"));
    await waitFor(() => expect(names()).toHaveLength(50), SLOW);
    fireEvent.click(await button("Load more"));
    await waitFor(() => expect(names()).toHaveLength(60), SLOW);
    expect(names()[0]).toBe("sync-060");
    expect(names()[59]).toBe("sync-001");
    expect(screen.queryByRole("button", { name: "Load more" })).toBeNull();
  });

  it("keeps the rows when the next page cannot be read", async () => {
    answers.set("GET /v1/jobs", { jobs: [job("job_nightly")], next: "job_nightly" });
    answers.set("GET /v1/jobs?before=job_nightly", problem(500, "the database is away"));
    showPage();
    fireEvent.click(await button("Load more"));
    await waitFor(() => expect(reads("/v1/jobs?before=job_nightly")).toHaveLength(1), SLOW);
    expect(await button("nightly")).toBeTruthy();
    expect(await button("Load more")).toBeTruthy();
  });
});

describe("one job", () => {
  it("opens from its row and its link, with its occurrences in its zone, and its runs", async () => {
    showPage();
    fireEvent.click(await button("nightly"));
    await waitFor(() => expect(history.get()).toBe("/jobs?job=job_nightly"), SLOW);
    const panel = await screen.findByRole("dialog", { name: "nightly" }, SLOW);
    expect(await within(panel).findByText("In Europe/Berlin", undefined, SLOW)).toBeTruthy();
    expect(within(panel).getByText("bin/report --yesterday")).toBeTruthy();
    expect(within(panel).getByText("3 failures in a row")).toBeTruthy();
    expect(await within(panel).findByText("12 reports sent", undefined, SLOW)).toBeTruthy();
    expect(within(panel).getByText(/On its schedule · .* · took 29 s · exit code 0/)).toBeTruthy();
  });

  it("never shows the name of the job opened before", async () => {
    showPage();
    fireEvent.click(await button("nightly"));
    await screen.findByRole("dialog", { name: "nightly" }, SLOW);
    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull(), SLOW);

    let answer: (r: Response) => void = () => {};
    answers.set(
      "GET /v1/jobs/job_cleanup",
      new Promise<Response>((resolve) => {
        answer = resolve;
      }),
    );
    fireEvent.click(await button("cleanup"));
    expect(await screen.findByRole("dialog", { name: "Job" }, SLOW)).toBeTruthy();
    answer(json(200, job("job_cleanup")));
    expect(await screen.findByRole("dialog", { name: "cleanup" }, SLOW)).toBeTruthy();
  });

  it("says that a job is gone when a link is too old", async () => {
    showPage("/jobs?job=job_gone");
    expect(await screen.findByText("This job is gone", undefined, SLOW)).toBeTruthy();
  });

  it("runs now with a key of its own, and once per press", async () => {
    showPage("/jobs?job=job_nightly");
    const run = await button("Run now");
    fireEvent.click(run);
    fireEvent.click(run);
    await waitFor(() => expect(writes()).toHaveLength(1), SLOW);
    expect(writes()[0]?.path).toBe("/v1/jobs/job_nightly/trigger");
    const keys = () => writes().map((w) => (w.body as { key: string }).key);
    const [first] = keys();
    expect(first).toMatch(/\S{8,}/);
    await waitFor(() => expect((run as HTMLButtonElement).disabled).toBe(false), SLOW);
    fireEvent.click(run);
    await waitFor(() => expect(writes()).toHaveLength(2), SLOW);
    expect(keys()[1]).not.toBe(first);
  });

  it("sends the same key again when the answer to a start was lost", async () => {
    answers.set("POST /v1/jobs/job_nightly/trigger", problem(503, "try again"));
    showPage("/jobs?job=job_nightly");
    const run = await button("Run now");
    fireEvent.click(run);
    await waitFor(() => expect(writes()).toHaveLength(1), SLOW);
    await waitFor(() => expect((run as HTMLButtonElement).disabled).toBe(false), SLOW);
    answers.delete("POST /v1/jobs/job_nightly/trigger");
    fireEvent.click(run);
    await waitFor(() => expect(writes()).toHaveLength(2), SLOW);
    expect(writes()[1]?.body).toEqual(writes()[0]?.body);
  });

  it("suspends a job, and resumes a suspended one", async () => {
    answers.set("POST /v1/jobs/job_nightly/suspend", { ...job("job_nightly"), suspended: true });
    showPage("/jobs?job=job_nightly");
    fireEvent.click(await button("Suspend"));
    await waitFor(
      () => expect(writes().map((w) => w.path)).toEqual(["/v1/jobs/job_nightly/suspend"]),
      SLOW,
    );
    cleanup();

    answers.set("GET /v1/jobs/job_nightly", {
      ...job("job_nightly"),
      suspended: true,
      suspend_reason: "auto_disabled",
      next: [],
    });
    showPage("/jobs?job=job_nightly");
    fireEvent.click(await button("Resume"));
    await waitFor(() => expect(writes()[1]?.path).toBe("/v1/jobs/job_nightly/resume"), SLOW);
    expect(screen.getByText("Suspended after failures")).toBeTruthy();
    expect(screen.queryByText("Next occurrences")).toBeNull();
  });

  it("offers only what the person may do", async () => {
    await without("jobs:run", "jobs:run-protected");
    showPage("/jobs?job=job_nightly");
    expect(await button("Suspend")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Run now" })).toBeNull();
    cleanup();

    await without("jobs:write");
    showPage("/jobs?job=job_nightly");
    expect(await button("Run now")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Suspend" })).toBeNull();
  });

  it("looks up the job's own environment for who may not run in a protected one", async () => {
    await without("jobs:run-protected");
    const environment = (isProtected: boolean) => ({ id: "env_prod", protected: isProtected });
    answers.set("GET /v1/resources/environments/env_prod", environment(true));
    showPage("/jobs?job=job_nightly");
    expect(await screen.findByText("This environment is protected", undefined, SLOW)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Run now" })).toBeNull();
    cleanup();

    answers.set("GET /v1/resources/environments/env_prod", environment(false));
    showPage("/jobs?job=job_nightly");
    expect(await button("Run now")).toBeTruthy();
    expect(screen.queryByText("This environment is protected")).toBeNull();
  });
});

describe("a resource's Jobs tab", () => {
  it("lists its jobs, and its runs by what they ran, with the output of each", async () => {
    showTab();
    const runs = await screen.findByRole("list", { name: "Runs, newest first" }, SLOW);
    await button("nightly");
    const items = within(runs).getAllByRole("listitem");
    expect(items).toHaveLength(3);
    // A command run once reads as its command, a job's run as the job.
    expect(within(items[0] as HTMLElement).getByText("bin/rails db:migrate")).toBeTruthy();
    expect(within(items[0] as HTMLElement).getByText("Running")).toBeTruthy();
    expect(within(items[1] as HTMLElement).getByText("cleanup")).toBeTruthy();
    expect(
      within(items[1] as HTMLElement).getByText("The command ended with exit code 2."),
    ).toBeTruthy();
    expect(
      within(items[1] as HTMLElement).getByText("cleanup: the disk is read-only"),
    ).toBeTruthy();
    expect(within(items[2] as HTMLElement).getByText("nightly")).toBeTruthy();
  });

  it("says so when there is no job and no run", async () => {
    answers.set(`GET ${TAB}`, { jobs: [], next: null });
    answers.set(`GET ${RUNS}`, { runs: [], next: null });
    showTab();
    expect(await screen.findByText("No jobs", undefined, SLOW)).toBeTruthy();
    expect(await screen.findByText("Nothing has run yet.", undefined, SLOW)).toBeTruthy();
    expect(await button("Run a command")).toBeTruthy();
  });

  it("says nothing of jobs or runs until each has been read", async () => {
    const jobsCome = later(`GET ${TAB}`);
    const runsCome = later(`GET ${RUNS}`);
    showTab();
    expect(await screen.findByRole("heading", { name: "Runs" }, SLOW)).toBeTruthy();
    expect(screen.queryByText("No jobs")).toBeNull();
    expect(screen.queryByText("Nothing has run yet.")).toBeNull();
    expect(screen.queryByRole("table")).toBeNull();

    jobsCome(fixture(TAB));
    expect(await button("nightly")).toBeTruthy();
    expect(screen.queryByRole("list", { name: "Runs, newest first" })).toBeNull();
    runsCome(fixture(RUNS));
    expect(await screen.findByRole("list", { name: "Runs, newest first" }, SLOW)).toBeTruthy();
  });

  it("loads many jobs, and many runs, a page at a time", async () => {
    // Ids sort by age, as the server's do.
    const id = (n: number) => String(n).padStart(3, "0");
    const jobsPage = (from: number, count: number) =>
      Array.from({ length: count }, (_, i) => ({
        ...job("job_nightly"),
        id: `job_${id(from - i)}`,
        name: `sync-${from - i}`,
      }));
    const first = fixture<{ runs: Record<string, unknown>[] }>(RUNS).runs[0];
    const runsPage = (from: number, count: number) =>
      Array.from({ length: count }, (_, i) => ({ ...first, id: `run_${id(from - i)}` }));
    answers.set(`GET ${TAB}`, { jobs: jobsPage(30, 25), next: "job_006" });
    answers.set(`GET ${TAB}&before=job_006`, { jobs: jobsPage(5, 5), next: null });
    answers.set(`GET ${RUNS}`, { runs: runsPage(40, 25), next: "run_016" });
    answers.set(`GET ${RUNS}&before=run_016`, { runs: runsPage(15, 15), next: null });
    showTab();
    await button("sync-30");
    const names = () => screen.getAllByRole("button", { name: /^sync-/ });
    const runs = () =>
      within(screen.getByRole("list", { name: "Runs, newest first" })).getAllByRole("listitem");
    await waitFor(() => expect(runs()).toHaveLength(25), SLOW);
    expect(names()).toHaveLength(25);

    // The jobs' button is the first of the two; once their list is whole, only the runs' is left.
    fireEvent.click(screen.getAllByRole("button", { name: "Load more" })[0] as HTMLElement);
    await waitFor(() => expect(names()).toHaveLength(30), SLOW);
    expect(runs()).toHaveLength(25);
    fireEvent.click(screen.getByRole("button", { name: "Load more" }));
    await waitFor(() => expect(runs()).toHaveLength(40), SLOW);
    expect(screen.queryByRole("button", { name: "Load more" })).toBeNull();
  });

  it("keeps the runs on screen when the jobs cannot be read", async () => {
    answers.set(`GET ${TAB}`, problem(500, "the database is away"));
    showTab();
    expect(await screen.findByRole("list", { name: "Runs, newest first" }, SLOW)).toBeTruthy();
    expect(await button(/try again|retry/i)).toBeTruthy();
    expect(screen.queryByText("No jobs")).toBeNull();
  });

  it("keeps the jobs on screen when the runs cannot be read", async () => {
    answers.set(`GET ${RUNS}`, problem(500, "the database is away"));
    showTab();
    expect(await button("nightly")).toBeTruthy();
    expect(await button(/try again|retry/i)).toBeTruthy();
    expect(screen.queryByText("Nothing has run yet.")).toBeNull();
  });

  it("runs a command as arguments, in a process, with a timeout", async () => {
    showTab();
    fireEvent.click(await button("Run a command"));
    const dialog = await screen.findByRole("dialog", { name: "Run a command" }, SLOW);
    type("Command", `bin/rails runner "Report.new('May 1').send"`);
    type("Process (optional)", "worker");
    type("Timeout in seconds (optional)", "900");
    expect(
      within(dialog).getByText(new RegExp(`ever-one run ${WEB} --process worker --timeout 900`)),
    ).toBeTruthy();
    fireEvent.click(within(dialog).getByRole("button", { name: "Run" }));
    await waitFor(() => expect(writes()).toHaveLength(1), SLOW);
    expect(writes()[0]).toEqual({
      method: "POST",
      path: `/v1/jobs/resources/${WEB}/run`,
      body: {
        command: ["bin/rails", "runner", "Report.new('May 1').send"],
        process: "worker",
        timeout_s: 900,
        key: expect.any(String),
      },
    });
    // It closes, and the runs are read again: the run it started is among them.
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull(), SLOW);
    await waitFor(() => expect(reads(RUNS).length).toBeGreaterThan(1), SLOW);
  });

  it("runs a command inside a replica when asked", async () => {
    showTab();
    fireEvent.click(await button("Run a command"));
    await screen.findByRole("dialog", { name: "Run a command" }, SLOW);
    type("Command", "cat /proc/1/status");
    fireEvent.click(screen.getByRole("switch", { name: "Run it inside a replica that is up" }));
    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    await waitFor(() => expect(writes()).toHaveLength(1), SLOW);
    expect(writes()[0]?.body).toMatchObject({
      command: ["cat", "/proc/1/status"],
      mode: "exec",
    });
  });

  it("names the field that is wrong, and sends nothing", async () => {
    showTab();
    fireEvent.click(await button("Run a command"));
    await screen.findByRole("dialog", { name: "Run a command" }, SLOW);
    const run = () => fireEvent.click(screen.getByRole("button", { name: "Run" }));
    run();
    expect(await screen.findByText("Write the command to run.", undefined, SLOW)).toBeTruthy();
    type("Command", `echo "one`);
    expect(await screen.findByText(/never closed/, undefined, SLOW)).toBeTruthy();
    type("Command", "echo one");
    type("Timeout in seconds (optional)", "1e3");
    run();
    expect(await screen.findByText(/whole number of seconds/, undefined, SLOW)).toBeTruthy();
    expect(writes()).toEqual([]);
    type("Timeout in seconds (optional)", "1000");
    run();
    await waitFor(() => expect(writes()).toHaveLength(1), SLOW);
  });

  it("keeps the form and says why when the server refuses the command", async () => {
    answers.set(
      `POST /v1/jobs/resources/${WEB}/run`,
      problem(409, "the resource has no release to run in"),
    );
    showTab();
    fireEvent.click(await button("Run a command"));
    await screen.findByRole("dialog", { name: "Run a command" }, SLOW);
    type("Command", "bin/check");
    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    expect(
      await screen.findByText(/the resource has no release to run in/i, undefined, SLOW),
    ).toBeTruthy();
    expect((screen.getByLabelText("Command") as HTMLInputElement).value).toBe("bin/check");
  });

  it("stops a run that goes, after it asked", async () => {
    showTab();
    // One of the three runs goes; an ended one has nothing to stop.
    expect(await screen.findAllByRole("button", { name: "Stop" }, SLOW)).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "Stop" }));
    const ask = await screen.findByRole("dialog", { name: "Stop this run?" }, SLOW);
    fireEvent.click(within(ask).getByRole("button", { name: "Keep it running" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull(), SLOW);
    expect(writes()).toEqual([]);

    fireEvent.click(screen.getByRole("button", { name: "Stop" }));
    fireEvent.click(await button("Stop the run"));
    await waitFor(
      () => expect(writes().map((w) => w.path)).toEqual(["/v1/jobs/runs/jrn_3/cancel"]),
      SLOW,
    );
  });

  it("offers no stop for a run no program of the platform holds", async () => {
    const page = fixture<{ runs: Record<string, unknown>[]; next: null }>(RUNS);
    answers.set(`GET ${RUNS}`, {
      ...page,
      runs: page.runs.map((r) => ({ ...r, program_id: null })),
    });
    showTab();
    expect(await screen.findByText("bin/rails db:migrate", undefined, SLOW)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Stop" })).toBeNull();
  });

  it("shows jobs and runs without what starts or stops one to who may only read", async () => {
    await without("jobs:run", "jobs:run-protected", "jobs:write", "jobs:host-tasks");
    showTab();
    expect(await screen.findByText("bin/rails db:migrate", undefined, SLOW)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Run a command" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Stop" })).toBeNull();
    expect(await menuOf("nightly")).toEqual(["Open"]);
  });

  it("tells who may not run in a protected environment, and offers no command there", async () => {
    await without("jobs:run-protected");
    answers.set("GET /v1/resources/environments/env_prod", { id: "env_prod", protected: true });
    showTab();
    expect(await screen.findByText("This environment is protected", undefined, SLOW)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Run a command" })).toBeNull();
    expect(await menuOf("nightly")).toEqual(["Open", "Suspend"]);
    cleanup();

    answers.set("GET /v1/resources/environments/env_prev", { id: "env_prev", protected: false });
    showTab({ ...web, environment_id: "env_prev", environment: "preview" });
    expect(await button("Run a command")).toBeTruthy();
  });

  it("offers nothing to run while it is not known whether the environment is protected", async () => {
    await without("jobs:run-protected");
    answers.set("GET /v1/resources/environments/env_prod", problem(500, "the database is away"));
    showTab();
    await button("nightly");
    await waitFor(
      () => expect(reads("/v1/resources/environments/env_prod").length).toBeGreaterThan(0),
      SLOW,
    );
    expect(screen.queryByRole("button", { name: "Run a command" })).toBeNull();
  });
});

describe("a server's tasks", () => {
  it("lists them with what they do, and runs and suspends one", async () => {
    answers.set(`POST ${TASKS.replace("srv_1", "tgt_srv1")}/engine.prune/trigger`, {
      id: "jrn_9",
      status: "succeeded",
      tail: "freed 2 GiB",
      error: null,
    });
    showServer();
    expect(await screen.findByText(/Removes the images nothing/, undefined, SLOW)).toBeTruthy();
    expect(screen.getByText(/find \/var\/log\/shop/)).toBeTruthy();
    await choose("engine.prune", "Run now");
    await waitFor(() => expect(writes()).toHaveLength(1), SLOW);
    expect(writes()[0]).toEqual({
      method: "POST",
      path: "/v1/jobs/servers/tgt_srv1/tasks/engine.prune/trigger",
      body: {},
    });
    await choose("engine.prune", "Suspend");
    await waitFor(() => expect(writes()).toHaveLength(2), SLOW);
    expect(writes()[1]).toEqual({
      method: "POST",
      path: "/v1/jobs/servers/tgt_srv1/tasks/engine.prune",
      body: { suspended: true },
    });
  });

  it("says so before the server has any task, and why the tasks could not be read", async () => {
    answers.set(`GET ${TASKS}`, {
      jobs: [],
      next: null,
      host_tasks: { enabled: false, run_as: "root" },
    });
    showServer();
    expect(await screen.findByText(/No tasks yet/, undefined, SLOW)).toBeTruthy();
    cleanup();

    answers.set(`GET ${TASKS}`, problem(500, "the database is away"));
    showServer();
    expect(await button(/try again|retry/i)).toBeTruthy();
    expect(screen.queryByText(/No tasks yet/)).toBeNull();
  });

  it("offers and says nothing of tasks until they have been read", async () => {
    const tasksCome = later(`GET ${TASKS}`);
    showServer();
    expect(await screen.findByRole("heading", { name: "Tasks" }, SLOW)).toBeTruthy();
    expect(screen.queryByText(/No tasks yet/)).toBeNull();
    expect(screen.queryByRole("table")).toBeNull();
    // Whether host tasks are on is part of the answer, so nothing is offered before it.
    expect(screen.queryByRole("button", { name: "Add a host task" })).toBeNull();
    expect(screen.queryByRole("switch")).toBeNull();
    tasksCome(fixture(TASKS));
    expect(await button("rotate-logs")).toBeTruthy();
    expect(await button("Add a host task")).toBeTruthy();
  });

  it("lists as many tasks as the server answers with", async () => {
    const all = fixture<{ jobs: Record<string, unknown>[] }>(TASKS);
    answers.set(`GET ${TASKS}`, {
      ...all,
      jobs: Array.from({ length: 100 }, (_, i) => ({
        ...all.jobs[0],
        id: `job_task_${i}`,
        name: `task-${i}`,
      })),
    });
    showServer();
    await button("task-0");
    expect(screen.getAllByRole("button", { name: /^task-/ })).toHaveLength(100);
  });

  it("turns host tasks on only after it said what they may do", async () => {
    answers.set(`GET ${TASKS}`, {
      ...fixture<Record<string, unknown>>(TASKS),
      host_tasks: { enabled: false, run_as: "ops" },
    });
    showServer();
    fireEvent.click(await screen.findByRole("switch", { name: "Host tasks" }, SLOW));
    const ask = await screen.findByRole("dialog", { name: "Turn on host tasks on box-1?" }, SLOW);
    expect(within(ask).getByText("ops")).toBeTruthy();
    expect(writes()).toEqual([]);
    fireEvent.click(within(ask).getByRole("button", { name: "Turn on host tasks" }));
    await waitFor(() => expect(writes()).toHaveLength(1), SLOW);
    // The host user stays the one it was: left out, the server would take root.
    expect(writes()[0]).toEqual({
      method: "POST",
      path: "/v1/jobs/servers/srv_1/host-tasks",
      body: { enabled: true, run_as: "ops" },
    });
  });

  it("turns them off at once, and offers to run none while they are off", async () => {
    showServer();
    expect(await menuOf("rotate-logs")).toEqual(["Open", "Run now", "Remove…"]);
    fireEvent.keyDown(screen.getByRole("menu"), { key: "Escape" });
    fireEvent.click(await screen.findByRole("switch", { name: "Host tasks" }, SLOW));
    await waitFor(
      () => expect(writes()[0]?.body).toEqual({ enabled: false, run_as: "root" }),
      SLOW,
    );
    cleanup();

    answers.set(`GET ${TASKS}`, {
      ...fixture<Record<string, unknown>>(TASKS),
      host_tasks: { enabled: false, run_as: "root" },
    });
    showServer();
    expect(await menuOf("rotate-logs")).toEqual(["Open", "Remove…"]);
    expect(screen.queryByRole("button", { name: "Add a host task" })).toBeNull();
  });

  it("adds a host task with its script, and checks its name first", async () => {
    showServer();
    fireEvent.click(await button("Add a host task"));
    await screen.findByRole("dialog", { name: "Add a host task" }, SLOW);
    type("Name", "Rotate Logs");
    type("Script", "logrotate /etc/logrotate.conf\n");
    const add = () => fireEvent.click(screen.getByRole("button", { name: "Add the task" }));
    add();
    expect(await screen.findByText(/Start with a lower-case letter/, undefined, SLOW)).toBeTruthy();
    expect(writes()).toEqual([]);
    type("Name", "logs-weekly");
    type("Schedule (optional)", "0 3 * * 0");
    add();
    await waitFor(() => expect(writes()).toHaveLength(1), SLOW);
    expect(writes()[0]).toEqual({
      method: "POST",
      path: TASKS,
      body: {
        name: "logs-weekly",
        script: "logrotate /etc/logrotate.conf\n",
        schedule: "0 3 * * 0",
      },
    });
  });

  it("removes a host task once its name is typed", async () => {
    showServer();
    await choose("rotate-logs", "Remove…");
    const ask = await screen.findByRole("dialog", { name: "Remove rotate-logs?" }, SLOW);
    const remove = within(ask).getByRole("button", { name: "Remove the task" });
    expect((remove as HTMLButtonElement).disabled).toBe(true);
    fireEvent.input(within(ask).getByRole("textbox"), { target: { value: "rotate-logs" } });
    fireEvent.click(remove);
    await waitFor(() => expect(writes()).toHaveLength(1), SLOW);
    expect(writes()[0]).toMatchObject({ method: "DELETE", path: `${TASKS}/rotate-logs` });
  });

  it("keeps host tasks from who may not change them, and built-in ones to their own rights", async () => {
    await without("jobs:host-tasks");
    showServer();
    expect(await menuOf("rotate-logs")).toEqual(["Open"]);
    fireEvent.keyDown(screen.getByRole("menu"), { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("menu")).toBeNull(), SLOW);
    expect(await menuOf("engine.prune")).toEqual(["Open", "Run now", "Suspend"]);
    expect(screen.queryByRole("switch", { name: "Host tasks" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Add a host task" })).toBeNull();
  });
});

describe("the panel and the dialogs, for assistive technology", () => {
  it("reports a field without a label (the check works)", async () => {
    const bad = document.createElement("div");
    bad.innerHTML = '<input type="text" />';
    document.body.append(bad);
    expect(await faults(bad)).not.toEqual([]);
    bad.remove();
  });

  it("has no fault in a job's panel", async () => {
    showPage("/jobs?job=job_nightly");
    const panel = await screen.findByRole("dialog", { name: "nightly" }, SLOW);
    await within(panel).findByText("12 reports sent", undefined, SLOW);
    expect(await faults(panel)).toEqual([]);
  });

  it("has no fault in the dialogs that run or stop a command", async () => {
    showTab();
    fireEvent.click(await button("Run a command"));
    expect(
      await faults(await screen.findByRole("dialog", { name: "Run a command" }, SLOW)),
    ).toEqual([]);
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull(), SLOW);
    fireEvent.click(await button("Stop"));
    expect(
      await faults(await screen.findByRole("dialog", { name: "Stop this run?" }, SLOW)),
    ).toEqual([]);
  });

  it("has no fault in the dialog that adds a host task", async () => {
    showServer();
    fireEvent.click(await button("Add a host task"));
    expect(
      await faults(await screen.findByRole("dialog", { name: "Add a host task" }, SLOW)),
    ).toEqual([]);
  });
});
