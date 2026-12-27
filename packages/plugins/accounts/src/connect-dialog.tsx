/**
 * Connecting an account (spec 081 §7.1): the provider (by family), how it connects, the
 * credential's fields as the provider describes them (a secret one typed password-style, a key
 * file pasted or read from a file and then hidden), the scopes it needs, and "Verify and connect".
 * The provider checks the credential before anything is saved; a refusal says what to fix and
 * where. The values live in this dialog until it closes, and are sent once. A connect on its way
 * cannot be stopped: until it is answered the dialog stays open and its fields wait.
 */
import { A } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  buttonVariants,
  Dialog,
  FileDrop,
  Input,
  Label,
  Spinner,
  StatusChip,
  TabPanel,
  Tabs,
  Textarea,
} from "@ever-one/ui";
import { createEffect, createSignal, For, on, Show } from "solid-js";
import { accounts, say } from "./api";
import {
  type Connection,
  connectBody,
  connectRefusal,
  foundHref,
  isTestProvider,
  type Method,
  methodWords,
  missingFields,
  type Provider,
  providerGroups,
  stateView,
} from "./model";
import { focusSoon, KindChips, READ_ONLY, SecretText } from "./parts";

/** A method's field's element id. */
const fieldId = (method: string, field: string) => `connect-field-${method}-${field}`;

