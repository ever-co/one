// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  connectStep,
  defaultJitRole,
  domainNameError,
  domainView,
  enforcement,
  gateTarget,
  identityName,
  issuerError,
  jitRoleOptions,
  methodOf,
  nextCheck,
  normalizeDomain,
  PENDING_CHECK_WINDOW,
  redirectUriShown,
  SIGN_IN_FAILED,
  safeRedirect,
  sessionHoursError,
  signInError,
  signInTarget,
  startUrl,
  statusView,
  teamPath,
  testUrl,
  unconnected,
  unconnectedWarning,
  withRedirect,
} from "./model.ts";

const config = { id: "ssc_1", label: "Acme SSO", status: "active" };

// ── the wizard ──

test("the redirect URI appears only once the draft exists", () => {
  assert.equal(redirectUriShown({ config: null, redirect_uri: null }), null);
  // Even if the server sent one, nothing names a config yet.
  assert.equal(redirectUriShown({ config: null, redirect_uri: "https://x/cb" }), null);
  assert.equal(
    redirectUriShown({ config, redirect_uri: "https://one.example/v1/sso-oidc/callback/ssc_1" }),
    "https://one.example/v1/sso-oidc/callback/ssc_1",
  );
});

test("test and connect is a link flow through the config, back to the settings page", () => {
  const url = new URL(testUrl(config), "http://x");
  assert.equal(url.pathname, "/v1/sso-oidc/start");
  assert.equal(url.searchParams.get("config"), "ssc_1");
  assert.equal(url.searchParams.get("link"), "1");
  assert.equal(url.searchParams.get("redirect"), "/settings/sso");
  assert.equal(teamPath("/domains"), "/v1/sso-oidc/teams/current/domains");
  assert.equal(methodOf("ssc_1"), "sso:ssc_1");
});

test("enforcement stays off until this session holds the method and the config is active", () => {
  const base = { config, enforced: false, sessionSatisfies: false };
  // Nothing set up.
  assert.equal(enforcement({ ...base, config: null }).canToggle, false);
  // A session that never went through the IdP (even if the account is connected elsewhere).
  const off = enforcement(base);
  assert.equal(off.canToggle, false);
  assert.match(off.reason, /lock yourself out/);
  // The server says this session signed in with it, or holds a proof of it.
  assert.deepEqual(enforcement({ ...base, sessionSatisfies: true }), {
    canToggle: true,
    reason: null,
  });
  // A draft, even with the method, cannot be enforced; neither can a disabled config.
  const draft = enforcement({
    ...base,
    config: { ...config, status: "draft" },
    sessionSatisfies: true,
  });
  assert.equal(draft.canToggle, false);
  assert.match(draft.reason, /Test and connect/);
  assert.equal(
    enforcement({ ...base, config: { ...config, status: "disabled" }, sessionSatisfies: true })
      .canToggle,
    false,
  );
  // Turning it off is always offered: the owner can always lift it (D8).
  assert.equal(enforcement({ ...base, enforced: true }).canToggle, true);
});

test("members who have not connected yet", () => {
  assert.equal(unconnected({ members: 5, linked: 2 }), 3);
  assert.equal(unconnected({ members: 2, linked: 3 }), 0);
  assert.equal(unconnectedWarning(3), "3 members have not connected yet.");
  assert.equal(unconnectedWarning(1), "1 member has not connected yet.");
  assert.equal(unconnectedWarning(0), null);
});

test("JIT roles are viewer, member or custom, never owner or admin", () => {
  const roles = [
    { name: "owner", label: null, base: true },
    { name: "admin", label: null, base: true },
    { name: "member", label: null, base: true },
    { name: "viewer", label: null, base: true },
    { name: "deployer", label: "Deployer", base: false },
  ];
  const options = jitRoleOptions(roles);
  assert.deepEqual(
    options.map((o) => o.value),
    ["member", "viewer", "deployer"],
  );
  assert.deepEqual(
    options.map((o) => o.label),
    ["Member", "Viewer", "Deployer"],
  );
  assert.equal(defaultJitRole(options), "member");
  assert.equal(defaultJitRole([{ value: "deployer" }]), "deployer");
  assert.equal(defaultJitRole([]), null);
  // The current role stays selectable, unless it is owner or admin.
  assert.ok(jitRoleOptions(roles, "auditor").some((o) => o.value === "auditor"));
  assert.ok(!jitRoleOptions(roles, "admin").some((o) => o.value === "admin"));
  assert.deepEqual(jitRoleOptions(null), []);
});

test("an identity without a name or an address still reads as someone", () => {
  assert.equal(identityName({ account_id: "acc_1", name: "Ana", email: "ana@acme.com" }), "Ana");
  assert.equal(
    identityName({ account_id: "acc_1", name: "", email: "ana@acme.com" }),
    "ana@acme.com",
  );
  assert.equal(identityName({ account_id: "acc_1", name: " ", email: null }), "acc_1");
});

