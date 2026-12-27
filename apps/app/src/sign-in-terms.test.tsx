// @vitest-environment jsdom
// What a person is told they agree to before an account starts (the sign-in page, a team's single
// sign-on page, the page an email link opens): the deployment's own Terms and Privacy Policy, each
// with its address, and nothing about a document the deployment has not named.
import "./test/api-stub";

import auth from "@ever-one/plugin-auth";
import { type FrontendPlugin, refreshSession } from "@ever-one/plugin-sdk";
import sso from "@ever-one/plugin-sso-oidc";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

vi.setConfig({ testTimeout: 30_000 });
const SLOW = { timeout: 15_000 };

const TERMS = { terms_url: "https://example.com/terms" };
const PRIVACY = { privacy_url: "https://example.com/privacy" };
const PROVIDERS = stub.fixtures["/v1/auth/providers"] as object;

/** A page, and the button that says it has loaded. */
const PAGES: { name: string; plugin: FrontendPlugin; path: string; url: string; ready: RegExp }[] =
  [
    {
      name: "the sign-in page",
      plugin: auth,
      path: "/sign-in",
      url: "/sign-in",
      ready: /Email me a sign-in link/,
    },
    {
      name: "the single sign-on page",
      plugin: sso,
      path: "/sign-in/sso",
      url: "/sign-in/sso",
      ready: /Continue with SSO/,
    },
    {
      name: "the page an email link opens",
      plugin: auth,
      path: "/auth/verify",
      url: "/auth/verify?token=tok_1",
      ready: /^Continue$/,
    },
  ];

async function open(page: (typeof PAGES)[number], legal: object) {
  stub.fixtures["/v1/auth/providers"] = { ...PROVIDERS, ...legal };
  const route = page.plugin.routes?.find((r) => r.path === page.path);
  if (!route) throw new Error(`no route ${page.path}`);
  const history = createMemoryHistory();
  history.set({ value: page.url });
  const { container } = render(() => (
    <MemoryRouter history={history}>
      <Route path={route.path} component={route.component} />
    </MemoryRouter>
  ));
  await screen.findByRole("button", { name: page.ready }, SLOW);
  return container;
}

/** The page's words as a person reads them: without what only a screen reader says. */
function words(container: HTMLElement) {
  const copy = container.cloneNode(true) as HTMLElement;
  for (const hidden of copy.querySelectorAll(".sr-only")) hidden.remove();
  return copy.textContent ?? "";
}

describe.each(PAGES)("the terms on $name", (page) => {
  beforeAll(async () => {
    stub.signedOut = true;
    await refreshSession();
  });
  afterEach(() => {
    cleanup();
    stub.fixtures["/v1/auth/providers"] = PROVIDERS;
  });

  it("links to both documents the deployment names", async () => {
    const container = await open(page, { ...TERMS, ...PRIVACY });
    const terms = await screen.findByRole("link", { name: /^Terms/ }, SLOW);
    expect(terms.getAttribute("href")).toBe(TERMS.terms_url);
    const privacy = screen.getByRole("link", { name: /^Privacy Policy/ });
    expect(privacy.getAttribute("href")).toBe(PRIVACY.privacy_url);
    expect(words(container)).toContain(
      "By continuing you agree to the Terms and acknowledge the Privacy Policy.",
    );
  });

  it("names only the document that has an address", async () => {
    const onlyTerms = await open(page, TERMS);
    await waitFor(
      () => expect(words(onlyTerms)).toContain("By continuing you agree to the Terms."),
      SLOW,
    );
    expect(words(onlyTerms)).not.toContain("Privacy Policy");
    cleanup();

    const onlyPrivacy = await open(page, PRIVACY);
    await waitFor(
      () =>
        expect(words(onlyPrivacy)).toContain("By continuing you acknowledge the Privacy Policy."),
      SLOW,
    );
    expect(words(onlyPrivacy)).not.toContain("Terms");
  });

  it("claims no agreement when the deployment names neither", async () => {
    const asked = vi.spyOn(globalThis, "fetch");
    const container = await open(page, {});
    await waitFor(
      () =>
        expect(asked.mock.calls.some(([url]) => String(url).includes("/v1/auth/providers"))).toBe(
          true,
        ),
      SLOW,
    );
    await Promise.all(asked.mock.results.map((r) => r.value));
    asked.mockRestore();
    expect(words(container)).not.toMatch(/By continuing|Terms|Privacy Policy/);
  });
});
