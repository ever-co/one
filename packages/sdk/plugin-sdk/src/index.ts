/**
 * `@ever-one/plugin-sdk` — everything an Ever One frontend plugin imports.
 *
 * A plugin depends on this package and on `@ever-one/ui`, never on another plugin. Data comes
 * from the API (`api`, paged lists with `createFeed`), live updates from topics
 * (`useTopic`/`useLiveQuery`), identity from the session (`me`, `can`), and the plugin describes
 * itself with `definePlugin`, and feature flags are read with `useFlag`. Failed requests are read with `classifyProblem`/`problemMessage`;
 * `@ever-one/ui` renders them (`Loaded`, `ProblemState`).
 */
export {
  ApiProblem,
  api,
  classifyProblem,
  idempotencyKey,
  onSecondFactorRequired,
  onSsoRequired,
  onUnauthenticated,
  type Problem,
  problemMessage,
  refusalCode,
  request,
  SECOND_FACTOR_REQUIRED,
  SSO_REQUIRED,
  ssoRequiredMethod,
} from "@ever-one/api-client";
export {
  actionsFor,
  activeNavItem,
  type ChecklistStep,
  type CommandItem,
  type CommandSearch,
  type Crumb,
  checklistFor,
  definePlugin,
  type FoundHeader,
  type FoundItemAction,
  type FoundItemRef,
  type FoundPlace,
  type FrontendPlugin,
  fillHref,
  foundHeadersFor,
  foundItemActionsFor,
  installedPlugins,
  installPlugins,
  kindMatches,
  NAV_SECTIONS,
  type NavGroup,
  type NavItem,
  type NavPart,
  type NavScope,
  type NavSectionDef,
  navFor,
  navTree,
  type OverviewCard,
  onZeroProject,
  overviewCardsFor,
  PINNED_MAX,
  type ProjectCard,
  type ProjectCreateOption,
  pageCrumbs,
  pinnedFor,
  projectCardsFor,
  projectCreateOptionsFor,
  projectKindOf,
  type ResourceAction,
  type ResourceRef,
  type ResourceTab,
  type ResourceTabProps,
  type RouteDef,
  type ScopeSwitcher,
  type ScopeSwitcherProps,
  type ServerRef,
  type ServerSection,
  scopeSwitchersFor,
  serverSectionsFor,
  setPageCrumbs,
  setProjectKind,
  tabsFor,
} from "@ever-one/plugin-host";
export {
  asOf,
  type LiveEvent,
  type LiveStatus,
  liveStatus,
  onLagged,
  subscribe,
  useTopic,
} from "@ever-one/realtime";
export {
  type Account,
  can,
  type Me,
  me,
  refreshSession,
  type SessionInfo,
  scopedWorkspace,
  session,
  signOut,
  switchWorkspace,
  type WorkspaceSummary,
} from "@ever-one/session";
// Routing, so plugins link and read params without a second router dependency.
export { A, useLocation, useNavigate, useParams, useSearchParams } from "@solidjs/router";
export { useBreadcrumb } from "./breadcrumb";
export { type ConfigWrite, gitNote } from "./config-write";
export { createFeed, type Feed, type Page } from "./feed";
export { useFlag } from "./flags";
export { useLiveQuery } from "./live-query";
export { redirectTo } from "./redirect";
