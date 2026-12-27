// @vitest-environment jsdom
// R78 on the logs page: the Degraded column shows each kind the framework sent (an unknown kind as
// sent) with its detail where one was kept, and the Degraded filter asks the API for degraded or
// clean entries only. The page checks (`pages.a11y.test.tsx`, `pages.keyboard.test.tsx`) judge the
// same page with the filter off and on.
import "./test/api-stub";

import { fireEvent, waitFor } from "@solidjs/testing-library";
import { afterEach, describe, expect, it } from "vitest";
import { leavePage, named, type Page, visit } from "./test/pages";

const teamLogs = named("the team's logs");

/** The Degraded cell of the row whose route is `route`: each kind, with its detail if any. */
function degraded(container: HTMLElement, route: string): string[][] | string {
  const table = container.querySelector("main table");
  if (!table) throw new Error("no table");
  const column = [...table.querySelectorAll("thead th")].findIndex(
    (th) => th.textContent?.trim() === "Degraded",
  );
  if (column < 0) throw new Error("no Degraded column");
  const row = [...table.querySelectorAll("tbody tr")].find((tr) =>
    [...tr.querySelectorAll("code")].some((c) => c.textContent === route),
  );
  const cell = row?.querySelectorAll("td")[column];
  if (!cell) throw new Error(`no row for ${route}`);
  const items = [...cell.querySelectorAll("li")];
  if (items.length === 0) return cell.textContent?.trim() ?? "";
  return items.map((li) => [...li.children].map((part) => part.textContent?.trim() ?? ""));
}

/** The text of the page's main region. */
const main = (container: HTMLElement) => container.querySelector("main")?.textContent ?? "";

describe("the logs page's degradation (R78)", { timeout: 30_000 }, () => {
  afterEach(leavePage);

  it("shows each kind, with the detail where one was kept, and a dash when clean", () =>
    visit(teamLogs, (container) => {
      expect(degraded(container, "/jobs")).toEqual([
        ["safe-template", "The plan failed validation."],
        ["skeleton"],
      ]);
      expect(degraded(container, "/pricing")).toBe("—");
    }));

  it("shows a kind it does not know as sent", () => {
    const page: Page = {
      ...teamLogs,
      shows: "GET /careers 200",
      fixtures: {
        "/v1/logs": {
          items: [
            {
              id: "log_9",
              requestId: "req_9",
              route: "/careers",
              tier: "synthesis",
              cacheHit: false,
              provenance: {},
              timestamp: "2026-10-20T09:00:00Z",
              level: "warn",
              source: "request",
              message: "GET /careers 200",
              degradation: [{ kind: "budget-capped-2" }],
              project: "acme-site",
            },
          ],
          nextCursor: null,
        },
      },
    };
    return visit(page, (container) => {
      expect(degraded(container, "/careers")).toEqual([["budget-capped-2"]]);
    });
  });

  it("says the Degraded filter may be why nothing matches", () => {
    const page: Page = {
      ...teamLogs,
      url: "/logs?degraded=true",
      shows: "No logs match these filters",
      fixtures: { "/v1/logs?degraded=true&limit=100": { items: [], nextCursor: null } },
    };
    return visit(page, (container) => {
      expect(main(container)).toContain("set Degraded back to All entries");
    });
  });

  it("lets the live tail add only what the Degraded filter keeps", async () => {
    // The live stream, by hand: the test delivers what the server would send.
    const streams: { url: string; listeners: Map<string, (event: MessageEvent) => void> }[] = [];
    class HandStream {
      onopen = null;
      onmessage = null;
      onerror = null;
      readyState = 0;
      readonly listeners = new Map<string, (event: MessageEvent) => void>();
      constructor(readonly url: string) {
        streams.push(this);
      }
      addEventListener(type: string, listener: (event: MessageEvent) => void) {
        this.listeners.set(type, listener);
      }
      removeEventListener() {}
      close() {}
    }
    const global = globalThis as unknown as { EventSource: unknown };
    const quiet = global.EventSource;
    global.EventSource = HandStream;
    const page: Page = {
      ...named("a project's logs"),
      url: "/projects/acme-site/logs?degraded=true",
      shows: "GET /jobs 200",
    };
    try {
      await visit(page, async (container) => {
        const tail = container.querySelector<HTMLInputElement>('input[role="switch"]');
        if (!tail) throw new Error("no Live tail switch");
        await waitFor(() => expect(tail.disabled).toBe(false));
        tail.click();
        // The project's topic, keyed by its id; the stream re-opens with it.
        const topic = "logs:ws_1:prj_2";
        const stream = await waitFor(() => {
          const found = [...streams]
            .reverse()
            .find((s) => decodeURIComponent(s.url).includes(topic));
          if (!found) throw new Error(`no stream for ${topic}`);
          return found;
        });
        const entry = (route: string, degradation?: { kind: string }[]) => ({
          id: `live${route.replace("/", "_")}`,
          requestId: `req${route.replace("/", "_")}`,
          route,
          tier: "synthesis",
          cacheHit: false,
          provenance: {},
          timestamp: "2026-10-20T09:30:00Z",
          level: "info",
          source: "request",
          ...(degradation ? { degradation } : {}),
        });
        stream.listeners.get("message")?.({
          data: JSON.stringify({
            id: "evt_1",
            seq: 1,
            topic,
            type: "logs.appended",
            ts: "2026-10-20T09:30:00Z",
            data: {
              project: "acme-site",
              entries: [entry("/live-clean"), entry("/live-degraded", [{ kind: "skeleton" }])],
            },
          }),
        } as MessageEvent);
        await waitFor(() => expect(main(container)).toContain("/live-degraded"));
        expect(main(container)).not.toContain("/live-clean");
        expect(main(container)).toContain("1 new entry since the tail started");
        expect(degraded(container, "/live-degraded")).toEqual([["skeleton"]]);
      });
    } finally {
      global.EventSource = quiet;
    }
  });

  it("asks for degraded or clean entries only, and clears back to both", () =>
    visit(teamLogs, async (container) => {
      const asked: string[] = [];
      const answer = globalThis.fetch;
      globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
        asked.push(String(input));
        return answer(input, init);
      }) as typeof fetch;
      try {
        const select = container.querySelector<HTMLSelectElement>("#log-degraded");
        if (!select) throw new Error("no Degraded filter");
        expect(select.labels?.[0]?.textContent).toBe("Degraded");

        fireEvent.change(select, { target: { value: "true" } });
        await waitFor(() => {
          expect(main(container)).toContain("GET /jobs 200");
          expect(main(container)).not.toContain("GET /pricing 200");
        });
        expect(asked).toContain("/v1/logs?degraded=true&limit=100");

        fireEvent.change(select, { target: { value: "false" } });
        await waitFor(() => {
          expect(main(container)).toContain("GET /pricing 200");
          expect(main(container)).not.toContain("GET /jobs 200");
        });
        expect(asked).toContain("/v1/logs?degraded=false&limit=100");

        const clear = [...container.querySelectorAll("button")].find(
          (b) => b.textContent === "Clear filters",
        );
        if (!clear) throw new Error("no Clear filters");
        fireEvent.click(clear);
        await waitFor(() => {
          expect(main(container)).toContain("GET /pricing 200");
          expect(main(container)).toContain("GET /jobs 200");
        });
        expect(container.querySelector<HTMLSelectElement>("#log-degraded")?.value).toBe("");
      } finally {
        globalThis.fetch = answer;
      }
    }));
});
