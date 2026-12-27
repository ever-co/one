import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ProgramTimeline } from "./index";

// The live stream, by hand: an EventSource the test pushes messages through.
const stream = vi.hoisted(() => {
  const opened: { url: string; listeners: Map<string, (e: { data: string }) => void> }[] = [];
  class FakeEventSource {
    static CLOSED = 2;
    readyState = 1;
    onopen: (() => void) | null = null;
    onerror: (() => void) | null = null;
    listeners = new Map<string, (e: { data: string }) => void>();
    constructor(readonly url: string) {
      opened.push(this);
      queueMicrotask(() => this.onopen?.());
    }
    addEventListener(type: string, fn: (e: { data: string }) => void) {
      this.listeners.set(type, fn);
    }
    removeEventListener() {}
    close() {
      this.readyState = 2;
    }
  }
  (globalThis as unknown as { EventSource: unknown }).EventSource = FakeEventSource;
  return { opened };
});

// The API, by hand: installed before any module loads (the session asks `/v1/auth/me` on import).
const api = vi.hoisted(() => {
  const state = { posted: [] as { path: string; body: unknown }[], status: "waiting" };
  const program = () => ({
    id: "prg_01",
    kind: "hello.wave",
    owner_plugin: "hello",
    subject: null,
    workspace_id: "ws_1",
    active_kind: "hello.wave",
    label: "start",
    status: state.status,
    wait_reason: "human",
    ending: null,
    attempts: 0,
    last_error: "wave back to ada",
    parent_id: null,
    outcome: null,
    next_run_at: "2200-01-01T00:00:00Z",
    deadline_at: null,
    hard_deadline_at: null,
    signals: ["cancel", "wake"],
    created_by: null,
    created_at: "2026-11-09T00:00:00Z",
    updated_at: "2026-11-09T00:00:00Z",
    ended_at: null,
  });
  const events = [
    {
      seq: 0,
      label: "start",
      kind: "started",
      status: "running",
      attempt: 0,
      message: null,
      started_at: null,
      at: "2026-11-09T00:00:00Z",
    },
    {
      seq: 0,
      label: "start",
      kind: "human",
      status: "waiting",
      attempt: 1,
      message: "wave back to ada",
      started_at: "2026-11-09T00:00:01Z",
      at: "2026-11-09T00:00:01Z",
    },
  ];
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input).replace(/^https?:\/\/[^/]+/, "");
    const json = (body: unknown) =>
      new Response(JSON.stringify(body), { headers: { "content-type": "application/json" } });
    if (init?.method === "POST") {
      state.posted.push({ path, body: JSON.parse(String(init.body)) });
      state.status = "canceled";
      return json(program());
    }
    if (path.startsWith("/v1/auth/me")) {
      return json({
        account: { id: "acc_1", name: "Ada", email: "ada@acme.test" },
        workspace: { id: "ws_1", name: "Acme", slug: "acme", personal: false, permissions: [] },
        workspaces: [],
      });
    }
    if (path === "/v1/programs/prg_01/events") return json(events);
    if (path === "/v1/programs/prg_01") return json(program());
    if (path.startsWith("/v1/programs?subject=res_1")) return json([program()]);
    if (path.startsWith("/v1/programs?subject=")) return json([]);
    return new Response("{}", { status: 404 });
  }) as typeof fetch;
  return state;
});

beforeEach(() => {
  api.posted = [];
  api.status = "waiting";
});

afterEach(cleanup);

describe("ProgramTimeline", () => {
  it("shows the steps, why it waits, and a Cancel that calls the programs.cancel action", async () => {
    render(() => <ProgramTimeline subject="res_1" />);
    await waitFor(() => expect(screen.getByText("hello.wave")).toBeTruthy());
    expect(screen.getByText("Waiting for a person")).toBeTruthy();
    expect(screen.getByText("wave back to ada")).toBeTruthy();
    const cancel = screen.getByRole("button", { name: /cancel/i });
    fireEvent.click(cancel);
    await waitFor(() => expect(api.posted).toHaveLength(1));
    expect(api.posted[0]).toEqual({
      path: "/v1/actions/programs.cancel",
      body: { input: { id: "prg_01" } },
    });
    // It re-reads after the cancel: the Cancel button goes once the program has ended.
    await waitFor(() => expect(screen.queryByRole("button", { name: /cancel/i })).toBeNull());
  });

  it("follows the workspace's programs topic", async () => {
    render(() => <ProgramTimeline program="prg_01" />);
    // The program and the step it stopped at both say so.
    await waitFor(() => expect(screen.getAllByText("Waiting").length).toBe(2));
    await waitFor(() =>
      expect(stream.opened.some((s) => s.url.includes(encodeURIComponent("programs:ws_1")))).toBe(
        true,
      ),
    );
    api.status = "canceled";
    const source = stream.opened.at(-1);
    source?.listeners.get("message")?.({
      data: JSON.stringify({
        id: "e1",
        seq: 1,
        topic: "programs:ws_1",
        type: "program.transition",
        ts: "2026-11-09T00:00:02Z",
        data: { id: "prg_01", status: "canceled" },
      }),
    });
    await waitFor(() => expect(screen.getAllByText("Canceled").length).toBeGreaterThan(0));
  });

  it("says so when nothing has run for the subject", async () => {
    render(() => <ProgramTimeline subject="res_none" />);
    await waitFor(() => expect(screen.getByText("No operation has run yet.")).toBeTruthy());
  });
});
