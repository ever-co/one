import { describe, expect, it } from "vitest";
import {
  cliCommand,
  defaultSource,
  deploysNothing,
  detectedOf,
  detectedOfFlow,
  emptyRequired,
  fixPlace,
  planInput,
  planOf,
  planRows,
  type Settings,
  type Source,
  sameChoices,
  shellWord,
  skippedWords,
  sourceOf,
} from "./model";
import {
  detected,
  detectedMonorepo,
  detectedWeb,
  flowView,
  planned,
  plannedWithoutDeploy,
} from "./test/deploys";

const d = () => detectedOf(detected());
const none = (): Settings => ({ sources: new Map() });
/** The sources chosen, by name. */
const chose = (o: Record<string, Source>) => new Map(Object.entries(o));

describe("copy as CLI never copies a value", () => {
  it("gives a typed value as --var NAME=-, read from standard input, and a generated one as --generate", () => {
    const s: Settings = { sources: chose({ DEBUG: "generated" }) };
    expect(cliCommand(d(), s)).toEqual({
      command: "ever-one deploy fake:acme/shop --var API_TOKEN=- --generate DEBUG",
      notes: [],
    });
  });

  it("gives one typed value on the command line and says what it cannot", () => {
    const s: Settings = {
      sources: chose({ DEBUG: "given", DATABASE_URL: "given" }),
      start: "node server.js",
    };
    const { command, notes } = cliCommand(d(), s);
    expect(command).toBe("ever-one deploy fake:acme/shop --var API_TOKEN=-");
    expect(command.match(/--var/g)).toHaveLength(1);
    expect(notes).toEqual([
      "It reads one value from standard input (API_TOKEN's, piped): set DEBUG, DATABASE_URL on the app afterwards.",
      "It does not change build or start commands.",
    ]);
  });

  it("quotes what a shell would read otherwise", () => {
    expect(shellWord("main")).toBe("main");
    expect(shellWord("feature/x y")).toBe("'feature/x y'");
    expect(shellWord("it's")).toBe(`'it'"'"'s'`);
    const { command } = cliCommand(d(), {
      sources: new Map(),
      ref: "release 1",
      name: "$(rm -rf ~)",
    });
    expect(command).toContain("--ref 'release 1'");
    expect(command).toContain("--name '$(rm -rf ~)'");
  });
});

describe("the settings as the plan reads them", () => {
  it("gives each variable the platform's source, a required one with none typed here", () => {
    const [token, debug, url] = d().variables;
    if (!token || !debug || !url) throw new Error("three variables");
    expect(sourceOf(token, d(), none())).toBe("given");
    expect(sourceOf(debug, d(), none())).toBe("default");
    expect(sourceOf(url, d(), none())).toBe("reference");
    // Without a database, its address is not referenced: the variable is typed here.
    expect(
      sourceOf(url, d(), { sources: chose({ DATABASE_URL: "reference" }), database: "none" }),
    ).toBe("given");
    expect(defaultSource({ ...debug, secretLike: true }, true)).toBe("generated");
  });

  it("sends only what differs from the detection, and never a value", () => {
    expect(planInput(d(), none())).toEqual({
      flow: "dfl_1",
      surface: "console",
      variables: { API_TOKEN: "given" },
    });
    expect(
      planInput(
        d(),
        {
          sources: chose({ DEBUG: "default", DATABASE_URL: "generated" }),
          ref: "main",
          port: 8080,
          database: "res_",
          domain: "generated",
          push: true,
          install: "npm ci",
          build: "npm run build",
        },
        "prj_1",
      ),
    ).toEqual({
      flow: "dfl_1",
      surface: "console",
      port: 8080,
      project: "prj_1",
      build: { build: "npm run build" },
      variables: { API_TOKEN: "given", DATABASE_URL: "generated" },
    });
    expect(
      planInput(d(), {
        sources: new Map(),
        database: "none",
        push: false,
        domain: "shop.example.com",
      }),
    ).toMatchObject({
      database: "none",
      push: false,
      domain: "shop.example.com",
      variables: { API_TOKEN: "given", DATABASE_URL: "given" },
    });
  });

  it("names the required variables left empty", () => {
    expect(emptyRequired(d(), none(), () => false)).toEqual(["API_TOKEN"]);
    expect(emptyRequired(d(), none(), (n) => n === "API_TOKEN")).toEqual([]);
    expect(emptyRequired(d(), { sources: new Map(), database: "none" }, () => false)).toEqual([
      "API_TOKEN",
      "DATABASE_URL",
    ]);
  });

  it("reads a hostile detection without throwing", () => {
    for (const answer of [
      null,
      1,
      "x",
      [],
      { detection: { variables: [null, 1, { name: 2 }], roots: "x" } },
    ]) {
      const read = detectedOf(answer);
      expect(read.variables).toEqual([]);
      expect(Array.isArray(read.roots)).toBe(true);
    }
  });
});

