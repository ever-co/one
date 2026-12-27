/**
 * A server an account holds, on its Found page (spec 081 §7.2, a `foundItemActions` region): the
 * node it became once adopted, else "Adopt", which opens the adopt sheet. Adopting adds the
 * machine to One as a server of the team's own: by a command the person runs on it (shown once),
 * or by One installing the agent over SSH with a key the person gives. Nothing at the provider
 * changes, and removing the node later never deletes the machine there.
 */
import {
  A,
  can,
  type FoundItemRef,
  type FoundPlace,
  liveStatus,
  me,
  useLiveQuery,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  CopyButton,
  Input,
  Label,
  Sheet,
  StatusChip,
  Switch,
  TabPanel,
  Tabs,
} from "@ever-one/ui";
import { createEffect, createSignal, For, Match, onCleanup, Switch as Pick, Show } from "solid-js";
import { accounts, say } from "./api";
import {
  type Adoption,
  adoptionOf,
  adoptionSettled,
  adoptionView,
  installCommands,
  publicAddress,
  reasonOf,
  sshTarget,
  text,
} from "./model";
import { focusSoon, SecretText } from "./parts";

/** While the live stream is down, the adoption is read this often. */
export const POLL_MS = 5000;

/** The node an adopted server is, from its item (`one_node`, set by the platform only). */
export const nodeOf = (item: FoundItemRef) => text(item.attrs.one_node);

export default function AdoptAction(props: { item: FoundItemRef; place: FoundPlace }) {
  const [open, setOpen] = createSignal(false);
  return (
    <>
      <Pick>
        <Match when={nodeOf(props.item)}>
          {(node) => (
            <A
              href={`/infrastructure/servers/${encodeURIComponent(node())}`}
              class="rounded-full focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <Badge tone="success">Node in One</Badge>
            </A>
          )}
        </Match>
        <Match when={!props.item.gone_at && can("accounts:connect")}>
          <Button
            variant="secondary"
            size="sm"
            aria-label={`Adopt ${props.item.name || props.item.key}`}
            onClick={() => setOpen(true)}
          >
            Adopt
          </Button>
        </Match>
      </Pick>
      {/* Outside the choice: once the agent joins, the server read again is a node, and the sheet
          stays to say so. */}
      <Show when={open()}>
        <AdoptSheet item={props.item} onClose={() => setOpen(false)} />
      </Show>
    </>
  );
}

/** The adoption's state, read live (and every 5 s while the stream is down) until it settles. */
function Following(props: { id: string; initial: Adoption }) {
  const topics = () => {
    const workspace = me()?.workspace.id;
    return workspace ? [`accounts:${workspace}`] : [];
  };
  const [read, { refetch }] = useLiveQuery(
    async () => adoptionOf(await accounts.adoption(props.id)),
    topics,
  );
  const now = () => (!read.error && read.latest) || props.initial;
  createEffect(() => {
    if (adoptionSettled(now().state) || liveStatus() === "live") return;
    const timer = setInterval(() => refetch(), POLL_MS);
    onCleanup(() => clearInterval(timer));
  });
  const view = () => adoptionView(now().state);
  return (
    <div class="space-y-3" data-adoption={props.id}>
      <div role="status" aria-live="polite">
        <StatusChip tone={view().tone} label={view().label} icon={view().icon} />
      </div>
      <Show when={now().state === "joined" && now().server}>
        <p class="text-sm">
          The agent linked: the machine is a server of yours.{" "}
          <A
            class="font-medium text-primary underline-offset-4 hover:underline"
            href={`/infrastructure/servers/${encodeURIComponent(now().server)}`}
          >
            Open the server
          </A>
        </p>
      </Show>
      <Show when={now().state === "bootstrapping" && now().program}>
        <p class="text-sm">
          One installs the agent over SSH.{" "}
          <A
            class="font-medium text-primary underline-offset-4 hover:underline"
            href={`/operations/${encodeURIComponent(now().program)}`}
          >
            Follow the installation
          </A>
        </p>
      </Show>
      <Show when={now().state === "expired"}>
        <Alert tone="danger">
          The agent did not link in time, or the installation failed. Adopt the server again to get
          a new command.
        </Alert>
      </Show>
      <Show when={now().state === "mismatch"}>
        <Alert tone="danger">
          The agent linked from another machine than this one. Run the command on the server this
          account lists, then adopt it again.
        </Alert>
      </Show>
    </div>
  );
}

