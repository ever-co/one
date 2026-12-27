import {
  A,
  ApiProblem,
  api,
  definePlugin,
  me,
  redirectTo,
  refreshSession,
  useNavigate,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  AuthLayout,
  Button,
  Field,
  Input,
  type LegalLinks,
  LegalNotice,
  Separator,
  Spinner,
} from "@ever-one/ui";
import KeyRound from "lucide-solid/icons/key-round";
import Mail from "lucide-solid/icons/mail";
import { createEffect, createResource, createSignal, For, onMount, Show } from "solid-js";

interface Providers extends LegalLinks {
  email: boolean;
  providers: { id: string; label: string }[];
}

/** Only same-site paths survive as a post-sign-in destination (mirrors the server's rule). */
function safeRedirect(value: string | string[] | undefined): string {
  const raw = Array.isArray(value) ? value[0] : value;
  // Browsers drop tabs/newlines and read `\\` as `/`, so `/\t/evil` would become `//evil`.
  // biome-ignore lint/suspicious/noControlCharactersInRegex: matching control characters is the point
  if (!raw?.startsWith("/") || raw.startsWith("//") || /[\u0000-\u001f\u007f\\]/.test(raw)) {
    return "/";
  }
  return raw;
}

function ProviderIcon(props: { id: string }) {
  // Brand marks stay out of the bundle; a letter tile is honest and themeable.
  return (
    <span class="inline-flex h-4 w-4 items-center justify-center rounded-sm bg-foreground text-[10px] font-bold text-background">
      {props.id.slice(0, 1).toUpperCase()}
    </span>
  );
}