describe("the plan as the review reads it", () => {
  it("says when a plan deploys nothing, and why", () => {
    expect(deploysNothing(planOf(planned()))).toBeNull();
    expect(deploysNothing(planOf(plannedWithoutDeploy()))).toMatch(/no builder yet/);
  });

  it("shows each operation without a value, and the app's own default as left to it", () => {
    const rows = planRows(planOf(planned()));
    expect(rows.find((r) => r.target === "API_TOKEN")).toMatchObject({
      changes: ["value: the value you typed"],
    });
    expect(rows.find((r) => r.target === "DATABASE_URL")).toMatchObject({
      changes: ["value: from shop-db.url"],
    });
    expect(skippedWords({ op: "set_variable", subject: "DEBUG", reason: "app_default" })).toBe(
      "DEBUG: left to the app's own default",
    );
  });

  it("is blocked by a blocker even when the answer forgot to say so", () => {
    const p = planOf(
      planned({ findings: [{ code: "x", level: "blocker", subject: "", fix: "", next: "" }] }),
    );
    expect(p.blocked).toBe(true);
  });

  it("sends each fix to its part of the settings", () => {
    const f = (next: string, code = "c") => ({
      code,
      level: "blocker",
      subject: "",
      fix: "",
      next,
    });
    expect(fixPlace(f("set_variable"))).toEqual({ section: "variables" });
    expect(fixPlace(f("pick_port"))).toEqual({ section: "port" });
    expect(fixPlace(f("", "name.taken"))).toEqual({ section: "names" });
    expect(fixPlace(f("ask_operator"))).toBeNull();
  });

  const finding = (next: string) => ({ code: "c", level: "blocker", subject: "", fix: "", next });

  it("connecting a Git host opens the sources' connections, which detection reads", () => {
    expect(fixPlace(finding("connect_git"))).toEqual({ href: "/settings/git" });
  });

  it("a domain finding's fix opens the address", () => {
    expect(fixPlace(finding("verify_domain"))).toEqual({ section: "domain" });
  });

  it("a stack's port step is a plain message, never the app's variables", () => {
    expect(fixPlace(finding("set_port_values"))).toBeNull();
  });
});

describe("names, directories and detections read again", () => {
  it("a variable named __proto__ or constructor is sent by its name, as any other", () => {
    const named = detectedOf(
      detected({
        variables: [
          { name: "__proto__", required: true, has_default: false, secret_like: false },
          { name: "constructor", required: false, has_default: false, secret_like: false },
        ],
        wants: [],
      }),
    );
    const body = planInput(named, {
      sources: new Map<string, Source>([["constructor", "generated"]]),
    });
    expect(JSON.stringify(body.variables)).toBe('{"__proto__":"given","constructor":"generated"}');
  });

  it("no directory picked is not the repository's own, which is sent and copied as such", () => {
    const mono = detectedOf(detectedMonorepo(["", "apps/api"]));
    expect(mono.root).toBeNull();
    const s: Settings = { ...none(), root: "" };
    expect(planInput(mono, s)).toMatchObject({ root: "" });
    expect(cliCommand(mono, s).command).toContain("--root .");
  });

  it("a flow read again is its new detection, and the command line gives again what it was detected with", () => {
    const web = detectedOfFlow(flowView(detectedWeb(), { root: "apps/web", target: "tgt_1" }));
    expect(web.root).toBe("apps/web");
    expect(web.variables.map((v) => v.name)).toEqual(["API_TOKEN", "DEBUG", "DATABASE_URL"]);
    const s: Settings = { ...none(), root: "apps/web", target: "tgt_1" };
    // The flow holds the directory now: the plan does not detect again for it.
    expect(planInput(web, s)).not.toHaveProperty("root");
    expect(cliCommand(web, s).command).toBe(
      "ever-one deploy fake:acme/shop --root apps/web --target tgt_1 --var API_TOKEN=-",
    );
  });
});

