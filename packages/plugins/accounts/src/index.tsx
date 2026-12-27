import { can, definePlugin } from "@ever-one/plugin-sdk";
import Cable from "lucide-solid/icons/cable";
import { lazy } from "solid-js";

const AccountsPage = lazy(() => import("./pages/accounts"));
const ImportPage = lazy(() => import("./pages/import"));

/**
 * Connected accounts (spec 081 / H60): Infrastructure → Connected accounts, where a team connects
 * an account at a cloud provider or another platform with a read-only credential and sees what it
 * holds on discovery's Found page; on that page, the account's card (its state, verify,
 * disconnect) and, per item, adopting a server into One and importing a project. The plugin calls
 * REST only and imports no other plugin: it meets discovery through the plugin host's Found
 * regions.
 */
export default definePlugin({
  id: "accounts",
  name: "Connected accounts",
  routes: [
    { path: "/accounts", component: AccountsPage },
    { path: "/accounts/imports/new", component: ImportPage },
    { path: "/accounts/imports/:id", component: ImportPage },
  ],
  nav: [
    {
      label: "Connected accounts",
      href: "/accounts",
      icon: Cable,
      group: "workspace",
      section: "infrastructure",
      // After Discovered (25): the accounts are places of it.
      order: 27,
      permission: "accounts:read",
    },
  ],
  foundHeaders: [
    {
      id: "account",
      sourceKinds: ["account.*"],
      permission: "accounts:read",
      component: lazy(() => import("./account-card")),
    },
  ],
  foundItemActions: [
    {
      // Readers see the node an adopted server became; adopting needs `accounts:connect`.
      id: "adopt-server",
      kinds: ["cloud.server"],
      permission: "accounts:read",
      component: lazy(() => import("./adopt")),
    },
    {
      id: "import-project",
      kinds: ["app.project"],
      permission: "accounts:import",
      component: lazy(() => import("./import-action")),
    },
  ],
  // The palette offers connecting only to who may connect, and importing a project file only to who
  // may import.
  commands: () => [
    ...(can("accounts:connect")
      ? [{ label: "Connect an account", hint: "Connected accounts", href: "/accounts?connect=1" }]
      : []),
    ...(can("accounts:import")
      ? [
          {
            label: "Import a project file",
            hint: "Connected accounts",
            href: "/accounts/imports/new",
          },
        ]
      : []),
    { label: "Connected accounts", hint: "Infrastructure", href: "/accounts" },
  ],
});
