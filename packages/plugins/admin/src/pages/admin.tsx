import { api, classifyProblem, useSearchParams } from "@ever-one/plugin-sdk";
import {
  Badge,
  EmptyState,
  LinkButton,
  Loading,
  PageHeader,
  ProblemState,
  TabPanel,
  Tabs,
} from "@ever-one/ui";
import Compass from "lucide-solid/icons/compass";
import ShieldCheck from "lucide-solid/icons/shield-check";
import {
  type Component,
  createEffect,
  createMemo,
  createResource,
  createSignal,
  For,
  Match,
  onCleanup,
  Show,
  Switch,
} from "solid-js";
import { Dynamic } from "solid-js/web";
import { AuditTab } from "../audit";
import { AccountsTab, WorkspacesTab } from "../directory";
import { FlagsTab } from "../flags";
import { AnalyticsTab, LeadsTab } from "../insights";
import {
  type AdminMe,
  countdown,
  pickTab,
  remainingMs,
  TABS,
  type TabKey,
  visibleTabs,
} from "../model";
import type { TabProps } from "../shared";
import { knownStaff } from "../staff";
import { StaffTab } from "../staff-tab";
import { Elevate, Enrol } from "../step-up";

// ── /admin ──────────────────────────────────────────────────────────────────

type StaffMe = Extract<AdminMe, { staff: true }>;

const PANELS: Record<TabKey, Component<TabProps>> = {
  accounts: AccountsTab,
  workspaces: WorkspacesTab,
  audit: AuditTab,
  staff: StaffTab,
  flags: FlagsTab,
  leads: LeadsTab,
  analytics: AnalyticsTab,
};

/** What anyone who is not staff sees: the app's own "Page not found", word for word. */
function NotFound() {
  return (
    <EmptyState
      icon={<Compass class="h-5 w-5" />}
      level={1}
      title="Page not found"
      description="The page you asked for does not exist, or you do not have access to it."
      action={<LinkButton href="/">Back to projects</LinkButton>}
    />
  );
}

/** A clock that ticks every second while the page is open. */
function useNow() {
  const [now, setNow] = createSignal(Date.now());
  const timer = setInterval(() => setNow(Date.now()), 1000);
  onCleanup(() => clearInterval(timer));
  return now;
}

function Workspace(props: {
  me: StaffMe;
  ended: boolean;
  onElevated: (until: string | null) => void;
  onStepUp: () => void;
}) {
  const [params, setParams] = useSearchParams();
  const now = useNow();
  const left = () => remainingMs(props.me.elevated_until, now());
  const elevated = () => props.me.totp === "enabled" && left() > 0;
  const tabs = createMemo(() => visibleTabs(props.me.scopes));
  const tab = () => pickTab(params.tab, tabs());

  // The 30 minutes ran out on screen: back to the code prompt.
  createEffect(() => {
    if (props.me.totp === "enabled" && props.me.elevated_until && left() === 0) props.onStepUp();
  });

  return (
    <>
      <PageHeader
        title="Staff admin"
        description="The platform's directory, audit log, staff, flags, leads and analytics. Every request is audited under your name."
        icon={<ShieldCheck class="h-4 w-4" />}
        actions={
          <Show when={elevated()}>
            <Badge tone="success">
              <span role="timer" aria-live="off">
                Confirmed · {countdown(left())} left
              </span>
            </Badge>
          </Show>
        }
      />
      <Switch>
        <Match when={props.me.totp !== "enabled"}>
          <Enrol pending={props.me.totp === "pending"} onElevated={props.onElevated} />
        </Match>
        <Match when={!elevated()}>
          <Elevate ended={props.ended} onElevated={props.onElevated} />
        </Match>
        <Match when={tabs().length === 0}>
          <EmptyState
            title="No staff scopes"
            description="Your staff record has no scopes. Another staff member with admin:staff can add them."
          />
        </Match>
        <Match when={tab()}>
          {(current) => (
            <Tabs
              value={current()}
              onChange={(value) => setParams({ tab: value })}
              tabs={TABS.filter((t) => tabs().includes(t.key)).map((t) => ({
                value: t.key,
                label: t.label,
              }))}
            >
              <div class="mt-6">
                <For each={tabs()}>
                  {(key) => (
                    <TabPanel value={key}>
                      <Dynamic
                        component={PANELS[key]}
                        stepUp={props.onStepUp}
                        scopes={props.me.scopes}
                      />
                    </TabPanel>
                  )}
                </For>
              </div>
            </Tabs>
          )}
        </Match>
      </Switch>
    </>
  );
}

export default function AdminPage() {
  const [who, { refetch, mutate }] = createResource(() => api.get<AdminMe>("/v1/admin/me"));
  // Set when the server (or the clock) asked for a fresh code after the session was confirmed.
  const [ended, setEnded] = createSignal(false);
  const staff = () => {
    const answer = who.error ? undefined : who();
    return answer?.staff ? answer : undefined;
  };

  createEffect(() => {
    const answer = who.error ? undefined : who();
    if (answer) knownStaff(answer.staff === true);
  });

  const onElevated = (until: string | null) => {
    const current = staff();
    if (!current) return;
    setEnded(false);
    mutate({ ...current, totp: "enabled", elevated_until: until });
    // The server is the source of truth for the deadline; read it back.
    void refetch();
  };
  const onStepUp = () => {
    const current = staff();
    if (!current?.elevated_until) return;
    setEnded(true);
    mutate({ ...current, elevated_until: null });
  };

  return (
    <Switch fallback={<Loading />}>
      <Match when={who.error && classifyProblem(who.error) === "not-found"}>
        <NotFound />
      </Match>
      <Match when={who.error}>
        <ProblemState error={who.error} subject="the staff tools" onRetry={refetch} />
      </Match>
      <Match when={who() && !who()?.staff}>
        <NotFound />
      </Match>
      <Match when={staff()}>
        {(me) => (
          <Workspace me={me()} ended={ended()} onElevated={onElevated} onStepUp={onStepUp} />
        )}
      </Match>
    </Switch>
  );
}
