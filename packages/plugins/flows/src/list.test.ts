/// <reference types="node" />
import { describe, expect, it } from "vitest";
import { canonicalText } from "./canonical";
import type { FlowDocument } from "./document";
import { branching, type Kinds, longestTimeout } from "./kinds";
import { fromList, type ListView, toList } from "./list";
import {
  canonicalFixtures,
  documentOf,
  listWritesFixture,
  placeholderFixture,
} from "./test/fixtures";

const isIf = (kind: string) => kind === "if";
/** Every test kind's longest timeout (the server's default, a day), for `fromList`. */
const aDay = () => 86_400;

function viewOf(document: FlowDocument): ListView {
  const read = toList(document, isIf);
  if (!read.ok) throw new Error(`not expressible: ${read.reason}`);
  return read.view;
}

function flow(steps: { [id: string]: string }, edges: [string, string, string][]): FlowDocument {
  return documentOf({
    schema: "ever-flow/v1",
    name: "A shape",
    steps: Object.fromEntries(Object.entries(steps).map(([id, kind]) => [id, { kind }])),
    edges: edges.map(([from, to, when]) => ({ from, to, when })),
  });
}

/** Shapes the fixtures do not hold, each expressible. */
const shapes: { [name: string]: FlowDocument } = {
  "a blank workflow": flow({}, []),
  "one step": flow({ a: "wait" }, []),
  "an if last, with one answer empty": flow({ start: "if", a: "notify" }, [["start", "a", "true"]]),
  "an if whose answers are both empty": flow({ x: "wait", y: "if", z: "notify" }, [
    ["x", "y", "success"],
    ["y", "z", "true"],
    ["y", "z", "false"],
  ]),
  "a failure chain on the last line": flow({ a: "deploy", b: "notify", c: "notify" }, [
    ["a", "b", "failure"],
    ["b", "c", "success"],
  ]),
  "always and a failure chain on one step": flow({ a: "deploy", b: "notify", c: "wait" }, [
    ["a", "b", "failure"],
    ["a", "c", "always"],
  ]),
};

describe("A-H61-8: the list round trip", () => {
  const fixtures = canonicalFixtures().map((f) => ({
    name: f.name,
    document: documentOf(f.input),
  }));
  const expressible = fixtures.filter((f) => toList(f.document, isIf).ok);

  it("covers the expressible fixtures", () => {
    // Control: the fixture set was read and judged; the rest are refused below.
    expect(expressible.map((f) => f.name)).toEqual([
      "empties-and-nulls",
      "list-lines",
      "minimal",
      "text-escapes",
    ]);
  });

  for (const { name, document } of [
    ...expressible,
    ...Object.entries(shapes).map(([name, document]) => ({ name, document })),
  ]) {
    it(`gives back the same canonical bytes: ${name}`, () => {
      const view = viewOf(document);
      expect(canonicalText(fromList(view, document, isIf, aDay))).toBe(canonicalText(document));
      // And the view of the result is the view.
      expect(viewOf(fromList(view, document, isIf, aDay))).toEqual(view);
    });
  }

  it("reads every kind of line", () => {
    const document = documentOf(
      canonicalFixtures().find((f) => f.name === "list-lines")?.input as unknown,
    );
    expect(viewOf(document).lines).toEqual([
      {
        type: "step",
        step: { id: "build", kind: "deploy" },
        continues: "success",
        ifFails: [
          { id: "tell_failed", kind: "notify", name: "Say the build failed" },
          { id: "undo", kind: "rollback" },
        ],
      },
      { type: "step", step: { id: "check", kind: "check" }, continues: "always", ifFails: [] },
      {
        type: "if",
        step: { id: "healthy", kind: "if" },
        whenTrue: [{ id: "tell_ok", kind: "notify" }],
        whenFalse: [
          { id: "page", kind: "notify" },
          { id: "rollback", kind: "rollback" },
        ],
      },
      { type: "step", step: { id: "settle", kind: "wait" }, continues: "success", ifFails: [] },
      { type: "if", step: { id: "again", kind: "if" }, whenTrue: [], whenFalse: [] },
      { type: "step", step: { id: "done", kind: "notify" }, continues: "success", ifFails: [] },
    ]);
  });
});