/** The adopt sheet: a command to paste, or One over SSH. */
export function AdoptSheet(props: { item: FoundItemRef; onClose: () => void }) {
  const [how, setHow] = createSignal<"connect" | "ssh">("connect");
  const [busy, setBusy] = createSignal(false);
  const [problem, setProblem] = createSignal<string | null>(null);
  const [adoption, setAdoption] = createSignal<Adoption | null>(null);
  const [commands, setCommands] = createSignal<{ id: string; label: string; command: string }[]>(
    [],
  );
  const [warning, setWarning] = createSignal("");
  const [repeated, setRepeated] = createSignal(false);
  const [next, setNext] = createSignal("");

  const [host, setHost] = createSignal(publicAddress(props.item.attrs));
  const [user, setUser] = createSignal("root");
  const [port, setPort] = createSignal("22");
  const [key, setKey] = createSignal("");
  const [hostKey, setHostKey] = createSignal("");
  const [keepKey, setKeepKey] = createSignal(false);
  const target = () => sshTarget(host(), user(), port());

  const name = () => props.item.name || props.item.key;

  const adopt = async () => {
    if (busy()) return;
    const method = how();
    const ssh = method === "ssh" ? target() : null;
    if (method === "ssh" && (!ssh || !key().trim())) return;
    setBusy(true);
    setProblem(null);
    let refused = false;
    try {
      const body: Record<string, unknown> = { item: props.item.id, method };
      if (ssh) {
        body.ssh = {
          host: ssh.host,
          user: ssh.user,
          port: ssh.port,
          private_key: key(),
          ...(hostKey().trim() ? { host_key: hostKey().trim() } : {}),
          ...(keepKey() ? { keep_key: true } : {}),
        };
      }
      const answer = await accounts.adopt(body);
      // The key is sealed by the platform now: the page keeps no copy.
      setKey("");
      setCommands(installCommands(answer.install));
      setWarning(answer.warning);
      setRepeated(answer.repeated);
      setNext(answer.next);
      setAdoption(adoptionOf(answer.adoption));
    } catch (e) {
      refused = true;
      setProblem(
        reasonOf(e) === "already_adopted"
          ? `This machine is adopted already. ${say(e)}`
          : say(e) || "The server could not be adopted.",
      );
    } finally {
      setBusy(false);
    }
    // The button was disabled while it waited: the focus goes back to it after a refusal, else to
    // the first command to copy, or the installation's link.
    if (refused) focusSoon("#adopt-submit");
    else focusSoon("[data-adopt-result] button", "[data-adopt-result] a[href]");
  };

  const sshReady = () => target() !== null && key().trim().length > 0;
  // Cancel, Escape, the close button and a click outside all close through here. While an adopt is
  // on its way none does: its answer may carry the commands shown once.
  const close = () => {
    if (busy()) return;
    props.onClose();
  };

  return (
    <Sheet
      open
      onOpenChange={(open) => {
        if (!open) close();
      }}
      title={`Adopt ${name()}`}
      description="Add this machine to One as a server of yours. Nothing at the provider changes."
      footer={
        <div class="flex w-full flex-wrap items-center justify-between gap-3">
          <p class="text-xs text-muted-foreground">
            Removing this node later never deletes the server at the provider.
          </p>
          <div class="flex gap-2">
            <Button variant="ghost" onClick={() => close()} disabled={busy()}>
              {adoption() ? "Close" : "Cancel"}
            </Button>
            <Show when={!adoption()}>
              <Button
                id="adopt-submit"
                loading={busy()}
                disabled={how() === "ssh" && !sshReady()}
                onClick={() => void adopt()}
              >
                {how() === "ssh" ? "Adopt over SSH" : "Adopt and show the command"}
              </Button>
            </Show>
          </div>
        </div>
      }
    >
      <Show when={problem()}>
        {(p) => (
          <Alert tone="danger" class="mb-4" title="Not adopted">
            {p()}
          </Alert>
        )}
      </Show>
      <Show
        when={adoption()}
        fallback={
          <Tabs
            value={how()}
            onChange={(v) => setHow(v === "ssh" ? "ssh" : "connect")}
            tabs={[
              { value: "connect", label: "Paste a command" },
              { value: "ssh", label: "Over SSH" },
            ]}
          >
            <TabPanel value="connect" class="mt-4">
              <p class="text-sm text-muted-foreground">
                One adds the server and shows a command to run on the machine, once. The agent it
                starts links the machine to One.
              </p>
            </TabPanel>
            <TabPanel value="ssh" class="mt-4">
              <SshForm
                host={host()}
                onHost={setHost}
                user={user()}
                onUser={setUser}
                port={port()}
                onPort={setPort}
                privateKey={key()}
                onKey={setKey}
                hostKey={hostKey()}
                onHostKey={setHostKey}
                keepKey={keepKey()}
                onKeepKey={setKeepKey}
                onError={setProblem}
              />
            </TabPanel>
          </Tabs>
        }
      >
        {(a) => (
          <div class="space-y-4" data-adopt-result>
            <Show when={repeated()}>
              <p class="text-sm" data-adopt-repeated>
                An earlier try stopped part way after adding this server: this is the same server,
                not a second one.
              </p>
            </Show>
            <Show when={next()}>
              <Alert tone="warning">{next()}</Alert>
            </Show>
            <Show when={commands().length > 0}>
              <section aria-label="Run on the machine">
                <p class="mb-2 text-sm">
                  Run one of these on the machine, as root. It is shown once: copy it now.
                </p>
                <ul class="space-y-2">
                  <For each={commands()}>
                    {(c) => (
                      <li class="rounded-md border border-border p-2">
                        <div class="mb-1 flex items-center justify-between gap-2">
                          <span class="text-xs font-medium">{c.label}</span>
                          <CopyButton value={c.command} label={`${c.label} command`}>
                            Copy
                          </CopyButton>
                        </div>
                        <pre class="overflow-x-auto whitespace-pre-wrap break-all font-mono text-xs">
                          {c.command}
                        </pre>
                      </li>
                    )}
                  </For>
                </ul>
              </section>
            </Show>
            <Show when={warning()}>
              <Alert tone="warning">{warning()}</Alert>
            </Show>
            <Following id={a().id} initial={a()} />
          </div>
        )}
      </Show>
    </Sheet>
  );
}

