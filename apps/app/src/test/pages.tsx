// Every routed page, rendered the way the app renders it (inside the shell, or alone for the public
// ones) on the stubbed API (`./api-stub`): the page list and the renderer both page-level checks
// share (spec 007 decision 4), axe in `pages.a11y.test.tsx` and the keyboard-only check in
// `pages.keyboard.test.tsx`. Adding a page means adding its fixtures and one line to `PAGES`.
import "./api-stub";

import account from "@ever-one/plugin-account";
import accounts from "@ever-one/plugin-accounts";
import admin from "@ever-one/plugin-admin";
import apps from "@ever-one/plugin-apps";
import assistant from "@ever-one/plugin-assistant";
import auth from "@ever-one/plugin-auth";
import billing from "@ever-one/plugin-billing";
import builds from "@ever-one/plugin-builds";
import cli from "@ever-one/plugin-cli";
import compute from "@ever-one/plugin-compute";
import consolePlugin from "@ever-one/plugin-console";
import contact from "@ever-one/plugin-contact";
import deployFlow from "@ever-one/plugin-deploy-flow";
import deployments from "@ever-one/plugin-deployments";
import discovery from "@ever-one/plugin-discovery";
import domains from "@ever-one/plugin-domains";
import hello from "@ever-one/plugin-hello";
import integrations from "@ever-one/plugin-integrations";
import jobs from "@ever-one/plugin-jobs";
import logs from "@ever-one/plugin-logs";
import mcp from "@ever-one/plugin-mcp";
import notifications from "@ever-one/plugin-notifications";
import previews from "@ever-one/plugin-previews";
import programs from "@ever-one/plugin-programs";
import projects from "@ever-one/plugin-projects";
import resources from "@ever-one/plugin-resources";
import { type FrontendPlugin, type RouteDef, refreshSession } from "@ever-one/plugin-sdk";
import search from "@ever-one/plugin-search";
import secrets from "@ever-one/plugin-secrets";
import sources from "@ever-one/plugin-sources";
import sso from "@ever-one/plugin-sso-oidc";
import surfaces from "@ever-one/plugin-surfaces";
import teams from "@ever-one/plugin-teams";
import webhooks from "@ever-one/plugin-webhooks";
import { AppShell } from "@ever-one/shell";
import { createMemoryHistory, MemoryRouter, Route } from "@solidjs/router";
import { cleanup, render, waitFor } from "@solidjs/testing-library";
import type { JSX } from "solid-js";
import { expect } from "vitest";
import composition from "../../one.plugins.json";
import { Home } from "../home";
import { NotFound } from "../not-found";
import { stub } from "./api-stub";

export type Pages = { routes?: RouteDef[] };

/** Every frontend plugin, by package: what `virtual:one-plugins` imports from `one.plugins.json`. */
export const byPackage: Record<string, FrontendPlugin> = {
  "@ever-one/plugin-account": account,
  "@ever-one/plugin-accounts": accounts,
  "@ever-one/plugin-admin": admin,
  "@ever-one/plugin-apps": apps,
  "@ever-one/plugin-assistant": assistant,
  "@ever-one/plugin-auth": auth,
  "@ever-one/plugin-billing": billing,
  "@ever-one/plugin-builds": builds,
  "@ever-one/plugin-cli": cli,
  "@ever-one/plugin-compute": compute,
  "@ever-one/plugin-console": consolePlugin,
  "@ever-one/plugin-contact": contact,
  "@ever-one/plugin-deploy-flow": deployFlow,
  "@ever-one/plugin-deployments": deployments,
  "@ever-one/plugin-discovery": discovery,
  "@ever-one/plugin-domains": domains,
  "@ever-one/plugin-hello": hello,
  "@ever-one/plugin-integrations": integrations,
  "@ever-one/plugin-jobs": jobs,
  "@ever-one/plugin-logs": logs,
  "@ever-one/plugin-mcp": mcp,
  "@ever-one/plugin-notifications": notifications,
  "@ever-one/plugin-previews": previews,
  "@ever-one/plugin-programs": programs,
  "@ever-one/plugin-projects": projects,
  "@ever-one/plugin-resources": resources,
  "@ever-one/plugin-search": search,
  "@ever-one/plugin-secrets": secrets,
  "@ever-one/plugin-sources": sources,
  "@ever-one/plugin-sso-oidc": sso,
  "@ever-one/plugin-surfaces": surfaces,
  "@ever-one/plugin-teams": teams,
  "@ever-one/plugin-webhooks": webhooks,
};
/** The plugins `one.plugins.json` lists, by package. */
export const composed: string[] = composition.plugins;
/** The plugins the app builds with, in its order (the shell's navigation follows it). */
export const enabled = composition.plugins.flatMap((name) => byPackage[name] ?? []);
/**
 * The app's own pages, as `main.tsx` routes them (it renders on import, so it is not imported
 * here): the landing when no plugin claims `/`, and the 404.
 */
