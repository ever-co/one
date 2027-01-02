import { describe, expect, it } from "vitest";
import {
  adoptionSettled,
  adoptionView,
  applyBody,
  applyWaits,
  connectBody,
  connectionOf,
  connectRefusal,
  ERASE_FAILING,
  type Finding,
  fileBody,
  findingsByLevel,
  fixHref,
  foundHref,
  installCommands,
  kindWords,
  listAdvice,
  mayDisconnect,
  placesOf,
  planOf,
  planRows,
  providerGroups,
  providersOf,
  publicAddress,
  reasonOf,
  scanWords,
  sourceFacts,
  sshTarget,
  stateAdvice,
  stateView,
  variablesWithoutValue,
} from "./model";
import { blocker, connection, planDoc, providers } from "./test/fixtures";

describe("providers", () => {
  it("distinguishes sandbox discovery from server inventory", () => {
    expect(kindWords("cloud.sandbox")).toBe("Sandboxes");
    expect(kindWords("cloud.server")).toBe("Servers");
    expect(kindWords("cloud.snapshot")).toBe("Snapshots");
    expect(kindWords("cloud.other")).toBe("cloud.other");
  });

  it("are read field by field, and grouped by family in the dialog's order", () => {
    const all = providersOf(providers);
    expect(all.map((p) => p.id)).toEqual(["fake", "cloudy"]);
    expect(all[0]?.methods[0]?.fields[0]).toEqual({
      name: "token",
      label: "API token",
      secret: true,
      multiline: false,
      help: "",
    });
    const groups = providerGroups([
      ...all,
      { ...(all[1] as (typeof all)[0]), id: "dnsy", family: "dns" },
      { ...(all[1] as (typeof all)[0]), id: "odd", family: "mystery" },
    ]);
    expect(groups.map((g) => g.title)).toEqual(["Cloud", "DNS", "Other"]);
  });

  it("an answer of the wrong shape reads as no provider, not a crash", () => {
    expect(providersOf(null)).toEqual([]);
    expect(providersOf({ providers: [{ title: "no id" }, 7] })).toEqual([]);
  });
});

describe("a connect's body", () => {
  it("trims a pasted single-line value and keeps a key file as it is", () => {
    const [, cloud] = providersOf(providers);
    const pair = cloud?.methods[1];
    if (!pair) throw new Error("fixture");
    const key = "-----BEGIN KEY-----\nbm90IGEga2V5\n-----END KEY-----\n";
    expect(connectBody("cloudy", pair, "  ", { key_id: " k1 \n", private_key: key })).toEqual({
      provider: "cloudy",
      method: "key_pair",
      fields: { key_id: "k1", private_key: key },
    });
  });

  it("names the connection only when a name is typed", () => {
    const [fake] = providersOf(providers);
    const method = fake?.methods[0];
    if (!method) throw new Error("fixture");
    expect(connectBody("fake", method, " prod ", { token: "t", account: "a" }).name).toBe("prod");
  });
});

