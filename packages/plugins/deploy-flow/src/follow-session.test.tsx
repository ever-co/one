// The follow page before the session has loaded: it cannot know who started the flow yet, so it
// says nothing about who may retry it. A file of its own, because the session loads once per test
// file.
import "./test/stub";
import "./test/session-pending";

import { me } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { render, screen } from "@solidjs/testing-library";
import { describe, expect, it } from "vitest";
import FollowPage from "./pages/follow";
import { diagnosed } from "./test/flows";
import { routes } from "./test/stub";

describe("before the session has loaded", () => {
  it("says nothing about who may retry the flow", async () => {
    routes.set("GET /v1/deploy-flow/flows/dfl_1", diagnosed("retry"));
    const history = createMemoryHistory();
    history.set({ value: "/deploy/flows/dfl_1" });
    render(() => (
      <MemoryRouter history={history}>
        <Route path="/deploy/flows/:id" component={FollowPage} />
      </MemoryRouter>
    ));
    await screen.findByRole("heading", { name: "The deploy failed" });
    expect(me()).toBeUndefined();
    expect(screen.queryByText("Only the person who started it can retry it.")).toBeNull();
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
  });
});
