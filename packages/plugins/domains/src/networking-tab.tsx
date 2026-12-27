import {
  api,
  can,
  problemMessage,
  type ResourceTabProps,
  useLiveQuery,
} from "@ever-one/plugin-sdk";
import { Badge, Button, EmptyState, Field, Input, Loaded, Section, toast } from "@ever-one/ui";
import Globe from "lucide-solid/icons/globe";
import { createSignal, For, Show } from "solid-js";
import { type Domain, topics } from "./shared";

/** One route of the resource and the hosts it answers (`domains.routes`, spec H06 §5). */
export interface RouteState {
  route: string;
  path: string;
  generated: string;
  bound: string[];
  refused: { host: string; reason: string }[];
  maintenance: { message: string | null; set_by: string; set_at: string } | null;
}

/** What a route asks of the edge beyond its hosts, read from the resource's spec. */
export function routeOptions(spec: Record<string, unknown>, route: string): string[] {
  const routes = Array.isArray(spec.routes) ? (spec.routes as Record<string, unknown>[]) : [];
  const r = routes.find((x) => x.name === route);
  if (!r) return [];
  const out: string[] = [];
  const auth = r.auth as Record<string, unknown> | string | undefined;
  const gate = typeof auth === "string" ? auth : auth ? Object.keys(auth)[0] : undefined;
  if (gate && gate !== "none") out.push(`Sign-in: ${gate}`);
  if (Array.isArray(r.ip_allow) && r.ip_allow.length > 0) out.push("IP allow-list");
  if (r.rate_limit) out.push("Rate limit");
  if (r.error_pages && Object.keys(r.error_pages as object).length > 0) out.push("Error pages");
  if (r.websocket) out.push("WebSocket");
  if (r.protocol && r.protocol !== "http") out.push(String(r.protocol));
  return out;
}

/** A domain bound to one of the resource's routes (`domains.bindings`). */
export interface Binding {
  id: string;
  host: string;
  path: string;
  environment_id: string;
  resource_id: string;
  route: string;
}

const routesOf = (resource: string) =>
  api.post<RouteState[]>("/v1/actions/domains.routes", { input: { resource } });
const bindingsOf = (resource: string) =>
  api.post<Binding[]>("/v1/actions/domains.bindings", { input: { resource } });

/**
 * Binds a verified domain to the route (spec H06): a domain of the team, a wildcard, or a host one
 * label below a verified wildcard, with an optional path prefix.
 */
