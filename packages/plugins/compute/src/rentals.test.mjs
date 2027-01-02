import assert from "node:assert/strict";
import { test } from "node:test";
import {
  approvalRows,
  approvalsEnabled,
  availableOrders,
  canCommit,
  commitRequest,
  currentDelivery,
  decisionRequest,
  deliverySummary,
  intervalDates,
  machineSizes,
  maxSeconds,
  pendingUsage,
  quoteBody,
  resourcePath,
  simulationEnabled,
  stopAction,
  timeBoundary,
  usageView,
  usd,
} from "./rentals.ts";

const catalog = {
  enabled: true,
  mode: "simulation",
  currency: "USD",
  region: "test-1",
  imageId: "linux-test",
  sizes: [
    { id: "c4", diskGiB: 32 },
    { id: "c8", diskGiB: 64 },
    { id: "c16", diskGiB: 128 },
  ],
};
const options = { seconds: 7, size: "c8", repository: " team/repo ", jobRef: " job-1 ", gib: 64 };
const vm = { id: "vm_1", kind: "vm", state: "ready", size: "c8" };
const snapshot = { id: "copy_1", kind: "snapshot", state: "ready", size: "c8" };
const runner = { id: "job_1", kind: "runner", state: "running" };

test("only an enabled USD simulator may render creation or lifecycle controls", () => {
  assert.ok(simulationEnabled(catalog));
  for (const change of [{ enabled: false }, { mode: "paid" }, { currency: "EUR" }]) {
    assert.equal(simulationEnabled({ ...catalog, ...change }), false);
  }
});

test("only browser managers on a simulator requiring agent approval see the queue", () => {
  const enabled = { ...catalog, agentApprovalRequired: true };
  assert.equal(approvalsEnabled(enabled, true, false), true);
  assert.equal(approvalsEnabled(enabled, false, false), false);
  assert.equal(approvalsEnabled(enabled, true, true), false);
  assert.equal(approvalsEnabled(enabled, true, undefined), false);
  for (const change of [{ enabled: false }, { mode: "live" }, { agentApprovalRequired: false }])
    assert.equal(approvalsEnabled({ ...enabled, ...change }, true, false), false);
  assert.equal(approvalsEnabled(catalog, true, false), false);
});

const pending = {
  mode: "simulation",
  operation: "create",
  intent: quoteBody(catalog, { action: "vm" }, options),
  approval: "pending",
  requester: { kind: "key", accountId: "acc_test", extra: "private" },
  quoteId: "quote_test",
  expiresAt: "2027-01-02T03:04:05Z",
  currency: "USD",
  nanoUsdPerSecond: "6000",
  totalNanoUsd: "42000",
  rateVersion: "test-1",
};
const reviewRow = (change = {}) =>
  approvalRows({ mode: "simulation", items: [{ ...pending, ...change }] })[0];

const waitingApproval = {
  ...pending,
  approval: "approved",
  operationId: "op_one",
  queuedDelivery: true,
  placementWindowSeconds: 120,
  placementDeadline: "2027-01-02T03:05:05Z",
};
const waitingRows = (change = {}) =>
  approvalRows({
    mode: "simulation",
    items: [],
    queued: [{ ...waitingApproval, ...change }],
  });

test("withdrawal binds the original order, quote and amount even after the quote expires", () => {
  const rows = waitingRows();
  const [row] = rows;
  assert.equal(row.placement.operationId, "op_one");
  const now = Date.parse(waitingApproval.expiresAt) + 1;
  assert.deepEqual(decisionRequest(row, "withdraw", rows, now), {
    path: "/v1/compute/rentals/quotes/quote_test/decide",
    body: { decision: "withdraw", operationId: "op_one", maxNanoUsd: "42000" },
  });
  for (const decision of ["approve", "reject"])
    assert.throws(() => decisionRequest(row, decision, rows, 0));
  const unused = reviewRow({ approval: "approved" });
  assert.throws(() => decisionRequest(unused, "withdraw", [unused], 0));
});

