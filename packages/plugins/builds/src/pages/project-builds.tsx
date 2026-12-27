import { A, useParams } from "@ever-one/plugin-sdk";
import { buttonVariants, PageHeader } from "@ever-one/ui";
import Hammer from "lucide-solid/icons/hammer";
import ScrollText from "lucide-solid/icons/scroll-text";
import { Show } from "solid-js";
import { buildLogsHref } from "../model";
import { TaskList } from "../shared";

// ── /projects/:projectId/builds ─────────────────────────────────────────────

export default function ProjectBuilds() {
  const params = useParams<{ projectId: string }>();
  return (
    <>
      <PageHeader
        docs="platform/deployments"
        title="Builds"
        description="This project's builds and plugin changes, run as tasks on a runner. States update live."
        icon={<Hammer class="h-4 w-4" />}
        actions={
          <A
            href={buildLogsHref(params.projectId)}
            class={buttonVariants({ variant: "secondary" })}
          >
            <ScrollText class="h-4 w-4" /> Build logs
          </A>
        }
      />
      {/* Keyed: a list (and its open task) belongs to one project. */}
      <Show when={params.projectId} keyed>
        {(slug) => <TaskList project={slug} />}
      </Show>
    </>
  );
}
