// Runs with `node --test` (no test framework): Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  asServerName,
  atProvider,
  cloudSummary,
  cloudsDescription,
  connectNote,
  createBody,
  defaultRegion,
  defaultSize,
  factRows,
  hostname,
  isServerRunner,
  kindsOffered,
  kindView,
  label,
  linkView,
  machine,
  memory,
  monthly,
  optionText,
  partitionRunners,
  placement,
  priceNote,
  providersFor,
  refusal,
  regionLabel,
  removeNote,
  seen,
  serverHref,
  serverNameError,
  serverWarning,
  sizeLabel,
  statusTone,
  statusView,
  tokenHint,
  vcpus,
} from "./model.ts";

const small = {
  key: "small",
  name: "Small",
  millicpu: 1000,
  memory_mib: 1024,
  monthly_minor: 600,
  slug: "s-1vcpu-1gb",
};
const micro = {
  ...small,
  key: "micro",
  name: "Micro",
  millicpu: 250,
  memory_mib: 512,
  monthly_minor: 400,
};
const xxl = {
  ...small,
  key: "xxl",
  name: "XXL",
  millicpu: 8000,
  memory_mib: 16384,
  monthly_minor: 9600,
};
const ocean = {
  id: "digitalocean",
  name: "DigitalOcean",
  managed: true,
  connected: false,
  sizes: [micro, small, xxl],
  regions: [
    { key: "nyc3", name: "New York" },
    { key: "ams3", name: "Amsterdam" },
  ],
};
const box = {
  id: "srv_1",
  runner: "byo:srv_1",
  name: "box-1",
  kind: "byo",
  provider: null,
  size: null,
  region: null,
  ipv4: null,
  info: {},
  status: "online",
  created_at: "2026-10-20T10:00:00Z",
  last_seen_at: "2026-10-20T10:00:00Z",
};

test("server names follow the server's rule", () => {
  for (const ok of ["box", "build-box-1", "a", "9", "a".repeat(63)]) {
    assert.equal(serverNameError(ok), null, ok);
  }
  assert.match(serverNameError(""), /Enter/);
  assert.match(serverNameError("   "), /Enter/);
  assert.match(serverNameError("a".repeat(64)), /63/);
  assert.match(serverNameError("Build Box"), /lowercase/);
  assert.match(serverNameError("box_1"), /lowercase/);
  assert.match(serverNameError("-box"), /Start and end/);
  assert.match(serverNameError("box-"), /Start and end/);
  assert.equal(asServerName("Build Box_1"), "build-box-1");
  assert.equal(asServerName("GPU  box"), "gpu-box");
});

test("status and kind labels", () => {
  assert.deepEqual(statusView("online"), { label: "Online", short: "online", tone: "success" });
  assert.equal(statusView("offline").tone, "neutral");
  assert.equal(statusView("pending").label, "Waiting for its agent");
  assert.equal(statusView("pending").tone, "warning");
  assert.equal(statusView("deleted").label, "Deleted");
  assert.equal(statusView("constructor").label, "Constructor");
  assert.equal(kindView("byo").label, "BYO");
  assert.equal(kindView("managed").label, "Managed");
  assert.equal(kindView("cloud").label, "Your cloud");
  assert.equal(kindView("toString").label, "toString");
});

test("the machine reads as people say it", () => {
  assert.equal(vcpus(250), "0.25 vCPU");
  assert.equal(vcpus(1000), "1 vCPU");
  assert.equal(vcpus(8000), "8 vCPUs");
  assert.equal(memory(512), "512 MB");
  assert.equal(memory(1024), "1 GB");
  assert.equal(memory(1536), "1.5 GB");
  assert.equal(
    machine({ os: "linux", arch: "amd64", cpus: 8, memory_mib: 16384, version: "v0.3.1" }),
    "linux/amd64 · 8 CPUs · 16 GB · agent 0.3.1",
  );
  assert.equal(machine({ os: "linux", cpus: 1 }), "linux · 1 CPU");
  assert.equal(machine({ cpus: "lots", os: "" }), "");
  assert.equal(machine({}), "");
  assert.equal(machine(null), "");
  assert.equal(hostname({ hostname: "build-01" }), "build-01");
  assert.equal(hostname({}), null);
  assert.equal(hostname(null), null);
});

