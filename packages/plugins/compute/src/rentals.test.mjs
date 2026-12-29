import assert from "node:assert/strict";
import { test } from "node:test";
import {
  availableOrders,
  commitRequest,
  machineSizes,
  maxSeconds,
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
