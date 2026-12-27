import { ApiProblem, api, useLocation } from "@ever-one/plugin-sdk";
import { Alert, Badge, Button, Card, Loaded, PageHeader } from "@ever-one/ui";
import Bot from "lucide-solid/icons/bot";
import { createResource, createSignal, For, Show } from "solid-js";
import { consentRequest, scopeList } from "../model";

interface Pending {
  /** `name` is the client's own claim; `destination` is where the code really goes. */
  client: { id: string; name: string; verified: boolean; destination: string };
  workspace: { id: string; name: string };
}

/**
 * `/oauth/consent` — a remote MCP client asks to act as the signed-in person (spec 006 decision
 * 9). The server already checked the client, its redirect address and the PKCE challenge; this
 * page names who is asking, where the answer goes, and the team it is for, and sends the person's
 * answer for exactly that team.
 */
export default function Consent() {
  const location = useLocation();
  const request = () => consentRequest(location.search);
  const [pending, { refetch }] = createResource(request, (r) =>
    api.get<Pending>(
      `/v1/mcp/oauth/request?client_id=${encodeURIComponent(r.client_id)}&redirect_uri=${encodeURIComponent(r.redirect_uri)}`,
    ),
  );
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);

  const answer = async (approve: boolean, workspace: string) => {
    const r = request();
    if (!r) return;
    setBusy(true);
    setError(null);
    try {
      const { redirect } = await api.post<{ redirect: string }>("/v1/mcp/oauth/approve", {
        ...r,
        workspace,
        approve,
      });
      window.location.assign(redirect);
    } catch (e) {
      setError(e instanceof ApiProblem ? e.detail || e.message : String(e));
      setBusy(false);
    }
  };

  return (
    <div class="mx-auto max-w-lg">
      <PageHeader
        title="Connect an agent"
        description="An app wants to use Ever One as you, through the Model Context Protocol."
        icon={<Bot class="h-4 w-4" />}
      />
      <Show
        when={request()}
        fallback={
          <Alert tone="danger">This sign-in link is incomplete. Start again from the app.</Alert>
        }
      >
        <Loaded resource={pending} subject="this request" onRetry={refetch}>
          {(p) => (
            <Card class="space-y-4 p-5">
              <p class="text-sm">
                <strong>{p().client.name}</strong> wants to act as you in{" "}
                <strong>{p().workspace.name || "your team"}</strong>, with the permissions your role
                has there
                <Show when={scopeList(request()?.scope).length > 0}>, limited to:</Show>
              </p>
              <p class="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
                <Show when={!p().client.verified}>
                  <Badge tone="warning">Unverified app</Badge>
                </Show>
                <span>
                  The name is the app's own claim. Your answer goes to{" "}
                  <strong class="font-mono text-foreground">{p().client.destination}</strong>; allow
                  only if you started this there.
                </span>
              </p>
              <Show when={scopeList(request()?.scope).length > 0}>
                <ul class="list-disc pl-5 font-mono text-xs">
                  <For each={scopeList(request()?.scope)}>{(s) => <li>{s}</li>}</For>
                </ul>
              </Show>
              <p class="text-xs text-muted-foreground">
                It gets a key that lasts an hour and renews while you keep it connected. It shows in
                Settings → Account → API keys as “MCP: {p().client.name}”, where you can revoke it.
                Destructive actions still ask first in the app that runs them.
              </p>
              <Show when={error()}>{(e) => <Alert tone="danger">{e()}</Alert>}</Show>
              <div class="flex justify-end gap-2">
                <Button
                  variant="secondary"
                  disabled={busy()}
                  onClick={() => void answer(false, p().workspace.id)}
                >
                  Deny
                </Button>
                <Button loading={busy()} onClick={() => void answer(true, p().workspace.id)}>
                  Allow
                </Button>
              </div>
            </Card>
          )}
        </Loaded>
      </Show>
    </div>
  );
}
