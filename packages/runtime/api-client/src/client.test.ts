import { afterEach, describe, expect, it, vi } from "vitest";
import {
  ApiProblem,
  api,
  classifyProblem,
  onSecondFactorRequired,
  onSsoRequired,
  ssoRequiredMethod,
} from "./index";

afterEach(() => vi.unstubAllGlobals());

describe("api client", () => {
  it("returns parsed JSON on success", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(
        async () =>
          new Response(JSON.stringify({ ok: 1 }), {
            headers: { "content-type": "application/json" },
          }),
      ),
    );
    await expect(api.get<{ ok: number }>("/v1/x")).resolves.toEqual({ ok: 1 });
  });

  it("turns problem+json into an ApiProblem", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(
        async () =>
          new Response(
            JSON.stringify({
              type: "urn:ever-one:not-configured",
              title: "Not configured",
              status: 503,
              detail: "no stripe",
            }),
            { status: 503, headers: { "content-type": "application/problem+json" } },
          ),
      ),
    );
    const error = await api.get("/v1/x").catch((e: unknown) => e);
    expect(error).toBeInstanceOf(ApiProblem);
    expect((error as ApiProblem).notConfigured).toBe(true);
    expect((error as ApiProblem).status).toBe(503);
  });

  it("recognises a team's sign-in requirement and tells its listeners", async () => {
    const answer = (type: string) =>
      new Response(
        JSON.stringify({
          type,
          title: "Single sign-on required",
          status: 403,
          detail: "sso:ssc_1",
        }),
        { status: 403, headers: { "content-type": "application/problem+json" } },
      );
    const heard: string[] = [];
    const off = onSsoRequired((method) => heard.push(method));
    try {
      vi.stubGlobal(
        "fetch",
        vi.fn(async () => answer("urn:ever-one:sso-required")),
      );
      const error = await api.get("/v1/webhooks").catch((e: unknown) => e);
      expect((error as ApiProblem).ssoRequired).toBe(true);
      expect(ssoRequiredMethod(error)).toBe("sso:ssc_1");
      expect(classifyProblem(error)).toBe("sso-required");
      expect(heard).toEqual(["sso:ssc_1"]);

      // Any other 403 is a plain refusal, and the gate hears nothing of it.
      vi.stubGlobal(
        "fetch",
        vi.fn(async () => answer("urn:ever-one:forbidden")),
      );
      const other = await api.get("/v1/webhooks").catch((e: unknown) => e);
      expect(ssoRequiredMethod(other)).toBeNull();
      expect(classifyProblem(other)).toBe("forbidden");
      expect(heard).toEqual(["sso:ssc_1"]);
    } finally {
      off();
    }
  });

  it("recognises a team's second-factor requirement and tells its listeners", async () => {
    const answer = (type: string) =>
      new Response(
        JSON.stringify({ type, title: "Second factor required", status: 403, detail: "add one" }),
        { status: 403, headers: { "content-type": "application/problem+json" } },
      );
    let heard = 0;
    const off = onSecondFactorRequired(() => {
      heard += 1;
    });
    try {
      vi.stubGlobal(
        "fetch",
        vi.fn(async () => answer("urn:ever-one:second-factor-required")),
      );
      const error = await api.get("/v1/teams/current/members").catch((e: unknown) => e);
      expect((error as ApiProblem).secondFactorRequired).toBe(true);
      expect(classifyProblem(error)).toBe("second-factor-required");
      expect(heard).toBe(1);

      // The single sign-on gate's refusal is not this one, nor is a plain 403.
      vi.stubGlobal(
        "fetch",
        vi.fn(async () => answer("urn:ever-one:sso-required")),
      );
      await api.get("/v1/teams/current/members").catch(() => undefined);
      vi.stubGlobal(
        "fetch",
        vi.fn(async () => answer("urn:ever-one:forbidden")),
      );
      await api.get("/v1/teams/current/members").catch(() => undefined);
      expect(heard).toBe(1);
    } finally {
      off();
    }
  });
});
