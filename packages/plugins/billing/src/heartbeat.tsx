import { api, me } from "@ever-one/plugin-sdk";
import { type JSX, onCleanup } from "solid-js";
import { ACTIVITY_EVENTS, HEARTBEAT_MS, isBuilderUi, shouldBeat } from "./model";

/** Listeners see the shell's own scroller too: `scroll` does not bubble, so they capture. */
const LISTEN = { passive: true, capture: true } as const;

/**
 * The builder heartbeat (D18 refined, spec 013): builders on a paid plan are billed per active
 * hour, metered per minute. Once a minute, while this tab is visible and the builder interacted in
 * the last five minutes, it tells the server one minute passed in the team the tab shows.
 * Fire-and-forget, never retried: a lost minute is never billed. The server decides who is a
 * builder, which team pays and whether the minute counts (a viewer, a free plan or a stale team
 * records nothing); the check here only saves requests. A build without the billing plugin mounts
 * none of this, so self-hosting sends nothing (R5).
 */
export function BuilderHeartbeat(props: { children: JSX.Element }): JSX.Element {
  let lastActive = Date.now();
  let stopped = false;
  const markActive = () => {
    lastActive = Date.now();
  };
  for (const type of ACTIVITY_EVENTS) window.addEventListener(type, markActive, LISTEN);
  const timer = setInterval(() => {
    const m = me();
    if (stopped || !m || m.via_api_key || !m.workspace?.id) return;
    if (!isBuilderUi(m.workspace.permissions)) return;
    if (!shouldBeat(document.visibilityState === "visible", Date.now(), lastActive)) return;
    void api
      .post("/v1/billing/activity", { workspace_id: m.workspace.id })
      .catch((error: unknown) => {
        // Signed out, refused or no billing here: stop until the next page load.
        const status = (error as { status?: number }).status;
        if (status === 401 || status === 403 || status === 404) {
          stopped = true;
          clearInterval(timer);
        }
      });
  }, HEARTBEAT_MS);
  onCleanup(() => {
    clearInterval(timer);
    for (const type of ACTIVITY_EVENTS) window.removeEventListener(type, markActive, LISTEN);
  });
  return props.children;
}