export function ConnectDialog(props: {
  open: boolean;
  providers: Provider[];
  /** The providers are being read. */
  providersLoading?: boolean;
  /** Reading the providers failed: said with "Try again", never as "no provider". */
  providersError?: unknown;
  onRetryProviders?: () => void;
  onOpenChange: (open: boolean) => void;
  /** A connection was made: the list reads again. */
  onConnected: (connection: Connection) => void;
}) {
  const [provider, setProvider] = createSignal<Provider | null>(null);
  const [methodId, setMethodId] = createSignal("");
  const [name, setName] = createSignal("");
  const [values, setValues] = createSignal<Record<string, string>>({});
  const [busy, setBusy] = createSignal(false);
  const [refusal, setRefusal] = createSignal<ReturnType<typeof connectRefusal> | null>(null);
  const [connected, setConnected] = createSignal<Connection | null>(null);

  const method = (): Method | null => {
    const p = provider();
    if (!p) return null;
    return p.methods.find((m) => m.method === methodId()) ?? p.methods[0] ?? null;
  };
  const missing = () => {
    const m = method();
    return m ? missingFields(m, values()) : [];
  };

  /** Everything typed goes when the dialog closes or another provider is picked. */
  const reset = () => {
    setProvider(null);
    setMethodId("");
    setName("");
    setValues({});
    setRefusal(null);
    setConnected(null);
  };
  // Cancel, Escape, the close button and a click outside all close through here. While a connect is
  // on its way none does: it cannot be stopped, so the dialog waits for its answer, which may be an
  // account the person would otherwise think they cancelled.
  const close = () => {
    if (busy()) return;
    reset();
    props.onOpenChange(false);
  };
  // Closed by its address too (the browser's Back, `?connect=1` gone): nothing typed stays for the
  // next opening. A connect on its way resets once it is answered.
  createEffect(
    on(
      () => props.open,
      (open) => {
        if (!open && !busy()) reset();
      },
      { defer: true },
    ),
  );
  const pick = (p: Provider) => {
    reset();
    setProvider(p);
    setMethodId(p.methods[0]?.method ?? "");
    focusSoon("#connect-name");
  };
  const back = () => {
    reset();
    focusSoon("[data-connect-provider]");
  };

  const connect = async () => {
    const p = provider();
    const m = method();
    if (!p || !m || busy() || missing().length > 0) return;
    setBusy(true);
    setRefusal(null);
    let focusAfter = ["#connect-submit"];
    try {
      const made = await accounts.connect(connectBody(p.id, m, name(), values()));
      // Sent, verified and stored by the platform: the dialog keeps no copy.
      setValues({});
      props.onConnected(made);
      if (props.open) {
        setConnected(made);
        focusAfter = ["#connect-found"];
      } else {
        // Left while it waited (the browser's Back): the list shows the account; opened again,
        // the dialog starts afresh rather than on this result.
        reset();
      }
    } catch (e) {
      if (props.open) {
        const r = connectRefusal(e);
        setRefusal(r);
        const first = m.fields[0];
        // The field to fix; a key hidden once it was in has no field in the page, so its toggle,
        // which shows it to check it.
        if (r.fields && first) {
          const id = fieldId(m.method, first.name);
          focusAfter = [`#${id}`, `#${id}-show`];
        }
      } else {
        // Refused after it was left: nothing typed stays for the next opening.
        reset();
      }
    } finally {
      setBusy(false);
    }
    if (props.open) focusSoon(...focusAfter);
  };

  const title = () => {
    const done = connected();
    if (done) return `Connected ${done.name || done.externalName || done.id}`;
    const p = provider();
    return p ? `Connect ${p.title}` : "Connect an account";
  };

  return (
    <Dialog
      open={props.open}
      onOpenChange={(open) => {
        if (!open) close();
      }}
      title={title()}
      description={connected() ? READ_ONLY : "One only reads with this credential."}
      class="sm:max-w-2xl"
      footer={
        <Show
          when={!connected()}
          fallback={
            <Button variant="secondary" onClick={() => close()}>
              Close
            </Button>
          }
        >
          <Show when={provider()}>
            <Button variant="ghost" onClick={() => back()} disabled={busy()}>
              Back
            </Button>
          </Show>
          <Button variant="ghost" onClick={() => close()} disabled={busy()}>
            Cancel
          </Button>
          <Show when={provider()}>
            <Button
              id="connect-submit"
              loading={busy()}
              disabled={missing().length > 0}
              onClick={() => void connect()}
            >
              {refusal()?.retry ? "Retry" : "Verify and connect"}
            </Button>
          </Show>
        </Show>
      }
    >
      <Show
        when={connected()}
        fallback={
          <Show
            when={provider()}
            fallback={
              <Providers
                providers={props.providers}
                loading={props.providersLoading === true}
                error={props.providersError}
                onRetry={() => props.onRetryProviders?.()}
                onPick={pick}
              />
            }
          >
            {(p) => (
              <>
                {/* In the page before it says anything, so a screen reader announces its words when
                    they come. */}
                <div role="status">
                  <Show when={busy()}>
                    <p class="mb-4 flex items-center gap-2 text-sm text-muted-foreground">
                      <Spinner />
                      <span>
                        Verifying with {p().title}, then reading what the credential may list… Once
                        sent, a connect cannot be stopped: wait here for its answer.
                      </span>
                    </p>
                  </Show>
                </div>
                <div class="space-y-4">
                  <Show when={refusal()}>
                    {(r) => (
                      <Alert tone="danger" title={r().title}>
                        {r().description}
                      </Alert>
                    )}
                  </Show>
                  {/* The fields and the tabs wait while a connect is on its way. */}
                  <fieldset disabled={busy()} class="m-0 min-w-0 space-y-4 border-0 p-0">
                    <div>
                      <Label for="connect-name">Name in One (optional)</Label>
                      <Input
                        id="connect-name"
                        value={name()}
                        maxLength={100}
                        placeholder="The account's name at the provider"
                        autocomplete="off"
                        onInput={(e) => setName(e.currentTarget.value)}
                      />
                    </div>
                    <Show
                      when={p().methods.length > 1}
                      fallback={
                        <Show when={method()}>
                          {(m) => (
                            <Fields
                              method={m()}
                              values={values()}
                              invalid={refusal()?.fields === true}
                              onValue={(field, value) => setValues({ ...values(), [field]: value })}
                            />
                          )}
                        </Show>
                      }
                    >
                      <Tabs
                        value={method()?.method ?? ""}
                        onChange={(v) => {
                          if (busy()) return;
                          setMethodId(v);
                          setValues({});
                          setRefusal(null);
                        }}
                        tabs={p().methods.map((m) => ({
                          value: m.method,
                          label: methodWords(m.method),
                        }))}
                        segmented
                      >
                        <For each={p().methods}>
                          {(m) => (
                            <TabPanel value={m.method} class="mt-4">
                              <Fields
                                method={m}
                                values={values()}
                                invalid={refusal()?.fields === true}
                                onValue={(field, value) =>
                                  setValues({ ...values(), [field]: value })
                                }
                              />
                            </TabPanel>
                          )}
                        </For>
                      </Tabs>
                    </Show>
                  </fieldset>
                </div>
              </>
            )}
          </Show>
        }
      >
        {(c) => {
          const view = () => stateView(c().state);
          return (
            <div class="space-y-4">
              <StatusChip tone={view().tone} label={view().label} icon={view().icon} />
              {/* The account the provider verified, by its name there: the name in One may be
                  another. */}
              <Show when={c().externalName || c().externalId}>
                {(there) => (
                  <p class="text-sm">
                    <span class="text-muted-foreground">
                      The account at {provider()?.title ?? c().provider}:{" "}
                    </span>
                    <span class="font-medium">{there()}</span>
                  </p>
                )}
              </Show>
              <div>
                <p class="mb-2 text-sm font-medium">What it reads</p>
                <KindChips readable={c().kindsReadable} missing={c().kindsMissing} />
              </div>
              <Show when={c().kindsMissing.length > 0}>
                <p class="text-sm text-muted-foreground">
                  The struck-through kinds were refused to this credential: give it their read scope
                  and verify, to see them too.
                </p>
              </Show>
              <p class="text-sm text-muted-foreground">
                The first scan has started. What the account holds shows on its page.
              </p>
              <A id="connect-found" href={foundHref(c())} class={buttonVariants()}>
                See what it holds
              </A>
            </div>
          );
        }}
      </Show>
    </Dialog>
  );
}

