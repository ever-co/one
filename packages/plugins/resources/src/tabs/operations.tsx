import { A, type ResourceTabProps } from "@ever-one/plugin-sdk";
import { ProgramTimeline } from "@ever-one/programs";
import { Section } from "@ever-one/ui";

/**
 * The Operations tab: the newest long-running operation acting on this resource (a rollout, a
 * move, a destroy), step by step and live. The timeline says so when none has run.
 */
export default function OperationsTab(props: ResourceTabProps) {
  return (
    <Section
      title="Latest operation"
      description="Long-running work on this resource. It survives restarts and resumes where it stopped."
      actions={
        <A
          href="/operations"
          class="shrink-0 text-sm text-primary underline-offset-4 hover:underline"
        >
          All operations
        </A>
      }
    >
      <ProgramTimeline subject={props.resource.id} />
    </Section>
  );
}
