import {
  activeNavItem,
  asOf,
  type FrontendPlugin,
  installPlugins,
  liveStatus,
  me,
  type NavScope,
  navFor,
  navTree,
  projectKindOf,
  scopedWorkspace,
  signOut,
  switchWorkspace,
  useFlag,
} from "@ever-one/plugin-sdk";
import { toggle as toggleTheme } from "@ever-one/theme";
import { Avatar, cn, DropdownMenu, Kbd, Logo, Toaster } from "@ever-one/ui";
import { A, useLocation, useNavigate } from "@solidjs/router";
import ChevronsUpDown from "lucide-solid/icons/chevrons-up-down";
import Menu from "lucide-solid/icons/menu";
import Moon from "lucide-solid/icons/moon";
import PanelLeftClose from "lucide-solid/icons/panel-left-close";
import PanelLeftOpen from "lucide-solid/icons/panel-left-open";
import Search from "lucide-solid/icons/search";
import Sun from "lucide-solid/icons/sun";
import {
  createEffect,
  createMemo,
  createSignal,
  For,
  type JSX,
  onCleanup,
  onMount,
  Show,
} from "solid-js";
import { Dynamic } from "solid-js/web";
import { BottomBar } from "./bottom-bar";
import { Breadcrumb } from "./breadcrumb";
import { createChunk } from "./chunk";
import { CommandPalette } from "./command-palette";
import { consented, openConsent, PREFERENCE_KEYS } from "./consent";
import { NavBlock } from "./nav";
import { Privacy } from "./privacy";
import { SecondFactorGate } from "./second-factor-gate";
import { ScopedChip, SsoGate } from "./sso-gate";

const [COLLAPSE_KEY, ASSISTANT_KEY] = PREFERENCE_KEYS;
/** The feature flag that shows the beta banner above every page. */
const BETA_FLAG = "show-beta-feature";

function readFlag(key: string, fallback: boolean): boolean {
  try {
    const v = localStorage.getItem(key);
    return v === null ? fallback : v === "1";
  } catch {
    return fallback;
  }
}

/** Remembers a layout choice, only with consent to preferences. */
function writeFlag(key: string, value: boolean): void {
  if (!consented("preferences")) return;
  try {
    localStorage.setItem(key, value ? "1" : "0");
  } catch {
    // ignore
  }
}

/** The selected project, derived from the URL alone (rule R130: no client state). */
export function projectFromPath(path: string): string | null {
  const match = path.match(/^\/(?:projects|console|p)\/([^/]+)/);
  const id = match?.[1];
  return id && id !== "new" ? decodeURIComponent(id) : null;
}

function WorkspaceSwitcher(props: { collapsed: boolean }) {
  const current = () => me()?.workspace;
  return (
    <Show
      when={!props.collapsed && current()}
      fallback={
        <A href="/" class="flex items-center" aria-label="Ever One home">
          <Logo compact />
        </A>
      }
    >
      {/* A session from a team's identity provider reaches that team only (spec 011 I4): no
          switching, and no new team. */}
      <Show
        when={!scopedWorkspace()}
        fallback={
          <A
            href="/"
            class="flex w-full min-w-0 items-center gap-2 rounded-md px-1 py-1 text-left hover:bg-surface-secondary"
          >
            <Logo compact />
            <span class="min-w-0 flex-1">
              <span class="block truncate text-sm font-medium">{current()?.name}</span>
              <span class="block truncate text-[11px] text-subtle-foreground">This team only</span>
            </span>
          </A>
        }
      >
        <DropdownMenu
          placement="bottom-start"
          label="Switch team"
          triggerClass="flex w-full min-w-0 items-center gap-2 rounded-md px-1 py-1 text-left hover:bg-surface-secondary"
          trigger={
            <>
              <Logo compact />
              <span class="min-w-0 flex-1">
                <span class="block truncate text-sm font-medium">{current()?.name}</span>
                <span class="block truncate text-[11px] text-subtle-foreground">
                  {current()?.personal ? "Personal" : current()?.role}
                </span>
              </span>
              <ChevronsUpDown class="h-4 w-4 text-subtle-foreground" />
            </>
          }
          items={[
            ...(me()?.workspaces ?? []).map((w) => ({
              label: w.name,
              onSelect: () => void switchWorkspace(w.id),
            })),
            { label: "Create team…", href: "/teams/new", separatorBefore: true },
          ]}
        />
      </Show>
    </Show>
  );
}

