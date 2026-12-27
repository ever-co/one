import { describe, expect, it } from "vitest";
import {
  endedSince,
  kindLabel,
  kindOwner,
  type ProgramEvent,
  type ProgramView,
  STATUS_FILTERS,
  steps,
  subjectHref,
  topicFor,
  waiting,
  wakeable,
  words,
} from "./timeline";

function event(label: string, kind: string, attempt = 1, message: string | null = null) {
  const n = ++clock;
  const at = `2026-11-09T00:${String(n).padStart(2, "0")}:00Z`;
  return { seq: n, label, kind, status: "running", attempt, message, started_at: at, at };
}
let clock = 0;

describe("steps", () => {
  it("folds a label's retries into one step and ends it when the next begins", () => {
    clock = 0;
    const events: ProgramEvent[] = [
      event("start", "started", 0),
      event("pull", "retry", 1, "registry timeout"),
      event("pull", "retry", 2, "registry timeout"),
      event("pull", "next", 3),
      event("wait_healthy", "wait", 1),
    ];
    const folded = steps(events, { status: "waiting" });
    expect(folded.map((s) => s.label)).toEqual(["start", "pull", "wait_healthy"]);
    const pull = folded[1];
    expect(pull?.attempts).toBe(3);
    expect(pull?.error).toBe("registry timeout");
    expect(pull?.ended).toBe(folded[2]?.started);
    expect(folded.map((s) => s.state)).toEqual(["done", "done", "active"]);
  });

  it("marks the last step by how the program ended, and an overdue step", () => {
    clock = 0;
    const events: ProgramEvent[] = [
      event("start", "started", 0),
      event("boot", "wait", 1),
      event("boot", "overdue", 1),
      event("boot", "failed", 1, "deadline_exceeded"),
    ];
    const folded = steps(events, { status: "failed" });
    expect(folded.at(-1)).toMatchObject({
      label: "boot",
      state: "failed",
      overdue: true,
      error: "deadline_exceeded",
    });
    expect(steps(events, { status: "canceled" }).at(-1)?.state).toBe("canceled");
    expect(steps(events, { status: "succeeded" }).at(-1)?.state).toBe("done");
  });

  it("starts a new step when a label is entered again after another", () => {
    clock = 0;
    const events = [event("check", "wait"), event("apply", "next"), event("check", "wait")];
    expect(steps(events).map((s) => s.label)).toEqual(["check", "apply", "check"]);
  });
});

describe("words", () => {
  it("names the topic and why a program waits", () => {
    expect(topicFor("01J9")).toBe("programs:01J9");
    expect(waiting({ status: "waiting", wait_reason: "human" })).toBe("Waiting for a person");
    expect(waiting({ status: "waiting", wait_reason: "window" })).toContain("maintenance window");
    expect(waiting({ status: "running", wait_reason: null })).toBeNull();
  });
});

describe("words", () => {
  it("says a kind as people say it", () => {
    expect(kindLabel("deployments.rollout")).toBe("Rollout");
    expect(kindLabel("hello.wave")).toBe("Wave");
    expect(kindLabel("backups.verify_restore")).toBe("Verify restore");
    expect(kindLabel("standalone")).toBe("Standalone");
    // A server string is never a table key.
    expect(kindLabel("constructor")).toBe("Constructor");
    expect(kindOwner("deployments.rollout")).toBe("deployments");
    expect(kindOwner("standalone")).toBe("");
    expect(words("wait_healthy")).toBe("Wait healthy");
    expect(words("pull-image")).toBe("Pull image");
  });

  it("links a subject to its page when it has one", () => {
    expect(subjectHref("res_01JC0000000000000000000001")).toBe("/r/res_01JC0000000000000000000001");
    expect(subjectHref("prg_01")).toBe("/operations/prg_01");
    expect(subjectHref("ws_1")).toBeNull();
    expect(subjectHref("res_../x")).toBeNull();
    expect(subjectHref(null)).toBeNull();
  });

  it("offers every status the API filters by", () => {
    expect(STATUS_FILTERS.map((f) => f.value)).toEqual([
      "",
      "active",
      "running",
      "waiting",
      "succeeded",
      "failed",
      "canceled",
    ]);
  });

  it("finds what ended between two snapshots", () => {
    const p = (id: string) => ({ id }) as ProgramView;
    expect(endedSince([p("a"), p("b"), p("c")], [p("b"), p("d")]).map((x) => x.id)).toEqual([
      "a",
      "c",
    ]);
    expect(endedSince([], [p("a")])).toEqual([]);
  });
});

describe("wakeable", () => {
  const p = (status: string, wait_reason: string | null, signals: string[]) =>
    ({ status, wait_reason, signals }) as Pick<ProgramView, "status" | "wait_reason" | "signals">;
  it("offers Resume only where a person can resume it", () => {
    expect(wakeable(p("waiting", "human", ["cancel", "wake"]))).toBe(true);
    expect(wakeable(p("waiting", "window", ["wake"]))).toBe(true);
    // Controls: a retry resumes by itself, a program that does not accept wake, one that runs.
    expect(wakeable(p("waiting", "retry", ["wake"]))).toBe(false);
    expect(wakeable(p("waiting", "human", ["cancel"]))).toBe(false);
    expect(wakeable(p("running", null, ["wake"]))).toBe(false);
  });
});
