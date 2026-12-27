import { can, useParams } from "@ever-one/plugin-sdk";
import { PageHeader } from "@ever-one/ui";
import Cpu from "lucide-solid/icons/cpu";
import { ComputeChoices, useComputeView, useServers } from "../shared";

// ── /projects/:projectId/compute ────────────────────────────────────────────

export default function ProjectCompute() {
  const params = useParams<{ projectId: string }>();
  const [view, { refetch }] = useComputeView(() => params.projectId);
  // Names the team's servers in the runner picker, with whether each can take work now.
  const servers = useServers();
  return (
    <>
      <PageHeader
        docs="platform/compute"
        local="0 ui"
        title="Compute"
        description="Where this project's agents run and its generated code executes."
        icon={<Cpu class="h-4 w-4" />}
      />
      <ComputeChoices
        project={params.projectId}
        editable={can("compute:write")}
        view={view}
        refetch={refetch}
        servers={servers.list()}
      />
    </>
  );
}
