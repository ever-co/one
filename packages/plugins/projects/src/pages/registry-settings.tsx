import { api, can, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Button,
  Field,
  Input,
  NativeSelect,
  PageHeader,
  Section,
  Spinner,
  toast,
} from "@ever-one/ui";
import Library from "lucide-solid/icons/library";
import { createEffect, createMemo, createResource, createSignal, For, Show } from "solid-js";
import {
  connectHref,
  type Defaults,
  type DefaultsView,
  type Host,
  message,
  type Owner,
  type RegistryInfo,
  Row,
  shortSha,
  topics,
} from "../shared";

// ── workspace defaults (R45) ────────────────────────────────────────────────

/** The team's render kit, deploy target and visibility: tokens only, set by admins, kept in the
 * registry's ever.yml. Empty falls through to the built-in shown as the placeholder. */
function DefaultsSection() {
  const [view, { refetch }] = createResource(() => api.get<DefaultsView>("/v1/projects/defaults"));
  const [renderer, setRenderer] = createSignal("");
  const [deployTarget, setDeployTarget] = createSignal("");
  const [visibility, setVisibility] = createSignal("");
  const [saving, setSaving] = createSignal(false);
  createEffect(() => {
    const d = view()?.defaults;
    if (!d) return;
    setRenderer(d.renderer ?? "");
    setDeployTarget(d.deployTarget ?? "");
    setVisibility(d.visibility ?? "");
  });
  const editable = () => can("projects:manage");
  const save = async () => {
    setSaving(true);
    const body: Defaults = {
      renderer: renderer().trim() || null,
      deployTarget: deployTarget().trim() || null,
      visibility: (visibility() || null) as Defaults["visibility"],
    };
    try {
      await api.put("/v1/projects/defaults", body);
      toast("Defaults saved", { tone: "success" });
      refetch();
    } catch (e) {
      toast("Could not save the defaults", { description: message(e), tone: "danger" });
    } finally {
      setSaving(false);
    }
  };
  return (
    <Section
      title="Defaults"
      description="What this team's projects start from unless a project sets its own. Kept in the registry's ever.yml."
    >
      <Show when={view()} fallback={<Spinner />}>
        {(v) => (
          <div class="space-y-4">
            <div class="grid gap-4 sm:grid-cols-3">
              <Field label="Render kit" for="d-renderer">
                <Input
                  id="d-renderer"
                  maxLength={64}
                  disabled={!editable()}
                  placeholder={v().builtIn.renderer}
                  value={renderer()}
                  onInput={(e) => setRenderer(e.currentTarget.value)}
                />
              </Field>
              <Field label="Deploy target" for="d-target">
                <Input
                  id="d-target"
                  maxLength={64}
                  disabled={!editable()}
                  placeholder={v().builtIn.deployTarget}
                  value={deployTarget()}
                  onInput={(e) => setDeployTarget(e.currentTarget.value)}
                />
              </Field>
              <Field label="Visibility" for="d-visibility">
                <NativeSelect
                  id="d-visibility"
                  disabled={!editable()}
                  value={visibility()}
                  onChange={(e) => setVisibility(e.currentTarget.value)}
                >
                  <option value="">Built-in ({v().builtIn.visibility})</option>
                  <option value="private">Private</option>
                  <option value="public">Public</option>
                </NativeSelect>
              </Field>
            </div>
            <Show when={editable()}>
              <div class="flex justify-end">
                <Button size="sm" loading={saving()} onClick={() => void save()}>
                  Save defaults
                </Button>
              </div>
            </Show>
          </div>
        )}
      </Show>
    </Section>
  );
}

// ── /settings/registry ──────────────────────────────────────────────────────

