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
  fireEvent.click(screen.getByRole("button", { name: "New app" }));
  return within(await screen.findByRole("dialog"));
}

function clipboard() {
  const writeText = vi.fn().mockResolvedValue(undefined);
  vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
  return writeText;
}

it("starts from an empty catalogue and copies only a validated starter", async () => {
  const box = await show([]);
  const copy = clipboard();
  const folder = box.getByLabelText("Folder name");
  const git = box.getByRole("switch", { name: /Git repository/ });
  const access = box.getByRole("switch", { name: /Allow public/ });
  expect(
    box.getByText(
      "ever one app new field-notes --template static && cd ./field-notes && ever one dev",
    ),
  ).toBeTruthy();
  fireEvent.input(folder, { target: { value: "x; run" } });
  expect(box.getByRole("alert")).toBeTruthy();
  expect(box.queryByRole("button", { name: "Copy command" })).toBeNull();
  fireEvent.input(folder, { target: { value: "paper" } });
  fireEvent.click(git);
  fireEvent.click(access);
  fireEvent.click(box.getByRole("button", { name: "Copy command" }));
  expect(copy).toHaveBeenLastCalledWith(
    "ever one app new paper --template static --no-git --public && cd ./paper && ever one dev",
  );
  const starter = box.getByLabelText("Starter");
  fireEvent.change(starter, { target: { value: "web" } });
  expect(box.queryByRole("switch", { name: /Allow public/ })).toBeNull();
  fireEvent.click(box.getByRole("button", { name: "Copy command" }));
  expect(copy).toHaveBeenLastCalledWith(
    "ever one app new paper --template web --no-git && cd ./paper && ever one dev",
  );
  fireEvent.change(starter, { target: { value: "worker" } });
  expect(box.getByText(/Edit dist\/index.js/)).toBeTruthy();
  fireEvent.change(starter, { target: { value: "static" } });
  expect((box.getByRole("switch", { name: /Allow public/ }) as HTMLInputElement).checked).toBe(
    false,
  );
}, 30000);

it("previews the complete agent instructions and clears the request on close", async () => {
  const box = await show([]);
  const copy = clipboard();
  fireEvent.click(box.getByRole("tab", { name: "My coding agent" }));
  const idea = await box.findByLabelText("App idea (optional)");
  fireEvent.input(idea, { target: { value: "https://example.com" } });
  expect(box.getByRole("alert")).toBeTruthy();
  expect(box.queryByRole("button", { name: "Copy prompt" })).toBeNull();
  fireEvent.input(idea, { target: { value: "A shared reading list" } });
  const prompt = box.getByText(/Stop and ask the owner/).textContent;
  expect(prompt).toContain("Requested idea\n\nA shared reading list\n");
  fireEvent.click(box.getByRole("button", { name: "Copy prompt" }));
  expect(copy).toHaveBeenCalledWith(prompt);
  fireEvent.click(box.getByRole("button", { name: "Done" }));
  fireEvent.click(screen.getByRole("button", { name: "New app" }));
  expect(screen.queryByText(/A shared reading list/)).toBeNull();
  expect(screen.getByLabelText("Folder name")).toBeTruthy();
}, 30000);

it("forgets the proposed name and access when switching teams", async () => {
  const box = await show([]);
  fireEvent.input(box.getByLabelText("Folder name"), { target: { value: "paper" } });
  fireEvent.click(box.getByRole("switch", { name: /Allow public/ }));
  stub.fixtures["/v1/auth/me"] = {
    ...stub.me,
    workspace: { ...stub.me.workspace, id: "01ARZ3NDEKTSV4RRFFQ69G5FAW", permissions: [] },
  };
  await refreshSession();
  expect(
    screen.getByText(
      "ever one app new field-notes --template static && cd ./field-notes && ever one dev",
    ),
  ).toBeTruthy();
  expect(screen.queryByText(/--public/)).toBeNull();
}, 30000);

const permissions = ["app-studio:read", "app-studio:create"];
const sessionId = "crs_01ARZ3NDEKTSV4RRFFQ69G5FAW";
const saveButton = { name: "Save starter to workspace" };
const settings = "/v1/app-studio/settings";
const preview = {
  template_id: "builtin:web",
  name: "paper",
  digest: `sha256:${"a".repeat(64)}`,
  public: false,
};
const session = {
  workspace_id: workspace,
  kind: "template",
  step: "starter_ready",
  status: "waiting",
  template_id: preview.template_id,
  id: sessionId,
  source: preview,
};