test("a machine in the team's own account shows its id at the provider", () => {
  assert.equal(atProvider(box, [ocean]), "");
  assert.equal(
    atProvider({ provider: "digitalocean", provider_ref: "4242" }, [ocean]),
    "DigitalOcean · 4242",
  );
  assert.equal(atProvider({ provider: "hetzner", provider_ref: "77" }, [ocean]), "hetzner · 77");
  // A managed server's view names no machine; neither does an older answer without the field.
  assert.equal(atProvider({ provider: "digitalocean", provider_ref: null }, [ocean]), "");
  assert.equal(atProvider({ provider: "digitalocean" }, [ocean]), "");
});

test("managed and cloud servers say where they live", () => {
  assert.equal(placement(box, [ocean]), "");
  assert.equal(
    placement({ provider: "digitalocean", size: "small", region: "nyc3" }, [ocean]),
    "DigitalOcean · Small · New York",
  );
  assert.equal(
    placement({ provider: "hetzner", size: "cx22", region: null }, [ocean]),
    "hetzner · cx22",
  );
});

test("last seen is relative", () => {
  const now = Date.parse("2026-10-20T12:00:00Z");
  assert.equal(seen(null, now), "Never");
  assert.equal(seen("not a date", now), "—");
  assert.equal(seen("2026-10-20T11:59:40Z", now), "just now");
  assert.equal(seen("2026-10-20T12:00:30Z", now), "just now");
  assert.equal(seen("2026-10-20T11:59:00Z", now), "1 min ago");
  assert.equal(seen("2026-10-20T11:15:00Z", now), "45 min ago");
  assert.equal(seen("2026-10-20T09:00:00Z", now), "3 h ago");
  assert.equal(seen("2026-10-19T11:00:00Z", now), "1 day ago");
  assert.equal(seen("2026-10-15T12:00:00Z", now), "5 days ago");
});

