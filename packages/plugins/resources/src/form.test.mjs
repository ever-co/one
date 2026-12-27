// Runs with `node --test` (no test framework): Node strips the types of `form.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  buildSpec,
  createCommand,
  editableLabels,
  parseEnvLines,
  parseLabelLines,
  phaseHelp,
  resourceHref,
  validImage,
  validName,
} from "./form.ts";

test("a resource's page has one address, with the tab as a segment", () => {
  assert.equal(resourceHref("shop", "production", "web"), "/projects/shop/env/production/r/web");
  assert.equal(
    resourceHref("shop", "production", "web", "overview"),
    "/projects/shop/env/production/r/web",
  );
  assert.equal(
    resourceHref("shop", "production", "web", "settings"),
    "/projects/shop/env/production/r/web/settings",
  );
});

test("names and images are checked the way the API checks them", () => {
  assert.equal(validName("web-2"), true);
  assert.equal(validName("Web"), false);
  assert.equal(validName("2web"), false);
  assert.equal(validName(""), false);
  assert.equal(validImage("ghcr.io/acme/web:1.4.2"), true);
  assert.equal(validImage(`ghcr.io/acme/web@sha256:${"a".repeat(64)}`), true);
  assert.equal(validImage("acme/web"), true);
  // A bare name has no registry or owner path: the schema refuses it.
  assert.equal(validImage("nginx:1.27"), false);
  assert.equal(validImage("ghcr.io/Acme/web"), false);
});

test("env lines parse as pairs, and a bad line names itself", () => {
  assert.deepEqual(parseEnvLines("A=1\n\n# note\nB = two words \nC="), {
    env: { A: "1", B: "two words", C: "" },
  });
  assert.match(parseEnvLines("A=1\nnot a pair").problem, /Line 2/);
  assert.match(parseEnvLines("1A=x").problem, /Line 1/);
});

test("an app's form becomes the app kind's spec", () => {
  assert.deepEqual(buildSpec("app", { name: "web", image: "ghcr.io/acme/web:1" }), {
    spec: { image: "ghcr.io/acme/web:1" },
  });
  assert.deepEqual(
    buildSpec("app", {
      name: "web",
      image: "ghcr.io/acme/web:1",
      port: "8080",
      replicas: "2",
      env: "LOG_LEVEL=info",
    }),
    {
      spec: {
        image: "ghcr.io/acme/web:1",
        processes: [
          { name: "web", ports: [{ name: "http", port: 8080, expose: "public" }], replicas: 2 },
        ],
        env: { LOG_LEVEL: "info" },
      },
    },
  );
  assert.match(buildSpec("app", { name: "web", image: "nginx" }).problem, /image/);
  assert.match(buildSpec("app", { name: "web", image: "a/b", port: "70000" }).problem, /port/);
  assert.match(buildSpec("app", { name: "web", image: "a/b", replicas: "-1" }).problem, /Replicas/);
  assert.match(buildSpec("app", { name: "web", image: "a/b", env: "oops" }).problem, /Line 1/);
});

test("the other kinds' forms become their baseline specs", () => {
  assert.deepEqual(
    buildSpec("job", {
      name: "nightly",
      image: "a/b:1",
      command: "node\n task.js \n",
      schedule: "0 3 * * *",
    }),
    { spec: { image: "a/b:1", command: ["node", "task.js"], schedule: "0 3 * * *" } },
  );
  assert.match(buildSpec("job", { name: "n", image: "a/b", command: "" }).problem, /command/);
  assert.match(
    buildSpec("job", { name: "n", image: "a/b", command: "x", schedule: "daily" }).problem,
    /schedule/,
  );
  assert.deepEqual(
    buildSpec("database", { name: "db", engine: "postgres", version: "17", size_mib: "1024" }),
    { spec: { engine: "postgres", version: "17", size_mib: 1024 } },
  );
  assert.match(buildSpec("database", { name: "db", engine: "" }).problem, /engine/);
  assert.deepEqual(buildSpec("volume", { name: "data" }), { spec: {} });
  assert.deepEqual(buildSpec("volume", { name: "data", size_mib: "512" }), {
    spec: { size_mib: 512 },
  });
  assert.deepEqual(buildSpec("vm", { name: "x", json: '{"cpus":2}' }), { spec: { cpus: 2 } });
  assert.match(buildSpec("vm", { name: "x", json: "[1]" }).problem, /JSON object/);
  assert.match(buildSpec("vm", { name: "x", json: "{" }).problem, /not valid JSON/);
});

test("the same create as a command", () => {
  assert.equal(
    createCommand("shop", "production", "app", "web", { image: "a/b:1" }),
    `ever-one resources create --project shop --env production --kind app web --spec '{"image":"a/b:1"}'`,
  );
  assert.equal(
    createCommand("shop", "production", "volume", "", {}),
    "ever-one resources create --project shop --env production --kind volume <name>",
  );
  // A name the API would refuse is not printed into a command.
  assert.ok(
    createCommand("shop", "production", "app", "web; rm -rf x", {}).endsWith("--kind app <name>"),
  );
  // A quote inside a value cannot end the shell's quoting.
  assert.ok(
    createCommand("shop", "production", "app", "web", { env: { A: "it's" } }).includes(`it'\\''s`),
  );
});

test("labels edit as lines, without the platform's own", () => {
  assert.equal(
    editableLabels({ tier: "", team: "web", "ever.manifest": "shop" }),
    "team=web\ntier",
  );
  assert.deepEqual(parseLabelLines("team=web\ntier\n"), { team: "web", tier: "" });
  assert.equal(parseLabelLines("ever.manifest=x"), null);
  assert.equal(parseLabelLines("Team=web"), null);
  assert.equal(parseLabelLines(`a=${"x".repeat(64)}`), null);
});

test("every phase has a sentence, and an unknown one has none", () => {
  for (const phase of [
    "pending-target",
    "pending",
    "deploying",
    "running",
    "degraded",
    "failed",
    "stopped",
    "asleep",
    "paused",
    "deleting",
  ]) {
    assert.ok(phaseHelp(phase).length > 10, phase);
  }
  assert.equal(phaseHelp("something-new"), "");
});