/** Where and how One connects over SSH: the key is pasted or read from a file, never shown back. */
function SshForm(props: {
  host: string;
  onHost: (v: string) => void;
  user: string;
  onUser: (v: string) => void;
  port: string;
  onPort: (v: string) => void;
  privateKey: string;
  onKey: (v: string) => void;
  hostKey: string;
  onHostKey: (v: string) => void;
  keepKey: boolean;
  onKeepKey: (v: boolean) => void;
  onError: (message: string) => void;
}) {
  return (
    <div class="space-y-3">
      <div class="grid gap-3 sm:grid-cols-[1fr_8rem_6rem]">
        <div>
          <Label for="adopt-ssh-host">Host</Label>
          <Input
            id="adopt-ssh-host"
            value={props.host}
            autocomplete="off"
            onInput={(e) => props.onHost(e.currentTarget.value)}
          />
        </div>
        <div>
          <Label for="adopt-ssh-user">User</Label>
          <Input
            id="adopt-ssh-user"
            value={props.user}
            autocomplete="off"
            onInput={(e) => props.onUser(e.currentTarget.value)}
          />
        </div>
        <div>
          <Label for="adopt-ssh-port">Port</Label>
          <Input
            id="adopt-ssh-port"
            value={props.port}
            inputmode="numeric"
            onInput={(e) => props.onPort(e.currentTarget.value)}
          />
        </div>
      </div>
      <div>
        {/* Hidden once it is in, shown only when asked. */}
        <SecretText
          id="adopt-ssh-key"
          label="Private key"
          value={props.privateKey}
          onValue={props.onKey}
          file="a private key file"
          placeholder="-----BEGIN OPENSSH PRIVATE KEY-----"
          describedBy="adopt-ssh-key-hint"
          onError={props.onError}
        />
        <p id="adopt-ssh-key-hint" class="mt-1 text-xs text-muted-foreground">
          Sealed by the platform, never shown again, and forgotten once the adoption ends unless you
          keep it.
        </p>
      </div>
      <div>
        <Label for="adopt-ssh-host-key">Host key fingerprint (optional)</Label>
        <Input
          id="adopt-ssh-host-key"
          value={props.hostKey}
          placeholder="SHA256:…"
          autocomplete="off"
          onInput={(e) => props.onHostKey(e.currentTarget.value)}
        />
        <p class="mt-1 text-xs text-muted-foreground">
          Without it, the first host key the machine presents is trusted.
        </p>
      </div>
      <Switch
        checked={props.keepKey}
        onChange={props.onKeepKey}
        label="Keep the key for SSH repairs later"
      />
    </div>
  );
}
