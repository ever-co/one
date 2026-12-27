import { A, can } from "@ever-one/plugin-sdk";
import { buttonVariants, Card, CardContent, CardHeader, CardTitle } from "@ever-one/ui";
import { Show } from "solid-js";

/** On an app project's page: deploy a Git repository into this project. */
export default function DeployIntoProject(props: { projectId: string }) {
  return (
    <Show when={can("deploy-flow:create")}>
      <Card>
        <CardHeader>
          <CardTitle>Deploy from a Git repository</CardTitle>
        </CardHeader>
        <CardContent class="space-y-3 text-sm">
          <p class="text-muted-foreground">
            Paste a repository's address: it is read and planned into this project, and deployed
            once you confirm.
          </p>
          <A
            href={`/projects/${encodeURIComponent(props.projectId)}/deploy/git`}
            class={buttonVariants({ variant: "secondary" })}
          >
            Deploy a repository here
          </A>
        </CardContent>
      </Card>
    </Show>
  );
}