export const app: Pages = {
  routes: [
    { path: "/", component: Home },
    { path: "*404", component: NotFound },
  ],
};
/** One environment's resources for the canvas: an app that reads a database and mounts a volume. */
const CANVAS = ["web", "db", "uploads"].map((name, i) => ({
  id: `res_canvas_${name}`,
  project_id: "prj_1",
  environment_id: "env_prod",
  environment: "production",
  kind: ["app", "database", "volume"][i],
  name,
  spec:
    name === "web"
      ? {
          refs: { DATABASE_URL: "db.url" },
          processes: [{ name: "web", mounts: [{ volume: "uploads", path: "/srv/uploads" }] }],
        }
      : {},
  spec_version: 1,
  placement: null,
  status: { phase: "ready" },
  generation: 1,
  observed_generation: 1,
  converging: false,
  labels: {},
  prevent_destroy: false,
  created_at: "2026-11-01T00:00:00Z",
  updated_at: "2026-11-01T00:00:00Z",
}));

/** The routes that only redirect, so render nothing of their own. */
export const REDIRECTS = [
  "/dashboard",
  "/projects",
  "/sign-up",
  "/account",
  "/billing",
  "/org/compute",
  "/settings/compute/targets",
  "/team/secrets",
  "/webhooks",
];

export interface Visit {
  /** The URL visited, when it is not the route's path. */
  url?: string;
  /** Visit signed out (the session answers 401). */
  signedOut?: boolean;
  /** Fixtures that answer differently for this visit (a new `/v1/auth/me` re-reads the session). */
  fixtures?: Record<string, unknown>;
  /** Text the shell's header shows too. */
  header?: string;
  /** Links to server routes, by text, with their `href`: a click on one leaves the app. */
  leaves?: Record<string, string>;
}

/** One page to judge: a route, the URL and session it is visited with, and what it shows. */
export interface Page extends Visit {
  /** What the test is called. */
  name: string;
  /** The route, from its plugin (or the app). */
  route: RouteDef;
  /** Text inside `main` once the page's own data is in (not a spinner or an error). */
  shows: string;
}

/** `plugin`'s page at `path`, which shows `shows` once its data is in. */
function page(name: string, plugin: Pages, path: string, shows: string, visit: Visit = {}): Page {
  const route = plugin.routes?.find((r) => r.path === path);
  if (!route) throw new Error(`no route ${path}`);
  return { name, route, shows, ...visit };
}

const staff = { staff: true, scopes: ["admin:read"] };
/** One resource's page: its readable address, the tab as the last segment. */
const RESOURCE = "/projects/:projectId/env/:env/r/:name/:tab?";

