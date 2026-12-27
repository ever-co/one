---
title: "Integrations"
description: "Activate and configure a project's plugins, and browse the catalog of available ones."
sidebar_position: 8
---

The per-project **Integrations** page in Ever One™ manages the plugins a project runs. It lists the plugins already active for the project, lets you configure or deactivate them, and lets you browse the catalog of plugins you can add.

:::note[Plugins are a registry fact]

Activating or deactivating a plugin writes its **selection layer** in your project's own `ever.yml` — `providers:` (per seam), or a scalar layer key (`runtime:`/`channel:`/`materialize:`/`layout:`/`compliance:`), or `extensions:` — as a reviewable commit. Only *configuring options* writes under `plugins.<name>.options`; a deactivation never touches the `plugins:` block. The dashboard reads and writes that file — it never holds a parallel copy of your plugin configuration.

:::

## What you can do

1. **See active plugins** — the list is the framework's own resolved view of your plugins (`describeProjectPlugins` over the data repo), showing each plugin's winning/degraded state. Ever One surfaces that view verbatim — it never re-derives enabled/winning/degraded from the raw `plugins:` array.
2. **Configure** — edit a plugin's declarative options; the change is committed to `plugins.<name>.options` in `ever.yml`.
3. **Browse the catalog** — the *available* plugins come from the shared catalog. Adding one wires it into `ever.yml` (the same effect `0 add <name>` has locally).
4. **Deactivate** — remove a plugin from the project; its selection-layer entry is un-wired from `ever.yml`.
5. **Bind secrets** — each plugin's required secret **names** (from its manifest `needs.secrets`) show a bound/unbound state with a handoff link to the [Secrets](/platform/secrets) page. Config options accept env-name references only; secret-looking values are rejected.
6. **Set team defaults** — the Workspace defaults editor (org-admin-gated) sets the org default render kit and deploy target. A per-project selection overrides the org default at boot.

The rendered plugin list and switcher are the framework's own view — the platform consumes it through the same IR that `0 ui` renders and adds only the server actions the controls invoke. When the framework UI endpoint is provisioned, the page also embeds the framework's own rendered **Plugins** view (the identical IR `0 ui` shows) alongside the native catalog and list. When that endpoint isn't provisioned for a deployment, the page degrades to a distinct non-blank state (the native catalog + list still work) rather than a blank surface.

## In an Ever Zero repo, with the `0` CLI

Plugin configuration lives in your project's data repo, so the Ever Zero CLI, `0` ([which is which](/#two-command-lines)), does the same over the same Git data:

```bash
0 add ui                 # install + wire the optional dashboard plugin into ever.yml
0 add mcp                # install + wire the MCP plugin
0 config --set <key>=<value>   # configure a plugin option (a reviewable ever.yml diff)
0 providers list         # list the seams the kernel already resolved (incl. plugins)
0 ui                     # render this exact Plugins view locally
```

Cancelling the hosted platform leaves every plugin activation and its configuration in your `ever.yml` intact and usable — the dashboard is a convenience, never a requirement.
