import Ban from "lucide-solid/icons/ban";
import Circle from "lucide-solid/icons/circle";
import CircleCheck from "lucide-solid/icons/circle-check";
import CircleDashed from "lucide-solid/icons/circle-dashed";
import CirclePause from "lucide-solid/icons/circle-pause";
import CircleStop from "lucide-solid/icons/circle-stop";
import CircleX from "lucide-solid/icons/circle-x";
import Clock from "lucide-solid/icons/clock";
import LoaderCircle from "lucide-solid/icons/loader-circle";
import Moon from "lucide-solid/icons/moon";
import TriangleAlert from "lucide-solid/icons/triangle-exclamation-point";
import type { JSX } from "solid-js";
import { Dynamic } from "solid-js/web";
import { cn } from "./cn";
import {
  type StatusDomain,
  type StatusIcon,
  type StatusTone,
  statusView,
  toneIcon,
} from "./status-vocabulary";

const TONES: Record<StatusTone, string> = {
  neutral: "bg-surface-secondary text-muted-foreground",
  info: "bg-info/10 text-blue-600 dark:text-blue-400",
  progress: "bg-primary/10 text-primary",
  success: "bg-success/15 text-emerald-700 dark:text-emerald-400",
  warning: "bg-warning/15 text-amber-700 dark:text-amber-400",
  danger: "bg-destructive/10 text-destructive",
};

const ICONS: Record<StatusIcon, (props: { class?: string }) => JSX.Element> = {
  dot: Circle,
  dashed: CircleDashed,
  clock: Clock,
  spinner: LoaderCircle,
  check: CircleCheck,
  warning: TriangleAlert,
  error: CircleX,
  stopped: CircleStop,
  canceled: Ban,
  asleep: Moon,
  paused: CirclePause,
};

/**
 * A state as the console shows it everywhere: an icon and the words, tinted by one of six tones;
 * never colour alone (spec 046 decision 20). Either name the state (`domain` + `state`, looked up
 * in the shared vocabulary) or give the `tone` and `label` yourself for a state of your own.
 */
export function StatusChip(props: {
  domain?: StatusDomain;
  state?: string;
  tone?: StatusTone;
  label?: string;
  /** Replaces the icon of the state or tone. */
  icon?: StatusIcon;
  /** More words after the label ("2/3"). */
  detail?: string;
  class?: string;
}) {
  const view = () => {
    const known = props.domain ? statusView(props.domain, props.state) : null;
    const tone = props.tone ?? known?.tone ?? "neutral";
    return {
      tone,
      label: props.label ?? known?.label ?? props.state ?? "Unknown",
      icon: props.icon ?? (props.tone ? toneIcon(tone) : (known?.icon ?? toneIcon(tone))),
    };
  };
  return (
    <span
      data-status-tone={view().tone}
      class={cn(
        "inline-flex items-center gap-1 whitespace-nowrap rounded-full px-2 py-0.5 text-xs font-medium",
        TONES[view().tone],
        props.class,
      )}
    >
      <Dynamic
        component={ICONS[view().icon]}
        class={cn(
          "h-3 w-3 shrink-0",
          view().icon === "spinner" && "motion-safe:animate-spin",
          view().icon === "dot" && "fill-current",
        )}
      />
      {view().label}
      {props.detail ? <span class="font-normal opacity-80">· {props.detail}</span> : null}
    </span>
  );
}