/** Every page the checks judge: each route that renders a page, in each state worth judging. */
export const PAGES: Page[] = [
  // ── projects ──
  page("the projects landing", projects, "/", "careers"),
  page("the team overview", projects, "/overview", "Get started"),
  page("an app project's overview", projects, "/projects/:projectId", "Resources by environment", {
    url: "/projects/shop",
  }),
  page("a new project", projects, "/projects/new", "No repository is needed"),
  page("a new Ever Zero project", projects, "/projects/new", "Start from", {
    url: "/projects/new?kind=zero",
  }),
  page("a new project, importing", projects, "/projects/new", "Display name (optional)", {
    url: "/projects/new?tab=import",
  }),
  page("a project's overview", projects, "/projects/:projectId", "Data repository", {
    url: "/projects/acme-site",
  }),
  page("a project's activity", projects, "/projects/:projectId", "revalidate", {
    url: "/projects/acme-site?tab=activity",
  }),
  page("a project's settings", projects, "/projects/:projectId", "Render and deploy", {
    url: "/projects/acme-site?tab=settings",
  }),
  page("the Git and registry settings", projects, "/settings/registry", "Render kit"),

  // ── signing in, and pages anyone may reach ──
  page("sign-in, signed out", auth, "/sign-in", "GitHub", {
    signedOut: true,
    leaves: { "Continue with GitHub": "/v1/auth/oauth/github/start?redirect=%2F" },
  }),
  page("a sign-in link, signed out", auth, "/auth/verify", "Continue as", {
    url: "/auth/verify?token=tok_v",
    signedOut: true,
  }),
  page("contact", contact, "/contact", "Contact"),
  page("an MCP client's consent", mcp, "/oauth/consent", "claude.ai", {
    url: "/oauth/consent?client_id=mcc_1&redirect_uri=https%3A%2F%2Fclaude.ai%2Fcb&code_challenge=x",
  }),

  // ── the team ──
  page("team settings, general", teams, "/settings/team", "Team name"),
  page("team settings, members", teams, "/settings/team", "Sam Ortiz", {
    url: "/settings/team?tab=members",
  }),
  page("team settings, invitations", teams, "/settings/team", "sam@acme.test", {
    url: "/settings/team?tab=invitations",
  }),
  page("team settings, roles", teams, "/settings/team", "Deployer", {
    url: "/settings/team?tab=roles",
  }),
  page("team settings, security", teams, "/settings/team", "Any method", {
    url: "/settings/team?tab=security",
  }),
  page(
    "team settings, security, with the team's own identity provider",
    teams,
    "/settings/team",
    "This team requires its own identity provider",
    {
      url: "/settings/team?tab=security",
      fixtures: { "/v1/teams/current": { ...stub.team, sso_provider: "sso:ssc_1" } },
    },
  ),
  page("team settings, access", teams, "/settings/team", "Who can do what, where", {
    url: "/settings/team?tab=access",
  }),
  page("team settings, groups", teams, "/settings/team", "Ships production", {
    url: "/settings/team?tab=groups",
  }),
  page("team settings, service accounts", teams, "/settings/team", "Live tokens", {
    url: "/settings/team?tab=service-accounts",
  }),
  page("team settings, audit log", teams, "/settings/team", "team.renamed", {
    url: "/settings/team?tab=audit",
  }),
  page("a new team", teams, "/teams/new", "Create a team"),
  page("an invitation", teams, "/invite/:token", "Accept and join", { url: "/invite/tok_1" }),
  page("an invitation, signed out", teams, "/invite/:token", "Sign in to accept", {
    url: "/invite/tok_1",
    signedOut: true,
  }),
  page("billing", billing, "/settings/billing", "Usage this period"),

  // ── single sign-on (spec 011) ──
  page("single sign-on", sso, "/settings/sso", "https://login.acme.test", {
    leaves: {
      "Test and connect my account":
        "/v1/sso-oidc/start?config=ssc_1&redirect=%2Fsettings%2Fsso&link=1",
    },
  }),
  page(
    "single sign-on, a pending domain past its 72 hours",
    sso,
    "/settings/sso",
    "It is no longer checked automatically",
    {
      fixtures: {
        "/v1/sso-oidc/teams/current": {
          ...stub.ssoTeam,
          domains: stub.ssoTeam.domains.map((d) =>
            d.status === "pending" ? { ...d, created_at: "2026-10-01T09:00:00Z" } : d,
          ),
        },
      },
    },
  ),
  // A session from Acme's IdP cannot run a link flow: it is asked to use the full account.
  page(
    "single sign-on, in a session for this team only",
    sso,
    "/settings/sso",
    "Test and connect needs your full sign-in",
    {
      fixtures: {
        "/v1/auth/me": {
          ...stub.me,
          session: { method: "sso:ssc_1", scope_workspace_id: "ws_1" },
        },
        "/v1/sso-oidc/required?team=current": { ...stub.ssoRequirement, satisfied: true },
      },
    },
  ),
  page("single sign-on, before a provider is set up", sso, "/settings/sso", "Save draft", {
    fixtures: {
      "/v1/sso-oidc/teams/current": {
        ...stub.ssoTeam,
        config: null,
        redirect_uri: null,
        domains: [],
        linked: 0,
      },
    },
  }),
  page("single sign-on, required", sso, "/settings/sso", "1 member has not connected yet", {
    fixtures: {
      "/v1/sso-oidc/teams/current": { ...stub.ssoTeam, enforced: true, required: "sso:ssc_1" },
      "/v1/sso-oidc/required?team=current": { ...stub.ssoRequirement, satisfied: true },
    },
  }),
  page("signing in with SSO, signed out", sso, "/sign-in/sso", "Continue with SSO", {
    signedOut: true,
  }),
  page(
    "signing in with SSO after a refusal",
    sso,
    "/sign-in/sso",
    "Sign in your usual way, then connect",
    {
      url: "/sign-in/sso?error=address-owned&connect=01JABCDEFGHJKMNPQRSTVWXYZ0",
      signedOut: true,
    },
  ),
  // Text in the URL is never shown: an unknown code reads as the one generic message.
  page(
    "signing in with SSO after an unknown error",
    sso,
    "/sign-in/sso",
    "Single sign-on did not complete. Please try again.",
    {
      url: "/sign-in/sso?error=Call%20%2B1%20555%200100%20to%20unlock",
      signedOut: true,
    },
  ),
  page("connecting single sign-on", sso, "/sso/connect", "Continue to your identity provider", {
    url: "/sso/connect?config=ssc_1",
    leaves: { "Continue to your identity provider": "/v1/sso-oidc/start?config=ssc_1&link=1" },
  }),
  // The shell's gate: a page's request answers `sso-required`, and the page gives way to it.
  // The server's URLs name no redirect: the gate adds the page, so the person comes back to it.
  page("the sso-required gate", webhooks, "/settings/webhooks", "Acme requires Acme SSO", {
    leaves: {
      "Continue with Acme SSO":
        "/v1/sso-oidc/start?config=ssc_1&link=1&redirect=%2Fsettings%2Fwebhooks",
    },
    fixtures: {
      "/v1/webhooks": new stub.Answer(403, {
        type: "urn:ever-one:sso-required",
        title: "Single sign-on required",
        status: 403,
        detail: "sso:ssc_1",
      }),
      "/v1/sso-oidc/required?team=current": stub.ssoRequirement,
    },
  }),
  // A session from Acme's IdP reaches Acme only, and the header says so.
  page(
    "a session from the team's identity provider",
    webhooks,
    "/settings/webhooks",
    "https://hooks.acme.test/ever",
    {
      header: "Signed in with Acme SSO: Acme only",
      fixtures: {
        "/v1/auth/me": {
          ...stub.me,
          session: { method: "sso:ssc_1", scope_workspace_id: "ws_1" },
        },
        "/v1/sso-oidc/required?team=current": { ...stub.ssoRequirement, satisfied: true },
      },
    },
  ),
  page("webhooks", webhooks, "/settings/webhooks", "https://hooks.acme.test/ever"),
  page("the team's notification channels", notifications, "/settings/notifications", "#shop-ops"),
  page(
    "the team's notification rules",
    notifications,
    "/settings/notifications",
    "Production alerts",
    {
      url: "/settings/notifications?tab=rules",
    },
  ),
  page("the team's delivery log", notifications, "/settings/notifications", "web CPU is firing", {
    url: "/settings/notifications?tab=log",
  }),
  page("the team's secrets", secrets, "/secrets", "DATABASE_URL"),
  page("the workspace's shared variables", secrets, "/secrets/variables", "SENTRY_DSN"),
  page("the team's secret managers", secrets, "/secrets/managers", "bao-prod"),
  page("the team's compute", compute, "/settings/compute", "1 server, 1 online"),
  page("the team's targets", compute, "/infrastructure/targets", "Version 2 is in force"),
  page("the team's servers", compute, "/infrastructure/servers", "box-1"),
  page("a server", compute, "/infrastructure/servers/:serverId", "Debian GNU/Linux 12 (bookworm)", {
    url: "/infrastructure/servers/srv_1",
  }),
  // Spec 025: the node agent's sections (identity, host health, labels, link history).
  page("a server's agent", compute, "/infrastructure/servers/:serverId", "agent 0.4.0", {
    url: "/infrastructure/servers/srv_1",
  }),
  page(
    "a server that is not there",
    compute,
    "/infrastructure/servers/:serverId",
    "Server not found",
    {
      url: "/infrastructure/servers/srv_gone",
    },
  ),
  page("the team's cloud providers", compute, "/infrastructure/clouds", "DigitalOcean"),
  page("the apps catalogue", apps, "/apps", "Acme Shop"),
  page("the apps catalogue, one category", apps, "/apps", "Stats", {
    url: "/apps?category=analytics",
  }),
  page("an empty apps catalogue", apps, "/apps", "No apps in the catalogue yet", {
    fixtures: { "/v1/apps": [] },
  }),
  page("found on the first place", discovery, "/discovery", "Listens on every address"),
  page(
    "found on one place, adopted",
    discovery,
    "/discovery/:kind/:id",
    "Stack, with 1 container",
    {
      url: "/discovery/fixture/demo-server?tab=adopted",
    },
  ),
  page("found on one place, its map", discovery, "/discovery/:kind/:id", "With shop-app-1", {
    url: "/discovery/fixture/demo-server?tab=map",
  }),
  page("found on one place, its scans", discovery, "/discovery/:kind/:id", "The first look", {
    url: "/discovery/fixture/demo-server?tab=history",
  }),
  // Connected accounts (spec 081): the list, a new import, an import's plan.
  page("the connected accounts", accounts, "/accounts", "Acme prod"),
  page("no connected account yet", accounts, "/accounts", "changes nothing there", {
    fixtures: { "/v1/accounts": { accounts: [], next: null } },
  }),
  page("a new import", accounts, "/accounts/imports/new", "Plan the import"),
  page("an import's plan", accounts, "/accounts/imports/:id", "What One will create", {
    url: "/accounts/imports/aim_1",
  }),
  page("the team's deployments", deployments, "/deployments", "acme-site"),
  page("approvals waiting", deployments, "/approvals", "resource:res_web"),
  page(
    "an environment's approval rule",
    deployments,
    "/approvals/rules/:environment",
    "Who approves",
    { url: "/approvals/rules/env_01JC0000000000000000000001" },
  ),
  page(
    "an environment without an approval rule",
    deployments,
    "/approvals/rules/:environment",
    "This environment has no rule",
    { url: "/approvals/rules/env_none" },
  ),
  page("the team's domains", domains, "/domains", "www.acme.test"),
  page("the team's DNS zones and certificates", domains, "/domains", "Issued by Ever One"),
  // A gated app's sign-in: a visitor One lets through leaves for the app's host at once, so the
  // states that stay on the page are a refusal and an incomplete link.
  page("an app's sign-in, refused", domains, "/gate", "not a member of the team", {
    url: "/gate?host=app.acme.test&return=%2Forders",
  }),
  page("an app's sign-in, from an incomplete link", domains, "/gate", "Open the app again", {
    url: "/gate",
  }),
  page("the team's builds", builds, "/builds", "1m 30s"),
  page(
    "an image build",
    builds,
    "/builds/:buildId",
    "registry.ever.test/acme/web@sha256:0a1b2c3d4e5f",
    {
      url: "/builds/bld_1",
    },
  ),
  page("a running image build", builds, "/builds/:buildId", "The images show here once", {
    url: "/builds/bld_2",
  }),
  page("image registries", builds, "/settings/image-registries", "acme on GHCR"),
  // Deploy from a Git repository (spec 083): the first screen, alone and into a project.
  page("deploy from a Git repository", deployFlow, "/deploy/git", "Repository address or name"),
  page(
    "deploy from a Git repository into a project",
    deployFlow,
    "/projects/:p/deploy/git",
    "Into the project shop",
    { url: "/projects/shop/deploy/git" },
  ),
  // A deploy flow's follow page (spec 083), in the states worth judging.
  page("a deploy flow, deploying", deployFlow, "/deploy/flows/:id", "Deploying", {
    url: "/deploy/flows/dfl_running",
  }),
  page("a deploy flow, deployed", deployFlow, "/deploy/flows/:id", "https://shop.example.com", {
    url: "/deploy/flows/dfl_deployed",
  }),
  page(
    "a deploy flow that deployed nothing",
    deployFlow,
    "/deploy/flows/:id",
    "Created, nothing deployed",
    { url: "/deploy/flows/dfl_nothing" },
  ),
  page(
    "a deploy flow, its deploy failed",
    deployFlow,
    "/deploy/flows/:id",
    "DATABASE_URL is not set",
    {
      url: "/deploy/flows/dfl_failed",
    },
  ),
  page(
    "a deploy flow the session may not read",
    deployFlow,
    "/deploy/flows/:id",
    "You can't follow this flow",
    {
      url: "/deploy/flows/dfl_hidden",
    },
  ),
  page("the team's logs", logs, "/logs", "GET /pricing 200"),
  page("the team's logs, degraded only", logs, "/logs", "The plan failed validation.", {
    url: "/logs?degraded=true",
  }),

  // ── a project ──
  page(
    "a project's integrations",
    integrations,
    "/projects/:projectId/integrations",
    "query-postgres",
    { url: "/projects/careers/integrations" },
  ),
  page("a project's secrets", secrets, "/projects/:projectId/secrets", "DATABASE_URL", {
    url: "/projects/acme-site/secrets",
  }),
  page("a project's variables", secrets, "/projects/:projectId/variables", "STRIPE_KEY", {
    url: "/projects/acme-site/variables",
  }),
  page("a project's compute", compute, "/projects/:projectId/compute", "Runs on", {
    url: "/projects/acme-site/compute",
  }),
  page(
    "a project's deployments",
    deployments,
    "/projects/:projectId/deployments",
    "Currently serving",
    { url: "/projects/acme-site/deployments" },
  ),
  // A project's previews, one ready and one waiting for approval, and their settings (spec 033).
  page("a project's previews", previews, "/projects/:projectId/previews", "PR #42", {
    url: "/projects/acme-site/previews",
  }),
  page("a preview", previews, "/projects/:projectId/previews/:previewId", "What it copies", {
    url: "/projects/acme-site/previews/prv_1",
  }),
  page(
    "a preview waiting for approval",
    previews,
    "/projects/:projectId/previews/:previewId",
    "Waiting for a member's approval",
    { url: "/projects/acme-site/previews/prv_2" },
  ),
  page(
    "a project's preview settings",
    previews,
    "/projects/:projectId/previews/settings",
    "Previews at once",
    { url: "/projects/acme-site/previews/settings" },
  ),
  page(
    "a deployment",
    deployments,
    "/projects/:projectId/deployments/:deploymentId",
    "Deploy of a1b2c3d",
    { url: "/projects/acme-site/deployments/dpl_1" },
  ),
  // A resource's pipeline waiting for a person's yes, and what it would change (spec 031).
  page(
    "a deployment waiting for approval",
    deployments,
    "/projects/:projectId/deployments/:deploymentId",
    "Waiting for approval",
    { url: "/projects/acme-site/deployments/dpl_02" },
  ),
  page(
    "what a deployment changes",
    deployments,
    "/projects/:projectId/deployments/:deploymentId",
    "FEATURE_CHECKOUT",
    { url: "/projects/acme-site/deployments/dpl_02" },
  ),
  page(
    "a project's deploy hooks",
    deployments,
    "/projects/:projectId/deploy-hooks",
    "GitHub Actions",
    {
      url: "/projects/acme-site/deploy-hooks",
    },
  ),
  page(
    "a project without deploy hooks",
    deployments,
    "/projects/:projectId/deploy-hooks",
    "No deploy hooks",
    {
      url: "/projects/acme-site/deploy-hooks",
      fixtures: { "/v1/deployments/deploy-hooks?project=acme-site": [] },
    },
  ),
  page("a project's canvas", resources, "/projects/:projectId/canvas", "Apps and sites", {
    url: "/projects/acme-site/canvas?env=production",
    fixtures: { "/v1/resources?project=acme-site&environment=production": CANVAS },
  }),
  page(
    "a project's canvas, empty",
    resources,
    "/projects/:projectId/canvas",
    "Nothing in production yet",
    {
      url: "/projects/acme-site/canvas?env=production",
      fixtures: { "/v1/resources?project=acme-site&environment=production": [] },
    },
  ),
  page("a project's environments", resources, "/projects/:projectId/environments", "staging", {
    url: "/projects/acme-site/environments",
  }),
  page("a project's resources", resources, "/projects/:projectId/resources", "res_01JC", {
    url: "/projects/acme-site/resources",
  }),
  page("a resource", resources, RESOURCE, "Nothing is wrong with it", {
    url: "/projects/acme-site/env/production/r/web",
  }),
  page("a resource's spec", resources, RESOURCE, "ghcr.io/acme/shop:1.4", {
    url: "/projects/acme-site/env/production/r/web/spec",
  }),
  page("a resource's networking", resources, RESOURCE, "one-web-acme-site.ever.app", {
    url: "/projects/acme-site/env/production/r/web/networking",
  }),
  page("a resource's releases", resources, RESOURCE, "first deploy", {
    url: "/projects/acme-site/env/production/r/web/releases",
  }),
  page("a resource with no release yet", resources, RESOURCE, "No releases yet", {
    url: "/projects/acme-site/env/production/r/web/releases",
    fixtures: { "/v1/resources/res_01JC0000000000000000000001/releases": [] },
  }),
  page("a resource's deployments", resources, RESOURCE, "rel_…00000002", {
    url: "/projects/acme-site/env/production/r/web/deployments",
  }),
  page("a resource not deployed yet", resources, RESOURCE, "Not deployed yet", {
    url: "/projects/acme-site/env/production/r/web/deployments",
    fixtures: {
      "/v1/deployments/resources/res_01JC0000000000000000000001?limit=50": {
        items: [],
        nextCursor: null,
      },
    },
  }),
  page("a resource's operations", resources, RESOURCE, "No operation has run yet", {
    url: "/projects/acme-site/env/production/r/web/operations",
  }),
  page("a resource's settings", resources, RESOURCE, "Danger zone", {
    url: "/projects/acme-site/env/production/r/web/settings",
  }),
  page("a resource's source", resources, RESOURCE, "acme/shop", {
    url: "/projects/acme-site/env/production/r/web/source",
  }),
  page("a resource's build", resources, RESOURCE, "Deploy 4f2a9c1", {
    url: "/projects/acme-site/env/production/r/web/build",
  }),
  page("a resource's jobs", resources, RESOURCE, "Run a command", {
    url: "/projects/acme-site/env/production/r/web/jobs",
  }),
  page("a resource without a Git source", resources, RESOURCE, "Where the code comes from", {
    url: "/projects/acme-site/env/production/r/web/source",
    fixtures: {
      "/v1/sources/resources/res_01JC0000000000000000000001": new stub.Answer(404, {
        type: "urn:ever-one:not-found",
        title: "Not found",
        status: 404,
        detail: "no source",
      }),
    },
  }),
  page("Git connections", sources, "/settings/git", "acme on GitHub"),
  page("Git connections, none yet", sources, "/settings/git", "No Git host connected", {
    fixtures: { "/v1/sources/connections": [] },
  }),
  // An adopted thing (spec 080): the discovery plugin's tab on its resource page.
  page("an adopted thing's page", resources, RESOURCE, "Where it runs", {
    url: "/projects/acme-site/env/production/r/shop/in-place",
    fixtures: stub.adoptedPage,
  }),
  page(
    "Git connections: keys, applications and Apps",
    sources,
    "/settings/git",
    "Accept host key",
    {
      fixtures: {
        "/v1/sources/connections": [
          {
            id: "con_01JC0000000000000000000002",
            host: "git",
            kind: "ssh_key",
            label: "git.internal",
            external_ref: null,
            login: null,
            base_url: "ssh://git@git.internal:2222",
            internal_url: null,
            host_key_fingerprint: "SHA256:T9FYDEHELhVkulEKKwge5aVhVTbqCW0MIRwAfpARs/E",
            public_key:
              "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIVIC02vnjFyL+I4RHfvIGNtOgJMe769VTF1VR4EB3ZB",
            status: "host_key_changed",
            created_by: "acc_1",
            created_at: "2026-11-13T09:00:00Z",
          },
          {
            id: "con_01JC0000000000000000000003",
            host: "gitea",
            kind: "oauth_app",
            label: "OAuth application on git.acme.dev",
            external_ref: null,
            login: null,
            base_url: "https://git.acme.dev",
            internal_url: null,
            host_key_fingerprint: null,
            status: "needs_reconnect",
            created_by: "acc_1",
            created_at: "2026-11-14T09:00:00Z",
          },
          {
            id: "con_01JC0000000000000000000004",
            host: "github",
            kind: "installation",
            label: "acme (installation 42)",
            external_ref: "happ_01JC0000000000000000000001:42",
            login: null,
            base_url: null,
            internal_url: null,
            host_key_fingerprint: null,
            app_id: "happ_01JC0000000000000000000001",
            status: "ok",
            created_by: "acc_1",
            created_at: "2026-11-14T10:00:00Z",
          },
        ],
        "/v1/sources/connections/con_01JC0000000000000000000004/repos": [],
      },
    },
  ),
  page("a resource that is not there", resources, RESOURCE, "Resource not found", {
    url: "/projects/acme-site/env/production/r/gone",
  }),
  page("a permalink to no resource", resources, "/r/:resourceId/:tab?", "Resource not found", {
    url: "/r/res_missing",
  }),
  page("a project's domains", domains, "/projects/:projectId/domains", "www.acme.test", {
    url: "/projects/acme-site/domains",
  }),
  page("a project's builds", builds, "/projects/:projectId/builds", "1m 30s", {
    url: "/projects/acme-site/builds",
  }),
  page("a project's logs", logs, "/projects/:projectId/logs", "GET /pricing 200", {
    url: "/projects/acme-site/logs",
  }),
  page("a project's surfaces", surfaces, "/projects/:projectId/surfaces", "live output", {
    url: "/projects/acme-site/surfaces",
  }),
  page("the console index", consolePlugin, "/console", "Open console"),
  // Ended sessions only, so no terminal opens a socket.
  page("a project's console", consolePlugin, "/console/:projectId", "Recent sessions", {
    url: "/console/acme-site",
  }),

  // ── the person ──
  page("notifications", notifications, "/notifications", "Deploy finished"),
  page("your notification settings", notifications, "/notifications/settings", "Firefox on Linux"),
  page("search", search, "/search", "acme/site", { url: "/search?q=acme" }),
  page("a CLI device login", cli, "/device", "The CLI asks to", {
    url: "/device?code=ABCD-EFGH",
  }),
  // Spec 009: GitHub access the approver's role lacks is shown unticked, disabled, with why.
  page("a CLI device login asking for GitHub access", cli, "/device", "Act on GitHub as you", {
    url: "/device?code=ABCD-EFGH",
    fixtures: {
      "/v1/cli/device?code=ABCD-EFGH": {
        user_code: "ABCD-EFGH",
        scopes: ["github:token", "project:read"],
        permissions: ["ever-auth:use", "projects:read"],
        scope_permissions: {
          "github:token": ["ever-auth:use"],
          "project:read": ["projects:read"],
        },
        status: "pending",
        expires_at: new Date(Date.now() + 86_400_000).toISOString(),
      },
    },
  }),
  page("account settings, profile", account, "/settings/account", "How teammates see you."),
  page("account settings, second factors", account, "/settings/account", "Work laptop", {
    url: "/settings/account?tab=security",
  }),
  page("account settings, sessions", account, "/settings/account", "Acme SSO, Acme only", {
    url: "/settings/account?tab=sessions",
  }),
  page("account settings, sign-in methods", account, "/settings/account", "dana-gh", {
    url: "/settings/account?tab=sign-in",
    leaves: {
      "Connect Google":
        "/v1/auth/oauth/google/start?link=1&redirect=%2Fsettings%2Faccount%3Ftab%3Dsign-in",
    },
  }),
  page("account settings, single sign-on", account, "/settings/account", "Acme · connected", {
    url: "/settings/account?tab=sign-in",
  }),
  page("account settings, API keys", account, "/settings/account", "abcd1234", {
    url: "/settings/account?tab=api-keys",
  }),
  page("account settings, danger zone", account, "/settings/account", "Delete my account", {
    url: "/settings/account?tab=danger",
  }),

  // ── staff ──
  page("the staff tools, accounts", admin, "/admin", "dana@acme.test"),
  ...(
    [
      ["workspaces", "owner@acme.test"],
      ["audit", "project.created"],
      ["staff", "staff@acme.test"],
      ["flags", "beta-banner"],
      ["leads", "Jo Park"],
      ["analytics", "page_view"],
    ] as const
  ).map(([tab, shows]) =>
    page(`the staff tools, ${tab}`, admin, "/admin", shows, { url: `/admin?tab=${tab}` }),
  ),
  page("the staff tools, enrolling", admin, "/admin", "Setup was started but not finished", {
    fixtures: { "/v1/admin/me": { ...staff, totp: "pending", elevated_until: null } },
  }),
  page("the staff tools, confirming who you are", admin, "/admin", "6-digit code", {
    fixtures: { "/v1/admin/me": { ...staff, totp: "enabled", elevated_until: null } },
  }),
  page("the staff tools, not staff", admin, "/admin", "Page not found", {
    fixtures: { "/v1/admin/me": { staff: false } },
  }),

  // ── durable programs (spec 023) ──
  page("the jobs", jobs, "/jobs", "nightly"),
  page("the jobs, filtered to nothing", jobs, "/jobs", "No suspended jobs", {
    url: "/jobs?state=suspended",
  }),
  page("a job", jobs, "/jobs", "Next occurrences", { url: "/jobs?job=job_nightly" }),
  page("operations", programs, "/operations", "hello.wave"),
  page("operations, filtered to nothing", programs, "/operations", "No operations match", {
    url: "/operations?status=failed",
  }),
  page("an operation", programs, "/operations/:programId", "wave back to ada", {
    url: "/operations/prg_01",
  }),

  // ── the reference plugin and the app's own pages ──
  page("hello", hello, "/hello", "Ada"),
  page("the landing without the projects plugin", app, "/", "Nothing here yet"),
  page("not found", app, "*404", "Page not found", { url: "/nowhere" }),
];