describe("a builder changed on Detected", () => {
  /** The Node app detected again as a static site: the flow, asked for `static`. */
  const asStatic = () =>
    detectedOfFlow(
      flowView(
        detected({
          kind: "static",
          builder: "static",
          detected_builder: "detect",
          port: 8080,
        }),
        { builder: "static" },
      ),
    );

  it("reads the builders the detection may be built by, and the one its rules decided", () => {
    expect(d().builders).toEqual(["detect", "static"]);
    expect(d().detectedBuilder).toBe("detect");
    const again = asStatic();
    expect(again.builder).toBe("static");
    expect(again.detectedBuilder).toBe("detect");
    expect(again.asked.builder).toBe("static");
    // A detection that lists none (an image, a stack, a flow recorded before the field) offers none.
    expect(detectedOf(detected({ builders: undefined })).builders).toEqual([]);
  });

  it("is a detect field: sent when it differs and is offered, and copied as --builder", () => {
    const s: Settings = { ...none(), builder: "static" };
    expect(planInput(d(), s)).toMatchObject({ builder: "static" });
    expect(cliCommand(d(), s).command).toBe(
      "ever-one deploy fake:acme/shop --builder static --var API_TOKEN=-",
    );
    // The one it was detected with, or one this detection does not offer, is not sent.
    for (const builder of ["detect", "dockerfile"]) {
      expect(planInput(d(), { ...none(), builder })).not.toHaveProperty("builder");
      expect(cliCommand(d(), { ...none(), builder }).command).not.toContain("--builder");
    }
    // Detected with it: not sent again (it would detect again), and always copied.
    expect(planInput(asStatic(), s)).not.toHaveProperty("builder");
    expect(cliCommand(asStatic(), none()).command).toContain("--builder static");
    // Back to the detector's own: sent, so the plan detects again without the change.
    expect(planInput(asStatic(), { ...none(), builder: "detect" })).toMatchObject({
      builder: "detect",
    });
  });

  it("the detected builder goes back in place of one asked that the directory refuses, and another directory drops it", () => {
    // Asked for `static`, which this directory refuses: the detection is the rules' own, offered
    // alone, and the blocker says so.
    const refused = detectedOfFlow(
      flowView(detected({ builder: "detect", builders: ["detect"] }), { builder: "static" }),
    );
    expect(refused.builder).toBe("detect");
    expect(refused.asked.builder).toBe("static");
    // The detected one, picked back: sent, though the detection already says it.
    expect(planInput(refused, { ...none(), builder: "detect" })).toMatchObject({
      builder: "detect",
    });
    // Another directory: the command line drops the builder asked for the old one, as the plan
    // does; the same directory keeps it.
    expect(cliCommand(asStatic(), { ...none(), root: "apps/api" }).command).not.toContain(
      "--builder",
    );
    expect(cliCommand(asStatic(), none()).command).toContain("--builder static");
  });
});

describe("the target chosen, and two plan inputs compared", () => {
  it("the target chosen is sent only when it differs from what the flow was detected with, and is always copied", () => {
    const s: Settings = { ...none(), target: "tgt_1" };
    // Not detected with a target yet: the plan detects again with it.
    expect(planInput(d(), s)).toMatchObject({ target: "tgt_1" });
    // Detected with it: sent again, it would detect again.
    const asked = detectedOfFlow(flowView(detected(), { target: "tgt_1" }));
    expect(planInput(asked, s)).not.toHaveProperty("target");
    expect(cliCommand(asked, s).command).toContain("--target tgt_1");
    // Another target picked since is sent.
    expect(planInput(asked, { ...s, target: "tgt_2" })).toMatchObject({ target: "tgt_2" });
  });

  it("two plan inputs ask the same choices whatever their keys' order, the detect fields aside", () => {
    expect(
      sameChoices(
        { flow: "dfl_1", root: "apps/web", variables: { API_TOKEN: "given", DEBUG: "unset" } },
        { variables: { DEBUG: "unset", API_TOKEN: "given" }, flow: "dfl_1" },
      ),
    ).toBe(true);
    expect(
      sameChoices(
        { flow: "dfl_1", variables: { API_TOKEN: "given", DEBUG: "given" } },
        { flow: "dfl_1", variables: { API_TOKEN: "given" } },
      ),
    ).toBe(false);
  });
});
