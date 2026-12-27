import { definePlugin } from "@ever-one/plugin-sdk";
import { lazy } from "solid-js";

/**
 * The `0` CLI's browser half. `0 login` is the OAuth 2.0 device grant (RFC 8628): the terminal
 * shows a code and opens `/device?code=…`, where a signed-in member approves it for the active
 * team. No nav entry: people arrive from the terminal (or the command palette).
 */
export default definePlugin({
  id: "cli",
  name: "CLI access",
  routes: [{ path: "/device", component: lazy(() => import("./pages/device")) }],
  commands: () => [{ label: "Approve CLI login", hint: "0 login", href: "/device" }],
});