test("removing says what ends", () => {
  assert.match(removeNote(box), /^Jobs running on it end now/);
  assert.match(removeNote(box), /A project that runs on it/);
  assert.doesNotMatch(removeNote(box), /deleted from/);
  assert.match(
    removeNote({ kind: "managed", provider: "digitalocean" }, { cloudName: "DigitalOcean" }),
    /deleted from DigitalOcean too/,
  );
  assert.match(removeNote(box, { teamRunner: true }), /the team's runner/);
});

test("runners are labelled, servers by their own name", () => {
  assert.equal(isServerRunner("byo:srv_1"), true);
  assert.equal(isServerRunner("docker"), false);
  assert.equal(isServerRunner(undefined), false);
  assert.equal(label("k8s"), "Kubernetes");
  assert.equal(label("node:vm"), "Node vm");
  assert.equal(label("constructor"), "constructor");
  assert.equal(label("byo:srv_1", [box]), "box-1");
  assert.equal(label("byo:srv_gone", [box]), "Server srv_gone");
  assert.deepEqual(
    partitionRunners([
      { id: "local", provisioned: true },
      { id: "byo:srv_1", provisioned: true },
      { id: "k8s", provisioned: false },
    ]),
    { builtIn: ["local", "k8s"], servers: ["byo:srv_1"] },
  );
  assert.equal(optionText({ id: "docker", provisioned: true }), "Docker");
  assert.equal(optionText({ id: "k8s", provisioned: false }), "Kubernetes (not provisioned)");
  assert.equal(optionText({ id: "byo:srv_1", provisioned: true }, [box]), "box-1 (online)");
  assert.equal(
    optionText({ id: "byo:srv_1", provisioned: true }, [{ ...box, status: "pending" }]),
    "box-1 (not connected yet)",
  );
  assert.equal(optionText({ id: "byo:srv_1", provisioned: true }), "Server srv_1");
});

test("a chosen server that can't take work says so", () => {
  assert.equal(serverWarning("byo:srv_1", [box]), null);
  assert.equal(serverWarning("docker", [box]), null);
  assert.equal(serverWarning("byo:srv_gone", [box]), null);
  assert.match(serverWarning("byo:srv_1", [{ ...box, status: "offline" }]).title, /is offline/);
  assert.match(
    serverWarning("byo:srv_1", [{ ...box, status: "pending" }]).title,
    /hasn't connected yet/,
  );
});

test("sizes, regions and clouds show their price", () => {
  assert.equal(monthly(600), "$6/month");
  assert.equal(monthly(1250), "$12.50/month");
  assert.equal(monthly(null), "—");
  assert.equal(sizeLabel(small), "Small · 1 vCPU · 1 GB · $6/month");
  assert.equal(sizeLabel(micro), "Micro · 0.25 vCPU · 512 MB · $4/month");
  assert.equal(regionLabel({ key: "nyc3", name: "New York" }), "New York (nyc3)");
  assert.equal(regionLabel({ key: "nyc3", name: "nyc3" }), "nyc3");
  assert.equal(cloudSummary(ocean), "3 sizes from $4/month · 2 regions");
  assert.equal(cloudSummary({ sizes: [], regions: [] }), "");
  assert.match(tokenHint(ocean), /DigitalOcean control panel/);
  assert.match(tokenHint({ id: "acme", name: "Acme" }), /your Acme account/);
  assert.match(priceNote("managed", ocean, small), /^\$6\/month, metered/);
  assert.match(priceNote("cloud", ocean, small), /billed to your DigitalOcean account\.$/);
  assert.equal(priceNote("byo", ocean, small), "");
  assert.equal(priceNote("managed", ocean, undefined), "");
});

test("your own machines show Ever's time charge only when billing publishes it", () => {
  const rates = { byo_server_month_minor: 300, node_month_minor: 300, cluster_minimum_minor: 1000 };
  const cloud = priceNote("cloud", ocean, small, rates);
  for (const re of [/\$3/, /by the hour/, /\$10/]) assert.match(cloud, re);
  assert.match(cloud, /billed to your DigitalOcean account/);
  assert.equal(priceNote("byo", ocean, small, rates), "");
  assert.doesNotMatch(priceNote("managed", ocean, small, rates), /node/);
  const kindCloud = kindView("cloud", rates).description;
  for (const re of [/\$3/, /by the hour/, /\$10/]) assert.match(kindCloud, re);
  assert.match(kindView("byo", rates).description, /\$3 per server per month while it's online/);
  // Without billing (self-hosting): no fee sentence at all.
  for (const kind of ["byo", "cloud", "managed"]) {
    assert.doesNotMatch(kindView(kind).description, /\$|by the hour/, kind);
    assert.doesNotMatch(kindView(kind, null).description, /\$|by the hour/, kind);
  }
  assert.doesNotMatch(priceNote("cloud", ocean, small), /Ever adds/);
  assert.match(cloudsDescription(rates), /\$3 per node per month, billed by the hour/);
  assert.match(cloudsDescription(rates), /\$10 minimum per connected cloud/);
  assert.doesNotMatch(cloudsDescription(null), /\$/);
  assert.equal(
    connectNote(ocean, rates),
    "Connecting DigitalOcean starts its $10 monthly minimum for as long as it stays connected.",
  );
  assert.equal(connectNote(ocean, null), "");
});

test("the add dialog offers only what this installation and team have", () => {
  const connected = { ...ocean, id: "acme", managed: false, connected: true };
  assert.deepEqual(kindsOffered([]), ["byo"]);
  assert.deepEqual(kindsOffered([{ ...ocean, managed: false }]), ["byo"]);
  assert.deepEqual(kindsOffered([ocean]), ["byo", "managed"]);
  assert.deepEqual(kindsOffered([ocean, connected]), ["byo", "managed", "cloud"]);
  assert.deepEqual(
    providersFor("managed", [ocean, connected]).map((c) => c.id),
    ["digitalocean"],
  );
  assert.deepEqual(
    providersFor("cloud", [ocean, connected]).map((c) => c.id),
    ["acme"],
  );
  assert.deepEqual(providersFor("byo", [ocean, connected]), []);
  assert.equal(defaultSize(ocean), "small");
  assert.equal(defaultSize({ sizes: [xxl] }), "xxl");
  assert.equal(defaultSize({ sizes: [] }), "");
  assert.equal(defaultRegion(ocean), "nyc3");
  assert.equal(defaultRegion({ regions: [] }), "");
});

test("the create request carries only what its kind needs", () => {
  const form = {
    name: " box-1 ",
    kind: "byo",
    provider: "digitalocean",
    size: "small",
    region: "nyc3",
  };
  assert.deepEqual(createBody(form), { name: "box-1" });
  assert.deepEqual(createBody({ ...form, kind: "managed" }), {
    name: "box-1",
    kind: "managed",
    provider: "digitalocean",
    size: "small",
    region: "nyc3",
  });
  assert.deepEqual(createBody({ ...form, kind: "cloud", size: "", region: "" }), {
    name: "box-1",
    kind: "cloud",
    provider: "digitalocean",
  });
});

test("refusals point at billing, access or the installation", () => {
  const problem = (status, kind, detail) => ({ status, kind, detail });
  assert.equal(
    refusal(problem(403, "forbidden", "BYO servers and connected clouds need the Pro plan")),
    "billing",
  );
  assert.equal(
    refusal(problem(403, "forbidden", "this team reached its spend cap ($100.00)")),
    "billing",
  );
  assert.equal(
    refusal(problem(403, "forbidden", "your role does not include `compute:manage`")),
    "access",
  );
  assert.equal(
    refusal(problem(503, "not-configured", "managed DigitalOcean servers are not offered")),
    "not-configured",
  );
  assert.equal(refusal(problem(400, "invalid", "a server name is 1–63 …")), "other");
  assert.equal(refusal(problem(503, "unavailable", "down")), "other");
  assert.equal(refusal(new TypeError("fetch failed")), "other");
  assert.equal(refusal(null), "other");
});

test("a server's page has an address of its own", () => {
  assert.equal(serverHref("srv_1"), "/infrastructure/servers/srv_1");
  assert.equal(serverHref("a/b"), "/infrastructure/servers/a%2Fb");
});

test("the link says whether and how the agent is connected", () => {
  assert.equal(linkView({ mode: "ws", since: null }).label, "Connected");
  assert.match(linkView({ mode: "long-poll", since: null }).detail, /plain HTTPS/);
  assert.equal(linkView({ mode: "offline", since: null }).label, "Offline");
  assert.equal(linkView(undefined).label, "Offline");
});

test("facts read as rows, in order, without what was not reported", () => {
  const rows = factRows({
    hostname: "box-1",
    os: "linux",
    arch: "x86_64",
    kernel: "6.8.0-45-generic",
    distribution: { id: "debian", version: "12", name: "Debian GNU/Linux 12 (bookworm)" },
    cgroup: "v2",
    systemd: true,
    engine: { name: "docker", version: "27.1.1", api_version: "1.46", rootless: false },
    cpu_model: "AMD EPYC 7B13",
    cpus: 8,
    memory_mib: 16384,
    disks: [{ mount: "/", fs: "ext4", size_mib: 40960, free_mib: 12288 }],
    addresses: { public_v4: ["203.0.113.7"], private_v4: ["10.0.0.4"] },
    virtualization: "kvm",
    provider_hint: "hetzner",
    region_hint: "fsn1",
  });
  assert.deepEqual(rows, [
    { label: "System", value: "Debian GNU/Linux 12 (bookworm)" },
    { label: "Kernel", value: "6.8.0-45-generic" },
    { label: "Architecture", value: "x86_64" },
    { label: "CPU", value: "AMD EPYC 7B13 · 8 CPUs" },
    { label: "Memory", value: "16 GB" },
    { label: "Container engine", value: "docker 27.1.1 · API 1.46" },
    { label: "Init", value: "cgroup v2 · systemd" },
    { label: "Disk /", value: "ext4 · 12 GB free of 40 GB" },
    { label: "Public addresses", value: "203.0.113.7" },
    { label: "Private addresses", value: "10.0.0.4" },
    { label: "Virtualization", value: "kvm" },
    { label: "Cloud", value: "hetzner · fsn1" },
  ]);
  assert.deepEqual(factRows({ os: "linux", gpu: true }), [
    { label: "System", value: "linux" },
    { label: "GPUs", value: "Present" },
  ]);
  assert.deepEqual(factRows(null), []);
  assert.deepEqual(factRows({}), []);
});

test("a tone reads in the status vocabulary: primary is info", () => {
  assert.equal(statusTone("primary"), "info");
  assert.equal(statusTone("warning"), "warning");
  assert.equal(statusTone("neutral"), "neutral");
});
