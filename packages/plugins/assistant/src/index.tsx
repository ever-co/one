import { ApiProblem, api, can, definePlugin, me, useLiveQuery } from "@ever-one/plugin-sdk";
import { Alert, Button, CopyButton, Spinner, Textarea, toast } from "@ever-one/ui";
import Bot from "lucide-solid/icons/bot";
import Plus from "lucide-solid/icons/plus";
import {
  createEffect,
  createMemo,
  createResource,
  createSignal,
  For,
  on,
  onCleanup,
  onMount,
  Show,
} from "solid-js";
import {
  answered,
  answering,
  held,
  keepFor,
  type ShownOnce,
  seen,
  seenKey,
  setAnswered,
  setAnswering,
  setHeld,
  setSeen,
} from "./kept";

interface Conversation {
  id: string;
  title: string;
  state: "idle" | "thinking" | "awaiting_confirmation";
  updated_at: string;
}

interface ToolCall {
  id: string;
  name: string;
  arguments: Record<string, unknown>;
}

interface Message {
  id: string;
  role: "user" | "assistant" | "tool" | "system";
  content: string;
  tool_calls: ToolCall[];
  tool_call_id: string | null;
  status: string;
}

interface Detail {
  id: string;
  title: string;
  state: Conversation["state"];
  messages: Message[];
  /** A call waiting for the confirmation shows a value once (spec 081). */
  shows_once?: boolean;
  /**
   * Values a confirmation issued after its request was gone, which this read carries to the
   * person, once (6i).
   */
  shown_once?: ShownOnce[];
}

/** What the conversation keeps where a value shown once was (`SHOWN_ONCE` on the server). */
const SHOWN_ONCE = "[issued, not kept here]";

const topics = () => (me() ? [`assistant:${me()?.account.id}`] : []);

function message(error: unknown): string {
  return error instanceof ApiProblem ? error.detail || error.message : String(error);
}

/** A value's name from its JSON pointer: `/signing/secret` is "signing secret". */
function nameOf(pointer: string): string {
  return pointer
    .split("/")
    .filter(Boolean)
    .map((part) => part.replaceAll("~1", "/").replaceAll("~0", "~"))
    .join(" ")
    .replaceAll("_", " ");
}

function textOf(value: unknown): string {
  return typeof value === "string" ? value : JSON.stringify(value);
}

/**
 * How to get a new value when the one shown once was not copied, by the action that issued it: a
 * hook is rotated, an access token rolled, a node token replaced.
 */
function adviceFor(action: string): string {
  switch (action) {
    case "deployments.hooks_create":
    case "deployments.hooks_rotate":
    case "sources.hook_create":
    case "sources.hook_rotate":
      return "rotate the hook for new ones";
    case "sources.image_hook_create":
      return "create the image hook again: the new one replaces this one";
    case "access.tokens.create":
    case "access.tokens.roll":
      return "roll the token for a new key";
    case "compute.node_tokens.create":
      return "create another node token, and revoke this one";
    case "compute.servers.create":
    case "compute.servers.token.rotate":
      return "rotate the server's token for a new one";
    case "accounts.adopt_server":
      return "rotate the server's token for a new install command";
    default:
      return "ask for a new one";
  }
}

function ToolCallView(props: { call: ToolCall }) {
  return (
    <div class="mt-1 rounded-md border border-border bg-surface-secondary px-2 py-1 text-xs">
      <span class="font-medium">{props.call.name}</span>
      <code class="ml-2 break-all text-muted-foreground">
        {JSON.stringify(props.call.arguments)}
      </code>
    </div>
  );
}

/**
 * The values a confirmed call shows once, under the call: held in this panel's memory only, so
 * another view (a reload, or the conversation opened again after leaving it) shows the label the
 * conversation keeps. Under the call, which every read holds, it stays where it is whether or not
 * the read after the confirmation came back with the call's answer. It takes the focus when it
 * appears, since the confirmation's buttons are gone.
 */