describe("what the list cannot show", () => {
  const reason = (document: FlowDocument) => {
    const read = toList(document, isIf);
    return read.ok ? "expressible" : read.reason;
  };

  it("refuses the fixtures that need the canvas, saying why", () => {
    const byName = Object.fromEntries(
      canonicalFixtures().map((f) => [f.name, documentOf(f.input)] as const),
    );
    // A failure chain that goes on whatever happens (`undo` → `tell` always).
    expect(reason(byName["deploy-on-push"] as FlowDocument)).toBe(
      "`undo` continues on `always`; a chain continues on success",
    );
    // `ask` runs after a failure and after the `if`'s yes.
    expect(reason(byName.branches as FlowDocument)).toBe(
      "`ask` runs after a failure and after other steps too",
    );
    expect(reason(byName["edge-order"] as FlowDocument)).toBe(
      "an edge names `🚀`, which is not a step",
    );
  });

  it("refuses each shape outside the grammar", () => {
    const cases: [string, FlowDocument][] = [
      ["a, b all start the workflow; the list shows one start", flow({ a: "wait", b: "wait" }, [])],
      [
        "every step has a step before it",
        flow({ a: "wait", b: "wait" }, [
          ["a", "b", "success"],
          ["b", "a", "success"],
        ]),
      ],
      [
        "`b` continues on `failure`; a chain continues on success",
        flow({ a: "deploy", b: "deploy", c: "notify" }, [
          ["a", "b", "failure"],
          ["b", "c", "failure"],
        ]),
      ],
      [
        "`a` leads to two next steps",
        flow({ a: "deploy", b: "wait", c: "wait" }, [
          ["a", "b", "success"],
          ["a", "c", "always"],
        ]),
      ],
      [
        "what runs when `a` fails leads back to `b`",
        flow({ a: "deploy", b: "wait", f: "notify" }, [
          ["a", "b", "success"],
          ["a", "f", "failure"],
          ["f", "b", "success"],
        ]),
      ],
      [
        "the answers of `y` do not meet at one step",
        // Yes meets `j`, no meets `k` (each reached twice).
        flow({ y: "if", a: "wait", b: "wait", j: "wait", k: "wait" }, [
          ["y", "a", "true"],
          ["y", "b", "false"],
          ["a", "j", "success"],
          ["b", "k", "success"],
          ["j", "k", "success"],
          ["k", "j", "success"],
        ]),
      ],
      ["`a` does not answer yes or no", flow({ a: "wait", b: "wait" }, [["a", "b", "true"]])],
      [
        "`y` answers yes or no; it continues on `true` or `false`",
        flow({ y: "if", b: "wait" }, [["y", "b", "success"]]),
      ],
      [
        "`x` answers yes or no inside a chain",
        flow({ a: "deploy", x: "if" }, [["a", "x", "failure"]]),
      ],
      [
        "`b` leads to more than one step inside a chain",
        flow({ a: "deploy", b: "notify", c: "wait", d: "wait" }, [
          ["a", "b", "failure"],
          ["b", "c", "success"],
          ["b", "d", "success"],
        ]),
      ],
      [
        "`a` has two chains for a failure",
        flow({ a: "deploy", b: "notify", c: "notify" }, [
          ["a", "b", "failure"],
          ["a", "c", "failure"],
        ]),
      ],
      [
        "`y` has two steps for one answer",
        flow({ y: "if", a: "wait", b: "wait" }, [
          ["y", "a", "true"],
          ["y", "b", "true"],
        ]),
      ],
      [
        // Both answers meet `j`, which a later step leads back to.
        "`j` is reached from outside the answers of `y`",
        flow({ y: "if", a: "wait", j: "wait", k: "wait" }, [
          ["y", "a", "true"],
          ["y", "j", "false"],
          ["a", "j", "success"],
          ["j", "k", "success"],
          ["k", "j", "success"],
        ]),
      ],
    ];
    for (const [expected, document] of cases) {
      expect(reason(document)).toBe(expected);
    }
    // Controls: the same steps in shapes the list shows.
    expect(reason(flow({ a: "wait", b: "wait" }, [["a", "b", "success"]]))).toBe("expressible");
    expect(reason(flow({ a: "deploy", x: "if" }, [["a", "x", "success"]]))).toBe("expressible");
  });
});

