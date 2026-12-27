/**
 * Screen states for data pages. Every load ends in exactly one of: the data, an empty state (the
 * page's own), or one of the problem states below. A refusal (a 4xx the API explains) never reads
 * as "can't connect"; only 502/503/424 and an unreachable server do.
 */
import { classifyProblem, type Problem, problemMessage } from "@ever-one/api-client";
import Ban from "lucide-solid/icons/ban";
import CloudOff from "lucide-solid/icons/cloud-off";
import KeyRound from "lucide-solid/icons/key-round";
import Lock from "lucide-solid/icons/lock";
import SearchX from "lucide-solid/icons/search-x";
import ShieldCheck from "lucide-solid/icons/shield-check";
import TriangleAlert from "lucide-solid/icons/triangle-exclamation-point";
import Wrench from "lucide-solid/icons/wrench";
import { type Accessor, type JSX, type Resource, Show } from "solid-js";
import { Button } from "./button";
import { EmptyState } from "./layout";
import { Card, CardContent, CardDescription, CardHeader, CardTitle, Spinner } from "./primitives";
import { toast } from "./toast";

const PROBLEM_ICON: Record<Problem, () => JSX.Element> = {
  "sso-required": () => <KeyRound class="h-5 w-5" />,
  "second-factor-required": () => <ShieldCheck class="h-5 w-5" />,
  forbidden: () => <Lock class="h-5 w-5" />,
  "not-found": () => <SearchX class="h-5 w-5" />,
  "not-configured": () => <Wrench class="h-5 w-5" />,
  unavailable: () => <CloudOff class="h-5 w-5" />,
  refused: () => <Ban class="h-5 w-5" />,
  failed: () => <TriangleAlert class="h-5 w-5" />,
};

/** The full-width state for a load that failed. */
export function ProblemState(props: {
  error: unknown;
  /** What the page lists, lower case: "secrets", "deployments". */
  subject: string;
  onRetry?: () => void;
  /** 404 copy for this page (a project-scoped page: the project is missing). */
  notFound?: { title: string; description: string };
  class?: string;
  /** `1` when the problem is the whole page (no `PageHeader` above it), so the page has an `h1`. */
  level?: 1 | 2;
}) {
  const kind = () => classifyProblem(props.error);
  const view = (): { title: string; description: string } => {
    switch (kind()) {
      // Inside the app the shell's gate replaces the page first; this is the fallback copy.
      case "sso-required":
        return {
          title: "Single sign-on required",
          description: `This team requires its own sign-in before you can view ${props.subject}. Sign in with it, then try again.`,
        };
      case "second-factor-required":
        return {
          title: "Second factor required",
          description: `This team requires a second factor before you can view ${props.subject}. Add a passkey or an authenticator app to your account, then try again.`,
        };
      case "forbidden":
        return {
          title: "You don't have access",
          description: `Your role in this team can't view ${props.subject}. Ask a team admin for access.`,
        };
      case "not-found":
        // Pages about one thing (a project, a deployment) pass their own copy; for a team-wide
        // list a 404 means the server does not serve it at all.
        return (
          props.notFound ?? {
            title: "Not available on this installation",
            description: `This server doesn't offer ${props.subject}. An administrator can turn it on.`,
          }
        );
      case "not-configured":
        return {
          title: "Not configured",
          description: `This installation has no provider for ${props.subject} yet. An administrator can set one up.`,
        };
      case "unavailable":
        return {
          title: "Can't connect right now",
          description: `${problemMessage(props.error)} Try again in a moment.`,
        };
      case "refused":
        return { title: "The request was refused", description: problemMessage(props.error) };
      default:
        return { title: "Something went wrong", description: problemMessage(props.error) };
    }
  };
  const retryable = () => kind() === "unavailable" || kind() === "failed";
  return (
    <EmptyState
      class={props.class}
      level={props.level}
      icon={PROBLEM_ICON[kind()]()}
      title={view().title}
      description={view().description}
      action={
        <Show when={retryable() && props.onRetry}>
          <Button variant="secondary" onClick={() => props.onRetry?.()}>
            Try again
          </Button>
        </Show>
      }
    />
  );
}

/** A centred spinner while the first snapshot (or a page's code) loads. */
export function Loading() {
  return (
    <div class="flex justify-center py-12 text-muted-foreground">
      <Spinner class="h-5 w-5" />
    </div>
  );
}

/** Renders a resource: spinner, then the data, or the problem state. */
export function Loaded<T>(props: {
  resource: Resource<T>;
  subject: string;
  onRetry?: () => void;
  notFound?: { title: string; description: string };
  /** `1` when a problem would be the whole page (the page's heading comes from its data). */
  problemLevel?: 1 | 2;
  children: (value: Accessor<NonNullable<T>>) => JSX.Element;
}) {
  return (
    <Show
      when={!props.resource.error}
      fallback={
        <ProblemState
          error={props.resource.error}
          subject={props.subject}
          onRetry={props.onRetry}
          notFound={props.notFound}
          level={props.problemLevel}
        />
      }
    >
      <Show when={props.resource()} fallback={<Loading />}>
        {(value) => props.children(value)}
      </Show>
    </Show>
  );
}

/** A titled card for one part of a page, with optional actions on the right. */
export function Section(props: {
  title: string;
  description?: string;
  actions?: JSX.Element;
  children: JSX.Element;
  class?: string;
}) {
  return (
    <Card class={props.class ?? "mb-6"}>
      <CardHeader>
        <div class="flex items-start justify-between gap-4">
          <div>
            <CardTitle>{props.title}</CardTitle>
            <Show when={props.description}>
              <CardDescription>{props.description}</CardDescription>
            </Show>
          </div>
          {props.actions}
        </div>
      </CardHeader>
      <CardContent>{props.children}</CardContent>
    </Card>
  );
}

/** "Load more" under a cursor-paged list (`createFeed` from the plugin SDK). */
export function LoadMore(props: {
  feed: { hasMore: () => boolean; loadingMore: () => boolean; loadMore: () => Promise<void> };
}) {
  const more = async () => {
    try {
      await props.feed.loadMore();
    } catch (error) {
      toast("Could not load more", { description: problemMessage(error), tone: "danger" });
    }
  };
  return (
    <Show when={props.feed.hasMore()}>
      <div class="mt-4 flex justify-center">
        <Button variant="secondary" loading={props.feed.loadingMore()} onClick={() => void more()}>
          Load more
        </Button>
      </div>
    </Show>
  );
}
