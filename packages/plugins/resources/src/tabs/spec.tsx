import type { ResourceTabProps } from "@ever-one/plugin-sdk";
import { CodeView, CopyAsCli } from "@ever-one/ui";
import type { Resource } from "../shared";

/** The Spec tab: what the resource is asked to be, as stored (references only, never secret values). */
export default function SpecTab(props: ResourceTabProps) {
  const r = () => props.resource as Resource;
  return (
    <div class="space-y-3">
      <p class="text-sm text-muted-foreground">
        Change {r().generation} of what this resource is asked to be, in schema version{" "}
        {r().spec_version}: it names secrets and other resources' outputs, and never holds a secret
        value.
      </p>
      <CodeView label="Spec" value={r().spec} heightClass="max-h-[60vh]" />
      <CopyAsCli command={`ever-one resources get ${r().id} --json`} />
    </div>
  );
}
