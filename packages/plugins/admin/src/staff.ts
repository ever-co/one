import { api, me } from "@ever-one/plugin-sdk";
import { createEffect, createRoot, createSignal, on, onCleanup } from "solid-js";

/**
 * Whether the signed-in account is staff, for the nav item only (the API decides everything):
 * asked once per account with `GET /v1/admin/me`, when the browser is idle, so it never holds up
 * a page. Off until known, and off when the server has no staff tools.
 */
const state = createRoot(() => {
  const [staff, setStaff] = createSignal(false);
  createEffect(
    on(
      () => me()?.account.id,
      (account) => {
        setStaff(false);
        if (!account) return;
        let live = true;
        onCleanup(() => {
          live = false;
        });
        const ask = () =>
          void api.get<{ staff?: unknown }>("/v1/admin/me").then(
            (answer) => live && setStaff(answer?.staff === true),
            () => undefined,
          );
        if (typeof requestIdleCallback === "function") requestIdleCallback(ask, { timeout: 3000 });
        else setTimeout(ask, 1);
      },
    ),
  );
  return { staff, setStaff };
});

export const isStaff = state.staff;

/** The staff page knows first-hand; it tells the nav. */
export function knownStaff(staff: boolean): void {
  state.setStaff(staff);
}
