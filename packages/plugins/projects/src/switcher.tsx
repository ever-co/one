import {
  api,
  can,
  type ScopeSwitcherProps,
  setProjectKind,
  useLiveQuery,
  useLocation,
  useNavigate,
} from "@ever-one/plugin-sdk";
import { DropdownMenu, type MenuItem } from "@ever-one/ui";
import Check from "lucide-solid/icons/check";
import ChevronsUpDown from "lucide-solid/icons/chevrons-up-down";
import { createEffect, createMemo } from "solid-js";
import { isAppProject, type Listing, type Project, topics } from "./shared";

/** How many projects the menu lists; the rest are on the projects page. */
const SHOWN = 20;

/** Where a project opens: an app project on what it runs, a Zero site on its repository page. */
function home(project: Project): string {
  const base = `/projects/${encodeURIComponent(project.slug)}`;
  return isAppProject(project) ? `${base}/resources` : base;
}

/**
 * The same page in another project when the page is one every project has
 * (`/projects/a/logs` → `/projects/b/logs`); otherwise the other project's home. A page about one
 * thing (a deployment, a resource) does not exist in the other project.
 */
export function samePageIn(path: string, from: string | null, to: Project): string {
  const prefix = from ? `/projects/${encodeURIComponent(from)}/` : null;
  const rest = prefix && path.startsWith(prefix) ? path.slice(prefix.length) : "";
  return /^[a-z][a-z0-9-]*$/.test(rest)
    ? `/projects/${encodeURIComponent(to.slug)}/${rest}`
    : home(to);
}

/**
 * The project picker in the header's breadcrumb: which project you are in, and the way to another
 * one or back to all of them. It also tells the navigation the project's kind, so the sidebar
 * shows what applies to it.
 */
export default function ProjectSwitcher(props: ScopeSwitcherProps) {
  const navigate = useNavigate();
  const location = useLocation();
  const [data] = useLiveQuery(() => api.get<Listing>("/v1/projects"), topics);
  const projects = createMemo(() => (data.error ? [] : (data()?.projects ?? [])));
  const current = () => projects().find((p) => p.slug === props.projectId);

  createEffect(() => {
    const project = current();
    if (project) setProjectKind(project.slug, isAppProject(project) ? "app" : "zero");
  });

  const recent = createMemo(() =>
    [...projects()].sort((a, b) => b.updated_at.localeCompare(a.updated_at)).slice(0, SHOWN),
  );
  const mark = (on: boolean) =>
    on ? <Check class="h-3.5 w-3.5" /> : <span class="inline-block w-3.5" aria-hidden="true" />;

  const items = (): MenuItem[] => [
    {
      label: "All projects",
      icon: mark(props.projectId === null),
      onSelect: () => navigate("/"),
    },
    ...recent().map((project, index) => ({
      label: project.name,
      icon: mark(project.slug === props.projectId),
      separatorBefore: index === 0,
      onSelect: () => navigate(samePageIn(location.pathname, props.projectId, project)),
    })),
    ...(projects().length > SHOWN
      ? [
          {
            label: `All ${projects().length} projects…`,
            icon: mark(false),
            onSelect: () => navigate("/"),
          },
        ]
      : []),
    ...(can("projects:create")
      ? [
          {
            label: "New project…",
            icon: mark(false),
            separatorBefore: true,
            onSelect: () => navigate("/projects/new"),
          },
        ]
      : []),
  ];

  return (
    <DropdownMenu
      placement="bottom-start"
      label="Switch project"
      triggerClass="inline-flex min-w-0 cursor-pointer items-center gap-1 rounded-md px-1.5 py-1 text-sm font-medium text-foreground hover:bg-surface-secondary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      trigger={
        <>
          <span class="max-w-28 truncate md:max-w-48">
            {current()?.name ?? props.projectId ?? "All projects"}
          </span>
          <ChevronsUpDown class="h-3.5 w-3.5 shrink-0 text-subtle-foreground" />
        </>
      }
      items={items()}
    />
  );
}
