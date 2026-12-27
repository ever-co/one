import { ApiProblem } from "@ever-one/plugin-sdk";
import { describe, expect, it } from "vitest";
import { NO_STRING } from "./test/hostile";
import {
  actKey,
  actProblem,
  logLines,
  notOffered,
  OPERATE_REASON,
  stateAnswer,
  verbButtons,
} from "./verbs";

const problem = (status: number, reason: string, detail: string) =>
  new ApiProblem(status, reason.replace(/_/g, "-"), reason, `${reason}: ${detail}`);

describe("the verbs of an adopted thing", () => {
  const all = ["status", "logs", "start", "stop", "restart", "reload", "exec", "backup"];
  const free = { canOperate: true, readOff: null, controlOff: null };

  it("offers the recorded verbs in the page's order, and names the rest", () => {
    const buttons = verbButtons(["restart", "status", "exec", "logs"], free);
    expect(buttons.map((b) => [b.label, b.changes, b.disabled])).toEqual([
      ["Status", false, null],
      ["Logs", false, null],
      ["Restart", true, null],
    ]);
    expect(notOffered(all)).toBe("run a command, back up");
    // Whatever shape the verbs came in, only words are buttons.
    expect(verbButtons({ status: true }, free)).toEqual([]);
    expect(verbButtons(["status", NO_STRING, 5], free).map((b) => b.verb)).toEqual(["status"]);
  });

  it("disables a change without discovery:operate, and every change when the server says so", () => {
    const member = verbButtons(all, { ...free, canOperate: false });
    expect(member.filter((b) => b.disabled).map((b) => b.verb)).toEqual([
      "start",
      "stop",
      "restart",
      "reload",
    ]);
    expect(member.find((b) => b.verb === "stop")?.disabled).toBe(OPERATE_REASON);
    const off = verbButtons(all, { ...free, controlOff: "set ONE_AGENT_ADOPTED=control" });
    expect(off.find((b) => b.verb === "restart")?.disabled).toBe("set ONE_AGENT_ADOPTED=control");
    expect(off.find((b) => b.verb === "logs")?.disabled, "control: a read stays").toBeNull();
    const reading = verbButtons(all, { ...free, readOff: "set ONE_AGENT_ADOPTED=read" });
    expect(reading.every((b) => b.disabled === "set ONE_AGENT_ADOPTED=read")).toBe(true);
  });

  it("says each refusal in words and what it means for the other buttons", () => {
    const changesOff = actProblem("stop", problem(501, "source_unsupported", "set it to control."));
    expect([changesOff.disable, changesOff.text]).toEqual(["changes", "Set it to control."]);
    expect(actProblem("status", problem(501, "source_unsupported", "x")).disable).toBe("all");
    const unconfirmed = actProblem("restart", problem(504, "act_unconfirmed", "no answer"));
    expect(unconfirmed.text).toContain("check its status before trying again");
    expect(unconfirmed.disable).toBeNull();
    expect(actProblem("restart", problem(503, "source_offline", "x")).title).toBe(
      "The place is offline",
    );
    expect(actProblem("restart", problem(403, "forbidden", "x")).text).toBe(OPERATE_REASON);
    expect(actProblem("status", problem(404, "not_found", "x")).disable).toBe("all");
    expect(actProblem("status", new Error("boom")).title).toBe("Not done");
  });

  it("reads the place's answers as text only", () => {
    expect(stateAnswer({ state: "running", since: 5, detail: NO_STRING })).toEqual({
      state: "running",
      since: "5",
      detail: '{"toString":0}',
    });
    expect(stateAnswer("nonsense").state).toBe("");
    expect(logLines({ lines: ["a", 2, null, { b: 1 }] })).toEqual(["a", "2", "", '{"b":1}']);
    expect(logLines({ lines: "not a list" })).toEqual([]);
  });

  it("names an act within the 64 characters the API takes", () => {
    const key = actKey("0123e4567-e89b-12d3-a456-426614174000");
    expect(key.startsWith("console-")).toBe(true);
    expect(key.length).toBeLessThanOrEqual(64);
    expect(/^[\x21-\x7e]+$/.test(key)).toBe(true);
  });
});

describe("a place that will not act on an adopted thing", () => {
  it("says so with the place's reasons, and nothing more is asked", () => {
    const refused = problem(
      422,
      "aliases_refused",
      "the place will not act on this adopted object, so `status` was not asked for: a part of the host itself",
    );
    const p = actProblem("status", refused);
    expect(p.title).toBe("Its place will not act on it");
    expect(p.text).toMatch(/a part of the host itself/);
    expect(p.disable).toBe("all");
  });
});
