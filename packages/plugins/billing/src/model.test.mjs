// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import {
  ACTIVITY_EVENTS,
  allowanceLabel,
  builderNote,
  cancellable,
  capError,
  clusterLabel,
  clusterLine,
  dollarsInput,
  featureLabel,
  fill,
  HEARTBEAT_MS,
  IDLE_AFTER_MS,
  includedSummary,
  isBuilderUi,
  meterHint,
  meterLabel,
  money,
  overAllowance,
  parseDollars,
  paused,
  planAction,
  planRank,
  price,
  providerLabel,
  quantity,
  redirectTarget,
  sentence,
  shouldBeat,
  standingView,
  statusView,
  topUpError,
  unpaidCapNote,
  usageNote,
} from "./model.ts";

const hobby = {
  key: "hobby",
  name: "Hobby",
  description: "",
  price_minor: 0,
  paid: false,
  builder_hour_micro_usd: 0,
  limits: { builders: 1 },
  self_serve: false,
  included: { runner_seconds: 3600, hosting_minutes: 44640 },
  features: [],
};
// D18 refined (spec 013): Pro has no flat price; builders pay by the active hour.
const pro = {
  ...hobby,
  key: "pro",
  name: "Pro",
  price_minor: 0,
  paid: true,
  builder_hour_micro_usd: 100_000,
  limits: {},
  self_serve: true,
};
const enterprise = {
  ...pro,
  key: "enterprise",
  name: "Enterprise",
  price_minor: null,
  self_serve: false,
};
const plans = [hobby, pro, enterprise];
const rates = {
  builder_hour_micro_usd: 100_000,
  byo_server_month_minor: 300,
  node_month_minor: 300,
  hours_per_month: 730,
  cluster_minimum_minor: 1000,
};

test("money is cents, shown as dollars; plans are priced by time", () => {
  assert.equal(money(0), "$0.00");
  assert.equal(money(123450), "$1,234.50");
  assert.equal(money(null), "—");
  assert.equal(price(hobby), "Free");
  assert.equal(price(pro), "$0.10 / active builder hour");
  assert.equal(price(enterprise), "Contact sales");
  assert.equal(price({ price_minor: 0 }), "Free", "a plan the server does not call paid");
  for (const plan of plans) assert.ok(!price(plan).includes("/month"), price(plan));
});

test("typed dollars become cents, exactly", () => {
  assert.equal(parseDollars("100"), 10000);
  assert.equal(parseDollars("$1,000.5"), 100050);
  assert.equal(parseDollars("0.07"), 7);
  assert.equal(parseDollars("12.345"), null);
  assert.equal(parseDollars("-5"), null);
  assert.equal(parseDollars("abc"), null);
  assert.equal(parseDollars(""), null);
  assert.equal(dollarsInput(10000), "100");
  assert.equal(dollarsInput(1250), "12.50");
});

test("cap and top-up bounds match the server", () => {
  assert.equal(capError(0), null);
  assert.equal(capError(100_000_000), null);
  assert.match(capError(100_000_001), /between/);
  assert.match(capError(null), /Enter/);
  assert.equal(topUpError(500), null);
  assert.equal(topUpError(1_000_000), null);
  assert.match(topUpError(499), /\$5\.00 and \$10,000\.00/);
  assert.match(topUpError(1_000_001), /between/);
});

test("meters read as time or dollars", () => {
  assert.equal(quantity("runner_seconds", 45), "45s");
  assert.equal(quantity("runner_seconds", 720), "12 min");
  assert.equal(quantity("runner_seconds", 3600), "1 h");
  assert.equal(quantity("runner_seconds", 11_100), "3h 05m");
  assert.equal(quantity("runner_seconds", 6_000_000), "1,666.7 h");
  assert.equal(quantity("hosting_minutes", 44_640), "744 h");
  assert.equal(quantity("node_minutes", 30), "30 min");
  assert.equal(quantity("ai_cost_micro_usd", 420_000), "$0.42");
  assert.equal(quantity("ai_cost_micro_usd", 3), "<$0.01");
  assert.equal(quantity("ai_cost_micro_usd", 0), "$0.00");
  assert.equal(quantity("builder_seconds", 5400), "1h 30m");
  assert.equal(quantity("control_plane_cents", 1000), "$10.00");
  assert.equal(meterLabel("builder_seconds"), "Builder time");
  assert.equal(meterLabel("control_plane_cents"), "Your clouds and clusters");
  assert.equal(
    meterHint("control_plane_cents", rates),
    "$3 per node per month, billed by the hour, with a $10 minimum per cluster each month.",
  );
  assert.equal(
    meterHint("byo_server_minutes", rates),
    "BYO servers under management, $3 per server per month.",
  );
  assert.doesNotMatch(meterHint("control_plane_cents"), /\$/, "no price without the server's");
  assert.equal(quantity("widgets", 1500), "1,500");
  assert.equal(quantity("runner_seconds", null), "—");
  assert.equal(meterLabel("runner_seconds"), "Runner time");
  assert.equal(meterLabel("constructor"), "constructor");
  assert.deepEqual(includedSummary(hobby), ["Runner time: 1 h", "Hosting: 744 h"]);
});