function serveStudio(
  save: (body: Record<string, string>) => Response,
  describe = async () => Response.json(preview),
) {
  const fetch = globalThis.fetch;
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const path = new URL(String(input), "http://localhost").pathname;
      if (path === settings) return Response.json({ kinds: ["template"] });
      if (path === "/v1/actions/app-studio.templates.get") return describe();
      if (path === "/v1/app-studio/sessions") return save(JSON.parse(String(init?.body)));
      return fetch(input, init);
    }),
  );
}

it("saves a private starter on request and reuses the retry key after a lost reply", async () => {
  const save = vi.fn((_body: Record<string, string>) => Response.json(session));
  save.mockReturnValueOnce(Response.json({ status: 503 }, { status: 503 }));
  serveStudio(save);
  const box = await show(permissions);
  const copy = clipboard();
  await box.findByRole("button", saveButton);
  expect(save).not.toHaveBeenCalled();
  fireEvent.click(box.getByRole("switch", { name: /Allow public/ }));
  expect(box.queryByRole("button", saveButton)).toBeNull();
  fireEvent.input(box.getByLabelText("Folder name"), { target: { value: "paper" } });
  fireEvent.change(box.getByLabelText("Starter"), { target: { value: "web" } });
  fireEvent.click(box.getByRole("switch", { name: /Git repository/ }));
  fireEvent.click(box.getByRole("button", saveButton));
  await box.findByRole("alert");
  fireEvent.click(box.getByRole("button", saveButton));
  await box.findByText("Starter saved to this workspace");
  expect(save).toHaveBeenCalledTimes(2);
  const request = save.mock.calls[0]?.[0];
  expect(request).toEqual({
    workspace_id: workspace,
    kind: "template",
    request_key: expect.stringMatching(/^[0-7][0-9A-HJKMNP-TV-Z]{25}$/),
    template_id: preview.template_id,
    name: preview.name,
    digest: preview.digest,
  });
  expect(save.mock.calls[1]?.[0]).toEqual(request);
  fireEvent.click(box.getByRole("button", { name: "Copy command" }));
  expect(copy).toHaveBeenLastCalledWith(
    `ever one app sessions open ${sessionId} --workspace ${workspace} --no-git && cd ./paper && ever one dev`,
  );
  fireEvent.click(box.getByRole("switch", { name: /Git repository/ }));
  expect(
    box.getByText(
      `ever one app sessions open ${sessionId} --workspace ${workspace} && cd ./paper && ever one dev`,
    ),
  ).toBeTruthy();
  expect(save).toHaveBeenCalledTimes(2);
  fireEvent.input(box.getByLabelText("Folder name"), { target: { value: "another" } });
  expect(box.queryByText(/sessions open/)).toBeNull();
}, 30000);

it("does not copy an unsafe ID or save a different selection", async () => {
  const save = vi.fn(() => Response.json({ ...session, id: `${sessionId}; run` }));
  serveStudio(save);
  const box = await show(permissions);
  fireEvent.click(await box.findByRole("button", saveButton));
  await box.findByRole("alert");
  expect(save).not.toHaveBeenCalled();
  fireEvent.input(box.getByLabelText("Folder name"), { target: { value: "paper" } });
  fireEvent.change(box.getByLabelText("Starter"), { target: { value: "web" } });
  fireEvent.click(box.getByRole("button", saveButton));
  await box.findByRole("alert");
  expect(save).toHaveBeenCalledTimes(1);
  expect(box.queryByText(/sessions open/)).toBeNull();
  expect(box.getByText(/app new paper/)).toBeTruthy();
}, 30000);

it.each(["close", "switch"])(
  "stops a pending preview on %s",
  async (mode) => {
    const save = vi.fn(() => Response.json(session));
    let finish: () => void = () => {};
    const describe = vi.fn(
      () =>
        new Promise<Response>((resolve) => {
          finish = () => resolve(Response.json(preview));
        }),
    );
    serveStudio(save, describe);
    const box = await show(permissions);
    fireEvent.input(box.getByLabelText("Folder name"), { target: { value: "paper" } });
    fireEvent.change(box.getByLabelText("Starter"), { target: { value: "web" } });
    fireEvent.click(await box.findByRole("button", saveButton));
    await vi.waitFor(() => expect(describe).toHaveBeenCalledTimes(1));
    if (mode === "close") fireEvent.click(box.getByRole("button", { name: "Done" }));
    else {
      stub.fixtures["/v1/auth/me"] = {
        ...stub.me,
        workspace: { ...stub.me.workspace, id: sessionId.slice(4), permissions },
      };
      await refreshSession();
    }
    finish();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(save).not.toHaveBeenCalled();
  },
  30000,
);
