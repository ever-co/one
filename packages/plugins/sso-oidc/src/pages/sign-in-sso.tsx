import { A, api, me, useSearchParams } from "@ever-one/plugin-sdk";
import {
  Alert,
  AuthLayout,
  Button,
  Field,
  Input,
  type LegalLinks,
  LegalNotice,
  LinkButton,
} from "@ever-one/ui";
import KeyRound from "lucide-solid/icons/key-round";
import { createSignal, onMount, Show } from "solid-js";
import { safeRedirect, signInError, signInTarget } from "../model";

// ── /sign-in/sso ────────────────────────────────────────────────────────────

/**
 * Sign in through a team's own identity provider: a work email (its verified domain finds the
 * team) or the team's URL name. Reachable signed in too: it then starts a session for that one
 * team. A refused sign-in comes back here with `?error=<code>`: the page shows that code's fixed
 * message (`signInError`), never text from the URL.
 */
export default function SignInSso() {
  const [params] = useSearchParams();
  const redirect = () => safeRedirect(params.redirect);
  const [value, setValue] = createSignal(typeof params.email === "string" ? params.email : "");
  const [error, setError] = createSignal<string | null>(signInError(params.error));
  // R4: an account already uses the address; it signs in its usual way, then connects.
  const connect = () =>
    typeof params.connect === "string" && /^[0-9A-Za-z]{26}$/.test(params.connect)
      ? params.connect
      : null;
  const [busy, setBusy] = createSignal(false);
  const [legal, setLegal] = createSignal<LegalLinks>();
  // Signing in works whether or not this answers.
  onMount(() => {
    api.get<LegalLinks>("/v1/auth/providers").then(setLegal, () => undefined);
  });
  const back = () =>
    redirect() === "/" ? "/sign-in" : `/sign-in?redirect=${encodeURIComponent(redirect())}`;

  const submit = (event: SubmitEvent) => {
    event.preventDefault();
    const target = signInTarget(value(), redirect());
    if ("error" in target) {
      setError(target.error);
      return;
    }
    setError(null);
    setBusy(true);
    // A full-page navigation: the server redirects on to the identity provider.
    window.location.assign(target.url);
  };

  return (
    <AuthLayout
      title="Sign in with SSO"
      subtitle="For teams that sign in through their own identity provider, such as Okta, Microsoft Entra ID or Google Workspace."
    >
      <div class="space-y-6">
        <Show when={error()}>
          <Alert tone="danger">{error()}</Alert>
        </Show>
        <Show when={connect()}>
          {(config) => (
            <LinkButton href={`/sso/connect?config=${config()}`} variant="secondary" class="w-full">
              Sign in your usual way, then connect
            </LinkButton>
          )}
        </Show>
        <Show when={me()}>
          {(current) => (
            <Alert title={`Signed in as ${current().account.email}`}>
              <p class="mt-1">
                Signing in with SSO starts a session for that team only. To use SSO alongside your
                other teams, open the team and choose Continue there.
              </p>
            </Alert>
          )}
        </Show>
        <form class="space-y-4" onSubmit={submit} novalidate>
          <Field
            label="Work email or team URL name"
            for="sso-who"
            hint="Your email's domain finds your team; a URL name looks like acme-inc."
          >
            <Input
              id="sso-who"
              autocomplete="username"
              autocapitalize="off"
              spellcheck={false}
              required
              placeholder="you@company.com"
              value={value()}
              onInput={(e) => setValue(e.currentTarget.value)}
            />
          </Field>
          <Button type="submit" class="w-full" loading={busy()}>
            <KeyRound class="h-4 w-4" />
            Continue with SSO
          </Button>
        </form>
        <p class="text-sm text-muted-foreground">
          <A href={back()} class="font-medium text-primary hover:underline">
            Back to other sign-in options
          </A>
        </p>
        <LegalNotice links={legal()} />
      </div>
    </AuthLayout>
  );
}