describe("writing the list back", () => {
  const base = () =>
    documentOf(canonicalFixtures().find((f) => f.name === "list-lines")?.input as unknown);

  it("names a new step after its kind with the smallest free number", () => {
    const document = base();
    document.steps.wait_1 = { kind: "wait" };
    document.edges?.push({ from: "done", to: "wait_1", when: "success" });
    const view = viewOf(document);
    view.lines.push(
      { type: "step", step: { kind: "wait" }, continues: "success", ifFails: [] },
      {
        type: "step",
        step: { kind: "notify", name: "Tell me" },
        continues: "success",
        ifFails: [{ kind: "notify" }],
      },
    );
    const written = fromList(view, document, isIf, aDay);
    expect(
      Object.keys(written.steps)
        .filter((id) => /_\d+$/.test(id))
        .sort(),
    ).toEqual(["notify_1", "notify_2", "wait_1", "wait_2"]);
    expect(written.steps.notify_1).toEqual({ kind: "notify", name: "Tell me" });
    expect(written.edges).toContainEqual({ from: "wait_1", to: "wait_2", when: "success" });
    expect(written.edges).toContainEqual({ from: "notify_1", to: "notify_2", when: "failure" });
  });

  it("never reuses the id of a removed step, so its fields stay with it", () => {
    const document = flow({ a: "wait", wait_1: "wait" }, [["a", "wait_1", "success"]]);
    document.steps.wait_1 = { kind: "wait", with: { for: "2h" } };
    const view: ListView = {
      lines: [
        { type: "step", step: { id: "a", kind: "wait" }, continues: "success", ifFails: [] },
        { type: "step", step: { kind: "wait" }, continues: "success", ifFails: [] },
      ],
    };
    const written = fromList(view, document, isIf, aDay);
    expect(Object.keys(written.steps).sort()).toEqual(["a", "wait_2"]);
    expect(written.steps.wait_2).toEqual({ kind: "wait" });
  });

  it("keeps every other field by id, and the layout it never writes", () => {
    const document = base();
    const view = viewOf(document);
    // Move `check` before `build`, rename `undo`, and drop the last line.
    const [build, check] = view.lines;
    if (build?.type !== "step" || check?.type !== "step") throw new Error("the fixture changed");
    build.ifFails[1] = { id: "undo", kind: "rollback", name: "Undo it" };
    view.lines = [check, build, ...view.lines.slice(2, -1)];
    const written = fromList(view, document, isIf, aDay);
    expect(written.steps.build).toEqual(document.steps.build);
    expect(written.steps.build?.layout).toEqual({ x: 0, y: 0 });
    expect(written.steps.undo).toEqual({ ...document.steps.undo, name: "Undo it" });
    expect(written.steps.done).toBeUndefined();
    expect(written.edges).toContainEqual({ from: "check", to: "build", when: "always" });
    expect(written.edges).toContainEqual({ from: "build", to: "healthy", when: "success" });
    expect(written.edges?.some((e) => e.to === "done")).toBe(false);
    // Everything but the steps and edges is the base's.
    expect(written.triggers).toEqual(document.triggers);
    expect(written.name).toBe(document.name);
  });

  it("refuses a view that holds one step twice", () => {
    const view: ListView = {
      lines: [
        { type: "step", step: { id: "a", kind: "wait" }, continues: "success", ifFails: [] },
        { type: "step", step: { id: "a", kind: "wait" }, continues: "success", ifFails: [] },
      ],
    };
    expect(() => fromList(view, flow({ a: "wait" }, []), isIf, aDay)).toThrow(RangeError);
  });
});