describe("a connection", () => {
  it("is read with its kinds and its credential's erase state, never a value", () => {
    const c = connectionOf(connection({ credential: { erase_failing: true } }));
    expect(c.kindsReadable).toEqual(["cloud.server", "app.project"]);
    expect(c.eraseFailing).toBe(true);
    expect(foundHref(c)).toBe("/discovery/account.fake/acc_c1");
  });

  it("says its state in words, and what to do when there is something to do", () => {
    expect(stateView("ok").label).toBe("Connected");
    expect(stateView("revoked").tone).toBe("danger");
    expect(stateView("later").label).toBe("later");
    expect(stateAdvice({ state: "degraded", kindsMissing: ["dns.zone"], lastError: "" })).toContain(
      "DNS zones",
    );
    expect(stateAdvice({ state: "ok", kindsMissing: [], lastError: "" })).toBe("");
  });

  it("finds its last scan among discovery's places", () => {
    const places = placesOf({
      sources: [
        {
          kind: "account.fake",
          id: "acc_c1",
          last_scan: { finished_at: "2026-11-22T10:00:00Z", items: 7 },
        },
        { kind: "server", id: "srv_1", last_scan: null },
      ],
    });
    expect(places.get("account.fake/acc_c1")).toEqual({
      lastScan: "2026-11-22T10:00:00Z",
      items: 7,
      status: "",
    });
    expect(places.get("server/srv_1")).toEqual({ lastScan: null, items: null, status: "" });
  });

  it("counts what a scan found only once it finished; a running or failed one says so", () => {
    const places = placesOf({
      sources: [
        {
          kind: "account.fake",
          id: "running",
          last_scan: { status: "running", started_at: "2026-11-22T10:00:00Z", items: 0 },
        },
        {
          kind: "account.fake",
          id: "failed",
          last_scan: { status: "failed", finished_at: "2026-11-22T10:00:00Z", items: 0 },
        },
        {
          kind: "account.fake",
          id: "partial",
          last_scan: { status: "partial", finished_at: "2026-11-22T10:00:00Z", items: 4 },
        },
      ],
    });
    const now = Date.parse("2026-11-22T10:05:00Z");
    const running = places.get("account.fake/running") ?? null;
    const failed = places.get("account.fake/failed") ?? null;
    const partial = places.get("account.fake/partial") ?? null;
    expect(running?.items).toBeNull();
    expect(scanWords(running, now)).toBe("scanning now");
    expect(failed?.items).toBeNull();
    expect(scanWords(failed, now)).toBe("failed 5 minutes ago");
    // Control: a finished scan, partial or not, counts what it found.
    expect(partial?.items).toBe(4);
    expect(scanWords(partial, now)).toBe("5 minutes ago");
    expect(scanWords(null, now)).toBe("never");
  });

  it("says what to do in the list too: a credential that could not be erased", () => {
    const stuck = connectionOf(
      connection({ state: "disconnected", credential: { erase_failing: true } }),
    );
    expect(listAdvice(stuck)).toBe(ERASE_FAILING);
    expect(listAdvice(connectionOf(connection({ state: "revoked" })))).toContain(
      "refuses the credential",
    );
    // Control: a connection with nothing to do says nothing.
    expect(listAdvice(connectionOf(connection()))).toBe("");
    expect(mayDisconnect(stuck)).toBe(false);
    expect(mayDisconnect(connectionOf(connection()))).toBe(true);
  });
});

describe("a refused connect", () => {
  const refused = (detail: string) => ({ detail });
  it("points at the fields when the credential is what was refused", () => {
    expect(reasonOf(refused("credential_refused: the provider said no"))).toBe(
      "credential_refused",
    );
    const r = connectRefusal(refused("credential_refused: the provider said no"));
    expect(r).toMatchObject({ fields: true, retry: false });
    expect(r.description).not.toContain("the provider said no");
  });

  it("offers a retry when the provider, the backend or a limit refused it", () => {
    for (const reason of ["provider_unavailable", "backend_failed", "connect_rate_limited"]) {
      expect(connectRefusal(refused(`${reason}: later`)).retry, reason).toBe(true);
    }
    expect(connectRefusal(refused("already_connected: acc_c1")).retry).toBe(false);
  });

  it("offers no retry for a refusal it does not know, a 403 among them", () => {
    const forbidden = { status: 403, detail: "forbidden: accounts:connect is needed" };
    expect(connectRefusal(forbidden).retry).toBe(false);
    expect(connectRefusal(new Error("network down")).retry).toBe(false);
  });
});

describe("an adoption", () => {
  it("is over once joined, expired, released or linked from another machine", () => {
    for (const state of ["joined", "expired", "released", "mismatch"]) {
      expect(adoptionSettled(state), state).toBe(true);
    }
    for (const state of ["waiting_link", "bootstrapping", ""]) {
      expect(adoptionSettled(state), state).toBe(false);
    }
    expect(adoptionView("mismatch")).toMatchObject({
      tone: "danger",
      label: "Linked from another machine",
    });
  });

  it("shows the install commands it answered, in the tabs' order", () => {
    expect(
      installCommands({ node: "n", docker: "d", other: "x" }).map((c) => [c.id, c.command]),
    ).toEqual([
      ["docker", "d"],
      ["node", "n"],
    ]);
  });

  it("over SSH takes a host, a user and a port, 22 when blank", () => {
    expect(sshTarget(" 203.0.113.7 ", "root", "")).toEqual({
      host: "203.0.113.7",
      user: "root",
      port: 22,
    });
    expect(sshTarget("h", "u", "70000")).toBeNull();
    expect(sshTarget("h h", "u", "22")).toBeNull();
    expect(sshTarget("", "u", "22")).toBeNull();
  });

  it("fills the host with the server's public address, as the account contract names it", () => {
    // `cloud.server` facts: `ipv4` and `ipv6` are public, `private_ipv4` is not.
    expect(publicAddress({ ipv4: "203.0.113.7", private_ipv4: "10.0.0.2" })).toBe("203.0.113.7");
    expect(publicAddress({ ipv6: "2001:db8::7", private_ipv4: "10.0.0.2" })).toBe("2001:db8::7");
    expect(publicAddress({ private_ipv4: "10.0.0.2" })).toBe("");
    expect(publicAddress({})).toBe("");
  });

  it("reads the address as the server does: trimmed, a blank fact none", () => {
    expect(publicAddress({ ipv4: " 203.0.113.7 " })).toBe("203.0.113.7");
    expect(publicAddress({ ipv4: "  ", ipv6: " 2001:db8::7 " })).toBe("2001:db8::7");
    expect(publicAddress({ ipv4: "", ipv6: "   " })).toBe("");
  });
});