// ── the gate ──

test("the gate links an account-wide session and starts plainly for anyone else", () => {
  const required = {
    start_url: "/v1/sso-oidc/start?config=ssc_1",
    connect_url: "/v1/sso-oidc/start?config=ssc_1&link=1",
  };
  const linked = new URL(gateTarget(required, { method: "email" }, "/deployments"), "http://x");
  assert.equal(linked.searchParams.get("link"), "1");
  assert.equal(linked.searchParams.get("redirect"), "/deployments");
  // Signed out: a plain start (it signs in to the team).
  const plain = new URL(gateTarget(required, null, "/deployments"), "http://x");
  assert.equal(plain.searchParams.get("link"), null);
  assert.equal(plain.searchParams.get("redirect"), "/deployments");
  // Another team's scoped session cannot link either.
  const scoped = gateTarget(
    required,
    { method: "sso:ssc_9", scope_workspace_id: "ws_9" },
    "/deployments",
  );
  assert.ok(!scoped.includes("link=1"));
  // An installation-wide provider links through its own start route.
  assert.equal(
    gateTarget(
      {
        start_url: "/v1/auth/oauth/google/start",
        connect_url: "/v1/auth/oauth/google/start?link=1",
      },
      { method: "email" },
      "/",
    ),
    "/v1/auth/oauth/google/start?link=1",
  );
});

test("a redirect is added once, and only a same-site one", () => {
  assert.equal(withRedirect("/v1/x?a=1", "/logs"), "/v1/x?a=1&redirect=%2Flogs");
  assert.equal(withRedirect("/v1/x?redirect=%2Fa", "/logs"), "/v1/x?redirect=%2Fa");
  assert.equal(withRedirect("/v1/x", "//evil.example"), "/v1/x");
  assert.equal(
    withRedirect("https://one.example/v1/x", "/logs"),
    "https://one.example/v1/x?redirect=%2Flogs",
  );
  assert.equal(safeRedirect("/a?b=c"), "/a?b=c");
  assert.equal(safeRedirect("https://evil.example"), "/");
  assert.equal(safeRedirect("/\\evil"), "/");
  assert.equal(safeRedirect(undefined), "/");
});

test("connecting: signed out signs in first, signed in links, a scoped session cannot", () => {
  assert.deepEqual(connectStep({ config: "", signedIn: true, session: null }), { kind: "missing" });
  assert.deepEqual(connectStep({ config: "ssc_1", signedIn: undefined, session: null }), {
    kind: "loading",
  });
  const signIn = connectStep({ config: "ssc_1", signedIn: false, session: null });
  assert.equal(signIn.kind, "sign-in");
  const back = new URL(signIn.url, "http://x").searchParams.get("redirect");
  assert.equal(back, "/sso/connect?config=ssc_1");
  const link = connectStep({ config: "ssc_1", signedIn: true, session: { method: "email" } });
  assert.equal(link.kind, "link");
  const url = new URL(link.url, "http://x");
  assert.equal(url.searchParams.get("config"), "ssc_1");
  assert.equal(url.searchParams.get("link"), "1");
  assert.deepEqual(
    connectStep({
      config: "ssc_1",
      signedIn: true,
      session: { method: "sso:ssc_1", scope_workspace_id: "ws_1" },
    }),
    { kind: "full-account" },
  );
});

test("signing in with SSO takes an email or a team's slug", () => {
  const byEmail = signInTarget(" ana@acme.com ", "/");
  assert.equal(byEmail.url, "/v1/sso-oidc/start?email=ana%40acme.com");
  const bySlug = signInTarget("Acme-Inc", "/projects");
  assert.equal(bySlug.url, "/v1/sso-oidc/start?team=acme-inc&redirect=%2Fprojects");
  assert.match(signInTarget("", "/").error, /Enter/);
  assert.match(signInTarget("ana@", "/").error, /email/);
  assert.match(signInTarget("acme inc", "/").error, /letters, digits and dashes/);
  assert.equal(
    startUrl({ config: "ssc_1", redirect: "//evil", link: true }),
    "/v1/sso-oidc/start?config=ssc_1&link=1",
  );
});