test("an older review cannot authorize withdrawing a different or already placed order", () => {
  const [row] = waitingRows();
  for (const next of [
    [],
    [reviewRow({ approval: "approved" })],
    waitingRows({ placementDeadline: "2027-01-02T03:05:06Z" }),
    waitingRows({ operationId: "op_two" }),
    waitingRows({ totalNanoUsd: "84000" }),
  ]) {
    assert.throws(() => decisionRequest(row, "withdraw", next, 0), /queue changed/);
  }
});

test("the queue rejects ambiguous or incomplete placement information", () => {
  for (const change of [
    { operationId: " " },
    { placementDeadline: "unknown" },
    { approval: "pending" },
    { queuedDelivery: false },
  ])
    assert.throws(() => waitingRows(change));
  assert.throws(() =>
    approvalRows({ mode: "simulation", items: [pending], queued: [waitingApproval] }),
  );
  assert.throws(() => approvalRows({ mode: "simulation", items: [], queued: null }));
});

const agentLimits = {
  scope: "workspace-account",
  perOrderNanoUsd: "1800000",
  budgetNanoUsd: "2000000",
  maxConcurrent: 2,
  maxSeconds: 600,
};

test("limited commitments require both permissions and only a session can review", () => {
  const limited = { ...catalog, agentApprovalRequired: true, agentLimits };
  assert.equal(canCommit(catalog, true, false), true);
  for (const [manage, spend] of [
    [false, true],
    [true, false],
    [false, false],
    [true, true],
  ]) {
    assert.equal(canCommit(limited, manage, spend), manage && spend);
    assert.equal(approvalsEnabled(limited, manage, false, spend), manage && spend);
    assert.equal(approvalsEnabled(limited, manage, true, spend), false);
    assert.equal(approvalsEnabled(limited, manage, undefined, spend), false);
  }
});

test("review binds each limit shown to the manager, including the account ceiling", () => {
  const row = reviewRow({ agentLimits });
  assert.equal(
    row.limits,
    "$0.002 across this account’s keys · $0.0018 per order · 2 active at once · 600 s maximum",
  );
  assert.deepEqual(decisionRequest(row, "approve", [row], 0).body, {
    decision: "approve",
    maxNanoUsd: "42000",
  });
  for (const change of [
    { maxConcurrent: 1 },
    { maxSeconds: 599 },
    { perOrderNanoUsd: "1799999" },
    { budgetNanoUsd: "2000001" },
  ]) {
    const changed = reviewRow({ agentLimits: { ...agentLimits, ...change } });
    assert.throws(() => decisionRequest(row, "approve", [changed], 0), /queue changed/);
  }
  assert.throws(() => decisionRequest(row, "approve", [reviewRow()], 0), /queue changed/);
  for (const change of [
    { maxConcurrent: 0 },
    { maxConcurrent: 257 },
    { maxSeconds: 2.5 },
    { maxSeconds: 2678401 },
    { scope: "key" },
    { budgetNanoUsd: "100000000001" },
    { budgetNanoUsd: "2e6" },
    { perOrderNanoUsd: "2000001" },
    { perOrderNanoUsd: "0" },
    { perOrderNanoUsd: 1800000 },
  ])
    assert.throws(() => reviewRow({ agentLimits: { ...agentLimits, ...change } }));
});

test("personal key budget uses the server's committed amount independently of team totals", () => {
  const usage = {
    mode: "simulation",
    currency: "USD",
    limitNanoUsd: "100000000000",
    accruedNanoUsd: "200000",
    heldNanoUsd: "0",
    availableNanoUsd: "99999800000",
    items: [],
    agentBudget: {
      limits: agentLimits,
      committedNanoUsd: "183000",
      availableNanoUsd: "1817000",
      active: 0,
    },
  };
  const budget = usageView(usage).agentBudget;
  assert.deepEqual(budget, {
    limits: reviewRow({ agentLimits }).limits,
    available: "$0.001817",
    committed: "$0.000183",
    active: 0,
  });
  assert.equal(usageView({ ...usage, agentBudget: undefined }).agentBudget, undefined);
});