test("meter bars stop at 100 and say when they went over", () => {
  assert.deepEqual(fill({ used: 1800, included: 3600 }), { percent: 50, over: false });
  assert.deepEqual(fill({ used: 7200, included: 3600 }), { percent: 100, over: true });
  assert.deepEqual(fill({ used: 5, included: 0 }), { percent: 100, over: true });
  assert.deepEqual(fill({ used: 0, included: 0 }), { percent: 0, over: false });
});

test("where nothing is sold, no limit and no price is named", () => {
  const open = { ...hobby, name: "Self-hosted", included: {}, limits: {}, unlimited: true };
  assert.doesNotMatch(usageNote(open), /includes/);
  assert.match(usageNote(hobby), /^What Hobby includes/);
  assert.match(unpaidCapNote({ plan: open, credit_minor: 0 }), /never pauses/);
  assert.equal(
    unpaidCapNote({ plan: hobby, credit_minor: 500 }),
    "On Hobby the cap doesn't apply: past the included time, only credit ($5.00) keeps metered work going.",
  );
  assert.doesNotMatch(meterHint("byo_server_minutes", null), /\$/);
  assert.doesNotMatch(meterHint("control_plane_cents", null), /billed|minimum|\$/);
  const cluster = { cluster: "cloud:hetzner", node_minutes: 60, fee_minor: 0 };
  assert.equal(clusterLine(cluster, null), "Hetzner · 1 node-hours · $0.00");
});

test("standing and status labels", () => {
  assert.equal(providerLabel("stripe"), "Stripe");
  assert.equal(providerLabel(null), "not configured on this installation");
  assert.equal(featureLabel("sso"), "Single sign-on");
  assert.equal(featureLabel("toString"), "toString");
  assert.equal(standingView("past_due").label, "Past due, access continues");
  assert.equal(standingView("paused_by_cap").tone, "danger");
  assert.equal(statusView("trialing").label, "Trial");
  assert.equal(statusView("__proto__").label, "__proto__");
  assert.equal(paused({ standing: "active", reason: null }), false);
  assert.equal(paused({ standing: "paused_by_cap", reason: null }), true);
  assert.equal(paused({ standing: "active", reason: "trial ended" }), true);
  assert.equal(cancellable({ status: "active", cancel_at_period_end: false }), true);
  assert.equal(cancellable({ status: "active", cancel_at_period_end: true }), false);
  assert.equal(cancellable({ status: "none", cancel_at_period_end: false }), false);
  assert.equal(sentence("this team reached its cap"), "This team reached its cap.");
});

test("each plan offers the right move", () => {
  const onHobby = { plan: hobby };
  const onPro = { plan: pro };
  const onEnterprise = { plan: enterprise };
  assert.deepEqual(planAction(hobby, onHobby), { kind: "current" });
  assert.deepEqual(
    planAction(pro, onHobby),
    { kind: "checkout" },
    "Pro at price_minor 0 is a checkout, not a downgrade",
  );
  assert.deepEqual(planAction(enterprise, onHobby), { kind: "sales" });
  assert.deepEqual(planAction(hobby, onPro), { kind: "downgrade" });
  assert.deepEqual(planAction(pro, onPro), { kind: "current" });
  assert.deepEqual(planAction(pro, onEnterprise), { kind: "checkout" });
  assert.ok(planRank(pro, plans) > planRank(hobby, plans), "an upgrade by catalogue order");
  assert.ok(planRank(enterprise, plans) > planRank(pro, plans));
  assert.equal(planRank({ key: "gone" }, plans), -1);
});