function UserFooter(props: { collapsed: boolean; plugins: FrontendPlugin[] }) {
  // Account settings refuse a session from a team's identity provider; don't offer them.
  const items = createMemo(() =>
    scopedWorkspace()
      ? []
      : props.plugins
          .flatMap((p) => p.accountMenu ?? [])
          .sort((a, b) => (a.order ?? 100) - (b.order ?? 100)),
  );
  return (
    <Show when={me()}>
      {(current) => (
        <DropdownMenu
          placement="top-start"
          label="Account"
          triggerClass={cn(
            "flex w-full items-center gap-3 rounded-md p-2 text-left hover:bg-surface-secondary",
            props.collapsed && "justify-center p-1",
          )}
          trigger={
            <>
              <Avatar
                name={current().account.name || current().account.email}
                src={current().account.avatar_url}
              />
              <Show when={!props.collapsed}>
                <span class="min-w-0 flex-1">
                  <span class="block truncate text-sm font-medium">
                    {current().account.name || current().account.email}
                  </span>
                  <span class="block truncate text-xs text-muted-foreground">
                    {current().account.email}
                  </span>
                </span>
              </Show>
            </>
          }
          items={[
            ...items().map((i) => ({ label: i.label, href: i.href })),
            { label: "Privacy choices", onSelect: openConsent },
            {
              label: "Sign out",
              danger: true,
              separatorBefore: true,
              onSelect: () => void signOut(),
            },
          ]}
        />
      )}
    </Show>
  );
}

function LiveIndicator() {
  const label = () => {
    const status = liveStatus();
    if (status === "live") return "Live";
    if (status === "offline") {
      const at = asOf();
      return at ? `Offline — as of ${at.toLocaleTimeString()}` : "Offline";
    }
    if (status === "connecting") return "Connecting…";
    return "";
  };
  return (
    <Show when={label()}>
      <span class="hidden items-center gap-1.5 text-xs text-muted-foreground sm:inline-flex">
        <span
          class={cn(
            "h-1.5 w-1.5 rounded-full",
            liveStatus() === "live" ? "bg-success" : "bg-warning",
          )}
        />
        {label()}
      </span>
    </Show>
  );
}

