/**
 * The account's card at the head of its Found page (spec 081 §7.2, a `foundHeaders` region): the
 * provider and the account there, the connection's state and what it reads, when it was last
 * verified, Verify and Disconnect. Scanning is the page's own "Scan now" (discovery's), which
 * scans the account through the same action, so the card has no second button for it.
 */
import { can, type FoundPlace, me, useLiveQuery, useNavigate } from "@ever-one/plugin-sdk";
import { Alert, Button, Card, StatusChip, toast } from "@ever-one/ui";
import { createResource, createSignal, Show } from "solid-js";
import { accounts, say } from "./api";
import {
  ago,
  type Connection,
  ERASE_FAILING,
  mayDisconnect,
  providerTitle,
  stateAdvice,
  stateView,
} from "./model";
import { Disconnect, focusSoon, KindChips, READ_ONLY, useNow } from "./parts";

export default function AccountCard(props: { place: FoundPlace }) {
  const navigate = useNavigate();
  const topics = () => {
    const workspace = me()?.workspace.id;
    return workspace ? [`accounts:${workspace}`] : [];
  };
  // "Last verified" moves on while the page stays open.
  const [now, touch] = useNow();
  const [connection, { refetch }] = useLiveQuery(async () => {
    const read = await accounts.get(props.place.id);
    touch();
    return read;
  }, topics);
  const [catalog] = createResource(() => accounts.providers().catch(() => null));
  const [verifying, setVerifying] = createSignal(false);
  const [leaving, setLeaving] = createSignal<Connection | null>(null);

  const verify = async (c: Connection) => {
    if (verifying()) return;
    setVerifying(true);
    try {
      const after = await accounts.verify(c.id);
      const view = stateView(after.state);
      toast(`Verified: ${view.label}`, {
        tone: after.state === "ok" ? "success" : "danger",
        description: stateAdvice(after) || "The credential reads what it read when connected.",
      });
      refetch();
    } catch (e) {
      toast("Not verified", { tone: "danger", description: say(e) });
    } finally {
      setVerifying(false);
    }
    // The button was disabled while it waited: the focus goes back to it.
    focusSoon("[data-account-verify]");
  };

  return (
    // A place that is not a connection the person may read (gone, another team's) shows no card:
    // the page itself says what it can of the place.
    <Show when={!connection.error && connection.latest}>
      {(c) => {
        const view = () => stateView(c().state);
        return (
          <Card class="mb-6 p-4" data-account-card={c().id}>
            <div class="flex flex-wrap items-start justify-between gap-3">
              <div class="min-w-0 space-y-1">
                <p class="text-xs font-medium text-muted-foreground">
                  {providerTitle(c().provider, catalog()?.providers ?? [])}
                  <Show when={c().externalName || c().externalId}>
                    {" · "}
                    <span class="text-foreground">{c().externalName || c().externalId}</span>
                  </Show>
                </p>
                <div class="flex flex-wrap items-center gap-2">
                  <StatusChip tone={view().tone} label={view().label} icon={view().icon} />
                  <span class="text-xs text-muted-foreground">
                    Last verified {ago(c().verifiedAt, now())}
                  </span>
                </div>
              </div>
              <Show when={can("accounts:connect") && mayDisconnect(c())}>
                <div class="flex flex-wrap gap-2">
                  <Button
                    data-account-verify
                    variant="secondary"
                    size="sm"
                    loading={verifying()}
                    onClick={() => void verify(c())}
                  >
                    Verify
                  </Button>
                  <Button variant="ghost" size="sm" onClick={() => setLeaving(c())}>
                    Disconnect
                  </Button>
                </div>
              </Show>
            </div>
            <div class="mt-3">
              <KindChips readable={c().kindsReadable} missing={c().kindsMissing} />
            </div>
            <Show when={stateAdvice(c())}>
              {(advice) => (
                <Alert tone={c().state === "revoked" ? "danger" : "warning"} class="mt-3">
                  {advice()}
                </Alert>
              )}
            </Show>
            <Show when={c().eraseFailing}>
              <Alert tone="danger" class="mt-3">
                {ERASE_FAILING}
              </Alert>
            </Show>
            <p class="mt-3 text-xs text-muted-foreground" data-read-only>
              {READ_ONLY}
            </p>
            <Disconnect
              connection={leaving()}
              onOpenChange={(open) => {
                if (!open) setLeaving(null);
              }}
              onDone={() => {
                setLeaving(null);
                navigate("/accounts");
              }}
            />
          </Card>
        );
      }}
    </Show>
  );
}