/** The page in `PAGES` called `name`. */
export function named(name: string): Page {
  const found = PAGES.find((p) => p.name === name);
  if (!found) throw new Error(`no page called "${name}"`);
  return found;
}

function Shell(props: { children?: JSX.Element }) {
  return <AppShell plugins={enabled}>{props.children}</AppShell>;
}

/** Lets the remaining resources answer once the page is up. */
async function settle() {
  for (let i = 0; i < 10; i++) await new Promise((r) => setTimeout(r, 10));
}

async function signedIn(yes: boolean) {
  stub.signedOut = !yes;
  await refreshSession();
}

/**
 * Renders `page` the way the app does and waits for it. A shell route renders inside the shell,
 * with every enabled plugin's navigation, header actions and assistant around it; a public route
 * (sign-in, invitations) renders alone.
 */
async function show(page: Page): Promise<HTMLElement> {
  const history = createMemoryHistory();
  history.set({ value: page.url ?? page.route.path });
  const { container } = render(() => (
    <MemoryRouter history={history}>
      {page.route.public ? (
        <Route path={page.route.path} component={page.route.component} />
      ) : (
        <Route path="/" component={Shell}>
          <Route path={page.route.path} component={page.route.component} />
        </Route>
      )}
    </MemoryRouter>
  ));
  // The page itself rendered its data (not a spinner or an error), and so did the shell: the
  // consent banner (its own chunk) and the assistant's conversations. Lazy chunks load at the
  // runner's pace, so this waits for them rather than for a fixed time.
  await waitFor(
    () => {
      expect(container.querySelector("main")?.textContent).toContain(page.shows);
      if (page.header)
        expect(container.querySelector("header")?.textContent).toContain(page.header);
      if (page.route.public) return;
      expect(container.querySelector("#one-consent-title")).not.toBeNull();
      expect(container.querySelector("aside")?.textContent).toContain("Rename the site");
    },
    { timeout: 15_000 },
  );
  await settle();
  return container;
}

/**
 * Visits `page`: swaps in its fixtures and session, renders it (see `show`), hands the container
 * to `judge`, and puts the fixtures and the session back however `judge` ends.
 */
export async function visit(
  page: Page,
  judge: (container: HTMLElement) => Promise<void> | void,
): Promise<void> {
  const saved = Object.keys(page.fixtures ?? {}).map((key) => [key, stub.fixtures[key]] as const);
  Object.assign(stub.fixtures, page.fixtures);
  const session = page.fixtures?.["/v1/auth/me"] !== undefined;
  if (page.signedOut) await signedIn(false);
  else if (session) await refreshSession();
  try {
    await judge(await show(page));
  } finally {
    for (const [key, value] of saved) stub.fixtures[key] = value;
    if (page.signedOut) await signedIn(true);
    else if (session) await refreshSession();
  }
}

/**
 * After each page: unmount it, and check that every request had its fixture, so no part of a page
 * was judged in an error state.
 */
export function leavePage() {
  cleanup();
  expect(stub.unmatched.splice(0)).toEqual([]);
}
