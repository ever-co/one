// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  AUDIT_PAGE,
  actorLabel,
  auditPath,
  centsFrom,
  cleanCode,
  codeError,
  countdown,
  dataSummary,
  dayRange,
  dollars,
  flagBody,
  flagErrors,
  flagForm,
  flagKeyError,
  flagState,
  grantKey,
  groupSecret,
  MAX_GRANT_MINOR,
  needsStepUp,
  nextBefore,
  parseIds,
  parseRollout,
  pickTab,
  remainingMs,
  sparkline,
  summarize,
  visibleTabs,
} from "./model.ts";

test("tabs follow scopes", () => {
  assert.deepEqual(visibleTabs(["admin:read"]), [
    "accounts",
    "workspaces",
    "audit",
    "leads",
    "analytics",
  ]);
  assert.deepEqual(visibleTabs(["admin:staff"]), ["staff"]);
  assert.deepEqual(visibleTabs(["admin:flags", "admin:staff"]), ["staff", "flags"]);
  assert.deepEqual(visibleTabs([]), []);
  assert.equal(pickTab("flags", ["staff", "flags"]), "flags");
  assert.equal(pickTab("audit", ["staff", "flags"]), "staff");
  assert.equal(pickTab(undefined, []), null);
});

test("step-up: time left, codes, and the refusal that asks for one", () => {
  const now = Date.parse("2026-10-20T10:00:00Z");
  assert.equal(remainingMs("2026-10-20T10:30:00Z", now), 30 * 60_000);
  assert.equal(remainingMs("2026-10-20T09:00:00Z", now), 0);
  assert.equal(remainingMs(null, now), 0);
  assert.equal(remainingMs("garbage", now), 0);
  assert.equal(countdown(30 * 60_000), "30:00");
  assert.equal(countdown(59_001), "1:00");
  assert.equal(countdown(5_000), "0:05");
  assert.equal(countdown(3_600_000), "1:00:00");
  assert.equal(countdown(-5), "0:00");
  assert.equal(cleanCode(" 123 456 "), "123456");
  assert.equal(codeError("123 456"), null);
  assert.match(codeError(""), /6-digit/);
  assert.match(codeError("12345"), /6 digits/);
  assert.match(codeError("12345a"), /6 digits/);
  assert.equal(
    needsStepUp({
      status: 403,
      detail: "step-up required: enter a TOTP code (POST /v1/admin/elevate)",
    }),
    true,
  );
  assert.equal(
    needsStepUp({
      status: 403,
      detail:
        "step-up required: the `admin:flags` staff scope needs an elevated session (POST /v1/admin/elevate)",
    }),
    true,
    "the staff contract's wording (flags, leads, analytics) as well as the admin plugin's",
  );
  assert.equal(needsStepUp({ status: 403, detail: "needs the `admin:staff` staff scope" }), false);
  assert.equal(needsStepUp({ status: 404, detail: "step-up required" }), false);
  assert.equal(needsStepUp(null), false);
  assert.equal(groupSecret("JBSWY3DPEHPK3PXP"), "JBSW Y3DP EHPK 3PXP");
});

test("audit: filters, keyset paging, actors", () => {
  assert.equal(auditPath({ workspace: "", action: "" }), "/v1/admin/audit");
  assert.equal(
    auditPath({ workspace: " ws_1 ", action: "member." }, "2026-10-20T10:00:00Z"),
    "/v1/admin/audit?workspace=ws_1&action=member.&before=2026-10-20T10%3A00%3A00Z",
  );
  const full = Array.from({ length: AUDIT_PAGE }, (_, i) => ({ at: `t${i}` }));
  assert.equal(nextBefore(full), `t${AUDIT_PAGE - 1}`);
  assert.equal(nextBefore(full.slice(1)), null);
  assert.equal(actorLabel({ kind: "account", account: "acc_1", session: "s" }), "acc_1");
  assert.equal(
    actorLabel({ kind: "api_key", account: "acc_1", key: "key_1" }),
    "API key key_1 (acc_1)",
  );
  assert.equal(actorLabel({ kind: "assistant", on_behalf_of: "acc_2" }), "Assistant for acc_2");
  assert.equal(actorLabel({ kind: "system" }), "System");
  assert.equal(actorLabel(null), "—");
  assert.equal(dataSummary({}), "");
  assert.equal(dataSummary({ a: 1 }), '{"a":1}');
  assert.equal(dataSummary("x".repeat(200), 10).length, 10);
});