test("builders: who pays, what the plan allows, and what it costs", () => {
  assert.equal(isBuilderUi(["projects:read", "billing:read"]), false, "viewers are free");
  assert.equal(isBuilderUi(["projects:read", "projects:write"]), true);
  assert.equal(isBuilderUi([]), false);
  assert.equal(isBuilderUi(undefined), false);
  assert.equal(allowanceLabel(1), "1");
  assert.equal(allowanceLabel(null), "Unlimited");
  // The count is builders only: viewers never put a team over its allowance.
  assert.equal(overAllowance({ count: 1, allowance: 1 }), false);
  assert.equal(overAllowance({ count: 2, allowance: 1 }), true);
  assert.equal(overAllowance({ count: 40, allowance: null }), false);
  assert.equal(
    builderNote({ rates }),
    "Builders are billed $0.10 per active hour, metered per minute. Viewers are free.",
  );
  assert.equal(
    builderNote({ rates: { ...rates, builder_hour_micro_usd: 0 } }),
    "Builder time is free on this plan. Viewers are free on every plan.",
  );
  assert.equal(clusterLabel("cloud:digitalocean"), "DigitalOcean");
  assert.equal(clusterLabel("k8s:clu_1"), "Kubernetes clu_1");
  assert.equal(
    clusterLine({ cluster: "cloud:digitalocean", node_minutes: 131_400, fee_minor: 1000 }, rates),
    "DigitalOcean · 2,190 node-hours · $10.00 (min $10/cluster)",
  );
  assert.equal(
    clusterLine({ cluster: "cloud:digitalocean", node_minutes: 438_000, fee_minor: 3000 }, rates),
    "DigitalOcean · 7,300 node-hours · $30.00",
  );
});

/** Ticks of the heartbeat over `minutes`, with interactions at `active` (ms after mount). */
function beats(minutes, { visible = true, active = [] } = {}) {
  let lastActive = 0;
  let count = 0;
  for (let t = HEARTBEAT_MS; t <= minutes * HEARTBEAT_MS; t += HEARTBEAT_MS) {
    for (const a of active) if (a <= t) lastActive = Math.max(lastActive, a);
    if (shouldBeat(visible, t, lastActive)) count++;
  }
  return count;
}

test("the heartbeat beats once a minute while a builder is active", () => {
  assert.equal(HEARTBEAT_MS, 60_000);
  assert.equal(IDLE_AFTER_MS, 300_000);
  assert.deepEqual([...ACTIVITY_EVENTS], ["pointerdown", "pointermove", "keydown", "scroll"]);
  assert.equal(beats(6), 4, "six idle minutes record four heartbeats");
  assert.equal(beats(3, { visible: false }), 0, "a hidden tab records nothing");
  assert.equal(beats(7, { active: [6 * 60_000 + 1] }), 5, "a keydown resumes recording");
  assert.equal(shouldBeat(true, 300_000, 0), false, "strict: five idle minutes stop it");
  assert.equal(shouldBeat(true, 299_999, 0), true);
});

test("copy names no seat price, flat fee or percentage", () => {
  const files = [
    "./sections.tsx",
    "./pages/team-billing.tsx",
    "../../compute/src/model.ts",
    "../../compute/src/clouds.tsx",
  ];
  for (const file of files) {
    const text = readFileSync(new URL(file, import.meta.url), "utf8");
    for (const banned of [/per (builder )?seat/i, /never per seat/i, /\bno seat fees\b/i]) {
      assert.doesNotMatch(text, banned, `${file}: ${banned}`);
    }
    for (const [, number] of text.matchAll(/(\d+(?:\.\d+)?)\s*(?:%|percent\b)/gi)) {
      assert.equal(number, "75", `${file}: only the 75% alert is a percentage`);
    }
  }
});

test("redirects go to http(s) or this origin only", () => {
  assert.equal(
    redirectTarget("https://checkout.stripe.com/c/x"),
    "https://checkout.stripe.com/c/x",
  );
  assert.equal(
    redirectTarget("http://localhost:8970/v1/payments-fake/checkout/s1"),
    "http://localhost:8970/v1/payments-fake/checkout/s1",
  );
  assert.equal(
    redirectTarget("/settings/billing?checkout=success"),
    "/settings/billing?checkout=success",
  );
  for (const bad of ["javascript:alert(1)", "//evil.example", "data:text/html,x", "https://", 5]) {
    assert.equal(redirectTarget(bad), null, String(bad));
  }
});