test("approval describes all five intents without forwarding requester metadata", () => {
  assert.deepEqual(reviewRow(), {
    operation: "Create VM · c8 · image linux-test",
    terms: "test-1 · 7 s · $0.000006/s · test-1",
    quoteId: "quote_test",
    requester: "API key · account acc_test",
    expiresAt: pending.expiresAt,
    approval: "pending",
    totalNanoUsd: "42000",
    maximum: "$0.000042",
  });
  for (const [action, source, expected] of [
    ["start", vm, "Start VM vm_1 · c8"],
    ["restore", snapshot, "Restore snapshot copy_1 as VM · c8"],
    ["runner", undefined, "Run CI job · team/repo · job-1 · c8"],
    ["snapshot", vm, "Snapshot VM vm_1 · up to 64 GiB"],
  ]) {
    const intent = quoteBody(catalog, { action, source }, options);
    const row = reviewRow({ operation: action, intent });
    assert.equal(row.operation, expected);
  }
  for (const kind of ["assistant", "workflow"])
    assert.equal(
      reviewRow({ requester: { kind, accountId: "abc" } }).requester,
      `${kind} · account abc`,
    );
});

test("decisions bind the exact quote maximum, stop at expiry and allow revocation", () => {
  const expiry = Date.parse(pending.expiresAt);
  const row = reviewRow({ quoteId: "id/extra", totalNanoUsd: "9007199254740993" });
  const path = "/v1/compute/rentals/quotes/id%2Fextra/decide";
  for (const decision of ["approve", "reject"]) {
    assert.deepEqual(decisionRequest(row, decision, [{ ...row }], expiry - 1), {
      path,
      body: { decision, maxNanoUsd: "9007199254740993" },
    });
    assert.throws(() => decisionRequest(row, decision, [row], expiry));
  }
  const approved = { ...row, approval: "approved" };
  assert.throws(() => decisionRequest(approved, "approve", [approved], expiry - 1));
  assert.deepEqual(decisionRequest(approved, "reject", [approved], expiry - 1), {
    path,
    body: { decision: "reject", maxNanoUsd: "9007199254740993" },
  });
});

test("a missing or changed queue after confirmation blocks the decision", () => {
  const row = reviewRow();
  for (const latest of [
    null,
    [],
    [reviewRow({ approval: "approved" })],
    [reviewRow({ totalNanoUsd: "43000" })],
    [reviewRow({ quoteId: "another" })],
    [reviewRow({ requester: { kind: "key", accountId: "another" } })],
    [reviewRow({ intent: { ...pending.intent, seconds: 8 } })],
  ]) {
    assert.throws(() => decisionRequest(row, "reject", latest, 0), /queue changed/);
  }
});

test("untrusted, incomplete or incompatible quotes cannot be reviewed", () => {
  assert.throws(() => approvalRows({ mode: "live", items: [pending] }));
  for (const change of [
    { mode: "live" },
    { approval: "rejected" },
    { currency: "EUR" },
    { totalNanoUsd: 4 },
    { nanoUsdPerSecond: "-1" },
    { expiresAt: "never" },
    { operation: "restore" },
    { operation: "unknown" },
    { requester: { kind: "user" } },
    { intent: { ...pending.intent, imageId: "" } },
  ])
    assert.throws(() => reviewRow(change));
});

const delivery = { queuedDelivery: true, placementWindowSeconds: 120 };
const waiting = {
  state: "queued",
  queuedAt: "2026-01-01T10:00:00Z",
  placementDeadline: "2026-01-01T10:02:00Z",
  heldNanoUsd: "42000",
  accruedNanoUsd: "0",
  releasedNanoUsd: "0",
  billedSeconds: 0,
};