describe("an import's plan", () => {
  it("waits for every blocker and every variable without a value, and says why", () => {
    const blocked = planOf(planDoc({ findings: [blocker], blocked: true }));
    expect(applyWaits(blocked, { DATABASE_URL: "x" }, false)).toContain("A blocker is listed");
    const plan = planOf(planDoc());
    expect(variablesWithoutValue(plan, {}, false)).toEqual(["DATABASE_URL"]);
    expect(applyWaits(plan, {}, false)).toBe("Give a value for DATABASE_URL.");
    expect(applyWaits(plan, { DATABASE_URL: "postgres://x" }, false)).toBe("");
    // Copying covers every variable only when the platform's values can be copied.
    expect(applyWaits(plan, {}, true)).toBe("Give a value for DATABASE_URL.");
    const copyable = planOf(planDoc({ values_copyable: true }));
    expect(applyWaits(copyable, {}, true)).toBe("");
  });

  it("is applied with its hash and only its own variables' values", () => {
    const plan = planOf(planDoc());
    expect(applyBody(plan, { DATABASE_URL: "v", STRAY: "s", PORT: "" }, true)).toEqual({
      plan_hash: "h1",
      values: { DATABASE_URL: "v" },
      copy_values: false,
    });
  });

  it("shows the deploy plan's operations as plan rows", () => {
    expect(planRows(planOf(planDoc()))).toEqual([
      { action: "create", target: "web", kind: "project" },
      { action: "create", target: "web", kind: "app" },
      {
        action: "update",
        target: "DATABASE_URL",
        kind: "variable",
        changes: ["value set when applied"],
      },
    ]);
  });

  it("counts the deploy plan's blockers with the import's, and says where a Git host is connected", () => {
    const denied = {
      code: "source.private",
      level: "blocker",
      subject: "github.com:acme/private",
      fix: "connect the Git host that holds it",
      next: "connect_git",
      check: "source.access",
    };
    const plan = planOf(
      planDoc({
        findings: [blocker],
        deploy_plan: { operations: [], blocked: true, findings: [denied] },
        blocked: true,
      }),
    );
    const { blockers } = findingsByLevel(plan);
    expect(blockers.map((f) => f.code)).toEqual(["build.unknown", "source.private"]);
    expect(applyWaits(plan, {}, false)).toBe(
      "2 blockers are listed: do what they say, then plan again.",
    );
    expect(fixHref(blockers[1] as Finding)).toEqual({
      href: "/settings/git",
      label: "Connect a Git host",
    });
    // Control: a finding with nothing to open elsewhere has no link.
    expect(fixHref(blockers[0] as Finding)).toBeNull();
  });

  it("reads the source's commands under the deploy flow's names", () => {
    const plan = planOf(
      planDoc({
        flow_input: {
          project: "web",
          repository: "github.com:acme/web",
          ref: "main",
          build: { build: "npm run build", start: "npm start" },
        },
      }),
    );
    expect(sourceFacts(plan)).toEqual([
      ["Project", "web"],
      ["Repository", "github.com:acme/web"],
      ["Branch", "main"],
      ["Build", "npm run build"],
      ["Start", "npm start"],
    ]);
  });

  it("sends a project file as base64 of its UTF-8 bytes", () => {
    const body = fileBody("app.json", '{"name":"café"}');
    expect(body.name).toBe("app.json");
    expect(
      new TextDecoder().decode(Uint8Array.from(atob(body.content_base64), (c) => c.charCodeAt(0))),
    ).toBe('{"name":"café"}');
  });
});
