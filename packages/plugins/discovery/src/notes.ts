/**
 * The words of every note a scan attaches (spec 080 decision 12: a note is a code with data, and
 * the surface that shows it words it). One dictionary, so the badge and its explanation say the
 * same thing everywhere; a code the console does not know yet shows as itself.
 */
import { lookup, type Note, placeWord, record, text } from "./model";

export type NoteTone = "info" | "warning" | "danger";

export interface NoteWords {
  /** The badge: two to four words. */
  label: string;
  /** What it means and what to do, in a sentence or two. */
  explain: string;
  tone: NoteTone;
}

/** What a note's sentence may use of its own data and of the item it is on. */
interface Context {
  data: Record<string, unknown>;
  critical: boolean;
  /** The item's kind (`database`, `container`, …). */
  kind: string;
  /** Whether the item is in a cluster (its place's kind). */
  cluster: boolean;
}

const port = (data: Record<string, unknown>) => {
  const value = text(data.port);
  return value ? `Port ${value}` : "Its port";
};

const DICTIONARY: Record<string, (c: Context) => Omit<NoteWords, "tone"> & { tone?: NoteTone }> = {
  "restart.none": () => ({
    label: "Won't restart",
    explain:
      "Nothing restarts it: after the server reboots or it stops, it stays down until someone starts it.",
    tone: "warning",
  }),
  // Spec 080: the note carries the exposure verdict. Only `public` means it was found reachable
  // from outside; anything else (`unknown`, or a note from before the verdict) means nothing
  // checked. In a cluster, the note's port is the pod's, not the node port or the load balancer's,
  // so the words name no port and no cause.
  "port.public": (c) => {
    const store = c.kind === "database" ? "database" : "data store";
    if (c.cluster) {
      const provider = "A provider firewall the platform cannot see may still block it.";
      return c.data.exposure === "public"
        ? {
            label: "Reachable from the internet",
            explain: `This ${store} is reachable from outside the cluster: anyone who finds its address can try to connect to it. ${provider}`,
            tone: "danger",
          }
        : {
            label: "May be reachable from the internet",
            explain: `This ${store} may be reachable from outside the cluster (a node port, a load balancer, or the node's own network), and nothing checked whether it is. If it is, anyone who finds its address can try to connect to it.`,
            tone: "danger",
          };
    }
    if (c.data.exposure === "public") {
      const provider = "A provider firewall the platform cannot see may still block it.";
      return c.critical
        ? {
            label: "Reachable from the internet",
            explain: `${port(c.data)} is reachable from outside: the server's firewall lets everyone in, so anyone who finds the server can try to connect to this ${store}. ${provider}`,
            tone: "danger",
          }
        : {
            label: "Open to other machines",
            explain: `${port(c.data)} is reachable from outside: the server's firewall lets everyone in. ${provider}`,
            tone: "info",
          };
    }
    return c.critical
      ? {
          label: "May be reachable from the internet",
          explain: `${port(c.data)} listens on every address; whether it is reachable from outside was not checked. If it is, anyone who finds the server can try to connect to this ${store}.`,
          tone: "danger",
        }
      : {
          label: "Listens on every address",
          explain: `${port(c.data)} listens on every address; whether it is reachable from outside was not checked.`,
          tone: "info",
        };
  },
  // A cluster's Services could not be read, so its reach is not known; this note stands in for
  // `port.public`, which is not written for want of a read.
  "exposure.unread": () => ({
    label: "Reach not known",
    explain:
      "The cluster's Services could not be read with this connection, so whether it is reachable from outside is not known.",
    tone: "info",
  }),
  "certificate.expiring": (c) => ({
    label: "Certificate expiring",
    explain:
      typeof c.data.days === "number"
        ? `The certificate ends in ${c.data.days} day${c.data.days === 1 ? "" : "s"}. Check that its renewal works.`
        : "The certificate ends within 21 days. Check that its renewal works.",
    tone: "warning",
  }),
  "certificate.expired": () => ({
    label: "Certificate expired",
    explain:
      "The certificate has ended: browsers refuse the sites that use it until it is renewed.",
    tone: "danger",
  }),
  "binary.deleted": () => ({
    label: "Program replaced",
    explain:
      "The program on disk was replaced or removed after this process started: it still runs the old one until it restarts.",
    tone: "warning",
  }),
  "health.failing": () => ({
    label: "Health check failing",
    explain: "The container's own health check fails.",
    tone: "warning",
  }),
  "stack.degraded": () => ({
    label: "Partly running",
    explain: "Some of the stack's containers do not run.",
    tone: "warning",
  }),
  "workload.degraded": () => ({
    label: "Replicas not ready",
    explain:
      "Some replicas are not ready, so it runs below the count it asks for. A rollout or a drained node does this for a while; if it stays, look at the replicas that are not ready.",
    tone: "warning",
  }),
  "manager.observe_only": (c) => ({
    label: "Status only",
    explain:
      typeof c.data.manager === "string" && text(c.data.manager) && c.data.manager !== "unknown"
        ? `It is kept running by ${text(c.data.manager)}, which Ever One can watch but not drive: adopted, it shows its status and history, and cannot be started or stopped from here.`
        : "It was started by hand or by something Ever One can watch but not drive: adopted, it shows its status and history, and cannot be started or stopped from here.",
    tone: "info",
  }),
  "backup.unknown": () => ({
    label: "No known backup",
    explain: "Nothing Ever One knows of backs this database up.",
    tone: "info",
  }),
  "found.failed": () => ({
    label: "Failing when found",
    explain:
      "It was already failing when Ever One first looked, so nobody was told: it is not something that broke since.",
    tone: "warning",
  }),
};

/** The codes the dictionary words (the docs' notes table lists the same ones). */
export const KNOWN_CODES = Object.keys(DICTIONARY);

const LEVEL_TONE: Record<string, NoteTone> = {
  info: "info",
  warning: "warning",
  critical: "danger",
};

/** A note in words, on an item of `kind`. A code the console does not know shows as itself. */
export function noteWords(note: Note, kind = "", place = ""): NoteWords {
  const critical = note.level === "critical";
  const entry = lookup(DICTIONARY, note.code);
  const levelTone = lookup(LEVEL_TONE, note.level) ?? "info";
  if (!entry) {
    return {
      label: text(note.code) || "note",
      explain: "The scan noted this; the console has no words for it yet.",
      tone: levelTone,
    };
  }
  const cluster = placeWord(text(place)) === "cluster";
  const words = entry({ data: record(note.data), critical, kind: text(kind), cluster });
  // The scan's level decides when it is stronger than the dictionary's default.
  const tone = critical ? "danger" : (words.tone ?? levelTone);
  return { label: words.label, explain: words.explain, tone };
}

/** A note's badge by its code alone ("Certificate expiring"), as an item's history names it. */
export function noteLabel(code: string): string {
  return noteWords({ code }).label;
}

/** Notes worst first: what should be read first comes first. */
export function byWeight(notes: Note[]): Note[] {
  const weight = (n: Note) => (n.level === "critical" ? 0 : n.level === "warning" ? 1 : 2);
  return [...notes].sort((a, b) => weight(a) - weight(b));
}
