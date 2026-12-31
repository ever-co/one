// @vitest-environment jsdom
import "./test/api-stub";
import apps from "@ever-one/plugin-apps";
import { refreshSession } from "@ever-one/plugin-sdk";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, fireEvent, render, screen, within } from "@solidjs/testing-library";
import { afterEach, expect, it, vi } from "vitest";
import { stub } from "./test/api-stub";

const previous = stub.fixtures["/v1/auth/me"];
const catalogue = stub.fixtures["/v1/apps"];
const workspace = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const repo = "https://github.com/acme/notes";
const slow = { timeout: 15000 };

afterEach(() => {
  cleanup();
  stub.fixtures["/v1/auth/me"] = previous;
  stub.fixtures["/v1/apps"] = catalogue;
  vi.unstubAllGlobals();
});

async function show(permissions: string[]) {
  stub.signedOut = false;
  stub.fixtures["/v1/auth/me"] = {
    ...stub.me,
    workspace: { ...stub.me.workspace, id: workspace, permissions },
  };
  stub.fixtures["/v1/apps"] = [];
  await refreshSession();
  const route = apps.routes?.find((r) => r.path === "/apps");
  if (!route) throw new Error("Missing Apps route");
  const history = createMemoryHistory();
  history.set({ value: route.path });
  render(() => (
    <MemoryRouter history={history}>
      <Route path={route.path} component={route.component} />
    </MemoryRouter>
  ));
  await screen.findByText("No apps in the catalogue yet", undefined, slow);
  fireEvent.click(screen.getByRole("button", { name: "Install from GitHub" }));
  return within(await screen.findByRole("dialog"));
}

it("copies the exact URL install with an empty catalogue and no team permission", async () => {
  const box = await show([]);
  const writeText = vi.fn().mockResolvedValue(undefined);
  vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
  expect(box.queryByRole("switch")).toBeNull();
  const input = box.getByLabelText("Public GitHub URL");
  fireEvent.input(input, { target: { value: `${repo} --target elsewhere` } });
  expect(box.getByRole("alert")).toBeTruthy();
  expect(box.queryByRole("button", { name: "Copy command" })).toBeNull();
  fireEvent.input(input, { target: { value: repo } });
  fireEvent.click(box.getByRole("button", { name: "Copy command" }));
  expect(writeText).toHaveBeenCalledWith(`ever one install ${repo}`);
}, 30000);

it("uses the current workspace only on request, preserving an exact release tag", async () => {
  const box = await show(["app-document:read"]);
  const url = `${repo}/releases/tag/v1.0.0`;
  fireEvent.input(box.getByLabelText("Public GitHub URL"), { target: { value: url } });
  expect(box.getByText(`ever one install ${url}`)).toBeTruthy();
  fireEvent.click(box.getByRole("switch"));
  expect(box.getByText(`ever one install ${url} --publisher-workspace ${workspace}`)).toBeTruthy();
  fireEvent.click(box.getByRole("button", { name: "Done" }));
  fireEvent.click(screen.getByRole("button", { name: "Install from GitHub" }));
  expect(screen.queryByText(/ever one install/)).toBeNull();
}, 30000);