/** The signed-in app frame: sidebar → assistant panel → header + content (design.md §4). */
export function AppShell(props: { plugins: FrontendPlugin[]; children?: JSX.Element }) {
  // Pages that render a region of their own (a resource's tabs) read the list from the host.
  installPlugins(props.plugins);
  const location = useLocation();
  const navigate = useNavigate();
  const [collapsed, setCollapsed] = createSignal(readFlag(COLLAPSE_KEY, false));
  const [mobileOpen, setMobileOpen] = createSignal(false);
  const [paletteOpen, setPaletteOpen] = createSignal(false);
  const [assistantOpen, setAssistantOpen] = createSignal(readFlag(ASSISTANT_KEY, true));
  const [assistantWidth, setAssistantWidth] = createSignal(380);

  // Signed out (the session resolved to nobody): go to sign-in and come back here afterwards.
  createEffect(() => {
    if (me() !== null) return;
    const back = location.pathname + location.search;
    const query = back && back !== "/" ? `?redirect=${encodeURIComponent(back)}` : "";
    navigate(`/sign-in${query}`, { replace: true });
  });

  const projectId = createMemo(() => projectFromPath(location.pathname));
  // The scope the navigation is drawn for: the project in the URL and, once the plugin that
  // lists projects has read it, its kind (an app project has no Ever Zero section).
  const scope = createMemo<NavScope>(() => ({
    projectId: projectId(),
    projectKind: projectKindOf(projectId()),
  }));
  const projectTree = createMemo(() =>
    projectId() ? navTree(props.plugins, "project", scope()) : [],
  );
  const workspaceTree = createMemo(() => navTree(props.plugins, "workspace", scope()));
  const teamTree = createMemo(() => navTree(props.plugins, "team", scope()));
  // The one current item across the three groups: the longest match of the path.
  const current = createMemo(() =>
    activeNavItem(
      [
        ...(projectId() ? navFor(props.plugins, "project", scope()) : []),
        ...navFor(props.plugins, "workspace", scope()),
        ...navFor(props.plugins, "team", scope()),
      ],
      location.pathname,
      projectId(),
    ),
  );
  // Inside a project the team's groups fold away (one click opens them, and the one holding the
  // current page is open); on a team-wide page they are simply the navigation.
  const [folds, setFolds] = createSignal<Record<string, boolean>>({});
  const holds = (group: "workspace" | "team") => current()?.group === group;
  const isOpen = (group: "workspace" | "team") =>
    folds()[group] ?? (projectId() === null || holds(group));
  const toggleFold = (group: "workspace" | "team") =>
    setFolds({ ...folds(), [group]: !isOpen(group) });
  const assistant = createMemo(() => props.plugins.find((p) => p.assistant)?.assistant);
  const headerActions = createMemo(() => props.plugins.flatMap((p) => p.headerActions ?? []));
  // Route patterns, for page views (the pattern is sent, never the path).
  const patterns = [
    ...new Set(["/", ...props.plugins.flatMap((p) => p.routes ?? []).map((r) => r.path)]),
  ];
  // The beta banner: its chunk loads only once the flag is on (flags load when idle).
  const beta = useFlag(BETA_FLAG);
  const BetaBanner = createChunk(beta, () => import("./beta-banner").then((m) => m.BetaBanner));

  const toggleCollapsed = () => {
    const next = !collapsed();
    setCollapsed(next);
    writeFlag(COLLAPSE_KEY, next);
  };
  const toggleAssistant = () => {
    const next = !assistantOpen();
    setAssistantOpen(next);
    writeFlag(ASSISTANT_KEY, next);
  };

  onMount(() => {
    const onKey = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setPaletteOpen((open) => !open);
      }
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "j" && assistant()) {
        event.preventDefault();
        toggleAssistant();
      }
    };
    window.addEventListener("keydown", onKey);
    onCleanup(() => window.removeEventListener("keydown", onKey));
  });

  const startResize = (event: PointerEvent) => {
    const startX = event.clientX;
    const startWidth = assistantWidth();
    const move = (e: PointerEvent) => {
      const next = Math.min(window.innerWidth / 2, Math.max(350, startWidth + e.clientX - startX));
      setAssistantWidth(next);
    };
    const up = () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
  };

  const sidebar = (mobile: boolean) => (
    <nav
      aria-label="Main"
      class={cn(
        "flex h-full flex-col border-r border-sidebar-border bg-sidebar transition-[width] duration-200",
        mobile ? "w-60" : collapsed() ? "w-16" : "w-60",
      )}
    >
      <div class="flex h-15 items-center gap-2 border-b border-sidebar-border px-3">
        <div class="min-w-0 flex-1">
          <WorkspaceSwitcher collapsed={!mobile && collapsed()} />
        </div>
        <Show when={!mobile}>
          <button
            type="button"
            class="rounded-md p-1.5 text-muted-foreground hover:bg-surface-secondary"
            onClick={toggleCollapsed}
            aria-label={collapsed() ? "Expand sidebar" : "Collapse sidebar"}
          >
            <Show when={collapsed()} fallback={<PanelLeftClose class="h-4 w-4" />}>
              <PanelLeftOpen class="h-4 w-4" />
            </Show>
          </button>
        </Show>
      </div>
      <div
        class={cn(
          "flex-1 space-y-4 overflow-y-auto py-3",
          !mobile && collapsed() ? "flex flex-col items-center px-2" : "px-2",
        )}
      >
        {/* Every group is always here: the project's when one is open, then the team's, then
            team settings. Nothing is swapped out; what is not the current scope folds. */}
        <NavBlock
          title="Project"
          subject={projectId() ?? undefined}
          parts={projectTree()}
          collapsed={!mobile && collapsed()}
          projectId={projectId()}
          current={current()}
        />
        <NavBlock
          title={projectId() ? "Team" : undefined}
          parts={workspaceTree()}
          collapsed={!mobile && collapsed()}
          projectId={projectId()}
          current={current()}
          foldable={projectId() !== null}
          open={isOpen("workspace")}
          onToggle={() => toggleFold("workspace")}
        />
        <NavBlock
          title="Team settings"
          parts={teamTree()}
          collapsed={!mobile && collapsed()}
          projectId={projectId()}
          current={current()}
          foldable={projectId() !== null}
          open={isOpen("team")}
          onToggle={() => toggleFold("team")}
        />
      </div>
      <div class="border-t border-sidebar-border p-2">
        <UserFooter collapsed={!mobile && collapsed()} plugins={props.plugins} />
      </div>
    </nav>
  );

  return (
    <div class="flex h-screen bg-surface text-foreground">
      <a
        href="#main"
        class="sr-only focus:not-sr-only focus:absolute focus:z-50 focus:m-2 focus:rounded focus:bg-background focus:p-2"
      >
        Skip to content
      </a>
      <div class="hidden md:flex">{sidebar(false)}</div>
      <Show when={mobileOpen()}>
        <div class="fixed inset-0 z-40 md:hidden">
          <button
            type="button"
            class="absolute inset-0 bg-black/50"
            aria-label="Close menu"
            onClick={() => setMobileOpen(false)}
          />
          <div class="relative h-full">{sidebar(true)}</div>
        </div>
      </Show>

      <Show when={assistant() && assistantOpen()}>
        <aside
          aria-label="Assistant"
          class="relative hidden shrink-0 border-r border-border bg-background lg:flex"
          style={{ width: `${assistantWidth()}px` }}
        >
          <div class="flex min-w-0 flex-1 flex-col">
            <Dynamic component={assistant()} />
          </div>
          <button
            type="button"
            aria-label="Resize assistant (arrow keys)"
            class="absolute top-0 right-0 h-full w-1 cursor-col-resize hover:bg-primary/30 focus-visible:bg-primary/40"
            onPointerDown={startResize}
            onKeyDown={(e) => {
              if (e.key === "ArrowLeft") setAssistantWidth((w) => Math.max(350, w - 20));
              if (e.key === "ArrowRight")
                setAssistantWidth((w) => Math.min(window.innerWidth / 2, w + 20));
            }}
          />
        </aside>
      </Show>

      <div class="@container/main flex min-w-0 flex-1 flex-col overflow-hidden">
        <header class="flex h-16 shrink-0 items-center gap-3 border-b border-border bg-background px-4">
          <button
            type="button"
            class="rounded-md p-1.5 text-muted-foreground hover:bg-surface-secondary md:hidden"
            onClick={() => setMobileOpen(true)}
            aria-label="Open menu"
          >
            <Menu class="h-5 w-5" />
          </button>
          <Breadcrumb plugins={props.plugins} projectId={projectId()} current={current()} />
          <div class="ml-auto flex shrink-0 items-center gap-3">
            {/* The palette's trigger: an icon where the header is narrow, the words where it is not;
                on a phone it is in the bottom bar. */}
            <button
              type="button"
              onClick={() => setPaletteOpen(true)}
              aria-label="Search or jump to…"
              class="hidden h-8 items-center gap-2 md:flex rounded-lg border border-border bg-card px-2 text-xs text-muted-foreground hover:border-border-strong @4xl/main:w-56 @4xl/main:px-3"
            >
              <Search class="h-3.5 w-3.5 shrink-0" />
              <span class="hidden flex-1 text-left @4xl/main:inline">Search or jump to…</span>
              <span class="hidden @4xl/main:inline">
                <Kbd>Ctrl K</Kbd>
              </span>
            </button>
            <Show when={scopedWorkspace()}>
              <ScopedChip />
            </Show>
            <LiveIndicator />
            <For each={headerActions()}>{(Action) => <Action />}</For>
            <Show when={assistant()}>
              <button
                type="button"
                class="hidden rounded-md px-2 py-1 text-xs text-muted-foreground hover:bg-surface-secondary lg:inline-flex"
                onClick={toggleAssistant}
                aria-pressed={assistantOpen()}
              >
                Assistant
              </button>
            </Show>
            <button
              type="button"
              class="rounded-md p-1.5 text-muted-foreground hover:bg-surface-secondary"
              onClick={toggleTheme}
              aria-label="Toggle theme"
            >
              <Sun class="hidden h-4 w-4 dark:block" />
              <Moon class="h-4 w-4 dark:hidden" />
            </button>
          </div>
        </header>
        {/* On a phone the bottom bar covers the last 4rem: the page scrolls past it. */}
        <main id="main" class="flex-1 overflow-y-auto bg-background pb-16 md:pb-0">
          <div class="mx-auto w-full max-w-full px-4 py-6 @sm/main:px-6 @3xl/main:px-8 @3xl/main:py-8 @5xl/main:max-w-7xl">
            <Show when={beta() && BetaBanner()}>
              {(banner) => <Dynamic component={banner()} />}
            </Show>
            <SsoGate>
              <SecondFactorGate>{props.children}</SecondFactorGate>
            </SsoGate>
          </div>
        </main>
      </div>
      <BottomBar
        plugins={props.plugins}
        scope={scope()}
        current={current()}
        onSearch={() => setPaletteOpen(true)}
        onMenu={() => setMobileOpen(true)}
      />
      <CommandPalette
        open={paletteOpen()}
        onClose={() => setPaletteOpen(false)}
        plugins={props.plugins}
        navigate={(href) => navigate(href)}
        projectId={projectId()}
        extra={[{ label: "Privacy choices", hint: "Account", run: openConsent }]}
      />
      <Privacy patterns={patterns} pathname={location.pathname} />
      <Toaster />
    </div>
  );
}