export default function RegistrySettings() {
  const [hosts, { refetch: refetchHosts }] = createResource(() =>
    api.get<Host[]>("/v1/projects/hosts"),
  );
  const [registry, { refetch }] = useLiveQuery(
    () => api.get<{ connected: boolean; registry?: RegistryInfo }>("/v1/projects/registry"),
    topics,
  );
  const host = createMemo(() => hosts()?.find((h) => h.connected) ?? null);
  const [owners] = createResource(
    () => host()?.id,
    (id) => api.get<Owner[]>(`/v1/projects/hosts/${id}/owners`),
  );
  const [owner, setOwner] = createSignal("");
  const [repo, setRepo] = createSignal("ever-workspace");
  const [busy, setBusy] = createSignal(false);

  createEffect(() => {
    const first = owners()?.[0];
    if (first && !owner()) setOwner(first.login);
  });

  const connect = async (create: boolean) => {
    setBusy(true);
    try {
      await api.post("/v1/projects/registry", {
        owner: owner(),
        repo: repo().trim(),
        create,
        provider: host()?.id,
      });
      toast("Registry connected and synced", { tone: "success" });
      refetch();
    } catch (e) {
      toast("Could not connect the registry", { description: message(e), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <PageHeader
        title="Git & registry"
        description="Your Git hosts, and the ever-workspace repo that lists the team's projects."
        icon={<Library class="h-4 w-4" />}
      />
      <Section
        title="Git hosts"
        description="Ever One creates repositories and commits registry files as you."
      >
        <Show when={hosts()} fallback={<Spinner />}>
          <div class="space-y-2">
            <For
              each={hosts()}
              fallback={
                <p class="text-sm text-muted-foreground">
                  No Git host is configured on this installation.
                </p>
              }
            >
              {(h) => (
                <div class="flex items-center justify-between rounded-md border border-border px-4 py-3">
                  <div>
                    <p class="text-sm font-medium">{h.label}</p>
                    <p class="text-xs text-muted-foreground">
                      {h.connected ? `Connected as ${h.login ?? "you"}` : "Not connected"}
                    </p>
                  </div>
                  <div class="flex gap-2">
                    <Show when={h.install_url}>
                      <a
                        href={h.install_url ?? "#"}
                        target="_blank"
                        rel="noreferrer"
                        class="text-sm text-muted-foreground hover:underline"
                      >
                        Install the watch app
                      </a>
                    </Show>
                    <Show when={!h.connected && h.connect_url}>
                      <a
                        href={connectHref(h, "/settings/registry") ?? "#"}
                        rel="external"
                        class="text-sm font-medium text-primary hover:underline"
                      >
                        Connect {h.label}
                      </a>
                    </Show>
                    <Show when={h.connected && h.connect_url}>
                      <button
                        type="button"
                        class="text-sm text-muted-foreground hover:underline"
                        onClick={() =>
                          void api
                            .delete(`/v1/vcs-${h.id}/connection`)
                            .then(() => refetchHosts())
                            .catch((e) =>
                              toast("Could not disconnect", {
                                description: message(e),
                                tone: "danger",
                              }),
                            )
                        }
                      >
                        Disconnect
                      </button>
                    </Show>
                  </div>
                </div>
              )}
            </For>
          </div>
        </Show>
      </Section>
      <Section
        title="Registry repo"
        description="ever.yml, team.yml and one projects/<name>.yml per project — the same files local 0 ui reads."
        actions={
          <Show when={registry()?.connected && can("projects:manage")}>
            <div class="flex gap-2">
              <Button
                size="sm"
                variant="secondary"
                onClick={() =>
                  void api
                    .post("/v1/projects/registry/sync")
                    .then(() => toast("Synced", { tone: "success" }))
                    .catch((e) => toast("Sync failed", { description: message(e), tone: "danger" }))
                }
              >
                Sync now
              </Button>
              <Button
                size="sm"
                variant="ghost"
                onClick={() => void api.delete("/v1/projects/registry").then(() => refetch())}
              >
                Disconnect
              </Button>
            </div>
          </Show>
        }
      >
        <Show
          when={registry()?.connected}
          fallback={
            <Show
              when={host() && can("projects:manage")}
              fallback={
                <p class="text-sm text-muted-foreground">
                  Connect a Git host, and ask an admin to connect the registry.
                </p>
              }
            >
              <div class="grid max-w-xl gap-4 sm:grid-cols-2">
                <Field label="Owner" for="rowner">
                  <NativeSelect
                    id="rowner"
                    value={owner()}
                    onChange={(e) => setOwner(e.currentTarget.value)}
                  >
                    <For each={owners()}>{(o) => <option value={o.login}>{o.login}</option>}</For>
                  </NativeSelect>
                </Field>
                <Field label="Repository" for="rrepo">
                  <Input
                    id="rrepo"
                    value={repo()}
                    onInput={(e) => setRepo(e.currentTarget.value)}
                  />
                </Field>
              </div>
              <div class="mt-4 flex gap-2">
                <Button loading={busy()} onClick={() => void connect(true)}>
                  Create &amp; connect
                </Button>
                <Button variant="secondary" disabled={busy()} onClick={() => void connect(false)}>
                  Connect existing
                </Button>
              </div>
            </Show>
          }
        >
          <Row label="Repository">
            {registry()?.registry?.owner}/{registry()?.registry?.repo}
          </Row>
          <Row label="Host">{registry()?.registry?.provider}</Row>
          <Row label="Branch">{registry()?.registry?.branch}</Row>
          <Row label="Last sync">
            <code class="text-xs">{shortSha(registry()?.registry?.last_synced_sha)}</code>
          </Row>
        </Show>
      </Section>
      <DefaultsSection />
    </>
  );
}
