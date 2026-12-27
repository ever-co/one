/// <reference types="node" />
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { eventWords, type ItemEvent } from "./model";
import { byWeight, KNOWN_CODES, noteLabel, noteWords } from "./notes";

/** The note codes the platform's documentation lists in its Notes table. */
function documentedCodes(): string[] {
  // Tests run from the package's folder.
  const doc = readFileSync(join(process.cwd(), "../../../docs/platform/discovery.md"), "utf8");
  const section = doc.split(/^## Notes$/m)[1]?.split(/^## /m)[0] ?? "";
  const codes = new Set<string>();
  for (const line of section.split(/\r?\n/)) {
    const first = line.startsWith("|") ? (line.split("|")[1] ?? "") : "";
    for (const match of first.matchAll(/`([a-z_]+\.[a-z_]+)`/g)) codes.add(match[1] as string);
  }
  return [...codes].sort();
}

describe("the note dictionary", () => {
  it("has words for every code the documentation lists", () => {
    const codes = documentedCodes();
    // Control: the table was read (it lists eleven codes today).
    expect(codes.length).toBeGreaterThanOrEqual(11);
    expect(codes.filter((code) => !KNOWN_CODES.includes(code))).toEqual([]);
    for (const code of codes) {
      const words = noteWords({ code, level: "warning" });
      expect(words.label, code).not.toBe(code);
      expect(words.explain.length, code).toBeGreaterThan(20);
    }
    // And the documentation lists every code the dictionary words.
    expect(KNOWN_CODES.filter((code) => !codes.includes(code))).toEqual([]);
  });

  it("shows an unknown code as itself", () => {
    const words = noteWords({ code: "disk.almost_full", level: "warning" });
    expect(words.label).toBe("disk.almost_full");
    expect(words.tone).toBe("warning");
    expect(noteWords({ code: "x.y" }).tone).toBe("info");
  });

  it("says a database port on every address may be reachable, and that nothing checked it", () => {
    // Spec 080: without the server's firewall read, the verdict is `unknown`; a note from before
    // the verdict (no `exposure`) reads the same.
    for (const data of [{ port: 5432, exposure: "unknown" }, { port: 5432 }]) {
      const db = noteWords({ code: "port.public", level: "critical", data }, "database");
      expect(db.label).toBe("May be reachable from the internet");
      expect(db.tone).toBe("danger");
      expect(db.explain).toContain("Port 5432 listens on every address");
      expect(db.explain).toContain("whether it is reachable from outside was not checked");
      expect(db.explain).toContain("database");
    }
    const web = noteWords(
      { code: "port.public", level: "info", data: { port: 443, exposure: "unknown" } },
      "listener",
    );
    expect(web.label).toBe("Listens on every address");
    expect(web.tone).toBe("info");
    expect(web.explain).toContain("was not checked");
  });

  it("says a port the firewall lets everyone reach is reachable, and a provider may still block it", () => {
    const db = noteWords(
      { code: "port.public", level: "critical", data: { port: 5432, exposure: "public" } },
      "database",
    );
    expect(db.label).toBe("Reachable from the internet");
    expect(db.tone).toBe("danger");
    expect(db.explain).toContain("Port 5432 is reachable from outside");
    expect(db.explain).toContain("A provider firewall the platform cannot see may still block it.");
    const web = noteWords(
      { code: "port.public", level: "info", data: { port: 443, exposure: "public" } },
      "listener",
    );
    expect(web.label).toBe("Open to other machines");
    expect(web.explain).toContain("may still block it");
  });

  it("words a cluster's note without a port or a cause", () => {
    const pub = noteWords(
      { code: "port.public", level: "critical", data: { port: 5432, exposure: "public" } },
      "database",
      "kubernetes",
    );
    expect(pub.label).toBe("Reachable from the internet");
    expect(pub.explain).toContain("reachable from outside the cluster");
    expect(pub.explain).not.toContain("firewall lets everyone in");
    expect(pub.explain).not.toContain("5432");
    const unknown = noteWords(
      { code: "port.public", level: "critical", data: { port: 5432, exposure: "unknown" } },
      "database",
      "kubernetes",
    );
    expect(unknown.label).toBe("May be reachable from the internet");
    expect(unknown.explain).toContain("a node port");
    expect(unknown.explain).not.toContain("5432");
    expect(unknown.explain).not.toContain("listens on every address");
    // The control: a server's note names its port.
    const host = noteWords(
      { code: "port.public", level: "critical", data: { port: 5432, exposure: "unknown" } },
      "database",
      "agent",
    );
    expect(host.explain).toContain("Port 5432 listens on every address");
  });

  it("says a database's reach is not known when the cluster's Services could not be read", () => {
    const words = noteWords({ code: "exposure.unread", level: "info" }, "database", "kubernetes");
    expect(words.label).toBe("Reach not known");
    expect(words.tone).toBe("info");
    expect(words.explain).toBe(
      "The cluster's Services could not be read with this connection, so whether it is reachable from outside is not known.",
    );
  });

  it("fills a note's sentence from its data", () => {
    expect(noteWords({ code: "certificate.expiring", data: { days: 1 } }).explain).toContain(
      "ends in 1 day.",
    );
    expect(noteWords({ code: "manager.observe_only", data: { manager: "pm2" } }).explain).toContain(
      "kept running by pm2",
    );
  });

  it("puts what matters most first", () => {
    const sorted = byWeight([
      { code: "backup.unknown", level: "info" },
      { code: "port.public", level: "critical" },
      { code: "restart.none", level: "warning" },
    ]);
    expect(sorted.map((n) => n.code)).toEqual(["port.public", "restart.none", "backup.unknown"]);
  });
});

describe("a noted entry in an item's history", () => {
  const noted = (changed: unknown): ItemEvent =>
    ({ kind: "noted", changed, first_scan: false, scan: "scn_1", at: null }) as ItemEvent;

  it("names each note by its badge", () => {
    expect(eventWords(noted(["certificate.expiring"]), noteLabel)).toBe(
      "Noted: Certificate expiring",
    );
    expect(eventWords(noted(["restart.none", "health.failing"]), noteLabel)).toBe(
      "Noted: Won't restart, Health check failing",
    );
    // A code the console has no words for shows as itself.
    expect(eventWords(noted(["disk.almost_full"]), noteLabel)).toBe("Noted: disk.almost_full");
  });

  it("words the note a rollout raises on a Kubernetes workload", () => {
    expect(eventWords(noted(["workload.degraded"]), noteLabel)).toBe("Noted: Replicas not ready");
    const words = noteWords({ code: "workload.degraded", level: "warning" });
    expect(words.tone).toBe("warning");
    expect(words.explain).toContain("Some replicas are not ready");
  });

  it("says Noted when it names no note, and shows a hostile code as text", () => {
    expect(eventWords(noted([]), noteLabel)).toBe("Noted");
    expect(eventWords(noted(null), noteLabel)).toBe("Noted");
    const rlo = String.fromCharCode(0x202e);
    expect(eventWords(noted([`x.${rlo}evil`, { toString: 0 }]), noteLabel)).toBe(
      'Noted: x.evil, {"toString":0}',
    );
  });

  it("shows the codes as they are without the dictionary", () => {
    expect(eventWords(noted(["certificate.expiring"]))).toBe("Noted: certificate.expiring");
  });
});