test("all five operations show the quoted delivery window without changing the order body", () => {
  assert.equal(deliverySummary(catalog), undefined);
  assert.ok(currentDelivery(catalog));
  assert.ok(currentDelivery({ ...catalog, queuedDelivery: false }));
  for (const [action, source] of [
    ["vm", undefined],
    ["runner", undefined],
    ["snapshot", vm],
    ["start", vm],
    ["restore", snapshot],
  ]) {
    const order = { action, source };
    const intent = quoteBody({ ...catalog, ...delivery }, order, options);
    const quote = { ...delivery, operation: action === "vm" ? "create" : action, intent };
    const row = reviewRow(quote);
    assert.match(row.delivery, /120 s placement window/);
    assert.match(row.delivery, /holds simulated credit/);
    assert.match(row.delivery, /Usage starts on delivery/);
    assert.ok(currentDelivery({ ...catalog, ...delivery }, row.delivery));
    assert.deepEqual(
      commitRequest(order, { ...pending, ...quote }, "retry"),
      commitRequest(order, pending, "retry"),
    );
  }
});

test("a manager cannot approve a changed delivery mode or window", () => {
  const row = reviewRow(delivery);
  const other = { ...delivery, placementWindowSeconds: 90 };
  const queued = { ...catalog, ...delivery };
  assert.equal(decisionRequest(row, "approve", [row], 0, queued).body.maxNanoUsd, "42000");
  for (const stale of [catalog, { ...catalog, ...other }]) {
    assert.throws(() => decisionRequest(row, "approve", [row], 0, stale), /queue changed/);
    assert.equal(decisionRequest(row, "reject", [row], 0, stale).body.decision, "reject");
  }
  for (const latest of [reviewRow(), reviewRow(other)]) {
    assert.throws(() => decisionRequest(row, "approve", [latest], 0, queued), /queue changed/);
  }
  for (const malformed of [
    { queuedDelivery: true },
    { placementWindowSeconds: 120 },
    { ...delivery, queuedDelivery: "true" },
    ...[0, -1, 0.1, "120", NaN].map((placementWindowSeconds) => ({
      ...delivery,
      placementWindowSeconds,
    })),
  ]) {
    assert.throws(() => reviewRow(malformed), /placement window/);
    assert.equal(currentDelivery({ ...catalog, ...malformed }, row.delivery), false);
  }
});

test("waiting orders show holds, remain polled after the placement deadline and restrict actions", () => {
  for (const [resource, action] of [
    [vm, "stop"],
    [runner, "cancel"],
    [snapshot, undefined],
  ]) {
    const row = { ...resource, ...waiting };
    assert.deepEqual(timeBoundary(row), {
      label: "Placement deadline",
      at: waiting.placementDeadline,
      active: true,
    });
    assert.deepEqual(intervalDates(row), [
      { label: "Queued", at: waiting.queuedAt },
      { label: "Placement deadline", at: waiting.placementDeadline },
    ]);
    assert.deepEqual(pendingUsage(row), {
      label: "Waiting for delivery",
      detail: "Held $0.000042",
    });
    assert.equal(stopAction(row), action);
    assert.deepEqual(availableOrders(row), []);
  }
  assert.deepEqual(intervalDates({ state: "queued", queuedAt: "invalid" }), []);
  assert.ok(timeBoundary({ state: "queued" }).active);
  assert.equal(timeBoundary({ ...waiting, placementDeadline: "invalid" }).at, undefined);
});

test("unsuccessful placement reports a release without a fictitious start or usage deadline", () => {
  for (const state of ["failed", "cancelled"]) {
    const row = {
      ...runner,
      ...waiting,
      state,
      endedAt: waiting.placementDeadline,
      releasedNanoUsd: "42000",
      heldNanoUsd: "0",
    };
    assert.deepEqual(intervalDates(row), [
      { label: "Queued", at: waiting.queuedAt },
      { label: "Ended", at: row.endedAt },
    ]);
    assert.equal(pendingUsage(row).detail, "Released $0.000042");
    assert.equal(timeBoundary(row).active, false);
    assert.equal(stopAction(row), undefined);
    assert.deepEqual(availableOrders(row), []);
  }
});