function SignIn() {
  const [params] = useSearchParams();
  const navigate = useNavigate();
  const redirect = () => safeRedirect(params.redirect);
  const [providers] = createResource(() => api.get<Providers>("/v1/auth/providers"));
  const [email, setEmail] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [sentTo, setSentTo] = createSignal<string | null>(null);
  const [error, setError] = createSignal<string | null>(
    typeof params.error === "string" ? params.error : null,
  );

  // Already signed in: straight through.
  createEffect(() => {
    if (me()) navigate(redirect(), { replace: true });
  });

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setError(null);
    setBusy(true);
    try {
      await api.post("/v1/auth/email", { email: email().trim(), redirect: redirect() });
      setSentTo(email().trim());
    } catch (e) {
      setError(e instanceof ApiProblem ? e.detail || e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const startUrl = (id: string) =>
    `/v1/auth/oauth/${encodeURIComponent(id)}/start?redirect=${encodeURIComponent(redirect())}`;
  // A team's own identity provider (spec 011): found by work email or team name on its own page.
  const ssoUrl = () =>
    redirect() === "/" ? "/sign-in/sso" : `/sign-in/sso?redirect=${encodeURIComponent(redirect())}`;

  return (
    <AuthLayout
      title={sentTo() ? "Check your email" : "Sign in to Ever One"}
      subtitle={
        sentTo() ? undefined : "New here? Signing in creates your account and a personal workspace."
      }
    >
      <Show
        when={!sentTo()}
        fallback={
          <div class="space-y-4">
            <Alert tone="success" title="Sign-in link sent">
              We sent a link to <strong>{sentTo()}</strong>. It works once and expires in 15
              minutes.
            </Alert>
            <Button variant="secondary" class="w-full" onClick={() => setSentTo(null)}>
              Use another address
            </Button>
          </div>
        }
      >
        <div class="space-y-6">
          <Show when={error()}>
            <Alert tone="danger">{error()}</Alert>
          </Show>
          <Show when={(providers()?.providers.length ?? 0) > 0}>
            <div class="grid gap-2">
              <For each={providers()?.providers}>
                {(p) => (
                  // A server route: `rel="external"` keeps the router from opening it in the app.
                  <a
                    href={startUrl(p.id)}
                    rel="external"
                    class="inline-flex h-10 items-center justify-center gap-2 rounded-md border border-border bg-card px-4 text-sm font-medium hover:bg-surface-secondary"
                  >
                    <ProviderIcon id={p.id} />
                    Continue with {p.label}
                  </a>
                )}
              </For>
            </div>
            <div class="flex items-center gap-3 text-xs text-muted-foreground">
              <Separator class="flex-1" />
              or
              <Separator class="flex-1" />
            </div>
          </Show>
          <form class="space-y-4" onSubmit={submit}>
            <Field label="Email" for="email">
              <Input
                id="email"
                type="email"
                autocomplete="email"
                required
                placeholder="you@company.com"
                value={email()}
                onInput={(e) => setEmail(e.currentTarget.value)}
              />
            </Field>
            <Button type="submit" class="w-full" loading={busy()}>
              <Mail class="h-4 w-4" />
              Email me a sign-in link
            </Button>
          </form>
          <A
            href={ssoUrl()}
            class="inline-flex h-10 w-full items-center justify-center gap-2 rounded-md border border-border bg-card px-4 text-sm font-medium hover:bg-surface-secondary"
          >
            <KeyRound class="h-4 w-4" />
            Sign in with SSO
          </A>
          <LegalNotice links={providers()} />
        </div>
      </Show>
    </AuthLayout>
  );
}

function Verify() {
  const [params] = useSearchParams();
  const navigate = useNavigate();
  const token = () => (typeof params.token === "string" ? params.token : "");
  const [error, setError] = createSignal<string | null>(null);
  const [email, setEmail] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const [legal, setLegal] = createSignal<LegalLinks>();

  // A new address gets its account here, so the person reads the terms here too. The link works
  // whether or not this answers.
  onMount(() => {
    api.get<LegalLinks>("/v1/auth/providers").then(setLegal, () => undefined);
  });

  // Preview first; the link is used only when the person clicks. A page that signed in on load
  // would let anyone sign a victim into the sender's account just by sending them a link.
  onMount(async () => {
    if (!token()) {
      setError("This link is missing its token. Request a new one.");
      return;
    }
    try {
      const preview = await api.post<{ email: string }>("/v1/auth/verify/preview", {
        token: token(),
      });
      setEmail(preview.email);
    } catch (e) {
      setError(e instanceof ApiProblem ? e.detail || e.message : String(e));
    }
  });

  const proceed = async () => {
    setBusy(true);
    try {
      const landed = await api.post<{ redirect: string; new_account: boolean }>("/v1/auth/verify", {
        token: token(),
      });
      await refreshSession();
      navigate(safeRedirect(landed.redirect), { replace: true });
    } catch (e) {
      setError(e instanceof ApiProblem ? e.detail || e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <AuthLayout title={error() ? "That link didn't work" : "Sign in to Ever One"}>
      <Show
        when={error()}
        fallback={
          <Show
            when={email()}
            fallback={
              <div class="flex items-center gap-3 text-sm text-muted-foreground">
                <Spinner /> Checking your link
              </div>
            }
          >
            <div class="space-y-4">
              <p class="text-sm text-muted-foreground">
                Continue as <strong class="text-foreground">{email()}</strong>?
              </p>
              <Button class="w-full" loading={busy()} onClick={proceed}>
                Continue
              </Button>
              <p class="text-xs text-muted-foreground">
                Not you? Close this page — nothing happens until you continue.
              </p>
              <LegalNotice links={legal()} />
            </div>
          </Show>
        }
      >
        <div class="space-y-4">
          <Alert tone="danger">{error()}</Alert>
          <Button class="w-full" onClick={() => navigate("/sign-in", { replace: true })}>
            Back to sign-in
          </Button>
        </div>
      </Show>
    </AuthLayout>
  );
}

export default definePlugin({
  id: "auth",
  name: "Sign-in",
  routes: [
    { path: "/sign-in", component: SignIn, public: true },
    // The sign-up entry point (R12): a magic link signs up and signs in alike.
    { path: "/sign-up", component: redirectTo("/sign-in"), public: true },
    { path: "/auth/verify", component: Verify, public: true },
  ],
});

export { safeRedirect };
