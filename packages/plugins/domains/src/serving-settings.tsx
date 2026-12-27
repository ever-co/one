import { api, can, problemMessage } from "@ever-one/plugin-sdk";
import { NativeSelect, Switch, toast } from "@ever-one/ui";
import { createSignal, Show } from "solid-js";

/** A domain's `www`/apex setting (spec H06). */
export type Redirect = "none" | "to-www" | "to-apex";

const action = (name: string, input: Record<string, unknown>) =>
  api.post(`/v1/actions/${name}`, { input });

/**
 * How a verified domain's hosts are served on the servers (spec H06 decision 7): HSTS for a year,
 * and the `www`/apex redirect. Each change reaches the servers without a deploy.
 */
export function ServingSettings(props: {
  name: string;
  hsts: boolean;
  redirect: string;
  onChange: () => void;
}) {
  const [busy, setBusy] = createSignal(false);
  const id = () => `redirect-${props.name}`;
  const run = async (name: string, input: Record<string, unknown>, done: string) => {
    setBusy(true);
    try {
      await action(name, input);
      toast(done, { description: "The servers follow within seconds.", tone: "success" });
      props.onChange();
    } catch (error) {
      toast("Could not change it", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <div class="flex flex-wrap items-center gap-x-6 gap-y-2 text-sm">
      <Switch
        label="HSTS (browsers keep to HTTPS for a year)"
        checked={props.hsts}
        disabled={busy() || !can("domains:write")}
        onChange={(on) =>
          void run("domains.hsts", { name: props.name, on }, on ? "HSTS on" : "HSTS off")
        }
      />
      <Show when={!props.name.startsWith("*.")}>
        <label class="inline-flex items-center gap-2" for={id()}>
          <span class="text-muted-foreground">www and apex</span>
          <NativeSelect
            id={id()}
            value={props.redirect}
            disabled={busy() || !can("domains:write")}
            onChange={(e) =>
              void run(
                "domains.redirect",
                { name: props.name, mode: e.currentTarget.value as Redirect },
                "Redirect saved",
              )
            }
          >
            <option value="none">Serve as bound</option>
            <option value="to-www">Send to www</option>
            <option value="to-apex">Send to the apex</option>
          </NativeSelect>
        </label>
      </Show>
    </div>
  );
}