test("usage time begins on delivery and old immediate intervals retain their dates", () => {
  const row = {
    ...runner,
    startedAt: "2026-01-01T10:00:35Z",
    deadline: "2026-01-01T10:01:35Z",
  };
  const immediate = [
    { label: "Started", at: row.startedAt },
    { label: "Until", at: row.deadline },
  ];
  assert.deepEqual(intervalDates(row), immediate);
  const delivered = { ...waiting, ...row };
  assert.deepEqual(intervalDates(delivered), [
    { label: "Queued", at: waiting.queuedAt },
    ...immediate,
  ]);
  assert.equal(timeBoundary(delivered).at, row.deadline);
  const cancelled = { ...delivered, state: "cancelled", endedAt: "2026-01-01T10:00:40Z" };
  assert.equal(intervalDates(cancelled).at(-1).at, cancelled.endedAt);
  for (const interval of [row, delivered, cancelled])
    assert.equal(pendingUsage(interval), undefined);
});

test("early stop replaces the original deadline and terminal rows stop polling", () => {
  const active = { ...vm, deadline: "2026-01-02T00:00:00Z" };
  const stopped = {
    ...active,
    state: "stopped",
    endedAt: "2026-01-01T10:00:00Z",
    recoverUntil: "2026-01-04T10:00:00Z",
  };
  assert.equal(timeBoundary(active).at, active.deadline);
  assert.equal(timeBoundary(stopped).at, stopped.recoverUntil);
  assert.deepEqual(timeBoundary({ ...stopped, state: "expired" }), {
    label: "Ended",
    at: stopped.endedAt,
    active: false,
  });
});

test("dollars preserve nanodollars, large integers and exact hourly rates", () => {
  assert.equal(usd("0"), "$0.00");
  assert.equal(usd("7"), "$0.000000007");
  assert.equal(usd("10000000"), "$0.01");
  assert.equal(usd("9007199254740993"), "$9007199.254740993");
  assert.equal(usd("2778", 3600), "$0.0100008");
});

test("usage keeps every restart and displays server totals without rounding to cents", () => {
  const usage = {
    mode: "simulation",
    currency: "USD",
    asOf: "2026-01-03T00:00:00Z",
    limitNanoUsd: "1000000000",
    accruedNanoUsd: "6007",
    heldNanoUsd: "3000",
    availableNanoUsd: "999990993",
    items: [
      { ...vm, operationId: "op_restart", accruedNanoUsd: "3000" },
      { ...snapshot, operationId: "op_copy", accruedNanoUsd: "7" },
      { ...vm, operationId: "op_first", accruedNanoUsd: "3000" },
    ],
  };
  const view = usageView(usage);
  assert.deepEqual(view.totals, [
    { label: "Accrued", value: "$0.000006007" },
    { label: "Held", value: "$0.000003" },
    { label: "Available", value: "$0.999990993" },
  ]);
  assert.equal(view.limit, "$1.00");
  assert.deepEqual(view.periods, []); // Older simulators still show totals and intervals.
  assert.deepEqual(
    view.intervals.map((row) => row.operationId),
    ["op_restart", "op_copy", "op_first"],
  );
  assert.equal(usageView(null), null);
  assert.equal(usageView({ ...usage, mode: "live" }), null);
  assert.equal(usageView({ ...usage, currency: "EUR" }), null);
});

