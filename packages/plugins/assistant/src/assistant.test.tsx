import "./test/stub";

import { refreshSession } from "@ever-one/plugin-sdk";
import { Toaster } from "@ever-one/ui";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import type { Component } from "solid-js";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import plugin from "./index";
import { forgetAll } from "./kept";
import { Answer, calls, callsTo, live, routes, signedIn } from "./test/stub";

const Panel = plugin.assistant as Component;
const TOKEN = "odh_0123456789-not-a-real-token";
const SECRET = "odhs_0123456789-not-a-real-secret";
const LABEL = "[issued, not kept here]";

const rotate = {
  id: "call_1",
  name: "deployments.hooks_rotate",
  arguments: { hook: "dhk_1" },
};

const message = (id: string, role: string, content: string, extra: object = {}) => ({
  id,
  role,
  content,
  tool_calls: [],
  tool_call_id: null,
  status: "done",
  ...extra,
});

/** The conversation waiting for the rotate's confirmation. */
const waiting = {
  id: "c1",
  title: "Rotate the hook",
  state: "awaiting_confirmation",
  shows_once: true,
  messages: [
    message("m1", "user", "rotate the ci hook"),
    message("m2", "assistant", "", { tool_calls: [rotate], status: "awaiting_confirmation" }),
  ],
};

/** The same conversation once confirmed: the rotate's answer kept with the label. */
const confirmed = {
  ...waiting,
  state: "idle",
  shows_once: false,
  messages: [
    waiting.messages[0],
    { ...waiting.messages[1], status: "confirmed" },
    message("m3", "tool", JSON.stringify({ id: "dhk_1", secret: LABEL, token: LABEL }), {
      tool_call_id: "call_1",
    }),
    message("m4", "assistant", "Rotated: copy the new token above."),
  ],
};

/** Another conversation, with nothing waiting. */
const other = {
  id: "c2",
  title: "Another",
  state: "idle",
  shows_once: false,
  messages: [
    message("n1", "user", "list my projects"),
    message("n2", "assistant", "You have two projects."),
  ],
};

async function open() {
  render(() => <Panel />);
  const picker = await screen.findByRole("combobox", { name: "Conversation" });
  await screen.findByRole("option", { name: "Rotate the hook" });
  fireEvent.change(picker, { target: { value: "c1" } });
  return picker;
}

beforeEach(async () => {
  routes.set("GET /v1/auth/me", signedIn(["assistant:use"]));
  await refreshSession();
  routes.set("GET /v1/assistant/status", { configured: true });
  routes.set("GET /v1/assistant/conversations", [
    { id: "c1", title: "Rotate the hook", state: "idle", updated_at: "2026-11-22T00:00:00Z" },
  ]);
  routes.set("GET /v1/assistant/conversations/c1", waiting);
  routes.set("POST /v1/assistant/conversations/c1/confirm", () => {
    routes.set("GET /v1/assistant/conversations/c1", confirmed);
    return new Answer(202, {
      shown_once: [
        {
          tool_call_id: "call_1",
          action: "deployments.hooks_rotate",
          values: { "/token": TOKEN, "/secret": SECRET },
        },
      ],
    });
  });
});

afterEach(() => {
  cleanup();
  // What the panels kept outlives them: each test starts afresh.
  forgetAll();
  calls.length = 0;
  for (const key of [...routes.keys()]) if (key !== "GET /v1/auth/me") routes.delete(key);
});

