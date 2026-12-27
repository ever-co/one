import { A, api, useNavigate, useParams } from "@ever-one/plugin-sdk";
import { buttonVariants, EmptyState, Loading, ProblemState } from "@ever-one/ui";
import SearchX from "lucide-solid/icons/search-x";
import { createEffect, createResource, Show } from "solid-js";
import { resource, resourceHref } from "../shared";

// ── /r/:resourceId/:tab? ────────────────────────────────────────────────────

interface ProjectRow {
  id: string;
  slug: string;
}

/**
 * The permalink of a resource (spec 046 decision 2): an id that keeps working when the resource
 * is renamed or moved. It resolves the id and opens the resource's page at its readable address.
 */
export default function ResourceLink() {
  const params = useParams<{ resourceId: string; tab?: string }>();
  const navigate = useNavigate();
  const [target] = createResource(
    () => params.resourceId,
    async (id) => {
      const found = await resource(id);
      // The resource names its project by id; the page's address uses the slug.
      const { projects } = await api.get<{ projects: ProjectRow[] }>("/v1/projects");
      const project = projects.find((p) => p.id === found.project_id);
      return project ? { slug: project.slug, found } : null;
    },
  );
  createEffect(() => {
    const t = target.error ? undefined : target();
    if (t) {
      navigate(resourceHref(t.slug, t.found.environment, t.found.name, params.tab), {
        replace: true,
      });
    }
  });
  const missing = (
    <EmptyState
      level={1}
      icon={<SearchX class="h-5 w-5" />}
      title="Resource not found"
      description="No resource has this id in this team. It may have been purged, or it belongs to another team."
      action={
        <A href="/" class={buttonVariants()}>
          Open projects
        </A>
      }
    />
  );
  return (
    <Show
      when={!target.error}
      fallback={
        <ProblemState
          level={1}
          error={target.error}
          subject="this resource"
          notFound={{
            title: "Resource not found",
            description:
              "No resource has this id in this team. It may have been purged, or it belongs to another team.",
          }}
        />
      }
    >
      <Show when={target.state === "ready" && target() === null} fallback={<Loading />}>
        {missing}
      </Show>
    </Show>
  );
}