function ShownOnceView(props: { once: ShownOnce; onDone: () => void }) {
  let group: HTMLElement | undefined;
  onMount(() => group?.focus());
  return (
    <section
      ref={group}
      aria-label="Shown once"
      tabIndex={-1}
      data-shown-once
      class="mt-1 space-y-2 rounded-md border border-border bg-card p-2 text-xs focus:outline-none focus-visible:ring-2 focus-visible:ring-ring"
    >
      <p>
        <span class="font-medium">Shown once: copy it now.</span> It is not kept in this
        conversation and is not shown again.
      </p>
      <ul class="space-y-2">
        <For each={Object.entries(props.once.values)}>
          {([pointer, value]) => (
            <li>
              <div class="mb-1 flex items-center justify-between gap-2">
                <span class="font-medium">{nameOf(pointer)}</span>
                <CopyButton value={textOf(value)} label={nameOf(pointer)}>
                  Copy
                </CopyButton>
              </div>
              <pre class="overflow-x-auto whitespace-pre-wrap break-all rounded bg-surface-secondary px-1.5 py-1 font-mono">
                {textOf(value)}
              </pre>
            </li>
          )}
        </For>
      </ul>
      <Button size="sm" variant="secondary" onClick={() => props.onDone()}>
        Done
      </Button>
    </section>
  );
}

function Bubble(props: {
  message: Message;
  /** The values a call shows once, while this panel shows them. */
  onceOf: (toolCall: string) => ShownOnce | undefined;
  /** This panel showed the call's values (only then does it say so). */
  wasShown: boolean;
  /** The action the call ran, for what to do when its value was not copied. */
  action: string;
  onDone: (toolCall: string) => void;
}) {
  const m = () => props.message;
  // The calls by id: a re-read brings fresh objects, and keyed by them the values would be drawn
  // anew.
  const calls = () => (m().tool_calls ?? []).map((c) => c.id);
  return (
    <Show
      when={m().role !== "tool"}
      fallback={
        <div class="px-1 text-[11px] text-muted-foreground">
          ↳ {m().content.length > 160 ? `${m().content.slice(0, 160)}…` : m().content}
          <Show when={!props.onceOf(m().tool_call_id ?? "") && m().content.includes(SHOWN_ONCE)}>
            <p data-shown-once-gone>
              {props.wasShown
                ? "Its value was shown once, when it was confirmed, and is not kept here."
                : "Its value is not kept here, so it cannot be shown again."}{" "}
              If you did not copy it, {adviceFor(props.action)}.
            </p>
          </Show>
        </div>
      }
    >
      <div class={m().role === "user" ? "ml-8 flex justify-end" : "mr-8"}>
        <div
          class={
            m().role === "user"
              ? "rounded-lg bg-action px-3 py-2 text-sm text-action-foreground"
              : "rounded-lg border border-border bg-card px-3 py-2 text-sm"
          }
        >
          <Show when={m().content}>
            <p class="whitespace-pre-wrap">{m().content}</p>
          </Show>
          <For each={m().tool_calls}>{(c) => <ToolCallView call={c} />}</For>
        </div>
        <For each={calls()}>
          {(call) => (
            <Show when={props.onceOf(call)}>
              {(once) => <ShownOnceView once={once()} onDone={() => props.onDone(call)} />}
            </Show>
          )}
        </For>
      </div>
    </Show>
  );
}

