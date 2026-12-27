import { A, api, me, refreshSession, useNavigate, useParams } from "@ever-one/plugin-sdk";
import { Alert, AuthLayout, Button, Spinner } from "@ever-one/ui";
import { createResource, createSignal, Show } from "solid-js";
import { message } from "../shared";

interface Preview {
  id: string;
  workspace_id: string;
  workspace_name: string;
  email: string;
  role: string;
}

// ── /invite/:token ──────────────────────────────────────────────────────────

export default function AcceptInvitation() {
  const params = useParams<{ token: string }>();
  const navigate = useNavigate();
  const [preview] = createResource(
    () => params.token,
    (token) => api.get<Preview>(`/v1/teams/invitations/${encodeURIComponent(token)}`),
  );
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const here = () => `/invite/${params.token}`;

  const accept = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.post(`/v1/teams/invitations/${encodeURIComponent(params.token)}/accept`);
      await refreshSession();
      navigate("/", { replace: true });
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <AuthLayout
      title={preview() ? `Join ${preview()?.workspace_name}` : "Team invitation"}
      subtitle={preview() ? `You were invited as ${preview()?.role}.` : undefined}
    >
      <Show when={!preview.loading} fallback={<Spinner />}>
        <Show
          when={preview()}
          fallback={
            <Alert tone="danger">
              This invitation is invalid, expired or already used. Ask for a new one.
            </Alert>
          }
        >
          {(p) => (
            <div class="space-y-4">
              <Show when={error()}>
                <Alert tone="danger">{error()}</Alert>
              </Show>
              <Show
                when={me()}
                fallback={
                  <>
                    <p class="text-sm text-muted-foreground">
                      Sign in as <strong>{p().email}</strong> to accept.
                    </p>
                    <A
                      href={`/sign-in?redirect=${encodeURIComponent(here())}`}
                      class="inline-flex h-10 w-full items-center justify-center rounded-md bg-action px-4 text-sm font-medium text-action-foreground hover:bg-action-hover"
                    >
                      Sign in to accept
                    </A>
                  </>
                }
              >
                <p class="text-sm text-muted-foreground">
                  Signed in as <strong>{me()?.account.email}</strong>.
                </p>
                <Button class="w-full" loading={busy()} onClick={accept}>
                  Accept and join
                </Button>
              </Show>
            </div>
          )}
        </Show>
      </Show>
    </AuthLayout>
  );
}