describe("a value shown once (spec 081)", () => {
  it("is shown once under its call, after the confirmation that names its message", async () => {
    await open();
    await screen.findByText(/It issues a value shown only once/);
    fireEvent.click(screen.getByRole("button", { name: "Do it" }));

    const group = await screen.findByRole("region", { name: "Shown once" });
    expect(callsTo("POST", "/v1/assistant/conversations/c1/confirm")[0]?.body).toEqual({
      approve: true,
      message: "m2",
    });
    expect(within(group).getByText(TOKEN)).toBeTruthy();
    expect(within(group).getByText(SECRET)).toBeTruthy();
    expect(within(group).getByRole("button", { name: /token/ })).toBeTruthy();
    expect(within(group).getByRole("button", { name: /secret/ })).toBeTruthy();
    await waitFor(() => expect(document.activeElement).toBe(group));

    // Done: the values are gone, and the answer says where they went.
    fireEvent.click(within(group).getByRole("button", { name: "Done" }));
    await waitFor(() => expect(screen.queryByRole("region", { name: "Shown once" })).toBeNull());
    expect(document.body.textContent).not.toContain(TOKEN);
    // (Under the call, the values can show before the read that brings the call's answer.)
    const note = await screen.findByText(/Its value was shown once, when it was confirmed/);
    // What to do for its kind: a hook is rotated.
    expect(note.textContent).toMatch(/rotate the hook/);
  });

  it("a live re-read keeps the values where they are: the same box, the focus left where it was", async () => {
    await open();
    fireEvent.click(await screen.findByRole("button", { name: "Do it" }));
    const group = await screen.findByRole("region", { name: "Shown once" });
    await waitFor(() => expect(document.activeElement).toBe(group));
    // The person moves on to the message box; the follow-up turn then reads the conversation
    // again (the model's reply added).
    const box = screen.getByRole("textbox", { name: "Message" }) as HTMLTextAreaElement;
    box.focus();
    routes.set("GET /v1/assistant/conversations/c1", {
      ...confirmed,
      messages: [...confirmed.messages, message("m5", "assistant", "Anything else?")],
    });
    await waitFor(() => expect(live("assistant:acc_1")).toBeGreaterThan(0));
    await screen.findByText("Anything else?");
    expect(screen.getByRole("region", { name: "Shown once" })).toBe(group);
    expect(document.activeElement).toBe(box);
    expect(within(group).getByText(TOKEN)).toBeTruthy();
  });

  it("never says a value was shown when its answer did not come, and says what to do for its kind", async () => {
    const create = {
      id: "call_2",
      name: "compute.node_tokens.create",
      arguments: { name: "edge" },
    };
    routes.set("GET /v1/assistant/conversations/c1", {
      ...waiting,
      messages: [
        message("m1", "user", "make a node token"),
        message("m2", "assistant", "", { tool_calls: [create], status: "awaiting_confirmation" }),
      ],
    });
    // The call ran, but its answer was lost on the way.
    routes.set("POST /v1/assistant/conversations/c1/confirm", () => {
      routes.set("GET /v1/assistant/conversations/c1", {
        ...confirmed,
        messages: [
          message("m1", "user", "make a node token"),
          message("m2", "assistant", "", { tool_calls: [create], status: "confirmed" }),
          message("m3", "tool", JSON.stringify({ id: "ntk_1", token: LABEL }), {
            tool_call_id: "call_2",
          }),
        ],
      });
      return new Answer(503, {
        type: "urn:ever-one:unavailable",
        title: "Unavailable",
        status: 503,
        detail: "the connection dropped",
      });
    });
    await open();
    fireEvent.click(await screen.findByRole("button", { name: "Do it" }));
    const note = await screen.findByText(/is not kept here/);
    expect(note.textContent).toMatch(/create another node token, and revoke this one/);
    expect(note.textContent).not.toMatch(/rotate/i);
    expect(screen.queryByText(/was shown once/)).toBeNull();
    expect(screen.queryByRole("region", { name: "Shown once" })).toBeNull();
  });

  it("Do it and Don't wait while the confirmation runs", async () => {
    let release = () => {};
    routes.set(
      "POST /v1/assistant/conversations/c1/confirm",
      () =>
        new Promise((resolve) => {
          release = () => {
            routes.set("GET /v1/assistant/conversations/c1", confirmed);
            resolve(new Answer(202, { shown_once: [] }));
          };
        }),
    );
    await open();
    const doIt = (await screen.findByRole("button", { name: "Do it" })) as HTMLButtonElement;
    const dont = screen.getByRole("button", { name: "Don't" }) as HTMLButtonElement;
    fireEvent.click(doIt);
    await waitFor(() => expect(doIt.disabled).toBe(true));
    expect(dont.disabled).toBe(true);
    fireEvent.click(dont);
    fireEvent.click(doIt);
    expect(callsTo("POST", "/v1/assistant/conversations/c1/confirm")).toHaveLength(1);
    release();
    await waitFor(() => expect(screen.queryByRole("button", { name: "Do it" })).toBeNull());
  });

  it("the picker does not wait for a confirmation: the values it answers wait for their conversation", async () => {
    routes.set("GET /v1/assistant/conversations", [
      { id: "c1", title: "Rotate the hook", state: "idle", updated_at: "2026-11-22T00:00:00Z" },
      { id: "c2", title: "Another", state: "idle", updated_at: "2026-11-22T00:00:00Z" },
    ]);
    routes.set("GET /v1/assistant/conversations/c2", other);
    let release = () => {};
    routes.set(
      "POST /v1/assistant/conversations/c1/confirm",
      () =>
        new Promise((resolve) => {
          release = () => {
            routes.set("GET /v1/assistant/conversations/c1", confirmed);
            resolve(
              new Answer(202, {
                shown_once: [
                  {
                    tool_call_id: "call_1",
                    action: "deployments.hooks_rotate",
                    values: { "/token": TOKEN, "/secret": SECRET },
                  },
                ],
              }),
            );
          };
        }),
    );
    render(() => <Toaster />);
    const picker = (await open()) as HTMLSelectElement;
    fireEvent.click(await screen.findByRole("button", { name: "Do it" }));
    await waitFor(() =>
      expect(callsTo("POST", "/v1/assistant/conversations/c1/confirm")).toHaveLength(1),
    );
    // The person moves on to another conversation while it runs.
    expect(picker.disabled).toBe(false);
    fireEvent.change(picker, { target: { value: "c2" } });
    await screen.findByText("You have two projects.");
    release();
    // Not drawn under another conversation: the person is told where they wait.
    await screen.findByText(/"Rotate the hook" issued values shown only once/);
    expect(screen.queryByRole("region", { name: "Shown once" })).toBeNull();
    expect(document.body.textContent).not.toContain(TOKEN);
    // Opened again, it shows them, once.
    fireEvent.change(picker, { target: { value: "c1" } });
    const group = await screen.findByRole("region", { name: "Shown once" });
    expect(within(group).getByText(TOKEN)).toBeTruthy();
    expect(within(group).getByText(SECRET)).toBeTruthy();
    fireEvent.click(within(group).getByRole("button", { name: "Done" }));
    await screen.findByText(/Its value was shown once, when it was confirmed/);
    expect(document.body.textContent).not.toContain(TOKEN);
  });

  it("while a read fails, the message box and the confirmation wait for a good read", async () => {
    await open();
    await screen.findByRole("button", { name: "Do it" });
    routes.set(
      "GET /v1/assistant/conversations/c1",
      new Answer(502, {
        type: "urn:ever-one:upstream",
        title: "Upstream failure",
        status: 502,
        detail: "postgres is unavailable",
      }),
    );
    await waitFor(() => expect(live("assistant:acc_1")).toBeGreaterThan(0));
    const failed = await screen.findByRole("alert");
    expect(failed.textContent).toMatch(/Could not read this conversation/);
    // The read on screen is the last good one: nothing acts on it.
    const doIt = screen.getByRole("button", { name: "Do it" }) as HTMLButtonElement;
    expect(doIt.disabled).toBe(true);
    expect((screen.getByRole("button", { name: "Don't" }) as HTMLButtonElement).disabled).toBe(
      true,
    );
    expect((screen.getByRole("textbox", { name: "Message" }) as HTMLTextAreaElement).disabled).toBe(
      true,
    );
    expect((screen.getByRole("button", { name: "Send" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(doIt);
    expect(callsTo("POST", "/v1/assistant/conversations/c1/confirm")).toHaveLength(0);
    // Read again once it can be: the confirmation and the message box are back.
    routes.set("GET /v1/assistant/conversations/c1", waiting);
    fireEvent.click(within(failed).getByRole("button", { name: "Read it again" }));
    await waitFor(() => expect(screen.queryByRole("alert")).toBeNull());
    expect((screen.getByRole("button", { name: "Do it" }) as HTMLButtonElement).disabled).toBe(
      false,
    );
    expect((screen.getByRole("textbox", { name: "Message" }) as HTMLTextAreaElement).disabled).toBe(
      false,
    );
  });

  it("a conversation that is gone is dropped, not kept on screen", async () => {
    const picker = (await open()) as HTMLSelectElement;
    await screen.findByText("rotate the ci hook");
    // Removed elsewhere.
    routes.delete("GET /v1/assistant/conversations/c1");
    routes.set("GET /v1/assistant/conversations", []);
    await waitFor(() => expect(live("assistant:acc_1")).toBeGreaterThan(0));
    await screen.findByText(/Ask me to do things in Acme/);
    expect(picker.value).toBe("");
    expect(screen.queryByText("rotate the ci hook")).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("a conversation gone while its values are shown keeps them until Done", async () => {
    await open();
    fireEvent.click(await screen.findByRole("button", { name: "Do it" }));
    const group = await screen.findByRole("region", { name: "Shown once" });
    await screen.findByText("Rotated: copy the new token above.");
    routes.delete("GET /v1/assistant/conversations/c1");
    await waitFor(() => expect(live("assistant:acc_1")).toBeGreaterThan(0));
    await screen.findByRole("alert");
    expect(screen.getByRole("region", { name: "Shown once" })).toBe(group);
    expect(within(group).getByText(TOKEN)).toBeTruthy();
    fireEvent.click(within(group).getByRole("button", { name: "Done" }));
    await screen.findByText(/Ask me to do things in Acme/);
    expect(document.body.textContent).not.toContain(TOKEN);
  });

  it("a team switch closes the conversation opened in the team before", async () => {
    const picker = (await open()) as HTMLSelectElement;
    await screen.findByRole("button", { name: "Do it" });
    const beta = signedIn(["assistant:use"]);
    routes.set("GET /v1/auth/me", {
      ...beta,
      workspace: { ...beta.workspace, id: "ws_2", name: "Beta", slug: "beta" },
    });
    routes.set("GET /v1/assistant/conversations", []);
    await refreshSession();
    await screen.findByText(/Ask me to do things in Beta/);
    expect(picker.value).toBe("");
    expect(screen.queryByText("rotate the ci hook")).toBeNull();
    expect(screen.queryByRole("button", { name: "Do it" })).toBeNull();
  });

  it("answered while the panel is closed wait for it, and a toast says where", async () => {
    let release = () => {};
    routes.set(
      "POST /v1/assistant/conversations/c1/confirm",
      () =>
        new Promise((resolve) => {
          release = () => {
            routes.set("GET /v1/assistant/conversations/c1", confirmed);
            resolve(
              new Answer(202, {
                shown_once: [
                  {
                    tool_call_id: "call_1",
                    action: "deployments.hooks_rotate",
                    values: { "/token": TOKEN, "/secret": SECRET },
                  },
                ],
              }),
            );
          };
        }),
    );
    render(() => <Toaster />);
    const panel = render(() => <Panel />);
    const picker = await screen.findByRole("combobox", { name: "Conversation" });
    await screen.findByRole("option", { name: "Rotate the hook" });
    fireEvent.change(picker, { target: { value: "c1" } });
    fireEvent.click(await screen.findByRole("button", { name: "Do it" }));
    await waitFor(() =>
      expect(callsTo("POST", "/v1/assistant/conversations/c1/confirm")).toHaveLength(1),
    );
    // The person closes the panel (Ctrl/Cmd+J) while it runs.
    panel.unmount();
    release();
    await screen.findByText(
      /"Rotate the hook" issued values shown only once: open the assistant and the conversation/,
    );
    expect(document.body.textContent).not.toContain(TOKEN);
    // Opened again, the conversation shows them, once.
    render(() => <Panel />);
    const again = await screen.findByRole("combobox", { name: "Conversation" });
    await screen.findByRole("option", { name: "Rotate the hook" });
    fireEvent.change(again, { target: { value: "c1" } });
    const group = await screen.findByRole("region", { name: "Shown once" });
    expect(within(group).getByText(TOKEN)).toBeTruthy();
    fireEvent.click(within(group).getByRole("button", { name: "Done" }));
    await screen.findByText(/Its value was shown once, when it was confirmed/);
    expect(document.body.textContent).not.toContain(TOKEN);
  });

  it("issued after the confirmation's request was gone, come with the next read, once (6i)", async () => {
    // The confirmation's request was gone when its values came (a reload, a dropped connection):
    // they wait for the person's next read of the conversation, which carries them once.
    let reads = 0;
    routes.set("GET /v1/assistant/conversations/c1", () => {
      reads += 1;
      return reads > 1
        ? confirmed
        : {
            ...confirmed,
            shown_once: [
              {
                tool_call_id: "call_1",
                action: "deployments.hooks_rotate",
                values: { "/token": TOKEN, "/secret": SECRET },
              },
            ],
          };
    });
    await open();
    const group = await screen.findByRole("region", { name: "Shown once" });
    expect(within(group).getByText(TOKEN)).toBeTruthy();
    expect(within(group).getByText(SECRET)).toBeTruthy();
    // A live re-read, which no longer carries them, leaves them where they are.
    await waitFor(() => expect(live("assistant:acc_1")).toBeGreaterThan(0));
    await waitFor(() => expect(reads).toBeGreaterThan(1));
    expect(screen.getByRole("region", { name: "Shown once" })).toBe(group);
    // Done: gone, and the answer says where they went.
    fireEvent.click(within(group).getByRole("button", { name: "Done" }));
    await waitFor(() => expect(screen.queryByRole("region", { name: "Shown once" })).toBeNull());
    expect(document.body.textContent).not.toContain(TOKEN);
    await screen.findByText(/Its value was shown once, when it was confirmed/);
  });

  it("values answered after a team switch say which team they wait in, and wait there", async () => {
    let release = () => {};
    routes.set(
      "POST /v1/assistant/conversations/c1/confirm",
      () =>
        new Promise((resolve) => {
          release = () => {
            routes.set("GET /v1/assistant/conversations/c1", confirmed);
            resolve(
              new Answer(202, {
                shown_once: [
                  {
                    tool_call_id: "call_1",
                    action: "deployments.hooks_rotate",
                    values: { "/token": TOKEN, "/secret": SECRET },
                  },
                ],
              }),
            );
          };
        }),
    );
    render(() => <Toaster />);
    const picker = (await open()) as HTMLSelectElement;
    fireEvent.click(await screen.findByRole("button", { name: "Do it" }));
    await waitFor(() =>
      expect(callsTo("POST", "/v1/assistant/conversations/c1/confirm")).toHaveLength(1),
    );
    // The person switches team while it runs.
    const acme = routes.get("GET /v1/auth/me");
    const beta = signedIn(["assistant:use"]);
    routes.set("GET /v1/auth/me", {
      ...beta,
      workspace: { ...beta.workspace, id: "ws_2", name: "Beta", slug: "beta" },
    });
    routes.set("GET /v1/assistant/conversations", []);
    await refreshSession();
    await screen.findByText(/Ask me to do things in Beta/);
    release();
    // The toast says where they wait: another team's conversation, not one of this team's.
    await screen.findByText(
      /"Rotate the hook" in Acme issued values shown only once: switch to Acme and open it/,
    );
    expect(screen.queryByRole("region", { name: "Shown once" })).toBeNull();
    expect(document.body.textContent).not.toContain(TOKEN);
    // Back in Acme, the conversation opened shows them, once.
    routes.set("GET /v1/auth/me", acme);
    routes.set("GET /v1/assistant/conversations", [
      { id: "c1", title: "Rotate the hook", state: "idle", updated_at: "2026-11-22T00:00:00Z" },
    ]);
    await refreshSession();
    await screen.findByRole("option", { name: "Rotate the hook" });
    fireEvent.change(picker, { target: { value: "c1" } });
    const group = await screen.findByRole("region", { name: "Shown once" });
    expect(within(group).getByText(TOKEN)).toBeTruthy();
    fireEvent.click(within(group).getByRole("button", { name: "Done" }));
    await screen.findByText(/Its value was shown once, when it was confirmed/);
    expect(document.body.textContent).not.toContain(TOKEN);
  });

  it("stay on screen when the read after the confirmation fails, which says it failed", async () => {
    routes.set("POST /v1/assistant/conversations/c1/confirm", () => {
      // What followed the call failed on the server, and so does reading the conversation.
      routes.set(
        "GET /v1/assistant/conversations/c1",
        new Answer(502, {
          type: "urn:ever-one:upstream",
          title: "Upstream failure",
          status: 502,
          detail: "postgres is unavailable",
        }),
      );
      return new Answer(202, {
        shown_once: [
          {
            tool_call_id: "call_1",
            action: "deployments.hooks_rotate",
            values: { "/token": TOKEN, "/secret": SECRET },
          },
        ],
      });
    });
    await open();
    fireEvent.click(await screen.findByRole("button", { name: "Do it" }));
    const group = await screen.findByRole("region", { name: "Shown once" });
    expect(within(group).getByText(TOKEN)).toBeTruthy();
    expect(within(group).getByText(SECRET)).toBeTruthy();
    const failed = await screen.findByRole("alert");
    expect(failed.textContent).toMatch(/Could not read this conversation/);
    expect(failed.textContent).toMatch(/postgres is unavailable/);
    // Answered: the read kept on screen, from before it, does not offer it again.
    expect(screen.queryByRole("button", { name: "Do it" })).toBeNull();
    // Read again once it can be: the same box, the call's answer now beside it.
    routes.set("GET /v1/assistant/conversations/c1", confirmed);
    fireEvent.click(within(failed).getByRole("button", { name: "Read it again" }));
    await screen.findByText("Rotated: copy the new token above.");
    expect(screen.getByRole("region", { name: "Shown once" })).toBe(group);
    expect(screen.queryByText(/Could not read this conversation/)).toBeNull();
  });

  it("is not shown by another view: the conversation opened again shows the label", async () => {
    const picker = await open();
    fireEvent.click(await screen.findByRole("button", { name: "Do it" }));
    await screen.findByRole("region", { name: "Shown once" });

    fireEvent.change(picker, { target: { value: "" } });
    fireEvent.change(picker, { target: { value: "c1" } });
    await screen.findByText(/Its value was shown once, when it was confirmed/);
    expect(screen.queryByRole("region", { name: "Shown once" })).toBeNull();
    expect(document.body.textContent).not.toContain(TOKEN);
    expect(document.body.textContent).not.toContain(SECRET);
  });

  it("a confirmation carried out elsewhere is said to be under way, and the message box waits for it", async () => {
    // Read after a reload, or in another tab, while the confirmed rotate runs: the conversation
    // still waits for it, and no message waits for the person.
    routes.set("GET /v1/assistant/conversations/c1", {
      ...waiting,
      shows_once: false,
      messages: [waiting.messages[0], { ...waiting.messages[1], status: "confirmed" }],
    });
    await open();
    await screen.findByText(/Carrying out the confirmed action/);
    expect(screen.queryByRole("button", { name: "Do it" })).toBeNull();
    const box = screen.getByRole("textbox", { name: "Message" }) as HTMLTextAreaElement;
    const send = screen.getByRole("button", { name: "Send" }) as HTMLButtonElement;
    expect(box.disabled).toBe(true);
    expect(send.disabled).toBe(true);
    // Carried out: the message box is back.
    routes.set("GET /v1/assistant/conversations/c1", confirmed);
    await waitFor(() => expect(live("assistant:acc_1")).toBeGreaterThan(0));
    await screen.findByText("Rotated: copy the new token above.");
    expect(screen.queryByText(/Carrying out the confirmed action/)).toBeNull();
    expect(box.disabled).toBe(false);
    expect(send.disabled).toBe(false);
  });

  it("an older message left waiting before a confirmed one offers no buttons", async () => {
    // An orphan: an older turn left it waiting, and a later confirmation was claimed since.
    const orphan = message("m0", "assistant", "", {
      tool_calls: [{ ...rotate, id: "call_0" }],
      status: "awaiting_confirmation",
    });
    const claimed = [orphan, waiting.messages[0], { ...waiting.messages[1], status: "confirmed" }];
    routes.set("GET /v1/assistant/conversations/c1", {
      ...waiting,
      shows_once: false,
      messages: claimed,
    });
    await open();
    await screen.findByText("rotate the ci hook");
    expect(screen.queryByRole("button", { name: "Do it" })).toBeNull();
    await screen.findByText(/Carrying out the confirmed action/);
    // Control: a message waiting after the confirmed one is offered, and is the one confirmed.
    routes.set("GET /v1/assistant/conversations/c1", {
      ...waiting,
      messages: [
        ...claimed,
        message("m3", "tool", '{"id":"dhk_1"}', { tool_call_id: "call_1" }),
        message("m4", "user", "rotate it again"),
        message("m5", "assistant", "", {
          tool_calls: [{ ...rotate, id: "call_5" }],
          status: "awaiting_confirmation",
        }),
      ],
    });
    await waitFor(() => expect(live("assistant:acc_1")).toBeGreaterThan(0));
    fireEvent.click(await screen.findByRole("button", { name: "Do it" }));
    await waitFor(() =>
      expect(callsTo("POST", "/v1/assistant/conversations/c1/confirm")[0]?.body).toEqual({
        approve: true,
        message: "m5",
      }),
    );
  });

  it("control: a confirmation whose calls show nothing once shows no values", async () => {
    routes.set("GET /v1/assistant/conversations/c1", { ...waiting, shows_once: false });
    routes.set("POST /v1/assistant/conversations/c1/confirm", () => {
      routes.set("GET /v1/assistant/conversations/c1", {
        ...confirmed,
        messages: [
          ...confirmed.messages.slice(0, 2),
          message("m3", "tool", '{"id":"dhk_1"}', {
            tool_call_id: "call_1",
          }),
        ],
      });
      return new Answer(202, { shown_once: [] });
    });
    await open();
    await screen.findByRole("button", { name: "Do it" });
    expect(screen.queryByText(/It issues a value shown only once/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Do it" }));
    await waitFor(() => expect(screen.queryByRole("button", { name: "Do it" })).toBeNull());
    expect(screen.queryByRole("region", { name: "Shown once" })).toBeNull();
    expect(screen.queryByText(/Its value was shown once/)).toBeNull();
  });
});