test("monthly usage preserves UTC order and keeps prior fractions out of new usage", () => {
  const usage = {
    mode: "simulation",
    currency: "USD",
    limitNanoUsd: "1000000000",
    accruedNanoUsd: "10002007",
    heldNanoUsd: "0",
    availableNanoUsd: "989997993",
    items: [],
    periods: [
      {
        month: "2027-01",
        vmNanoUsd: "4000000",
        runnerNanoUsd: "1000000",
        snapshotNanoUsd: "7",
        accruedNanoUsd: "5000007",
        openingRemainderNanoUsd: "5002000",
        wholeCents: "1",
        remainderNanoUsd: "2007",
      },
      {
        month: "2026-12",
        vmNanoUsd: "5002000",
        runnerNanoUsd: "0",
        snapshotNanoUsd: "0",
        accruedNanoUsd: "5002000",
        openingRemainderNanoUsd: "0",
        wholeCents: "0",
        remainderNanoUsd: "5002000",
      },
    ],
  };
  assert.deepEqual(usageView(usage).periods, [
    {
      month: "2027-01",
      vm: "$0.004",
      runner: "$0.001",
      snapshot: "$0.000000007",
      total: "$0.005000007",
      remainder: "$0.000002007",
    },
    {
      month: "2026-12",
      vm: "$0.005002",
      runner: "$0.00",
      snapshot: "$0.00",
      total: "$0.005002",
      remainder: "$0.005002",
    },
  ]);
  assert.deepEqual(usageView({ ...usage, periods: [] }).periods, []);
});

test("new quotes only contain fields appropriate to their resource", () => {
  const common = { seconds: 7, region: "test-1" };
  assert.deepEqual(quoteBody(catalog, { action: "vm" }, options), {
    ...common,
    kind: "vm",
    size: "c8",
    imageId: "linux-test",
  });
  assert.deepEqual(quoteBody(catalog, { action: "runner" }, options), {
    ...common,
    kind: "runner",
    size: "c8",
    repository: "team/repo",
    jobRef: "job-1",
  });
  assert.deepEqual(quoteBody(catalog, { action: "snapshot", source: vm }, options), {
    ...common,
    kind: "snapshot",
    sourceId: vm.id,
    gib: 64,
  });
  assert.equal(maxSeconds({ action: "runner" }), 21600);
  assert.equal(maxSeconds({ action: "vm" }), 2678400);
});

test("restart and restore pin their source and restrict eligible sizes", () => {
  const restart = { action: "start", source: { ...vm, state: "stopped" } };
  const restore = { action: "restore", source: snapshot };
  assert.deepEqual(machineSizes(restart, catalog.sizes), catalog.sizes.slice(1, 2));
  assert.deepEqual(machineSizes(restore, catalog.sizes), catalog.sizes.slice(1));
  for (const order of [restart, restore]) {
    assert.deepEqual(quoteBody(catalog, order, options), {
      seconds: 7,
      region: "test-1",
      kind: "vm",
      size: "c8",
      sourceId: order.source.id,
      operation: order.action,
    });
  }
});

test("retry uses unchanged request key and exact ceiling on the bound route", () => {
  const quote = { quoteId: "quote_1", totalNanoUsd: "9007199254740993", other: 42 };
  for (const [action, source, route] of [
    ["vm", undefined, "rentals"],
    ["runner", undefined, "runners"],
    ["snapshot", vm, "snapshots"],
    ["start", vm, "rentals/vm_1/start"],
    ["restore", snapshot, "snapshots/copy_1/restore"],
  ]) {
    const order = { action, source };
    const request = commitRequest(order, quote, "intent-1");
    assert.deepEqual(request, {
      path: `/v1/compute/${route}`,
      body: { quoteId: "quote_1", requestKey: "intent-1", maxNanoUsd: "9007199254740993" },
    });
    assert.deepEqual(commitRequest(order, quote, "intent-1"), request);
  }
  assert.equal(resourcePath({ ...vm, id: "id/extra" }), "/v1/compute/rentals/id%2Fextra");
});

test("actions follow the server lifecycle and exclude completed or unknown states", () => {
  assert.equal(stopAction(vm), "stop");
  assert.equal(stopAction(runner), "cancel");
  assert.equal(stopAction(snapshot), undefined);
  assert.equal(availableOrders(snapshot)[0].action, "restore");
  assert.equal(availableOrders(vm)[0].action, "snapshot");
  assert.equal(availableOrders({ ...vm, state: "stopped" })[0].action, "start");
  for (const row of [vm, snapshot, runner]) {
    for (const state of ["cancelled", "completed", "unknown"]) {
      assert.deepEqual(availableOrders({ ...row, state }), []);
      assert.equal(stopAction({ ...row, state }), undefined);
    }
  }
});
