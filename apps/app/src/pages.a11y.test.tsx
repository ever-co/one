// @vitest-environment jsdom
// The accessibility check at page level (spec 007 decision 4): every routed page (`PAGES`),
// rendered the way the app renders it (inside the shell, or alone for the public ones) on a
// stubbed API with fixtures, then run through axe-core over the whole document. The kit-level check
// and the token contrast check live in `@ever-one/ui`; the two rules jsdom cannot run are left out
// (see `violations`). The keyboard-only check runs over the same pages in `pages.keyboard.test.tsx`.
import "./test/api-stub";

import account from "@ever-one/plugin-account";
import { refreshSession } from "@ever-one/plugin-sdk";
import teams from "@ever-one/plugin-teams";
import axe from "axe-core";
import { afterEach, describe, expect, it } from "vitest";
import { stub } from "./test/api-stub";
import {
  app,
  byPackage,
  composed,
  enabled,
  leavePage,
  PAGES,
  REDIRECTS,
  visit,
} from "./test/pages";

/** axe's violations over the whole document, as `rule: target — help`. */
async function violations(): Promise<string[]> {
  // The whole document, so the page-level rules run too: one `main`, an `h1`, a way to skip to
  // the content, and all content inside landmarks (`region`). Two rules need what jsdom lacks:
  // computed colours (`color-contrast`; the token contrast test covers it) and a canvas
  // (`label-content-name-mismatch` draws text to tell icon ligatures from words).
  const result = await axe.run(document, {
    rules: {
      "color-contrast": { enabled: false },
      "label-content-name-mismatch": { enabled: false },
    },
  });
  // A rule that could not run (jsdom lacks something it needs) would otherwise pass in silence.
  const failed = result.incomplete.flatMap((r) =>
    r.error ? [`${r.id} could not run: ${r.error.message}`] : [],
  );
  return [
    ...failed,
    ...result.violations.flatMap((v) =>
      v.nodes.map((n) => `${v.id}: ${n.target.join(" ")} — ${v.help}`),
    ),
  ];
}

/**
 * The link reading `text` goes to `href`, a server route (`/v1/...`), and a click on it is left to
 * the browser: the router, which opens same-site links in the app (a server route would be its 404
 * page), passes it by. The router listens on `document`; a listener on `window` hears the click
 * after it, sees whether it took the click, and stops jsdom from navigating.
 */
function leavesTheApp(container: HTMLElement, text: string, href: string) {
  const link = [...container.querySelectorAll("a")].find((a) => a.textContent?.includes(text));
  if (!link) throw new Error(`no link reads ${text}`);
  expect(link.getAttribute("href")).toBe(href);
  let routed: boolean | undefined;
  const after = (event: Event) => {
    routed = event.defaultPrevented;
    event.preventDefault();
  };
  window.addEventListener("click", after);
  try {
    link.click();
  } finally {
    window.removeEventListener("click", after);
  }
  expect(routed, `the router took "${text}"`).toBe(false);
}

// A page's first render compiles its lazy chunk, so a test gets longer than `waitFor` waits.
describe("page accessibility", { timeout: 30_000 }, () => {
  afterEach(leavePage);

  // One test per page: it shows its data, its links to server routes leave the app, and axe finds
  // nothing on it.
  for (const page of PAGES) {
    it(page.name, () =>
      visit(page, async (container) => {
        for (const [text, href] of Object.entries(page.leaves ?? {})) {
          leavesTheApp(container, text, href);
        }
        expect(await violations()).toEqual([]);
      }),
    );
  }

  it("covers every route the app has", () => {
    const covered = new Set(PAGES.map((p) => p.route));
    const routes = [...enabled, app].flatMap((p) => p.routes ?? []);
    const missing = routes.filter((r) => !covered.has(r) && !REDIRECTS.includes(r.path));
    expect(missing.map((r) => r.path)).toEqual([]);
    // A redirect that is no longer a route is a stale entry.
    expect(REDIRECTS.filter((path) => !routes.some((r) => r.path === path))).toEqual([]);
  });

  it("knows every plugin the app builds with", () => {
    expect(composed.filter((name) => !byPackage[name])).toEqual([]);
  });
});

describe("a session from a team's identity provider", () => {
  const labels = () => [account, teams].flatMap((p) => p.commands?.() ?? []).map((c) => c.label);

  it("is not offered account settings, API keys or a new team in the palette", async () => {
    expect(labels()).toEqual(
      expect.arrayContaining(["Account settings", "Create an API key", "Create a team"]),
    );
    const saved = stub.fixtures["/v1/auth/me"];
    stub.fixtures["/v1/auth/me"] = {
      ...stub.me,
      session: { method: "sso:ssc_1", scope_workspace_id: "ws_1" },
    };
    try {
      await refreshSession();
      expect(labels()).toEqual(["Invite a member"]);
    } finally {
      stub.fixtures["/v1/auth/me"] = saved;
      await refreshSession();
    }
    expect(labels()).toContain("Account settings");
  });
});
