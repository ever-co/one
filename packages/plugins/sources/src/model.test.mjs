// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  appInput,
  archiveProblem,
  bindingHealth,
  builderWords,
  buildHints,
  byUrgency,
  childDirs,
  connectInput,
  connectionState,
  connectionStatus,
  deliveryWords,
  detectedFacts,
  findingTone,
  gitSource,
  hostLabel,
  imageSource,
  parentDir,
  refWords,
  shortSha,
} from "./model.ts";

test("a connect form becomes the action's input, or says what is missing", () => {
  assert.deepEqual(
    connectInput({ host: "github", kind: "token", label: " ops ", token: " t0k " }),
    {
      input: { host: "github", kind: "token", label: "ops", token: "t0k" },
    },
  );
  assert.deepEqual(
    connectInput({ host: "git", kind: "none", label: "", base_url: "https://git.example.com/" }),
    { input: { host: "git", kind: "none", base_url: "https://git.example.com" } },
  );
  assert.match(connectInput({ host: "git", kind: "none", label: "" }).problem, /address/);
  assert.match(
    connectInput({ host: "gitea", kind: "none", label: "", base_url: "git.example.com" }).problem,
    /https/,
  );
  assert.match(connectInput({ host: "github", kind: "token", label: "" }).problem, /token/);
  assert.match(
    connectInput({ host: "gitea", kind: "basic", label: "", user: "a" }).problem,
    /password/,
  );
  assert.match(
    connectInput({ host: "github", kind: "installation", label: "" }).problem,
    /installation/,
  );
  assert.match(connectInput({ host: "github", kind: "", label: "" }).problem, /Choose/);
});

test("a source block names the connection, repository and branch", () => {
  assert.deepEqual(gitSource({ connection: "con_1", repo: "acme/web", branch: "main" }), {
    kind: "git",
    connection: "con_1",
    repo: "acme/web",
    ref: { branch: "main" },
  });
  assert.deepEqual(
    gitSource({ connection: "con_1", repo: "acme/mono", branch: "main", root_dir: "/apps/web/" }),
    {
      kind: "git",
      connection: "con_1",
      repo: "acme/mono",
      ref: { branch: "main" },
      root_dir: "apps/web",
    },
  );
});

test("states and refs read as words", () => {
  assert.deepEqual(connectionStatus("ok"), { tone: "success", label: "Connected" });
  assert.equal(connectionStatus("needs_reconnect").tone, "danger");
  assert.equal(connectionStatus("new-state").label, "new-state");
  assert.deepEqual(bindingHealth("webhook_failing"), { tone: "warning", label: "Webhook failing" });
  assert.equal(bindingHealth("unavailable").tone, "danger");
  assert.equal(refWords({ branch: "main" }), "branch main");
  assert.equal(refWords({ tag: "v1.2" }), "tag v1.2");
  assert.equal(refWords({ commit: "1a2b3c4d5e" }), "commit 1a2b3c4");
  assert.equal(shortSha(null), "—");
  assert.equal(deliveryWords("poll"), "Polling");
  assert.equal(deliveryWords(null), "Not set up yet");
  assert.equal(hostLabel("gitea"), "Gitea, Forgejo or Codeberg");
  assert.equal(hostLabel("bitbucket"), "Bitbucket Cloud");
  assert.equal(hostLabel("other"), "other");
});

test("an SSH key, an OAuth application and a workspace App's installation take their own fields", () => {
  assert.deepEqual(
    connectInput({
      host: "git",
      kind: "ssh_key",
      label: "",
      base_url: "ssh://git@git.example.com:2222",
      host_key: " SHA256:abc ",
    }),
    {
      input: {
        host: "git",
        kind: "ssh_key",
        base_url: "ssh://git@git.example.com:2222",
        host_key: "SHA256:abc",
      },
    },
  );
  assert.equal(
    connectInput({ host: "git", kind: "ssh_key", label: "", base_url: "git@example.com:team" })
      .input.base_url,
    "git@example.com:team",
  );
  assert.match(
    connectInput({ host: "git", kind: "ssh_key", label: "", base_url: "https://x.example" })
      .problem,
    /SSH address/,
  );
  assert.match(
    connectInput({ host: "gitea", kind: "token", label: "", token: "t", host_key: "md5:zz" })
      .problem,
    /host key/,
  );
  assert.deepEqual(
    connectInput({
      host: "gitea",
      kind: "oauth_app",
      label: "",
      base_url: "https://git.example.com",
      client_id: "cid",
      client_secret: "cs",
    }),
    {
      input: {
        host: "gitea",
        kind: "oauth_app",
        base_url: "https://git.example.com",
        client_id: "cid",
        client_secret: "cs",
      },
    },
  );
  assert.match(
    connectInput({ host: "gitea", kind: "oauth_app", label: "", client_id: "cid" }).problem,
    /secret/,
  );
  assert.deepEqual(
    connectInput({
      host: "github",
      kind: "installation",
      label: "",
      installation: "42",
      app: "happ_1",
    }).input,
    { host: "github", kind: "installation", installation: "42", app: "happ_1" },
  );
  assert.equal(connectionState({ kind: "oauth_app", status: "needs_reconnect" }), "authorize");
  assert.equal(connectionState({ kind: "token", status: "needs_reconnect" }), "needs_reconnect");
});

