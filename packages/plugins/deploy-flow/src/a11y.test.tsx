// @vitest-environment jsdom
// The follow page in each of its states, run through axe-core like the kit's own check (spec 007
// decision 4), and operable from the keyboard alone: every control is a native link or button
// with a name, none taken out of the tab order. Colour contrast is left out because jsdom computes
// no styles; the design tokens are checked for contrast in `@ever-one/tokens`.
import "./test/stub";

import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import axe from "axe-core";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import FollowPage from "./pages/follow";
import {
  canceled,
  canceledDuringDeploy,
  deployed,
  diagnosed,
  failedInDeploy,
  flowOf,
  nothingDeployed,
  settledUndo,
  undone,
  undoneAll,
  undoneNone,
} from "./test/flows";
import { Answer, openStream, problem, routes } from "./test/stub";

const GET = "GET /v1/deploy-flow/flows/dfl_1";
const POST = "POST /v1/deploy-flow/flows";

vi.setConfig({ testTimeout: 30_000 });
document.elementFromPoint ??= () => null;
document.elementsFromPoint ??= () => [];

async function violations(root: Element): Promise<string[]> {
  const result = await axe.run(root, {
    rules: { "color-contrast": { enabled: false }, region: { enabled: false } },
  });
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

/** Every focusable control: a link with an address or a button, named, in the tab order. */
function keyboardProblems(root: Element): string[] {
  const out: string[] = [];
  for (const el of root.querySelectorAll("a, button, [tabindex], [role='button']")) {
    const name = (el.getAttribute("aria-label") ?? el.textContent ?? "").trim();
    if (el.tagName === "A" && !el.getAttribute("href"))
      out.push(`a link without an address: ${name}`);
    if (el.tagName !== "A" && el.tagName !== "BUTTON" && el.getAttribute("tabindex") !== "0") {
      out.push(`not a native control: ${el.outerHTML.slice(0, 80)}`);
    }
    if (el.getAttribute("tabindex") === "-1") out.push(`out of the tab order: ${name}`);
    if (!name) out.push(`a control without a name: ${el.outerHTML.slice(0, 80)}`);
  }
  return out;
}

function show() {
  const history = createMemoryHistory();
  history.set({ value: "/deploy/flows/dfl_1" });
  return render(() => (
    <main>
      <MemoryRouter history={history}>
        <Route path="/deploy/flows/:id" component={FollowPage} />
      </MemoryRouter>
    </main>
  ));
}

beforeAll(async () => {
  document.documentElement.lang = "en";
  await refreshSession();
});

afterEach(() => {
  cleanup();
  routes.delete(GET);
  routes.delete(POST);
});

/** The checks every state passes: axe, the keyboard, and one page heading. */
async function judged(container: Element) {
  expect(await violations(container)).toEqual([]);
  expect(keyboardProblems(container)).toEqual([]);
  // One page heading, the flow's or its state's.
  expect(container.querySelectorAll("h1")).toHaveLength(1);
}

describe("the follow page, accessible in every state", () => {
  const states: [string, unknown, string][] = [
    ["running", flowOf(), "Deploying"],
    ["deployed", deployed(), "Deployed"],
    ["nothing deployed", nothingDeployed(), "Created, nothing deployed"],
    ["failed in its deploy, the retry as its next", diagnosed("retry"), "The deploy failed"],
    ["failed in its deploy, a link as its next", diagnosed("fix_variable"), "Set the variable"],
    ["failed in its deploy, the docs as its next", diagnosed("ask_operator"), "Who to ask"],
    ["failed and undone", undoneAll(), "Failed, and what it made was taken back"],
    ["failed and partly undone", undone(), "Failed, and part of what it made was taken back"],
    ["failed, its removals kept", undoneNone(), "Failed"],
    ["failed after its deploy began, nothing taken back", failedInDeploy(), "Failed"],
    ["canceled before its deploy", canceled(), "Canceled"],
    ["canceled during its deploy", canceledDuringDeploy(), "Canceled"],
    ["its clean-up did not finish", settledUndo(), "Failed, and its clean-up did not finish"],
    ["never confirmed", flowOf({ status: "planned", steps: [] }), "Not created"],
    [
      "a status the page does not know",
      flowOf({ status: "pausing" }),
      "A status this page does not know",
    ],
    [
      "no permission",
      problem(403, "forbidden", "missing permission"),
      "You can't follow this flow",
    ],
    ["not found", undefined, "No such deploy flow"],
  ];
  for (const [label, answer, heading] of states) {
    it(`${label}: no axe violation, every control on the keyboard`, async () => {
      if (answer !== undefined) routes.set(GET, answer);
      const { container } = show();
      await screen.findAllByText(heading);
      await judged(container);
    });
  }

  it("the session ended: no axe violation, every control on the keyboard", async () => {
    routes.set(GET, problem(401, "unauthenticated", "sign in"));
    try {
      const { container } = show();
      await screen.findByRole("heading", { name: "Your session ended" });
      await judged(container);
    } finally {
      // A 401 ends the session everywhere: sign in again for the tests after this one.
      await refreshSession();
    }
  });

  it("not read again: no axe violation, every control on the keyboard", async () => {
    let fail = false;
    routes.set(GET, () => (fail ? problem(503, "unavailable", "the server is busy") : flowOf()));
    const { container } = show();
    await screen.findAllByText("Deploying");
    // The stream turning live reads the flow again, and that reading fails.
    fail = true;
    await waitFor(() => expect(openStream()).toBeGreaterThan(0));
    await screen.findByText("Not read again");
    await judged(container);
  });

  it("a refused retry's banner, with its docs link: no axe violation, every control on the keyboard", async () => {
    routes.set(GET, diagnosed("retry"));
    routes.set(POST, problem(400, "invalid_input", "a value is needed for: API_TOKEN"));
    const { container } = show();
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
    await screen.findByRole("link", { name: /How to retry with values/ });
    await judged(container);
  });

  it("an accepted retry's banner: no axe violation, every control on the keyboard", async () => {
    routes.set(GET, diagnosed("retry"));
    routes.set(POST, () => {
      // The reading after the retry is still on its way: the banner stays until it lands.
      routes.set(GET, new Promise(() => {}));
      return new Answer(202, { flow: "dfl_1", status: "applying", poll: "" });
    });
    const { container } = show();
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
    await screen.findByText("Retrying: the steps below follow it.");
    await judged(container);
  });
});