function AssistantPanel() {
  const [status] = createResource(() => api.get<{ configured: boolean }>("/v1/assistant/status"));
  const [list, { refetch: refetchList }] = useLiveQuery(
    () =>
      can("assistant:use")
        ? api.get<Conversation[]>("/v1/assistant/conversations")
        : Promise.resolve([] as Conversation[]),
    topics,
  );
  const [current, setCurrent] = createSignal<string | null>(null);
  const [detail, { refetch }] = useLiveQuery(
    () =>
      current()
        ? api.get<Detail>(`/v1/assistant/conversations/${current()}`)
        : Promise.resolve(null as Detail | null),
    topics,
  );
  // What the panel shows: each read as it last came back. A read that fails keeps the last one on
  // screen, with its own error below it, and the values shown once with it: a resource read while
  // it is in error throws, which would leave a blank panel.
  const view = createMemo<Detail | null | undefined>((last) => {
    if (detail.error) return last?.id === current() ? last : undefined;
    return detail.latest;
  }, undefined);
  const conversations = createMemo<Conversation[]>(
    (last) => (list.error ? last : (list.latest ?? [])),
    [],
  );
  const configured = () => (status.error ? undefined : status.latest?.configured);
  // The read on screen is the last good one while a read fails: nothing acts on it until a read
  // comes back.
  const stale = () => Boolean(current() && detail.error);
  const [text, setText] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  // What follows is kept outside this panel, in the page's memory only (`./kept`), so closing the
  // panel while a confirmation runs loses nothing:
  // - `answering`: the conversations whose confirmation is on its way, whose buttons wait for it.
  //   The picker does not, since the values it answers wait for their conversation.
  // - `answered`: the confirmations answered. A read from before one, kept on screen when the read
  //   after it fails, does not offer it again.
  // - `held`: the values shown once, by conversation and then by tool call. A conversation's are
  //   drawn while it is on screen and dropped when the person leaves it; those answered for a
  //   conversation not on screen wait for it to be opened.
  // - `seen`: the calls whose values were shown, by conversation: the note on a value no longer
  //   shown says it was shown only when it was. They are another account's no more once this one is
  //   signed in.
  createEffect(() => keepFor(me()?.account.id));
  const answeringHere = () => {
    const id = view()?.id;
    return Boolean(id && answering().has(id));
  };
  const shown = (): Record<string, ShownOnce> => {
    const id = current();
    return (id && held()[id]) || {};
  };
  let scroller: HTMLDivElement | undefined;

  // The messages by id: a live re-read brings fresh objects, and keyed by them each message would
  // be drawn anew, the values shown once with it (their focus, their copy buttons).
  const ids = createMemo(() => view()?.messages.map((m) => m.id) ?? []);
  const byId = createMemo(() => new Map((view()?.messages ?? []).map((m) => [m.id, m])));
  // Each tool call's action, for the note on its answer.
  const actions = createMemo(
    () =>
      new Map(
        (view()?.messages ?? []).flatMap((m) => (m.tool_calls ?? []).map((c) => [c.id, c.name])),
      ),
  );
  // The message waiting for the person's confirmation, as the server has it: the newest one waiting
  // after the last one confirmed or declined (an older one left waiting is an orphan, which the
  // server never claims).
  const pending = () => {
    for (const m of [...(view()?.messages ?? [])].reverse()) {
      if (m.status === "confirmed" || m.status === "declined") return undefined;
      if (m.status === "awaiting_confirmation") return m;
    }
    return undefined;
  };
  // That message, unless this panel answered it.
  const waiting = () => {
    const found = pending();
    return found && !answered().has(found.id) ? found : undefined;
  };
  // A confirmation claimed elsewhere (another tab, or before the page was read again) is being
  // carried out: the conversation waits for it, and no message waits for the person. One this panel
  // answered is done, its read on screen not yet read again.
  const carryingOut = () => view()?.state === "awaiting_confirmation" && !pending();
  const actionOf = (toolCall: string | null) =>
    toolCall ? (actions().get(toolCall) ?? shown()[toolCall]?.action ?? "") : "";

  const drop = (conversation: string) =>
    setHeld((all) => Object.fromEntries(Object.entries(all).filter(([id]) => id !== conversation)));
  // Leaving a conversation drops the values it showed.
  createEffect(
    on(
      current,
      (_now, before) => {
        if (before) drop(before);
      },
      { defer: true },
    ),
  );

  // The panel closed (Ctrl/Cmd+J) while a confirmation runs: its answer says where its values wait.
  let closed = false;
  onCleanup(() => {
    closed = true;
  });

  // A team switch closes the conversation opened in the team before.
  let team: string | undefined;
  createEffect(() => {
    const id = me()?.workspace.id;
    if (!id) return;
    if (team && id !== team) setCurrent(null);
    team = id;
  });

  // A conversation that is gone is dropped, not kept on screen, once the values it shows once are
  // done with: they stay until then.
  createEffect(() => {
    const id = current();
    const error = detail.error;
    if (!id || !(error instanceof ApiProblem) || error.status !== 404) return;
    if (Object.keys(held()[id] ?? {}).length > 0) return;
    setCurrent(null);
    refetchList();
  });

  // Keeps the values `once` shown in `conversation`, and that they were shown.
  const keep = (conversation: string, once: ShownOnce[]) => {
    if (once.length === 0) return;
    setHeld((all) => ({
      ...all,
      [conversation]: {
        ...all[conversation],
        ...Object.fromEntries(once.map((o) => [o.tool_call_id, o])),
      },
    }));
    setSeen(
      (before) => new Set([...before, ...once.map((o) => seenKey(conversation, o.tool_call_id))]),
    );
  };

  // Values a confirmation issued after its request was gone (the page reloaded, a proxy stopped
  // waiting) come with the next read of their conversation, once (6i): they are kept like those a
  // confirmation answers.
  createEffect(
    on(
      () => (detail.error ? undefined : detail.latest),
      (d) => {
        if (d) keep(d.id, d.shown_once ?? []);
      },
    ),
  );

  createEffect(() => {
    void view()?.messages.length;
    queueMicrotask(() => scroller?.scrollTo({ top: scroller.scrollHeight }));
  });

  const forget = (toolCall: string) => {
    const conversation = current();
    if (!conversation) return;
    setHeld((all) => ({
      ...all,
      [conversation]: Object.fromEntries(
        Object.entries(all[conversation] ?? {}).filter(([call]) => call !== toolCall),
      ),
    }));
  };

  const send = async (event?: SubmitEvent) => {
    event?.preventDefault();
    const content = text().trim();
    if (!content || stale() || carryingOut()) return;
    setBusy(true);
    try {
      if (current()) {
        await api.post(`/v1/assistant/conversations/${current()}/messages`, { content });
      } else {
        const created = await api.post<{ id: string }>("/v1/assistant/conversations", { content });
        setCurrent(created.id);
      }
      setText("");
      refetch();
      refetchList();
    } catch (e) {
      toast("Could not send", { description: message(e), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  // The confirmation names the message it answers, so sent again it answers nothing else. Its
  // answer holds the values the calls show once, which this panel keeps in memory only, for the
  // conversation they belong to, whichever is on screen when they come: in another team's, once the
  // person has switched team, which the toast names.
  const confirm = async (approve: boolean) => {
    const d = view();
    const pending = waiting();
    if (!d || !pending || answering().has(d.id) || stale()) return;
    const id = d.id;
    const team = me()?.workspace;
    setAnswering((before) => new Set([...before, id]));
    try {
      const answer = await api.post<{ shown_once?: ShownOnce[] } | undefined>(
        `/v1/assistant/conversations/${id}/confirm`,
        { approve, message: pending.id },
      );
      setAnswered((before) => new Set([...before, pending.id]));
      const once = answer?.shown_once ?? [];
      if (once.length > 0) {
        keep(id, once);
        if (team && me()?.workspace.id !== team.id) {
          toast("Values to copy in another team", {
            description: `"${d.title}" in ${team.name} issued values shown only once: switch to ${team.name} and open it to copy them.`,
          });
        } else if (closed) {
          toast("Values to copy in the assistant", {
            description: `"${d.title}" issued values shown only once: open the assistant and the conversation to copy them.`,
          });
        } else if (current() !== id) {
          toast("Values to copy in another conversation", {
            description: `"${d.title}" issued values shown only once: open it to copy them.`,
          });
        }
      }
      if (current() === id) refetch();
    } catch (e) {
      toast("Could not answer", { description: message(e), tone: "danger" });
      if (current() === id) refetch();
    } finally {
      setAnswering((before) => new Set([...before].filter((c) => c !== id)));
    }
  };

  return (
    <div class="flex h-full min-h-0 flex-col">
      <div class="flex h-15 items-center gap-2 border-b border-border px-3">
        <Bot class="h-4 w-4 text-primary" />
        <select
          aria-label="Conversation"
          class="min-w-0 flex-1 truncate bg-transparent text-sm font-medium outline-none disabled:opacity-60"
          value={current() ?? ""}
          onChange={(e) => setCurrent(e.currentTarget.value || null)}
        >
          <option value="">New conversation</option>
          <For each={conversations()}>{(c) => <option value={c.id}>{c.title}</option>}</For>
        </select>
        <button
          type="button"
          aria-label="New conversation"
          class="rounded-md p-1 text-muted-foreground hover:bg-surface-secondary"
          onClick={() => setCurrent(null)}
        >
          <Plus class="h-4 w-4" />
        </button>
      </div>
      <div ref={scroller} class="flex-1 space-y-3 overflow-y-auto p-3">
        <Show when={configured() === false}>
          <Alert>The assistant is not configured on this installation.</Alert>
        </Show>
        <Show when={!can("assistant:use")}>
          <Alert>Your role in this team does not include the assistant.</Alert>
        </Show>
        <Show
          when={view()}
          fallback={
            <p class="px-1 text-sm text-muted-foreground">
              Ask me to do things in {me()?.workspace.name ?? "this team"} — I can only do what you
              can, and I ask before anything destructive.
            </p>
          }
        >
          {(d) => (
            <>
              <For each={ids()}>
                {(id) => (
                  <Show when={byId().get(id)}>
                    {(m) => (
                      <Bubble
                        message={m()}
                        onceOf={(call) => shown()[call]}
                        wasShown={seen().has(seenKey(d().id, m().tool_call_id ?? ""))}
                        action={actionOf(m().tool_call_id)}
                        onDone={forget}
                      />
                    )}
                  </Show>
                )}
              </For>
              <Show when={d().state === "thinking"}>
                <div class="flex items-center gap-2 px-1 text-xs text-muted-foreground">
                  <Spinner class="h-3 w-3" /> Working…
                </div>
              </Show>
              <Show when={carryingOut()}>
                <div class="flex items-center gap-2 px-1 text-xs text-muted-foreground">
                  <Spinner class="h-3 w-3" /> Carrying out the confirmed action…
                </div>
              </Show>
              <Show when={d().state === "awaiting_confirmation" && waiting()}>
                <Alert tone="warning" title="Confirm this action?">
                  <Show when={d().shows_once}>
                    <p class="mt-1">
                      It issues a value shown only once: it appears here, once, for you to copy.
                    </p>
                  </Show>
                  <div class="mt-2 flex gap-2">
                    <Button
                      size="sm"
                      variant="destructive"
                      disabled={answeringHere() || stale()}
                      onClick={() => void confirm(true)}
                    >
                      Do it
                    </Button>
                    <Button
                      size="sm"
                      variant="secondary"
                      disabled={answeringHere() || stale()}
                      onClick={() => void confirm(false)}
                    >
                      Don't
                    </Button>
                  </div>
                </Alert>
              </Show>
            </>
          )}
        </Show>
        <Show when={current() && detail.error}>
          {(error) => (
            <Alert tone="danger" title="Could not read this conversation">
              <p class="mt-1">{message(error())}</p>
              <div class="mt-2">
                <Button size="sm" variant="secondary" onClick={() => refetch()}>
                  Read it again
                </Button>
              </div>
            </Alert>
          )}
        </Show>
      </div>
      <form class="border-t border-border p-3" onSubmit={send}>
        <Textarea
          aria-label="Message"
          rows={3}
          placeholder="Create a project called acme-careers…"
          value={text()}
          disabled={
            !can("assistant:use") || view()?.state === "thinking" || carryingOut() || stale()
          }
          onInput={(e) => setText(e.currentTarget.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.shiftKey) {
              e.preventDefault();
              void send();
            }
          }}
        />
        <div class="mt-2 flex justify-end">
          <Button
            type="submit"
            size="sm"
            loading={busy()}
            disabled={!can("assistant:use") || carryingOut() || stale()}
          >
            Send
          </Button>
        </div>
      </form>
    </div>
  );
}

export default definePlugin({
  id: "assistant",
  name: "Assistant",
  assistant: AssistantPanel,
});
