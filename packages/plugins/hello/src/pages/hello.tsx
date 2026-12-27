import { api, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Button,
  Card,
  CardContent,
  EmptyState,
  Input,
  PageHeader,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import Hand from "lucide-solid/icons/hand";
import { createSignal, For, Show } from "solid-js";

interface Greeting {
  id: number;
  name: string;
  created_at: string;
}

/** The reference page: a list that updates live when anyone, anywhere, greets someone. */
export default function HelloPage() {
  const [greetings, { mutate }] = useLiveQuery(
    () => api.get<Greeting[]>("/v1/hello/greetings"),
    () => ["hello:greetings"],
  );
  const [name, setName] = createSignal("");
  const [busy, setBusy] = createSignal(false);

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    if (!name().trim()) return;
    setBusy(true);
    try {
      const created = await api.post<Greeting>("/v1/hello/greetings", { name: name() });
      mutate([created, ...(greetings() ?? [])]);
      setName("");
    } catch (error) {
      toast("Could not greet", { description: String(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <PageHeader
        title="Hello"
        description="The reference plugin. Open this page in two tabs and greet someone — both update live."
        icon={<Hand class="h-4 w-4" />}
      />
      <Card class="mb-6">
        <CardContent class="pt-5">
          <form class="flex gap-3" onSubmit={submit}>
            <Input
              placeholder="Who should we greet?"
              value={name()}
              onInput={(e) => setName(e.currentTarget.value)}
              maxLength={64}
              aria-label="Name"
            />
            <Button type="submit" loading={busy()}>
              Greet
            </Button>
          </form>
        </CardContent>
      </Card>
      <Show
        when={(greetings() ?? []).length > 0}
        fallback={<EmptyState title="No greetings yet" description="Be the first." />}
      >
        <Table>
          <THead>
            <tr>
              <Th>Name</Th>
              <Th align="right">When</Th>
            </tr>
          </THead>
          <tbody>
            <For each={greetings()}>
              {(g) => (
                <Tr>
                  <Td>{g.name}</Td>
                  <Td align="right" class="tabular-nums text-muted-foreground">
                    {new Date(g.created_at).toLocaleTimeString()}
                  </Td>
                </Tr>
              )}
            </For>
          </tbody>
        </Table>
      </Show>
    </>
  );
}
