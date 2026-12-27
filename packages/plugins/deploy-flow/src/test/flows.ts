// Flows as `GET /v1/deploy-flow/flows/{flow}` answers them, for the follow page's tests. The
// repository and the addresses are neutral examples.
import type { FlowView } from "../flow";

export function step(seq: number, op: string, subject: string, state: string, over = {}) {
  return {
    seq,
    op,
    subject,
    state,
    object: null,
    detail: {},
    error: null,
    started_at: null,
    finished_at: null,
    ...over,
  };
}

/** A flow of `acme/shop`, started by `acc_1`, with `over` applied. */
export function flowOf(over: Partial<FlowView> & Record<string, unknown> = {}): FlowView {
  return {
    id: "dfl_1",
    status: "applying",
    surface: "console",
    created_by: "acc_1",
    created_at: "2026-11-15T10:00:00Z",
    updated_at: "2026-11-15T10:00:05Z",
    finished_at: null,
    input: { detect: { repository: "fake:acme/shop" }, choices: {} },
    detection: { found: true, kind: "app", source: { host: "fake", repo: "acme/shop" } },
    findings: [],
    plan: { names: { project: "shop", environment: "production", resource: "shop" } },
    plan_hash: "0".repeat(64),
    program: "prg_1",
    result: null,
    diagnosis: null,
    steps: [
      step(1, "create_project", "shop", "done", { object: "prj_1" }),
      step(2, "create_resource", "shop", "done", { object: "res_1" }),
      step(3, "deploy", "shop", "running"),
    ],
    ...over,
  } as FlowView;
}

/** A flow that deployed, with its address. */
export const deployed = () =>
  flowOf({
    status: "succeeded",
    steps: [
      step(1, "create_project", "shop", "done", { object: "prj_1" }),
      step(2, "create_resource", "shop", "done", { object: "res_1" }),
      step(3, "deploy", "shop", "done", { object: "dpl_1" }),
    ],
    result: {
      project: "shop",
      environment: "production",
      resource: "res_1",
      deployment: "dpl_1",
      commit: "c2c2c2c2c2c2c2c2c2c2",
      address: "https://shop.example.com",
      address_reason: null,
    },
  });

/** A flow that made its objects and deployed nothing: the installation has no builder. */
export const nothingDeployed = () =>
  flowOf({
    status: "succeeded",
    steps: [
      step(1, "create_project", "shop", "done", { object: "prj_1" }),
      step(2, "create_resource", "shop", "done", { object: "res_1" }),
    ],
    result: {
      project: "shop",
      resource: "res_1",
      deployment: null,
      address: null,
      address_reason: "builder_unavailable",
    },
  });

/** A deploy that failed: the diagnosis says why and what next. */
export const diagnosed = (next = "fix_variable", over = {}) =>
  flowOf({
    status: "failed",
    steps: [
      step(1, "create_project", "shop", "done", { object: "prj_1" }),
      step(2, "create_resource", "shop", "done", { object: "res_1" }),
      step(3, "deploy", "shop", "failed", { error: "the app exited with code 1" }),
    ],
    diagnosis: {
      step: "deploy",
      deployment: "dpl_1",
      cause: "DATABASE_URL is not set",
      fix: "Set DATABASE_URL on the app, then deploy again.",
      next,
      explainer: "deploy-flow",
      ...over,
    },
  });

/** A flow that failed before its deploy: all it made was taken back. */
export const undoneAll = () =>
  flowOf({
    status: "failed",
    steps: [
      step(1, "create_project", "shop", "undone", { object: "prj_1" }),
      step(2, "create_resource", "shop", "failed", {
        error: "permission missing: resources:create",
      }),
    ],
    result: { removed: [{ op: "create_project", object: "prj_1" }], kept: [] },
  });

/**
 * A flow that failed before its deploy whose undo took nothing back: the project's removal failed
 * on its last attempt, so the undo kept it (`program.rs`), with why.
 */
export const undoneNone = () =>
  flowOf({
    status: "failed",
    steps: [
      step(1, "create_project", "shop", "done", {
        object: "prj_1",
        error: "kept: the service is unavailable",
      }),
      step(2, "create_resource", "shop", "failed", {
        error: "permission missing: resources:create",
      }),
    ],
    result: {
      removed: [],
      kept: [{ op: "create_project", object: "prj_1", why: "the service is unavailable" }],
    },
  });

/** A flow that failed before its deploy: part of what it made was taken back, the rest kept. */
export const undone = () =>
  flowOf({
    status: "failed",
    steps: [
      step(1, "create_project", "shop", "undone", { object: "prj_1" }),
      step(2, "create_resource", "shop", "failed", {
        error: "permission missing: resources:create",
      }),
    ],
    result: {
      removed: [{ op: "create_project", object: "prj_1" }],
      kept: [
        { op: "ensure_connection", object: "con_1", why: "the workspace's public connection" },
      ],
    },
  });

/** A flow canceled before its deploy. */
export const canceled = () =>
  flowOf({
    status: "canceled",
    steps: [step(1, "create_project", "shop", "undone", { object: "prj_1" })],
    result: { removed: [{ op: "create_project", object: "prj_1" }], kept: [] },
  });

/**
 * A flow canceled while its deploy ran: the undo takes nothing back after a deploy began and
 * writes no lists (`program.rs`), so the result holds none.
 */
export const canceledDuringDeploy = () =>
  flowOf({
    status: "canceled",
    steps: [
      step(1, "create_project", "shop", "done", { object: "prj_1" }),
      step(2, "create_resource", "shop", "done", { object: "res_1" }),
      step(3, "deploy", "shop", "running", { detail: { requested: 1 } }),
    ],
    result: null,
  });

/**
 * A deploy that failed without the diagnose step (its attempts ran out, or its deadline passed):
 * no diagnosis, no lists, and what the flow made stays.
 */
export const failedInDeploy = () =>
  flowOf({
    status: "failed",
    steps: [
      step(1, "create_project", "shop", "done", { object: "prj_1" }),
      step(2, "create_resource", "shop", "done", { object: "res_1" }),
      step(3, "deploy", "shop", "failed", {
        object: "dpl_1",
        detail: { requested: 1 },
        error: "the deployment did not go live in time",
      }),
    ],
    result: null,
    diagnosis: null,
  });

/** A flow its program left unfinished, ended by the daily prune: its undo did not finish. */
export const settledUndo = () =>
  flowOf({
    status: "failed",
    steps: [
      step(1, "create_project", "shop", "done", { object: "prj_1" }),
      step(2, "create_resource", "shop", "failed", { error: "the engine did not answer" }),
    ],
    result: null,
    diagnosis: { step: "undo", cause: "the create program is gone", fix: null, next: "retry" },
  });
