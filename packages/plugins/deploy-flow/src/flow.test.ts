import { describe, expect, it } from "vitest";
import {
  deployBegan,
  endingOf,
  flowChip,
  moving,
  nextStep,
  opWords,
  reasonWords,
  stepChip,
  stepsOf,
  subjectOf,
  takenShare,
} from "./flow";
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
} from "./test/flows";

/** An object whose `toString` is data: `String()` and template literals throw on it. */
const NO_STRING = JSON.parse('{"toString": 0}') as unknown;

describe("a flow in words", () => {
  it("names each operation, and an unknown one as itself", () => {
    expect(opWords("create_project", "shop")).toBe("Create the project shop");
    expect(opWords("register_trigger", "acme/shop")).toBe("Deploy every push to acme/shop");
    expect(opWords("ensure_connection", "")).toBe("Connect to the Git host");
    expect(opWords("constructor", "x")).toBe("constructor x");
    expect(opWords("__proto__", "")).toBe("__proto__");
  });

  it("gives every step state a chip, and an unknown one its own words", () => {
    expect(stepChip("running")).toEqual({ domain: "step", state: "active" });
    expect(stepChip("undone")).toMatchObject({ tone: "warning", label: "Taken back" });
    expect(stepChip("hasOwnProperty")).toEqual({ tone: "neutral", label: "hasOwnProperty" });
    expect(flowChip("applying")).toEqual({ domain: "program", state: "running" });
    expect(flowChip("")).toEqual({ tone: "neutral", label: "Unknown" });
  });

  it("says why nothing was deployed", () => {
    expect(reasonWords("builder_unavailable")).toMatch(/^this installation has no builder yet/);
    expect(reasonWords("valueOf")).toBe("valueOf");
  });

  it("tells each ending apart", () => {
    expect(endingOf(flowOf()).kind).toBe("running");
    expect(endingOf(deployed())).toMatchObject({
      kind: "deployed",
      address: "https://shop.example.com",
      project: "shop",
    });
    expect(endingOf(nothingDeployed())).toMatchObject({ kind: "nothing_deployed" });
    expect(endingOf(diagnosed("retry"))).toMatchObject({
      kind: "diagnosed",
      resource: "res_1",
      diagnosis: { next: "retry", cause: "DATABASE_URL is not set" },
    });
    expect(endingOf(undone())).toMatchObject({
      kind: "failed",
      began: false,
      failed: { op: "create_resource", error: "permission missing: resources:create" },
      taken: { removed: [{ op: "create_project", object: "prj_1" }] },
    });
    expect(endingOf(flowOf({ status: "detected" }))).toEqual({
      kind: "not_started",
      status: "detected",
    });
    expect(endingOf(flowOf({ status: "pausing" }))).toEqual({ kind: "unknown", status: "pausing" });
  });

  it("tells how much of what it made an undo took back, from its lists", () => {
    const made = { op: "create_project", object: "prj_1", why: "" };
    const kept = { op: "create_resource", object: "res_1", why: "the service is unavailable" };
    expect(takenShare({ removed: [made], kept: [] })).toBe("all");
    expect(takenShare({ removed: [made], kept: [kept] })).toBe("part");
    expect(takenShare({ removed: [], kept: [kept] })).toBe("none");
    expect(takenShare({ removed: [], kept: [] })).toBe("nothing");
  });

  it("says something was taken back only when the undo's lists say so, before the deploy began", () => {
    expect(endingOf(canceled())).toMatchObject({ kind: "canceled", began: false });
    expect(endingOf(canceled())).not.toMatchObject({ taken: null });
    expect(endingOf(canceledDuringDeploy())).toEqual({
      kind: "canceled",
      began: true,
      taken: null,
    });
    expect(endingOf(failedInDeploy())).toMatchObject({ kind: "failed", began: true, taken: null });
    // Lists a deploy that began would not have written are not believed.
    const raced = failedInDeploy();
    raced.result = { removed: [{ op: "create_project", object: "prj_1" }], kept: [] };
    expect(endingOf(raced)).toMatchObject({ taken: null });
    // No lists, no deploy: nothing is said to be taken back either.
    expect(endingOf(flowOf({ status: "canceled", steps: [], result: null }))).toEqual({
      kind: "canceled",
      began: false,
      taken: null,
    });
    expect(endingOf(settledUndo())).toEqual({
      kind: "cleanup_unfinished",
      cause: "the create program is gone",
    });
  });

  it("decides the deploy began as the server does", () => {
    const deploy = (state: string, over = {}) =>
      stepsOf(flowOf({ steps: [step(1, "deploy", "shop", state, over)] }));
    expect(deployBegan(deploy("pending"))).toBe(false);
    expect(deployBegan(deploy("running"))).toBe(true);
    expect(deployBegan(deploy("done"))).toBe(true);
    expect(deployBegan(deploy("failed"))).toBe(true);
    expect(deployBegan(deploy("pending", { object: "dpl_1" }))).toBe(true);
    expect(deployBegan(deploy("pending", { detail: { requested: 2 } }))).toBe(true);
    expect(deployBegan(deploy("pending", { detail: { requested: null } }))).toBe(true);
    // Another step that ran is not the deploy.
    expect(
      deployBegan(stepsOf(flowOf({ steps: [step(1, "create_project", "shop", "done")] }))),
    ).toBe(false);
  });

  it("polls only a flow that moves on its own", () => {
    expect(moving("applying")).toBe(true);
    expect(moving("pausing")).toBe(true);
    for (const status of ["detected", "planned", "succeeded", "failed", "canceled"]) {
      expect(moving(status)).toBe(false);
    }
  });

  it("a deployment of a flow that succeeded is what makes it deployed", () => {
    const flow = deployed();
    (flow.result as Record<string, unknown>).deployment = null;
    expect(endingOf(flow).kind).toBe("nothing_deployed");
  });

  it("reads data of any shape as text, never as a broken page", () => {
    const hostile = flowOf({
      steps: [{ seq: "1", op: NO_STRING, subject: 5, state: null }, "a step", null],
      detection: null,
      input: { repository: NO_STRING },
      result: NO_STRING,
      diagnosis: [],
    });
    const steps = stepsOf(hostile);
    expect(steps).toHaveLength(3);
    expect(steps.map((s) => s.op)).toEqual(["", "", ""]);
    expect(subjectOf(hostile)).toBe("dfl_1");
    expect(endingOf({ ...hostile, status: "failed" })).toMatchObject({
      kind: "failed",
      taken: null,
    });
    expect(endingOf({ ...hostile, status: "succeeded" }).kind).toBe("nothing_deployed");
  });

  it("each next goes to its object, or to the docs when the object is unknown", () => {
    expect(nextStep("fix_variable", "shop", "")).toMatchObject({
      href: "/projects/shop/variables",
    });
    expect(nextStep("fix_variable", "", "").kind).toBe("docs");
    expect(nextStep("change_port", "", "res_1")).toMatchObject({ href: "/r/res_1/processes" });
    expect(nextStep("retry", "", "").kind).toBe("retry");
    expect(nextStep("ask_operator", "shop", "res_1")).toMatchObject({
      kind: "docs",
      label: "Who to ask",
    });
    // A project named with a path is one segment of the address.
    expect(nextStep("fix_variable", "../admin", "")).toMatchObject({
      href: "/projects/..%2Fadmin/variables",
    });
  });
});
