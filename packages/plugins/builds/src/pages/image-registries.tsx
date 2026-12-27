import { api, can, me, problemMessage, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  Dialog,
  EmptyState,
  Field,
  Input,
  Loaded,
  NativeSelect,
  PageHeader,
  Section,
  Switch,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import Boxes from "lucide-solid/icons/boxes";
import Plus from "lucide-solid/icons/plus";
import { createSignal, For, Show } from "solid-js";
import {
  FLAVOURS,
  flavourLabel,
  type Registry,
  type RegistryList,
  type RegistryTest,
  registryPrefix,
  repositoryProblem,
  type TagPage,
  testText,
} from "../model";

// ── /settings/image-registries (spec 032 / H11) ─────────────────────────────

const topics = () => (me() ? [`registry:${me()?.workspace.id}`] : []);
const registryPath = (id: string) => `/v1/registry/registries/${encodeURIComponent(id)}`;

/** Add a registry: its kind, host, prefix and credential (sealed; never shown again). */
function AddDialog(props: { providers: string[]; onClose: () => void; onAdded: () => void }) {
  const [name, setName] = createSignal("");
  const [flavour, setFlavour] = createSignal(FLAVOURS[0]?.value ?? "generic");
  const [endpoint, setEndpoint] = createSignal(FLAVOURS[0]?.endpoint ?? "");
  const [namespace, setNamespace] = createSignal("");
  const [username, setUsername] = createSignal("");
  const [password, setPassword] = createSignal("");
  const [defaultPush, setDefaultPush] = createSignal(false);
  const [allowDelete, setAllowDelete] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [problem, setProblem] = createSignal<string | null>(null);
  // The registry kinds this installation has, other than One's own: `oci` serves every flavour.
  const providers = () => props.providers.filter((p) => p !== "builtin");
  const [provider, setProvider] = createSignal(providers()[0] ?? "oci");

  const pickFlavour = (value: string) => {
    const before = FLAVOURS.find((f) => f.value === flavour());
    setFlavour(value);
    // A host the person has not typed follows the kind.
    if (!endpoint() || endpoint() === before?.endpoint) {
      setEndpoint(FLAVOURS.find((f) => f.value === value)?.endpoint ?? "");
    }
  };

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setProblem(null);
    if (!name().trim() || !endpoint().trim()) {
      setProblem("Give the registry a name and a host.");
      return;
    }
    if (Boolean(username().trim()) !== Boolean(password())) {
      setProblem("A credential needs both a username and a password or token.");
      return;
    }
    const body: Record<string, unknown> = {
      name: name().trim(),
      provider: provider(),
      flavour: flavour(),
      endpoint: endpoint().trim(),
      default_push: defaultPush(),
      allow_delete: allowDelete(),
    };
    if (namespace().trim()) body.namespace = namespace().trim();
    if (username().trim()) body.credential = { username: username().trim(), password: password() };
    setBusy(true);
    try {
      await api.post("/v1/registry/registries", body);
      setPassword("");
      toast("Registry added", {
        description: "Test it to check One can reach it.",
        tone: "success",
      });
      props.onAdded();
    } catch (error) {
      setProblem(problemMessage(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title="Add an image registry"
      description="Builds push images here; the credential is stored sealed and never shown again."
    >
      <form class="space-y-4" onSubmit={(e) => void submit(e)}>
        <Field label="Name" for="registry-name">
          <Input
            id="registry-name"
            value={name()}
            maxLength={64}
            onInput={(e) => setName(e.currentTarget.value)}
          />
        </Field>
        <Field label="Kind" for="registry-flavour">
          <NativeSelect
            id="registry-flavour"
            value={flavour()}
            onChange={(e) => pickFlavour(e.currentTarget.value)}
          >
            <For each={FLAVOURS}>{(f) => <option value={f.value}>{f.label}</option>}</For>
          </NativeSelect>
        </Field>
        <Show when={providers().length > 1}>
          <Field label="Provider" for="registry-provider">
            <NativeSelect
              id="registry-provider"
              value={provider()}
              onChange={(e) => setProvider(e.currentTarget.value)}
            >
              <For each={providers()}>{(p) => <option value={p}>{p}</option>}</For>
            </NativeSelect>
          </Field>
        </Show>
        <Field
          label="Host"
          for="registry-endpoint"
          hint="With a port when it has one: registry.example.com:5000"
        >
          <Input
            id="registry-endpoint"
            value={endpoint()}
            maxLength={300}
            onInput={(e) => setEndpoint(e.currentTarget.value)}
          />
        </Field>
        <Field
          label="Repository prefix"
          for="registry-namespace"
          hint="Optional: One pushes under it (acme)."
        >
          <Input
            id="registry-namespace"
            value={namespace()}
            maxLength={200}
            onInput={(e) => setNamespace(e.currentTarget.value)}
          />
        </Field>
        <Field label="Username" for="registry-username">
          <Input
            id="registry-username"
            value={username()}
            autocomplete="off"
            maxLength={256}
            onInput={(e) => setUsername(e.currentTarget.value)}
          />
        </Field>
        <Field label="Password or token" for="registry-password">
          <Input
            id="registry-password"
            type="password"
            autocomplete="new-password"
            value={password()}
            maxLength={8192}
            onInput={(e) => setPassword(e.currentTarget.value)}
          />
        </Field>
        <Switch
          checked={defaultPush()}
          onChange={setDefaultPush}
          label="Builds push here unless a resource names another registry"
        />
        <Switch
          checked={allowDelete()}
          onChange={setAllowDelete}
          label="Retention may delete images One pushed here"
        />
        <Show when={problem()}>
          {(p) => (
            <Alert tone="danger" title="Not added">
              {p()}
            </Alert>
          )}
        </Show>
        <div class="flex justify-end gap-2">
          <Button type="button" variant="secondary" onClick={props.onClose}>
            Cancel
          </Button>
          <Button type="submit" disabled={busy()}>
            Add registry
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

/** A page of one repository's tags, read with a short-lived pull grant. */
function TagsDialog(props: { registry: Registry; onClose: () => void }) {
  const [repository, setRepository] = createSignal("");
  const [page, setPage] = createSignal<TagPage | null>(null);
  const [problem, setProblem] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);

  const read = async (event: SubmitEvent) => {
    event.preventDefault();
    const bad = repositoryProblem(repository());
    setProblem(bad);
    if (bad) return;
    setBusy(true);
    try {
      setPage(
        await api.get<TagPage>(
          `${registryPath(props.registry.id)}/tags?repository=${encodeURIComponent(repository().trim())}&limit=100`,
        ),
      );
    } catch (error) {
      setPage(null);
      setProblem(problemMessage(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={`Tags in ${props.registry.name}`}
      description={`A repository under ${registryPrefix(props.registry)}`}
    >
      <form class="flex items-end gap-2" onSubmit={(e) => void read(e)}>
        <div class="min-w-0 flex-1">
          <Field label="Repository" for="tags-repository" error={problem()}>
            <Input
              id="tags-repository"
              value={repository()}
              placeholder="team/app"
              onInput={(e) => setRepository(e.currentTarget.value)}
            />
          </Field>
        </div>
        <Button type="submit" disabled={busy()}>
          Show tags
        </Button>
      </form>
      <Show when={page()}>
        {(p) => (
          <div class="mt-4">
            <Show
              when={p().tags.length > 0}
              fallback={<p class="text-sm text-muted-foreground">No tags in this repository.</p>}
            >
              <ul class="flex flex-wrap gap-2" aria-label={`Tags of ${p().repository}`}>
                <For each={p().tags}>
                  {(tag) => (
                    <li>
                      <code class="rounded bg-surface-secondary px-2 py-0.5 text-xs">{tag}</code>
                    </li>
                  )}
                </For>
              </ul>
              <Show when={p().next}>
                <p class="mt-2 text-xs text-muted-foreground">
                  The first 100 tags, in lexical order; the CLI pages through the rest.
                </p>
              </Show>
            </Show>
          </div>
        )}
      </Show>
    </Dialog>
  );
}

function DeleteDialog(props: { registry: Registry; onClose: () => void; onDeleted: () => void }) {
  const [busy, setBusy] = createSignal(false);
  const remove = async () => {
    setBusy(true);
    try {
      await api.delete(registryPath(props.registry.id));
      toast("Registry removed", { description: "Images already pushed there stay there." });
      props.onDeleted();
    } catch (error) {
      toast("Could not remove the registry", {
        description: problemMessage(error),
        tone: "danger",
      });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={`Remove ${props.registry.name}?`}
      description="Builds stop pushing to it and its sealed credential is deleted. The images in it are not touched."
      footer={
        <>
          <Button variant="secondary" onClick={props.onClose}>
            Keep it
          </Button>
          <Button variant="destructive" disabled={busy()} onClick={() => void remove()}>
            Remove
          </Button>
        </>
      }
    />
  );
}

export default function ImageRegistries() {
  const [list, { refetch }] = useLiveQuery(
    () => api.get<RegistryList>("/v1/registry/registries"),
    topics,
  );
  const manage = () => can("registry:manage");
  const [adding, setAdding] = createSignal(false);
  const [tagsOf, setTagsOf] = createSignal<Registry | null>(null);
  const [deleting, setDeleting] = createSignal<Registry | null>(null);
  const [tests, setTests] = createSignal<Record<string, RegistryTest | "testing">>({});

  const test = async (registry: Registry) => {
    setTests((t) => ({ ...t, [registry.id]: "testing" }));
    try {
      const result = await api.post<RegistryTest>(`${registryPath(registry.id)}/test`, {});
      setTests((t) => ({ ...t, [registry.id]: result }));
    } catch (error) {
      setTests((t) => ({
        ...t,
        [registry.id]: { registry: registry.id, ok: false, detail: problemMessage(error) },
      }));
    }
  };

  const addButton = () => (
    <Show when={manage()}>
      <Button onClick={() => setAdding(true)}>
        <Plus class="h-4 w-4" /> Add registry
      </Button>
    </Show>
  );

  return (
    <>
      <PageHeader
        docs="platform/registry"
        title="Image registries"
        description="Where builds push images and deployments pull them from. One's own registry is always there."
        icon={<Boxes class="h-4 w-4" />}
        actions={<Show when={!list.error}>{addButton()}</Show>}
      />
      <Loaded resource={list} subject="image registries" onRetry={refetch}>
        {(l) => (
          <Show
            when={l().registries.length > 0}
            fallback={
              <EmptyState
                icon={<Boxes class="h-5 w-5" />}
                title="No registries"
                description="Add one so builds have somewhere to push."
                action={addButton()}
              />
            }
          >
            <Section title="Registries" description="The default push registry first.">
              <Table>
                <THead>
                  <tr>
                    <Th>Registry</Th>
                    <Th>Kind</Th>
                    <Th>Credential</Th>
                    <Th align="right">Actions</Th>
                  </tr>
                </THead>
                <tbody>
                  <For each={l().registries}>
                    {(registry) => {
                      const outcome = () => tests()[registry.id];
                      return (
                        <Tr>
                          <Td class="max-w-xs">
                            <span class="font-medium">{registry.name}</span>
                            <Show when={registry.default_push}>
                              <Badge tone="primary" class="ml-2">
                                Default
                              </Badge>
                            </Show>
                            <span class="block truncate font-mono text-xs text-muted-foreground">
                              {registryPrefix(registry)}
                            </span>
                            <Show when={outcome()}>
                              {(o) => {
                                const result = o();
                                if (result === "testing") {
                                  return (
                                    <span class="mt-1 block text-xs text-muted-foreground">
                                      Testing…
                                    </span>
                                  );
                                }
                                const text = testText(result);
                                return (
                                  <span
                                    role="status"
                                    class={`mt-1 block text-xs ${text.ok ? "text-foreground" : "text-destructive"}`}
                                  >
                                    {text.title}
                                    {text.detail ? ` ${text.detail}` : ""}
                                  </span>
                                );
                              }}
                            </Show>
                          </Td>
                          <Td class="text-muted-foreground">{flavourLabel(registry.flavour)}</Td>
                          <Td class="text-muted-foreground">
                            {registry.builtin
                              ? "Managed by One"
                              : registry.has_credential
                                ? `Stored for ${registry.username ?? "a user"}`
                                : "None (anonymous)"}
                          </Td>
                          <Td align="right">
                            <div class="flex flex-wrap justify-end gap-1">
                              <Button
                                size="sm"
                                variant="ghost"
                                aria-label={`Tags in ${registry.name}`}
                                onClick={() => setTagsOf(registry)}
                              >
                                Tags
                              </Button>
                              <Show when={manage() && !registry.builtin}>
                                <Button
                                  size="sm"
                                  variant="ghost"
                                  aria-label={`Test ${registry.name}`}
                                  disabled={outcome() === "testing"}
                                  onClick={() => void test(registry)}
                                >
                                  Test
                                </Button>
                                <Button
                                  size="sm"
                                  variant="ghost"
                                  aria-label={`Remove ${registry.name}`}
                                  onClick={() => setDeleting(registry)}
                                >
                                  Remove
                                </Button>
                              </Show>
                            </div>
                          </Td>
                        </Tr>
                      );
                    }}
                  </For>
                </tbody>
              </Table>
            </Section>
          </Show>
        )}
      </Loaded>
      <Show when={adding()}>
        <AddDialog
          providers={list.error ? [] : (list()?.providers ?? [])}
          onClose={() => setAdding(false)}
          onAdded={() => {
            setAdding(false);
            refetch();
          }}
        />
      </Show>
      <Show when={tagsOf()} keyed>
        {(registry) => <TagsDialog registry={registry} onClose={() => setTagsOf(null)} />}
      </Show>
      <Show when={deleting()} keyed>
        {(registry) => (
          <DeleteDialog
            registry={registry}
            onClose={() => setDeleting(null)}
            onDeleted={() => {
              setDeleting(null);
              refetch();
            }}
          />
        )}
      </Show>
    </>
  );
}
