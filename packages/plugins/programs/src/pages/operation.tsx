import { A, api, me, useBreadcrumb, useLiveQuery, useParams } from "@ever-one/plugin-sdk";
import {
  kindLabel,
  ProgramTimeline,
  type ProgramView,
  subjectHref,
  topicFor,
} from "@ever-one/programs";
import {
  Card,
  CardContent,
  CodeView,
  CopyAsCli,
  Copyable,
  formatDateTime,
  Loaded,
  PageHeader,
  Section,
} from "@ever-one/ui";
import ArrowLeft from "lucide-solid/icons/arrow-left";
import Workflow from "lucide-solid/icons/workflow";
import { type JSX, Show } from "solid-js";

function Fact(props: { term: string; children: JSX.Element }) {
  return (
    <div class="flex items-start justify-between gap-4 border-b border-border py-2 text-sm last:border-0">
      <dt class="shrink-0 text-muted-foreground">{props.term}</dt>
      <dd class="min-w-0 text-right font-medium">{props.children}</dd>
    </div>
  );
}

/** One operation: what it is, what it acts on, its live timeline, and how it ended. */
export default function OperationPage() {
  const params = useParams<{ programId: string }>();
  const [program] = useLiveQuery(
    () => api.get<ProgramView>(`/v1/programs/${encodeURIComponent(params.programId)}`),
    () => {
      const workspace = me()?.workspace?.id;
      return workspace ? [topicFor(workspace)] : [];
    },
  );
  useBreadcrumb(() => {
    const p = program.error ? undefined : program();
    return [{ label: p ? kindLabel(p.kind) : params.programId }];
  });

  return (
    <>
      <A
        href="/operations"
        class="mb-4 inline-flex items-center gap-1 text-xs text-muted-foreground hover:text-foreground lg:hidden"
      >
        <ArrowLeft class="h-3 w-3" /> Operations
      </A>
      <Loaded
        resource={program}
        subject="this operation"
        problemLevel={1}
        notFound={{
          title: "Operation not found",
          description: "It may belong to another team, or the link is wrong.",
        }}
      >
        {(p) => (
          <>
            <PageHeader
              docs="platform/operations"
              title={kindLabel(p().kind)}
              description={`${p().kind} · started ${formatDateTime(p().created_at)}`}
              icon={<Workflow class="h-4 w-4" />}
            />
            <div class="grid gap-4 @4xl/main:grid-cols-5">
              <div class="@4xl/main:col-span-3">
                <Card>
                  <CardContent class="pt-5">
                    <ProgramTimeline program={p().id} />
                  </CardContent>
                </Card>
              </div>
              <div class="space-y-4 @4xl/main:col-span-2">
                <Section title="Details" class="mb-0">
                  <dl>
                    <Fact term="Id">
                      <Copyable value={p().id} label="operation id" />
                    </Fact>
                    <Fact term="Acting on">
                      <Show
                        when={p().subject}
                        fallback={<span class="font-normal text-muted-foreground">The team</span>}
                      >
                        {(s) => (
                          <Show
                            when={subjectHref(s())}
                            fallback={<span class="font-mono">{s()}</span>}
                          >
                            {(href) => (
                              <A href={href()} class="font-mono text-primary hover:underline">
                                {s()}
                              </A>
                            )}
                          </Show>
                        )}
                      </Show>
                    </Fact>
                    <Fact term="Part of">{p().owner_plugin}</Fact>
                    <Fact term="Attempts">{p().attempts}</Fact>
                    <Show when={p().deadline_at}>
                      {(at) => <Fact term="Deadline">{formatDateTime(at())}</Fact>}
                    </Show>
                    <Show when={p().ended_at}>
                      {(at) => <Fact term="Ended">{formatDateTime(at())}</Fact>}
                    </Show>
                  </dl>
                </Section>
                <Show when={p().outcome !== null && p().outcome !== undefined}>
                  <CodeView label="Outcome" value={p().outcome} />
                </Show>
                <CopyAsCli command={`ever-one programs events ${p().id}`} />
              </div>
            </div>
          </>
        )}
      </Loaded>
    </>
  );
}
