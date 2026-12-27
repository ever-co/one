import { ApiProblem, api, useLocation } from "@ever-one/plugin-sdk";
import { Alert, Card, PageHeader } from "@ever-one/ui";
import ShieldCheck from "lucide-solid/icons/shield-check";
import { createSignal, onMount, Show } from "solid-js";

/**
 * `/gate` — a visitor of an app behind the platform sign-in gate (spec H06 decision 4a). The shell
 * has signed them in; this page asks One for their way back to the app's host (a one-time code the
 * host's edge trades for its own cookie) and goes there. Someone who may not reach the app is told
 * why, and is not sent round again.
 */
export default function Gate() {
  const location = useLocation();
  const [error, setError] = createSignal<string | null>(null);
  const params = () => new URLSearchParams(location.search);
  const host = () => params().get("host") ?? "";

  onMount(async () => {
    if (!host()) {
      setError("This sign-in link is incomplete. Open the app again.");
      return;
    }
    try {
      const { redirect } = await api.post<{ redirect: string }>("/v1/domains/forward-auth/start", {
        host: host(),
        return: params().get("return") ?? "/",
      });
      window.location.assign(redirect);
    } catch (e) {
      setError(e instanceof ApiProblem ? e.detail || e.message : String(e));
    }
  });

  return (
    <div class="mx-auto max-w-lg">
      <PageHeader
        title="Signing in to an app"
        description={host() ? `Taking you back to ${host()}.` : undefined}
        icon={<ShieldCheck class="h-4 w-4" />}
      />
      <Show
        when={error()}
        fallback={
          <Card class="p-5 text-sm text-muted-foreground">One moment, checking your access…</Card>
        }
      >
        {(why) => <Alert tone="danger">{why()}</Alert>}
      </Show>
    </div>
  );
}
