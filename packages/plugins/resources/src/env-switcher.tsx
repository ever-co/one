import {
  type ScopeSwitcherProps,
  useLocation,
  useNavigate,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import { cn, DropdownMenu, type MenuItem } from "@ever-one/ui";
import Check from "lucide-solid/icons/check";
import ChevronsUpDown from "lucide-solid/icons/chevrons-up-down";
import { createResource, createSignal, Show } from "solid-js";
import { environments, resourceHref } from "./shared";

/** A resource's page: `/projects/<project>/env/<environment>/r/<name>[/<tab>]`. */
const RESOURCE = /^\/projects\/[^/]+\/env\/([^/]+)\/r\/([^/]+)/;

/**
 * The environment picker in the header's breadcrumb, inside a project. On a page that filters by
 * environment it is the filter (`?env=`); on a resource's page it shows the resource's environment
 * and hops to the same name in another one; on a page that shows every environment it says so,
 * and picking one opens the project's resources there.
 */
export default function EnvironmentSwitcher(props: ScopeSwitcherProps) {
  return (
    <Show when={props.projectId} keyed>
      {(slug) => <Picker slug={slug} applies={props.environmentApplies} />}
    </Show>
  );
}

function Picker(props: { slug: string; applies: boolean }) {
  const navigate = useNavigate();
  const location = useLocation();
  const [search, setSearch] = useSearchParams<{ env?: string }>();
  // The list is read when the picker is first reached for, not on every page view.
  const [wanted, setWanted] = createSignal(false);
  const [list] = createResource(
    () => (wanted() ? props.slug : null),
    (slug) => environments(slug).catch(() => []),
  );
  const onResource = () => RESOURCE.exec(location.pathname);
  const current = (): string | null => {
    const resource = onResource();
    if (resource?.[1]) return decodeURIComponent(resource[1]);
    return props.applies && typeof search.env === "string" && search.env ? search.env : null;
  };
  const resourcesIn = (env: string | null) =>
    `/projects/${encodeURIComponent(props.slug)}/resources${env ? `?env=${encodeURIComponent(env)}` : ""}`;

  const pick = (env: string | null) => {
    const resource = onResource();
    if (resource?.[2] && env) {
      // The same service in another environment is the resource of the same name there.
      navigate(resourceHref(props.slug, env, decodeURIComponent(resource[2])));
    } else if (props.applies && !resource) {
      setSearch({ env: env ?? undefined });
    } else {
      navigate(resourcesIn(env));
    }
  };
  const mark = (on: boolean) =>
    on ? <Check class="h-3.5 w-3.5" /> : <span class="inline-block w-3.5" aria-hidden="true" />;

  const items = (): MenuItem[] => {
    const names = (list() ?? []).map((e) => e.name);
    const all: MenuItem = {
      label: "All environments",
      icon: mark(current() === null),
      onSelect: () => pick(null),
    };
    if (list.loading || !wanted()) {
      return [all, { label: "Loading environments…", icon: mark(false), separatorBefore: true }];
    }
    return [
      all,
      ...names.map((name, index) => ({
        label: name,
        icon: mark(name === current()),
        separatorBefore: index === 0,
        onSelect: () => pick(name),
      })),
    ];
  };
  const everything = () => !props.applies && !onResource();

  return (
    <span
      class="inline-flex min-w-0"
      onPointerEnter={() => setWanted(true)}
      onFocusIn={() => setWanted(true)}
      title={everything() ? "This page shows every environment" : undefined}
    >
      <DropdownMenu
        placement="bottom-start"
        label="Switch environment"
        triggerClass={cn(
          "inline-flex min-w-0 cursor-pointer items-center gap-1 rounded-md px-1.5 py-1 text-sm hover:bg-surface-secondary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
          current() ? "font-medium text-foreground" : "text-muted-foreground",
        )}
        trigger={
          <>
            <span class="max-w-24 truncate md:max-w-40">{current() ?? "All environments"}</span>
            <ChevronsUpDown class="h-3.5 w-3.5 shrink-0 text-subtle-foreground" />
          </>
        }
        items={items()}
      />
    </span>
  );
}
