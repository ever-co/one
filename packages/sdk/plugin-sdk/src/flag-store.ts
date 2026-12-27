import { api } from "@ever-one/api-client";
import { me } from "@ever-one/session";
import { type Accessor, createEffect, createRoot, createSignal, on } from "solid-js";

/** A window focus within this long of the last fetch does not fetch again. */
export const FLAGS_REFRESH_MS = 30_000;

export type FlagMap = Readonly<Record<string, boolean>>;

/** Only `true` turns a flag on; anything else the server sends reads as off. */
function clean(input: unknown): FlagMap {
  const out: Record<string, boolean> = {};
  if (input && typeof input === "object" && !Array.isArray(input)) {
    for (const [key, value] of Object.entries(input)) if (value === true) out[key] = true;
  }
  return out;
}

/**
 * The session's flags: `GET /v1/flags` (evaluated server-side for the account in its active
 * workspace) once the session is known, again when the account or workspace changes, and on window
 * focus at most every {@link FLAGS_REFRESH_MS}. Until it answers, and when the server has no flags
 * or cannot be reached, every flag reads as off. Its own chunk: `useFlag` loads it when idle.
 */
export function createFlagStore(): { flags: Accessor<FlagMap>; dispose: () => void } {
  return createRoot((disposeRoot) => {
    const [flags, setFlags] = createSignal<FlagMap>({});
    let owner = "";
    let last = 0;
    let seq = 0;
    const load = async () => {
      if (!owner) return;
      const mine = ++seq;
      last = Date.now();
      try {
        const answer = clean(await api.get<unknown>("/v1/flags"));
        if (mine === seq) setFlags(answer);
      } catch {
        // No flags on this server, or offline: keep what is known (all off at first).
      }
    };
    createEffect(
      on(
        () => {
          const current = me();
          return current ? `${current.account.id}:${current.workspace.id}` : "";
        },
        (key) => {
          owner = key;
          if (key) {
            void load();
            return;
          }
          seq++;
          setFlags({});
        },
      ),
    );
    const refocus = () => {
      if (owner && Date.now() - last >= FLAGS_REFRESH_MS) void load();
    };
    if (typeof window !== "undefined") window.addEventListener("focus", refocus);
    const dispose = () => {
      seq++;
      if (typeof window !== "undefined") window.removeEventListener("focus", refocus);
      disposeRoot();
    };
    return { flags, dispose };
  });
}
