/* @refresh reload */
import "./app.css";

import plugins from "virtual:one-plugins";
import type { FrontendPlugin } from "@ever-one/plugin-sdk";
import { AppShell, withPageFallback } from "@ever-one/shell";
import { watchSystem } from "@ever-one/theme";
import { Route, Router } from "@solidjs/router";
import { For, type JSX } from "solid-js";
import { render } from "solid-js/web";
import { Home } from "./home";
import { NotFound } from "./not-found";

const enabled = plugins as FrontendPlugin[];
watchSystem();

/** Wraps the app in every plugin's root provider, outermost first. */
function Providers(props: { children: JSX.Element }): JSX.Element {
  return enabled
    .filter((p) => p.root)
    .reduceRight<JSX.Element>((children, p) => {
      const Root = p.root as (props: { children: JSX.Element }) => JSX.Element;
      return <Root>{children}</Root>;
    }, props.children);
}

function Shell(props: { children?: JSX.Element }) {
  return <AppShell plugins={enabled}>{props.children}</AppShell>;
}

// Plugins declare their pages with `lazy(() => import("./pages/…"))`, so each page is its own
// chunk; their definitions (nav, permissions, commands) stay in this bundle and the shell paints
// at once. `withPageFallback` shows the shared loading state while a page's chunk arrives.
const routes = enabled
  .flatMap((p) => p.routes ?? [])
  .map((r) => ({
    ...r,
    component: withPageFallback(r.component),
  }));
const publicRoutes = routes.filter((r) => r.public);
const shellRoutes = routes.filter((r) => !r.public);
const hasHome = shellRoutes.some((r) => r.path === "/");

const root = document.getElementById("root");
if (root) {
  render(
    () => (
      <Providers>
        <Router>
          <For each={publicRoutes}>{(r) => <Route path={r.path} component={r.component} />}</For>
          <Route path="/" component={Shell}>
            {hasHome ? null : <Route path="/" component={Home} />}
            <For each={shellRoutes}>{(r) => <Route path={r.path} component={r.component} />}</For>
            <Route path="*404" component={NotFound} />
          </Route>
        </Router>
      </Providers>
    ),
    root,
  );
}