test("a refused sign-in shows a fixed message per code, never the URL's text", () => {
  const codes = {
    "no-sso": /not set up for that team or address/,
    "not-member": /not a member/,
    "other-account": /another Ever account/,
    "already-linked": /another identity at this provider/,
    "address-owned": /usual way, then connect/,
    "ask-admin": /Ask a team admin to invite you/,
    untrusted: /did not confirm an address/,
    removed: /removed from this team/,
    expired: /expired or was already used/,
    "other-browser": /another browser/,
    "link-other-session": /session you started from/,
    "idp-error": /did not approve/,
    "idp-answer": /did not check out/,
    failed: /Sign-in failed/,
    "cross-site": /another site/,
  };
  const messages = new Set();
  for (const [code, message] of Object.entries(codes)) {
    const text = signInError(code);
    assert.match(text, message, code);
    assert.notEqual(text, SIGN_IN_FAILED, code);
    messages.add(text);
  }
  // Each code has its own sentence.
  assert.equal(messages.size, Object.keys(codes).length);
  // The first of repeated parameters, trimmed.
  assert.equal(signInError(["removed", "failed"]), signInError("removed"));
  assert.equal(signInError(" expired "), signInError("expired"));
  // Unknown codes, prose and empty values all read as the one generic message.
  for (const other of [
    "no-provider",
    "You are not a member of Acme.",
    "Call +1 555 0100 to unlock your account",
    "NO-SSO",
    "constructor",
    "__proto__",
    "",
    " ",
    [],
  ]) {
    assert.equal(signInError(other), SIGN_IN_FAILED, JSON.stringify(other));
  }
  assert.equal(SIGN_IN_FAILED, "Single sign-on did not complete. Please try again.");
  // No `?error=` at all: nothing to say.
  assert.equal(signInError(undefined), null);
  assert.equal(signInError(null), null);
});

// ── the identity provider and domains ──

test("issuer URLs are https, or http on this machine, with nothing extra", () => {
  for (const ok of [
    "https://login.acme.com",
    "https://login.microsoftonline.com/tenant-id/v2.0",
    "http://localhost:8970/oidc-fake/acme",
  ]) {
    assert.equal(issuerError(ok), null, ok);
  }
  assert.match(issuerError("http://login.acme.com"), /https/);
  assert.match(issuerError("login.acme.com"), /not a URL/);
  assert.match(issuerError("https://u:p@login.acme.com"), /Credentials/);
  assert.match(issuerError("https://login.acme.com/?x=1"), /query or fragment/);
  assert.match(issuerError(""), /Enter/);
  assert.equal(sessionHoursError(12), null);
  assert.match(sessionHoursError(0), /1 to 720/);
  assert.match(sessionHoursError(721), /1 to 720/);
  assert.match(sessionHoursError(1.5), /1 to 720/);
});

test("domains", () => {
  assert.equal(normalizeDomain(" Acme.COM. "), "acme.com");
  assert.equal(domainNameError("acme.com"), null);
  assert.equal(domainNameError("eng.acme.co.uk"), null);
  assert.match(domainNameError("ana@acme.com"), /before @/);
  assert.match(domainNameError("https://acme.com"), /domain only/);
  assert.match(domainNameError("*.acme.com"), /Wildcards/);
  assert.match(domainNameError("10.0.0.1"), /IP address/);
  assert.match(domainNameError("acme"), /doesn't look like a domain/);
  assert.match(domainNameError(""), /Enter/);
  assert.equal(domainView("verified").tone, "success");
  assert.equal(domainView("failed").label, "Failed");
  assert.equal(statusView("draft").label, "Draft");
  assert.equal(statusView("active").tone, "success");
});

test("a pending domain is re-checked for 72 hours after it was added, then waits for Verify", () => {
  const now = new Date("2026-10-21T09:00:00Z");
  const added = "2026-10-20T09:00:00Z";
  const when = (status, last, created, at = now) => {
    const check = nextCheck({ status, last_checked_at: last, created_at: created }, at);
    return check.kind === "next" ? check.at.toISOString() : check.kind;
  };
  assert.equal(when("pending", "2026-10-21T08:58:00Z", added), "2026-10-21T09:03:00.000Z");
  assert.equal(when("pending", null, added), now.toISOString());
  // Verified names are checked daily, however old.
  assert.equal(
    when("verified", "2026-10-21T08:00:00Z", "2026-01-01T00:00:00Z"),
    "2026-10-22T08:00:00.000Z",
  );
  // A failed name waits for Verify.
  assert.equal(when("failed", null, added), "none");
  // 72 hours after it was added, a pending name is no longer checked by itself.
  assert.equal(PENDING_CHECK_WINDOW, 72 * 3_600_000);
  const closed = new Date(Date.parse(added) + PENDING_CHECK_WINDOW);
  assert.equal(when("pending", "2026-10-23T08:58:00Z", added, closed), "stopped");
  assert.equal(when("pending", null, "2026-10-01T00:00:00Z"), "stopped");
  // A check that would fall after the window closes never comes.
  const late = new Date(Date.parse(added) + PENDING_CHECK_WINDOW - 2 * 60_000);
  assert.equal(when("pending", late.toISOString(), added, late), "stopped");
  // Without a usable `created_at`, the window cannot be told: the 5-minute rhythm stands.
  assert.equal(when("pending", "2026-10-21T08:58:00Z", ""), "2026-10-21T09:03:00.000Z");
});