function BindDomain(props: {
  resource: { id: string; environment_id: string };
  route: string;
  verified: string[];
  onBound: () => void;
}) {
  const [name, setName] = createSignal("");
  const [path, setPath] = createSignal("");
  const [error, setError] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const id = () => `bind-${props.route}`;
  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    try {
      const input: Record<string, unknown> = {
        name: name().trim(),
        resource: props.resource.id,
        environment: props.resource.environment_id,
        route: props.route,
      };
      if (path().trim()) input.path = path().trim();
      await api.post("/v1/actions/domains.bind", { input });
      toast(`${name().trim()} bound to ${props.route}`, {
        description: "The servers answer it within seconds.",
        tone: "success",
      });
      setName("");
      setPath("");
      props.onBound();
    } catch (e) {
      setError(problemMessage(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <form class="mt-3 flex flex-wrap items-end gap-2" onSubmit={submit}>
      <Field label="Bind a domain" for={id()} error={error()}>
        <Input
          id={id()}
          list={`${id()}-verified`}
          required
          maxLength={253}
          autocomplete="off"
          spellcheck={false}
          placeholder="www.example.com"
          value={name()}
          onInput={(e) => setName(e.currentTarget.value.toLowerCase())}
        />
      </Field>
      <datalist id={`${id()}-verified`}>
        <For each={props.verified}>{(d) => <option value={d} />}</For>
      </datalist>
      <Field label="Path (optional)" for={`${id()}-path`}>
        <Input
          id={`${id()}-path`}
          maxLength={256}
          autocomplete="off"
          placeholder="/"
          value={path()}
          onInput={(e) => setPath(e.currentTarget.value)}
        />
      </Field>
      <Button type="submit" variant="secondary" loading={busy()} disabled={!name().trim()}>
        Bind
      </Button>
    </form>
  );
}

function Maintenance(props: { resource: string; route: RouteState; onChanged: () => void }) {
  const [message, setMessage] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const on = () => props.route.maintenance !== null;
  const id = () => `maintenance-${props.route.route}`;
  const set = async (value: boolean) => {
    setBusy(true);
    try {
      const input: Record<string, unknown> = {
        resource: props.resource,
        route: props.route.route,
        on: value,
      };
      if (value && message().trim()) input.message = message().trim();
      await api.post("/v1/actions/domains.maintenance", { input });
      toast(value ? "Maintenance page on" : "Maintenance page off", { tone: "success" });
      props.onChanged();
    } catch (error) {
      toast("Could not change maintenance", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <div class="mt-3 space-y-2">
      <Show
        when={on()}
        fallback={
          <Show when={can("domains:write")}>
            <div class="flex flex-wrap items-end gap-2">
              <Field label="Line for visitors (optional)" for={id()}>
                <Input
                  id={id()}
                  maxLength={500}
                  value={message()}
                  onInput={(e) => setMessage(e.currentTarget.value)}
                />
              </Field>
              <Button variant="secondary" disabled={busy()} onClick={() => set(true)}>
                Show maintenance page
              </Button>
            </div>
          </Show>
        }
      >
        <div class="flex flex-wrap items-center gap-2">
          <Badge tone="warning">Maintenance page on</Badge>
          <Show when={props.route.maintenance?.message}>
            <span class="text-sm text-muted-foreground">{props.route.maintenance?.message}</span>
          </Show>
          <Show when={can("domains:write")}>
            <Button variant="secondary" disabled={busy()} onClick={() => set(false)}>
              Take it down
            </Button>
          </Show>
        </div>
      </Show>
    </div>
  );
}

/**
 * The Networking tab (spec H06): each route of the resource with the hosts it answers on servers
 * (its generated host, the verified domains bound to it, and the hosts its spec names that are not
 * served, with why), what it asks of the edge, and its maintenance page.
 */
export default function NetworkingTab(props: ResourceTabProps) {
  const [routes, { refetch }] = useLiveQuery(() => routesOf(props.resource.id), topics);
  const [bindings, { refetch: refetchBindings }] = useLiveQuery(
    () => bindingsOf(props.resource.id),
    topics,
  );
  const [domains] = useLiveQuery(() => api.get<Domain[]>("/v1/domains"), topics);
  const verified = () =>
    domains.error
      ? []
      : (domains() ?? []).filter((d) => d.status === "verified").map((d) => d.name);
  const bindingOf = (route: string, host: string) =>
    (bindings.error ? [] : (bindings() ?? [])).find((b) => b.route === route && b.host === host);
  const changed = () => {
    refetch();
    refetchBindings();
  };
  const unbind = async (b: Binding) => {
    try {
      await api.post("/v1/actions/domains.unbind", { input: { binding: b.id } });
      toast(`${b.host} unbound`);
      changed();
    } catch (error) {
      toast("Could not unbind", { description: problemMessage(error), tone: "danger" });
    }
  };
  return (
    <Section
      title="Routes"
      description="The hosts each route answers on your servers: its own, and the verified domains bound to it."
    >
      <Loaded resource={routes} subject="routes" onRetry={refetch}>
        {(list) => (
          <Show
            when={list().length > 0}
            fallback={
              <EmptyState
                icon={<Globe class="h-5 w-5" />}
                title="No routes"
                description="This resource has no route, so nothing reaches it from the internet."
              />
            }
          >
            <ul class="divide-y divide-border">
              <For each={list()}>
                {(r) => (
                  <li class="py-4">
                    <div class="flex flex-wrap items-baseline gap-2">
                      <h3 class="font-medium">{r.route}</h3>
                      <Show when={r.path && r.path !== "/"}>
                        <code class="text-sm text-muted-foreground">{r.path}</code>
                      </Show>
                      <For each={routeOptions(props.resource.spec, r.route)}>
                        {(o) => <Badge tone="neutral">{o}</Badge>}
                      </For>
                    </div>
                    <ul class="mt-2 space-y-1 text-sm">
                      <li>
                        <a
                          class="text-primary underline-offset-4 hover:underline"
                          href={`https://${r.generated}`}
                          target="_blank"
                          rel="noreferrer"
                        >
                          {r.generated}
                        </a>{" "}
                        <span class="text-muted-foreground">generated</span>
                      </li>
                      <For each={r.bound}>
                        {(host) => (
                          <li>
                            <a
                              class="text-primary underline-offset-4 hover:underline"
                              href={`https://${host}`}
                              target="_blank"
                              rel="noreferrer"
                            >
                              {host}
                            </a>{" "}
                            <span class="text-muted-foreground">bound</span>
                            <Show when={can("domains:write") && bindingOf(r.route, host)}>
                              {(b) => (
                                <Button
                                  size="sm"
                                  variant="ghost"
                                  aria-label={`Unbind ${host}`}
                                  onClick={() => void unbind(b())}
                                >
                                  Unbind
                                </Button>
                              )}
                            </Show>
                          </li>
                        )}
                      </For>
                      <For each={r.refused}>
                        {(h) => (
                          <li>
                            <span>{h.host}</span> <Badge tone="danger">Not served</Badge>{" "}
                            <span class="text-muted-foreground">{h.reason}</span>
                          </li>
                        )}
                      </For>
                    </ul>
                    <Show when={can("domains:write")}>
                      <BindDomain
                        resource={props.resource}
                        route={r.route}
                        verified={verified()}
                        onBound={changed}
                      />
                    </Show>
                    <Maintenance resource={props.resource.id} route={r} onChanged={refetch} />
                  </li>
                )}
              </For>
            </ul>
          </Show>
        )}
      </Loaded>
    </Section>
  );
}
