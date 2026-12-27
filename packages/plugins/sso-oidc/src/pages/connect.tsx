import { A, me, session, signOut, useNavigate, useSearchParams } from "@ever-one/plugin-sdk";
import { Alert, AuthLayout, Button, LinkButton, Spinner } from "@ever-one/ui";
import KeyRound from "lucide-solid/icons/key-round";
import { createEffect, createMemo, Match, Switch } from "solid-js";
import { connectStep } from "../model";

// ── /sso/connect?config= ────────────────────────────────────────────────────

/**
 * Where an account that already exists connects to a team's identity provider (R4: "sign in your
 * usual way; Acme will then ask you to connect"). Signed out, it signs in first and comes back
 * here. Signed in, the person starts the link flow with a click: the identity provider is run by
 * the team's admins, so a link never starts just because a page was opened.
 */
export default function Connect() {
  const [params] = useSearchParams();
  const navigate = useNavigate();
  const step = createMemo(() =>
    connectStep({
      config: typeof params.config === "string" ? params.config : null,
      signedIn: me() === undefined ? undefined : me() !== null,
      session: session(),
      redirect: typeof params.redirect === "string" ? params.redirect : undefined,
    }),
  );

  // Signed out: sign in, then come back here to connect.
  createEffect(() => {
    const current = step();
    if (current.kind === "sign-in") navigate(current.url, { replace: true });
  });

  return (
    <AuthLayout
      title="Connect single sign-on"
      subtitle="Your team signs in through its own identity provider. Connect it to your Ever account once, and keep your other teams."
    >
      <Switch
        fallback={
          <div class="flex items-center gap-3 text-sm text-muted-foreground">
            <Spinner /> Checking your session
          </div>
        }
      >
        <Match when={step().kind === "missing"}>
          <div class="space-y-4">
            <Alert tone="danger">
              This link is missing which identity provider to connect. Open it again from your team,
              or from the email you were sent.
            </Alert>
            <LinkButton href="/" variant="secondary" class="w-full">
              Go to Ever One
            </LinkButton>
          </div>
        </Match>
        <Match when={step().kind === "full-account"}>
          <div class="space-y-4">
            <Alert tone="warning" title="This needs your full account">
              <p class="mt-1">
                You are signed in through a team's identity provider, for that team only. Sign in
                your usual way to connect another one.
              </p>
            </Alert>
            <Button class="w-full" onClick={() => void signOut()}>
              Use your full account
            </Button>
          </div>
        </Match>
        <Match
          when={(() => {
            const current = step();
            return current.kind === "link" ? current : null;
          })()}
        >
          {(link) => (
            <div class="space-y-4">
              <p class="text-sm text-muted-foreground">
                Signed in as{" "}
                <strong class="text-foreground">{me()?.account.email ?? "your account"}</strong>.
                Continuing opens your team's identity provider; once you sign in there, it can sign
                you in to that team, and only that team.
              </p>
              {/* A server route: `rel="external"` keeps the router from opening it in the app. */}
              <LinkButton href={link().url} rel="external" class="w-full">
                <KeyRound class="h-4 w-4" />
                Continue to your identity provider
              </LinkButton>
              <p class="text-xs text-muted-foreground">
                Not what you expected? Close this page; nothing is connected until you continue. You
                can remove a connection any time in{" "}
                <A
                  href="/settings/account?tab=sign-in"
                  class="font-medium text-primary hover:underline"
                >
                  account settings
                </A>
                .
              </p>
            </div>
          )}
        </Match>
      </Switch>
    </AuthLayout>
  );
}
