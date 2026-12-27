// @vitest-environment jsdom
// R11: the stable URLs keep working. Every route shape R11 names resolves to a page or a redirect
// of the plugins this build includes (`one.plugins.json`), checked against each plugin's own route
// list, the way the app registers them.
import type { FrontendPlugin } from "@ever-one/plugin-sdk";
import { describe, expect, it, vi } from "vitest";
import build from "../one.plugins.json";

// Plugins load the session on import; nobody is signed in, and nothing streams.
vi.hoisted(() => {
  globalThis.fetch = (async () =>
    new Response(JSON.stringify({ title: "Sign in", status: 401 }), {
      status: 401,
      headers: { "content-type": "application/problem+json" },
    })) as typeof fetch;
  (globalThis as unknown as { EventSource: unknown }).EventSource = class {
    close() {}
    addEventListener() {}
    removeEventListener() {}
  };
});

/** The route shapes rule R11 keeps stable, with a sample value for each parameter. */
const STABLE_PATHS = [
  "/",
  "/sign-in",
  "/sign-up",
  "/projects/new",
  "/projects/acme-site",
  "/projects/acme-site/deployments",
  "/projects/acme-site/logs",
  "/projects/acme-site/secrets",
  "/console/acme-site",
  "/deployments",
  "/logs",
  "/domains",
  "/team/secrets",
  "/org/compute",
  "/settings/registry",
  "/settings/compute",
  "/billing",
  "/webhooks",
  "/account",
  "/search",
  "/contact",
  "/dashboard",
  "/projects",
];

/** Whether `path` matches a route pattern (`:param` segments, a trailing `*`). */
function matches(pattern: string, path: string): boolean {
  const p = pattern.split("/").filter(Boolean);
  const s = path.split("/").filter(Boolean);
  if (p.at(-1)?.startsWith("*"))
    return (
      s.length >= p.length - 1 &&
      p.slice(0, -1).every((seg, i) => seg.startsWith(":") || seg === s[i])
    );
  return p.length === s.length && p.every((seg, i) => seg.startsWith(":") || seg === s[i]);
}

describe("stable URLs (R11)", () => {
  it("every stable route shape has a page or a redirect", async () => {
    const list = build.plugins;
    const plugins = (await Promise.all(list.map((name) => import(/* @vite-ignore */ name)))).map(
      (m) => m.default as FrontendPlugin,
    );
    const patterns = plugins.flatMap((p) => (p.routes ?? []).map((r) => r.path));
    const missing = STABLE_PATHS.filter(
      (path) => !patterns.some((pattern) => matches(pattern, path)),
    );
    expect(missing).toEqual([]);
    // Importing every plugin compiles them all once.
    // Importing every plugin takes most of a minute on a busy shared runner.
  }, 180_000);

  it("the matcher reads parameters and stays exact otherwise", () => {
    expect(matches("/projects/:projectId", "/projects/acme")).toBe(true);
    expect(matches("/projects/:projectId", "/projects/acme/logs")).toBe(false);
    expect(matches("/", "/")).toBe(true);
    expect(matches("/docs/*rest", "/docs/a/b")).toBe(true);
  });
});
