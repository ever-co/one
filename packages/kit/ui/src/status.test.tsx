import { render, screen } from "@solidjs/testing-library";
import { describe, expect, it } from "vitest";
import { StatusChip, type StatusDomain, type StatusTone, statusStates, statusView } from "./index";

const TONES: StatusTone[] = ["neutral", "info", "progress", "success", "warning", "danger"];
const DOMAINS: StatusDomain[] = ["resource", "deployment", "build", "run", "program", "step"];

describe("the status vocabulary", () => {
  it("gives every known state a label and one of the six tones", () => {
    for (const domain of DOMAINS) {
      const states = statusStates(domain);
      expect(states.length).toBeGreaterThan(0);
      for (const state of states) {
        const view = statusView(domain, state);
        expect(view.label, `${domain}/${state}`).toMatch(/^[A-Z]/);
        expect(TONES, `${domain}/${state}`).toContain(view.tone);
      }
    }
  });

  it("says the same thing for the same idea in every domain", () => {
    // Work in flight is `progress`, a failure is `danger`, a good end is `success`, whoever owns it.
    expect(statusView("resource", "deploying").tone).toBe("progress");
    expect(statusView("deployment", "building").tone).toBe("progress");
    expect(statusView("build", "running").tone).toBe("progress");
    expect(statusView("run", "running").tone).toBe("progress");
    expect(statusView("program", "running").tone).toBe("progress");
    expect(statusView("step", "active").tone).toBe("progress");
    for (const [domain, state] of [
      ["resource", "failed"],
      ["deployment", "error"],
      ["build", "failed"],
      ["run", "failed"],
      ["program", "failed"],
      ["step", "failed"],
    ] as [StatusDomain, string][]) {
      expect(statusView(domain, state)).toMatchObject({ label: "Failed", tone: "danger" });
    }
    expect(statusView("resource", "running").tone).toBe("success");
    expect(statusView("deployment", "ready").tone).toBe("success");
    expect(statusView("build", "done").tone).toBe("success");
    expect(statusView("run", "succeeded").tone).toBe("success");
    expect(statusView("program", "succeeded").tone).toBe("success");
  });

  it("tells a resource at rest from a stopped or held one", () => {
    expect(statusView("resource", "asleep")).toEqual({
      label: "Asleep",
      tone: "neutral",
      icon: "asleep",
    });
    expect(statusView("resource", "paused")).toMatchObject({ label: "Paused", icon: "paused" });
    expect(statusView("resource", "stopped").icon).toBe("stopped");
  });

  it("is honest about a resource with nowhere to run", () => {
    expect(statusView("resource", "pending-target")).toEqual({
      label: "Waiting for a target",
      tone: "neutral",
      icon: "dashed",
    });
  });

  it("reads a state it does not know as itself, and never a table's inherited key", () => {
    expect(statusView("build", "paused")).toEqual({
      label: "paused",
      tone: "neutral",
      icon: "dot",
    });
    expect(statusView("resource", "__proto__").label).toBe("__proto__");
    expect(statusView("resource", "constructor").tone).toBe("neutral");
    expect(statusView("program", undefined).label).toBe("Unknown");
    expect(statusView("program", 7).label).toBe("Unknown");
  });
});

describe("StatusChip", () => {
  it("shows the state's words and an icon, never colour alone", () => {
    render(() => <StatusChip domain="resource" state="degraded" />);
    const chip = screen.getByText("Degraded");
    expect(chip.getAttribute("data-status-tone")).toBe("warning");
    // The icon is decoration: the words carry the state.
    const icon = chip.querySelector("svg");
    expect(icon).not.toBeNull();
    expect(icon?.getAttribute("aria-hidden")).toBe("true");
  });

  it("takes a tone and a label for a state outside the vocabulary", () => {
    render(() => <StatusChip tone="progress" label="Converging" detail="1/2" />);
    const chip = screen.getByText("Converging");
    expect(chip.getAttribute("data-status-tone")).toBe("progress");
    expect(chip.textContent).toContain("1/2");
  });

  it("lets a caller relabel a known state and keeps its tone", () => {
    render(() => <StatusChip domain="program" state="waiting" label="Waiting for a person" />);
    expect(screen.getByText("Waiting for a person").getAttribute("data-status-tone")).toBe("info");
  });
});
