import { me, onSecondFactorRequired } from "@ever-one/plugin-sdk";
import { EmptyState, LinkButton } from "@ever-one/ui";
import { useLocation } from "@solidjs/router";
import ShieldCheck from "lucide-solid/icons/shield-check";
import { createEffect, createMemo, createSignal, type JSX, on, onCleanup, Show } from "solid-js";

/** Where an account adds a factor. It is the account's own, so no team ever gates it. */
export const ENROL_HREF = "/settings/account?tab=security";

/**
 * The shell's answer to `second-factor-required` (spec 044 decision 26a): when any request into
 * the active team comes back 403 `urn:ever-one:second-factor-required`, the page body is replaced
 * by the way to add a factor. The account's own pages stay reachable; a new page, or another
 * team, asks again.
 */
export function SecondFactorGate(props: { children: JSX.Element }) {
  const location = useLocation();
  const [required, setRequired] = createSignal(false);
  const off = onSecondFactorRequired(() => setRequired(true));
  onCleanup(off);
  const where = createMemo(() => `${location.pathname}|${me()?.workspace.id ?? ""}`);
  createEffect(on(where, () => setRequired(false), { defer: true }));
  const enrolling = () => location.pathname.startsWith("/settings/account");
  return (
    <Show when={required() && !enrolling()} fallback={props.children}>
      <EmptyState
        level={1}
        icon={<ShieldCheck class="h-5 w-5" />}
        title={`${me()?.workspace.name ?? "This team"} requires a second factor`}
        description="Add a passkey or an authenticator app to your account, then come back. Your other teams and your personal workspace are not affected."
        action={<LinkButton href={ENROL_HREF}>Add a second factor</LinkButton>}
      />
    </Show>
  );
}