describe("a line's kind, checked against what the server saves", () => {
  const cases = listWritesFixture();
  const server = (name: string) => {
    const found = cases.find((c) => c.name === name);
    if (found === undefined) throw new Error(`list-writes.json has no ${name}`);
    return { document: documentOf(found.document), problems: found.problems };
  };
  const never = () => false;

  it("refuses a step line whose kind answers yes or no", () => {
    const { document, problems } = server("a_step_line_holding_an_if");
    const view: ListView = {
      lines: [
        { type: "step", step: { id: "ask", kind: "if" }, continues: "success", ifFails: [] },
        { type: "step", step: { id: "tell", kind: "notify" }, continues: "success", ifFails: [] },
      ],
    };
    expect(() => fromList(view, document, isIf, aDay)).toThrow(
      new RangeError("`ask` answers yes or no: it belongs on an if line"),
    );
    // Unchecked, the list writes the document the server refuses.
    expect(canonicalText(fromList(view, document, never, aDay))).toBe(canonicalText(document));
    expect(problems).toContainEqual({ code: "edge.when", path: "/edges/0/when" });
  });

  it("refuses an if line whose kind does not answer yes or no", () => {
    const { document, problems } = server("an_if_line_holding_a_plain_kind");
    const view: ListView = {
      lines: [
        {
          type: "if",
          step: { id: "ask", kind: "check" },
          whenTrue: [{ id: "yes", kind: "notify" }],
          whenFalse: [],
        },
      ],
    };
    expect(() => fromList(view, document, isIf, aDay)).toThrow(
      new RangeError("`ask` does not answer yes or no: it cannot be an if line"),
    );
    const checkAnswers = (kind: string) => kind === "check";
    expect(canonicalText(fromList(view, document, checkAnswers, aDay))).toBe(
      canonicalText(document),
    );
    expect(problems).toContainEqual({ code: "edge.when", path: "/edges/0/when" });
  });

  it("refuses a chain step whose kind answers yes or no, which the list could not read back", () => {
    const chains: [ListView, FlowDocument][] = [
      [
        {
          lines: [
            {
              type: "step",
              step: { id: "a", kind: "deploy" },
              continues: "success",
              ifFails: [{ id: "ask", kind: "if" }],
            },
          ],
        },
        flow({ a: "deploy", ask: "if" }, [["a", "ask", "failure"]]),
      ],
      [
        {
          lines: [
            {
              type: "if",
              step: { id: "a", kind: "if" },
              whenTrue: [],
              whenFalse: [{ id: "ask", kind: "if" }],
            },
          ],
        },
        flow({ a: "if", ask: "if" }, [["a", "ask", "false"]]),
      ],
    ];
    for (const [view, document] of chains) {
      expect(() => fromList(view, document, isIf, aDay)).toThrow(
        new RangeError("`ask` answers yes or no inside a chain"),
      );
      // The document those lines stand for, which the list refuses to show.
      expect(toList(document, isIf)).toEqual({
        ok: false,
        reason: "`ask` answers yes or no inside a chain",
        step: "ask",
      });
    }
  });

  it("drops `on` and `with` when the view changes a step's kind", () => {
    const kept = server("a_kind_kept");
    const changed = server("a_kind_changed");
    const view = viewOf(kept.document);
    const [line] = view.lines;
    if (line?.type !== "step") throw new Error("the fixture changed");
    line.step.kind = "notify";
    expect(canonicalText(fromList(view, kept.document, isIf, aDay))).toBe(
      canonicalText(changed.document),
    );
    // No problem against the test registry, whose `notify` takes no title: the old `on` and `with`
    // no longer cause `on.kind` and `with.schema`.
    expect(changed.problems).toEqual([]);
    // Kept, the server refuses them: the new kind takes neither.
    const both = server("a_kind_changed_keeping_on_and_with");
    expect(both.problems.map((p) => p.code).sort()).toEqual(["on.kind", "with.schema"]);
  });

  // The kinds as the server lists them (`flows.kinds`), from the validator's own fixture, whose
  // `http_request` takes at most 10 minutes, as production's.
  const kinds = (placeholderFixture() as { kinds: Kinds }).kinds;

  it("keeps a timeout across a kind change only when the new kind takes it", () => {
    const kept = server("a_kind_changed_keeping_its_timeout");
    const dropped = server("a_kind_changed_dropping_its_timeout");
    const fits = server("a_kind_changed_keeping_a_timeout_that_fits");
    expect(longestTimeout(kinds)("http_request")).toBe(600);
    // The sample's `deploy` (`timeout: "20m"`) changed to `http_request` drops its timeout;
    // one of `10m` stays.
    for (const [timeout, wanted] of [
      ["20m", dropped],
      ["10m", fits],
    ] as const) {
      const base: FlowDocument = {
        ...kept.document,
        steps: { deploy: { kind: "deploy", timeout } },
      };
      const view = viewOf(base);
      const [line] = view.lines;
      if (line?.type !== "step") throw new Error("the fixture changed");
      line.step.kind = "http_request";
      const written = fromList(view, base, branching(kinds), longestTimeout(kinds));
      expect(canonicalText(written)).toBe(canonicalText(wanted.document));
      expect(wanted.problems).toEqual([]);
    }
    // Kept, the server refuses it.
    expect(kept.problems).toEqual([{ code: "limits.timeout", path: "/steps/deploy/timeout" }]);
    // Control: an unchanged kind keeps its timeout, whatever it is.
    const base: FlowDocument = {
      ...kept.document,
      steps: { deploy: { kind: "deploy", timeout: "20m" } },
    };
    const same = fromList(viewOf(base), base, branching(kinds), longestTimeout(kinds));
    expect(same.steps.deploy?.timeout).toBe("20m");
  });

  it("has the server's cases, each checked here", () => {
    expect(cases.map((c) => c.name).sort()).toEqual(
      [
        "a_step_line_holding_an_if",
        "an_if_line_holding_a_plain_kind",
        "a_kind_changed_keeping_on_and_with",
        "a_kind_changed",
        "a_kind_kept",
        "a_kind_changed_keeping_its_timeout",
        "a_kind_changed_dropping_its_timeout",
        "a_kind_changed_keeping_a_timeout_that_fits",
      ].sort(),
    );
  });

  it("control: an unchanged kind keeps its `on` and `with`", () => {
    const kept = server("a_kind_kept");
    const written = fromList(viewOf(kept.document), kept.document, isIf, aDay);
    expect(canonicalText(written)).toBe(canonicalText(kept.document));
    expect(written.steps.save?.on).toEqual({ resource: "{{inputs.app}}" });
    expect(written.steps.save?.with).toEqual({ scope: "databases" });
    expect(kept.problems).toEqual([]);
  });
});