test("an App registration names its host, and maybe a name, an organization and a server", () => {
  assert.deepEqual(appInput({ host: "github" }), { input: { host: "github" } });
  assert.deepEqual(
    appInput({
      host: "github",
      name: " Acme ",
      organization: "acme-inc",
      web_base: "https://git.acme.dev/",
    }),
    {
      input: {
        host: "github",
        name: "Acme",
        organization: "acme-inc",
        web_base: "https://git.acme.dev",
      },
    },
  );
  assert.match(appInput({ host: "github", name: "x".repeat(35) }).problem, /34/);
  assert.match(appInput({ host: "github", organization: "acme inc" }).problem, /login/);
  assert.match(appInput({ host: "github", web_base: "git.acme.dev" }).problem, /https/);
});

test("a recursive tree reads as directories, their parents and their build files", () => {
  const entries = [
    { path: "apps", kind: "dir", size: null },
    { path: "apps/web/package.json", kind: "file", size: 10 },
    { path: "apps/web/Dockerfile", kind: "file", size: 10 },
    { path: "apps/api/Cargo.toml", kind: "file", size: 10 },
    { path: "README.md", kind: "file", size: 10 },
    { path: "docs", kind: "dir", size: null },
  ];
  assert.deepEqual(childDirs(entries, ""), ["apps", "docs"]);
  assert.deepEqual(childDirs(entries, "apps"), ["apps/api", "apps/web"]);
  assert.deepEqual(childDirs(entries, "apps/web"), []);
  assert.equal(parentDir("apps/web"), "apps");
  assert.equal(parentDir("apps"), "");
  assert.deepEqual(buildHints(entries, "apps/web"), ["Dockerfile", "package.json"]);
  assert.deepEqual(buildHints(entries, ""), []);
});

test("an archive is checked before it is sent, and an image form becomes a source", () => {
  assert.equal(archiveProblem("site.zip", 10), undefined);
  assert.equal(archiveProblem("site.tar.zst", 10), undefined);
  assert.match(archiveProblem("site.rar", 10), /\.zip/);
  assert.match(archiveProblem("site.zip", 0), /empty/);
  assert.match(archiveProblem("site.zip", 600 * 1024 * 1024), /500 MiB/);
  assert.deepEqual(imageSource({ repository: " GHCR.io/acme/web ", pin: "tag", value: "1.4" }), {
    source: { kind: "image", repository: "ghcr.io/acme/web", tag: "1.4" },
  });
  assert.deepEqual(
    imageSource({ repository: "nginx", pin: "track", value: "^1.27", track_mode: "semver" }),
    { source: { kind: "image", repository: "nginx", track: { mode: "semver", value: "^1.27" } } },
  );
  assert.match(imageSource({ repository: "nginx", pin: "digest", value: "abc" }).problem, /sha256/);
  assert.match(
    imageSource({ repository: "Bad Name", pin: "tag", value: "1" }).problem,
    /repository/,
  );
});

test("a scan reads as facts, skipping what the detector left out", () => {
  const facts = detectedFacts({
    resource: "res_1",
    commit: "0123456789abcdef0123456789abcdef01234567",
    analysis: {
      builder: "detect",
      framework: "nextjs",
      root: "",
      port: 3000,
      plan: {
        language: "node",
        versions: { node: "20" },
        package_manager: "pnpm",
        install: "pnpm install --frozen-lockfile",
        build: "pnpm build",
        start: "pnpm start",
      },
      variables: [
        { name: "DATABASE_URL", required: true, secret_like: true, provided_by: "database" },
        { name: "API_KEY", required: true, secret_like: true },
        { name: "LOG_LEVEL", required: false, secret_like: false },
      ],
      wants: [{ kind: "database", engine: "postgres" }],
      findings: [],
    },
  });
  const by = Object.fromEntries(facts.map((f) => [f.term, f.value]));
  assert.equal(by.Commit, "0123456");
  assert.equal(by.Directory, "the repository's root");
  assert.equal(by.Language, "node (node 20)");
  assert.equal(by["Built with"], "a Dockerfile written from what the repository is");
  assert.equal(by["Listens on port"], "3000");
  assert.equal(by["Wants attached"], "postgres (database)");
  assert.equal(
    by["Variables it needs"],
    "API_KEY",
    "attached ones and optional ones are not asked",
  );
  assert.equal(by["Static output"], undefined);
});

test("beside the repository's own Dockerfile, a strategy that passes over it says what it builds with", () => {
  // The analysis's builder stays the directory's own (its Dockerfile), but the `detect` and
  // `static` strategies build from the resource's settings, as the scan's warning says.
  const builtWith = (strategy) =>
    detectedFacts({
      resource: "res_1",
      commit: "0123456789abcdef0123456789abcdef01234567",
      strategy,
      analysis: {
        builder: "dockerfile",
        root: "",
        plan: {},
        variables: [],
        wants: [],
        findings: [],
      },
    }).find((f) => f.term === "Built with")?.value;
  assert.equal(builtWith(undefined), "the repository's own Dockerfile");
  assert.equal(builtWith("dockerfile"), "the repository's own Dockerfile");
  assert.equal(
    builtWith("detect"),
    "a Dockerfile written from the resource's commands, not the repository's own",
  );
  assert.equal(
    builtWith("static"),
    "the static server, from the resource's commands and output directory, not the repository's own Dockerfile",
  );
});

test("builders and finding levels read in words", () => {
  assert.equal(builderWords("dockerfile"), "the repository's own Dockerfile");
  assert.equal(builderWords(null), undefined);
  assert.equal(findingTone("blocker"), "danger");
  assert.equal(findingTone("warning"), "warning");
  assert.equal(findingTone("info"), "neutral");
  const sorted = byUrgency([{ level: "info" }, { level: "warning" }, { level: "blocker" }]);
  assert.deepEqual(
    sorted.map((f) => f.level),
    ["blocker", "warning", "info"],
  );
});
