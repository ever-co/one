import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  type ClientEvent,
  createTracker,
  eventId,
  MAX_BATCH,
  routePattern,
  UNMATCHED,
} from "./analytics";
import {
  CONSENT_KEY,
  CONSENT_POLICY,
  chooseConsent,
  consent,
  consented,
  consentRecord,
  consentShown,
  openConsent,
  PREFERENCE_KEYS,
  parseConsent,
} from "./consent";

// The sender's transport is not under test (and the real SDK would start a session request).
vi.mock("@ever-one/plugin-sdk", () => ({
  api: { post: () => Promise.resolve(undefined) },
  ApiProblem: class extends Error {},
}));

describe("consent", () => {
  it("reads only a record for the current policy", () => {
    const record = consentRecord({ preferences: true, analytics: false }, new Date(0));
    expect(parseConsent(JSON.stringify(record))).toEqual({
      policy: CONSENT_POLICY,
      necessary: true,
      preferences: true,
      analytics: false,
      at: "1970-01-01T00:00:00.000Z",
    });
    expect(parseConsent(JSON.stringify({ ...record, policy: "2020-01-01" }))).toBeNull();
    expect(parseConsent(JSON.stringify({ ...record, analytics: "yes" }))?.analytics).toBe(false);
    expect(parseConsent("{not json")).toBeNull();
    expect(parseConsent(null)).toBeNull();
    expect(parseConsent("null")).toBeNull();
  });

  it("asks until answered, stores the answer, and can be reopened", () => {
    localStorage.setItem(PREFERENCE_KEYS[0], "1");
    expect(consent()).toBeNull();
    expect(consentShown()).toBe(true);
    expect(consented("necessary")).toBe(true);
    expect(consented("analytics")).toBe(false);

    chooseConsent({ preferences: false, analytics: true });
    expect(consentShown()).toBe(false);
    expect(consented("analytics")).toBe(true);
    expect(consented("preferences")).toBe(false);
    expect(parseConsent(localStorage.getItem(CONSENT_KEY))?.analytics).toBe(true);
    // Withdrawn preferences take their stored values along.
    expect(localStorage.getItem(PREFERENCE_KEYS[0])).toBeNull();

    openConsent();
    expect(consentShown()).toBe(true);
    chooseConsent({ preferences: true, analytics: false });
    expect(consentShown()).toBe(false);
    expect(consented("analytics")).toBe(false);
  });
});

describe("page views", () => {
  const patterns = [
    "/",
    "/projects/new",
    "/projects/:projectId",
    "/projects/:projectId/deployments/:deploymentId",
    "/settings/account",
    "/invite/:token",
    "*404",
  ];

  it("are reported as route patterns, never paths", () => {
    expect(routePattern("/", patterns)).toBe("/");
    expect(routePattern("/projects/new", patterns)).toBe("/projects/new");
    expect(routePattern("/projects/acme-web", patterns)).toBe("/projects/:projectId");
    expect(routePattern("/projects/acme/deployments/dep_01HX?tab=logs", patterns)).toBe(
      "/projects/:projectId/deployments/:deploymentId",
    );
    expect(routePattern("/invite/secret-token", patterns)).toBe("/invite/:token");
    expect(routePattern("/settings/account?tab=api-keys#x", patterns)).toBe("/settings/account");
    expect(routePattern("/someone@example.com/42", patterns)).toBe(UNMATCHED);
    expect(routePattern("/projects/acme/unknown", patterns)).toBe(UNMATCHED);
  });

  it("have ULID-style ids", () => {
    const id = eventId(1_700_000_000_000, new Uint8Array(16));
    expect(id).toMatch(/^[0-9A-HJKMNP-TV-Z]{26}$/);
    expect(id.slice(10)).toBe("0".repeat(16));
    expect(eventId(1_700_000_000_001).slice(0, 10) > id.slice(0, 10)).toBe(true);
    expect(eventId()).not.toBe(eventId());
  });

  describe("queue", () => {
    let sent: ClientEvent[][];
    beforeEach(() => {
      vi.useFakeTimers();
      sent = [];
    });
    afterEach(() => {
      vi.useRealTimers();
    });

    const tracker = (answer = true) =>
      createTracker({
        patterns,
        debounceMs: 1000,
        send: (events) => {
          sent.push(events);
          return Promise.resolve(answer);
        },
      });

    it("batches after a pause, at most 20 events a request", async () => {
      const t = tracker();
      t.view("/projects/a");
      t.view("/projects/b?q=secret");
      expect(sent).toHaveLength(0);
      await vi.advanceTimersByTimeAsync(1000);
      expect(sent).toHaveLength(1);
      expect(sent[0]?.map((e) => [e.name, e.properties])).toEqual([
        ["page.viewed", { path: "/projects/:projectId" }],
        ["page.viewed", { path: "/projects/:projectId" }],
      ]);
      for (let i = 0; i < MAX_BATCH + 3; i++) t.view("/");
      expect(sent).toHaveLength(2);
      expect(sent[1]).toHaveLength(MAX_BATCH);
      t.flush();
      expect(sent[2]).toHaveLength(3);
    });

    it("drops everything once stopped", async () => {
      const t = tracker();
      t.view("/");
      t.stop();
      t.view("/");
      await vi.advanceTimersByTimeAsync(5000);
      expect(sent).toHaveLength(0);
    });

    it("stops asking a server without analytics", async () => {
      const t = tracker(false);
      t.view("/");
      t.flush();
      await vi.advanceTimersByTimeAsync(0);
      t.view("/");
      t.flush();
      expect(sent).toHaveLength(1);
    });
  });
});