test("flags: keys, ids, rollout and the body", () => {
  assert.equal(flagKeyError("show-beta-feature"), null);
  assert.match(flagKeyError("Show Beta"), /lowercase/);
  assert.match(flagKeyError(""), /Enter/);
  assert.match(flagKeyError("x".repeat(65)), /64/);
  assert.deepEqual(parseIds("acc_1, acc_2\nacc_1  acc_3,"), ["acc_1", "acc_2", "acc_3"]);
  assert.equal(parseRollout("25"), 25);
  assert.equal(parseRollout("101"), null);
  assert.equal(parseRollout("2.5"), null);
  assert.equal(parseRollout(""), null);
  const form = { ...flagForm(), key: "beta", rollout: "10", accounts: "a b a", enabled: true };
  assert.deepEqual(flagErrors(form, true), {});
  assert.deepEqual(Object.keys(flagErrors({ ...form, key: "B!", rollout: "x" }, true)), [
    "key",
    "rollout",
  ]);
  assert.deepEqual(flagErrors({ ...form, key: "B!" }, false), {});
  assert.deepEqual(flagBody(form), {
    description: "",
    enabled: true,
    rollout: 10,
    accounts: ["a", "b"],
    workspaces: [],
  });
  const flag = {
    key: "k",
    description: "d",
    enabled: true,
    rollout: 0,
    accounts: ["x"],
    workspaces: [],
  };
  assert.equal(flagForm(flag).accounts, "x");
  assert.equal(flagState(flag), "On for 1 account");
  assert.equal(flagState({ ...flag, rollout: 100 }), "On for everyone");
  assert.equal(
    flagState({ ...flag, rollout: 25, workspaces: ["w1", "w2"] }),
    "On for 25% + 1 account + 2 workspaces",
  );
  assert.equal(flagState({ ...flag, accounts: [] }), "On for nobody yet");
  assert.equal(flagState({ ...flag, enabled: false }), "Off");
});

test("analytics: per-event series over the window", () => {
  const today = new Date("2026-10-20T15:00:00Z");
  assert.deepEqual(dayRange(3, today), ["2026-10-18", "2026-10-19", "2026-10-20"]);
  const { days, series } = summarize(
    [
      { day: "2026-10-20", name: "page.viewed", count: 5, accounts: 2, workspaces: 1 },
      { day: "2026-10-18", name: "page.viewed", count: 3, accounts: 3, workspaces: 2 },
      { day: "2026-10-19", name: "project.created", count: 1, accounts: 1, workspaces: 1 },
      { day: "2026-09-01", name: "project.created", count: 9, accounts: 1, workspaces: 1 },
    ],
    3,
    today,
  );
  assert.equal(days.length, 3);
  assert.deepEqual(
    series.map((s) => [s.name, s.total, s.peakAccounts, s.counts]),
    [
      ["project.created", 10, 1, [0, 1, 0]],
      ["page.viewed", 8, 3, [3, 0, 5]],
    ],
  );
  assert.equal(sparkline([0, 5, 10], 100, 20), "M0,20L50,10L100,0");
  assert.equal(sparkline([0, 0], 10, 4), "M0,4L10,4");
  assert.equal(sparkline([], 10, 4), "");
});

test("billing: dollars, typed amounts, grant keys", () => {
  assert.equal(dollars(250_050), "$2,500.50");
  assert.equal(dollars(undefined), "—");
  assert.equal(centsFrom("25"), 2500);
  assert.equal(centsFrom("$1,000.5"), 100_050);
  assert.equal(centsFrom("0.01"), 1);
  assert.equal(centsFrom("1.234"), null);
  assert.equal(centsFrom("ten"), null);
  assert.equal(MAX_GRANT_MINOR, 1_000_000, "the server's per-grant limit");
  const key = grantKey(new Uint8Array(32).fill(1));
  assert.equal(key, "b".repeat(32));
  assert.match(grantKey(), /^[a-z0-9]{32}$/);
  assert.notEqual(grantKey(), grantKey());
});
