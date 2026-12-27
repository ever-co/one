import { describe, expect, it } from "vitest";
import { fallbackRequirement, gateTarget, safeRedirect, withRedirect } from "./sso-required";

const required = {
  start_url: "/v1/sso-oidc/start?config=ssc_1",
  connect_url: "/v1/sso-oidc/start?config=ssc_1&link=1",
};

describe("the sso-required gate", () => {
  it("links an account-wide session, so its other teams stay as they are", () => {
    expect(gateTarget(required, { method: "email" }, "/deployments")).toBe(
      "/v1/sso-oidc/start?config=ssc_1&link=1&redirect=%2Fdeployments",
    );
  });

  it("starts plainly for anyone who cannot link", () => {
    expect(gateTarget(required, null, "/")).toBe("/v1/sso-oidc/start?config=ssc_1");
    expect(gateTarget(required, { method: "sso:ssc_9", scope_workspace_id: "ws_9" }, "/logs")).toBe(
      "/v1/sso-oidc/start?config=ssc_1&redirect=%2Flogs",
    );
  });

  it("keeps a redirect the server set, and only ever adds a same-site one", () => {
    expect(withRedirect("/v1/x?redirect=%2Fa", "/b")).toBe("/v1/x?redirect=%2Fa");
    expect(withRedirect("/v1/x", "//evil.example")).toBe("/v1/x");
    expect(safeRedirect("/\tevil")).toBe("/");
    expect(safeRedirect("/settings/sso")).toBe("/settings/sso");
  });

  it("falls back to an installation provider's own link route, never for a team's IdP", () => {
    expect(fallbackRequirement("google")).toMatchObject({
      kind: "installation",
      label: "Google",
      connect_url: "/v1/auth/oauth/google/start?link=1",
    });
    expect(fallbackRequirement("sso:ssc_1")).toBeNull();
    expect(fallbackRequirement("")).toBeNull();
  });
});