/**
 * The providers, by family: one button each. While they are read, says so; when the read failed,
 * says that with "Try again", never that no provider is installed.
 */
function Providers(props: {
  providers: Provider[];
  loading: boolean;
  error: unknown;
  onRetry: () => void;
  onPick: (p: Provider) => void;
}) {
  return (
    <Show
      when={!props.error}
      fallback={
        <Alert tone="danger" title="The providers could not be read">
          <p>{say(props.error)}</p>
          <Button class="mt-3" variant="secondary" size="sm" onClick={() => props.onRetry()}>
            Try again
          </Button>
        </Alert>
      }
    >
      <Show
        when={props.providers.length > 0}
        fallback={
          <Show
            when={!props.loading}
            fallback={
              <p class="flex items-center gap-2 text-sm text-muted-foreground">
                <Spinner /> Reading the providers…
              </p>
            }
          >
            <p class="text-sm text-muted-foreground">
              No provider is installed here. An operator turns providers on in the server's plugins.
            </p>
          </Show>
        }
      >
        <div class="space-y-4">
          <For each={providerGroups(props.providers)}>
            {(group) => (
              <section aria-label={group.title}>
                <h3 class="mb-2 text-xs font-semibold uppercase tracking-wide text-muted-foreground">
                  {group.title}
                </h3>
                <ul class="grid gap-2 sm:grid-cols-2">
                  <For each={group.providers}>
                    {(p) => (
                      <li>
                        <button
                          type="button"
                          data-connect-provider
                          class="flex w-full items-center justify-between gap-2 rounded-lg border border-border bg-card px-3 py-3 text-left text-sm font-medium hover:border-primary/40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                          onClick={() => props.onPick(p)}
                        >
                          <span>{p.title}</span>
                          <Show when={isTestProvider(p)}>
                            <Badge tone="info">For tests</Badge>
                          </Show>
                        </button>
                      </li>
                    )}
                  </For>
                </ul>
              </section>
            )}
          </For>
        </div>
      </Show>
    </Show>
  );
}

/** A method's fields, as its provider describes them, and the scopes the credential needs. */
function Fields(props: {
  method: Method;
  values: Record<string, string>;
  invalid: boolean;
  onValue: (field: string, value: string) => void;
}) {
  return (
    <div class="space-y-3">
      <For each={props.method.fields}>
        {(f) => {
          const id = fieldId(props.method.method, f.name);
          const hint = `${id}-hint`;
          return (
            <div>
              <Show
                when={f.multiline}
                fallback={
                  <>
                    <Label for={id}>{f.label}</Label>
                    <Input
                      id={id}
                      type={f.secret ? "password" : "text"}
                      value={props.values[f.name] ?? ""}
                      autocomplete="off"
                      spellcheck={false}
                      aria-invalid={props.invalid ? "true" : undefined}
                      aria-describedby={f.help ? hint : undefined}
                      onInput={(e) => props.onValue(f.name, e.currentTarget.value)}
                    />
                  </>
                }
              >
                {/* A secret that spans lines (a key) is hidden once it is in. */}
                <Show
                  when={f.secret}
                  fallback={
                    <>
                      <Label for={id}>{f.label}</Label>
                      <Textarea
                        id={id}
                        class="font-mono text-xs"
                        value={props.values[f.name] ?? ""}
                        autocomplete="off"
                        spellcheck={false}
                        aria-invalid={props.invalid ? "true" : undefined}
                        aria-describedby={f.help ? hint : undefined}
                        onInput={(e) => props.onValue(f.name, e.currentTarget.value)}
                      />
                      <FileDrop
                        class="mt-2"
                        what={`the ${f.label.toLowerCase()} file`}
                        onText={(text) => props.onValue(f.name, text)}
                      />
                    </>
                  }
                >
                  <SecretText
                    id={id}
                    label={f.label}
                    value={props.values[f.name] ?? ""}
                    onValue={(value) => props.onValue(f.name, value)}
                    file={`the ${f.label.toLowerCase()} file`}
                    invalid={props.invalid}
                    describedBy={f.help ? hint : undefined}
                  />
                </Show>
              </Show>
              <Show when={f.help}>
                <p id={hint} class="mt-1 text-xs text-muted-foreground">
                  {f.help}
                </p>
              </Show>
            </div>
          );
        }}
      </For>
      <Show when={props.method.scopes}>
        <p class="rounded-md bg-surface-secondary px-3 py-2 text-xs text-muted-foreground">
          The credential needs: {props.method.scopes}
        </p>
      </Show>
    </div>
  );
}
