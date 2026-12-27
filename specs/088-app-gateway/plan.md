# Plan H67: App gateway

Spec: [spec.md](spec.md). Constitution check: spec §9. Contract: [S2](contracts/S2-gateway-protocol.md).

## 1. One's side: `p_app_gateway`

```sql
CREATE TABLE p_app_gateway.gateways (
  id TEXT PRIMARY KEY,                                   -- gtw_…
  workspace_id TEXT NOT NULL, target_id TEXT NOT NULL, home_host TEXT NOT NULL,
  form TEXT NOT NULL CHECK (form IN ('server','worker')), place TEXT NOT NULL DEFAULT 'yours' CHECK (place IN ('yours','ours')),
  mode TEXT NOT NULL DEFAULT 'off' CHECK (mode IN ('off','shadow','on')),
  state TEXT NOT NULL CHECK (state IN ('planned','installing','unclaimed','ready','waiting','fault','moving','removed')),
  digest TEXT, wanted_digest TEXT, kept_digests JSONB NOT NULL DEFAULT '[]', auto_update JSONB,   -- last three digests; window
  control_key_jwk JSONB, identity_keys JSONB NOT NULL DEFAULT '[]',      -- public halves only
  policy_version BIGINT NOT NULL DEFAULT 0, confirmed_version BIGINT NOT NULL DEFAULT 0, local_seq BIGINT NOT NULL DEFAULT 0, local_id TEXT,
  last_seen_at TIMESTAMPTZ, report JSONB, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), removed_at TIMESTAMPTZ
);                                                       -- unique (target_id, workspace_id, home_host) where removed_at is null
CREATE TABLE p_app_gateway.apps (
  gateway_id TEXT NOT NULL, app_id TEXT NOT NULL, environment TEXT NOT NULL, resource_id TEXT, host TEXT NOT NULL,
  access_default TEXT NOT NULL DEFAULT 'members', roles JSONB NOT NULL DEFAULT '[]', public_routes JSONB NOT NULL DEFAULT '[]',
  signin JSONB NOT NULL DEFAULT '{"mode":"identity"}', admins_may_open BOOLEAN NOT NULL DEFAULT true,
  foreign_origins JSONB NOT NULL DEFAULT '[]', frameable JSONB NOT NULL DEFAULT '[]', resource_policy TEXT NOT NULL DEFAULT 'same-origin',
  mode TEXT NOT NULL DEFAULT 'normal' CHECK (mode IN ('normal','readOnly')), route JSONB NOT NULL, services JSONB NOT NULL DEFAULT '{}',
  told_state TEXT, closed_at TIMESTAMPTZ, migrated_from TEXT, rights_hash TEXT, proposed JSONB,   -- what a newer document asks for and nobody accepted yet
  version BIGINT NOT NULL DEFAULT 1, PRIMARY KEY (gateway_id, app_id, environment)
);                                                       -- unique (gateway_id, host)
CREATE TABLE p_app_gateway.old_hosts (host TEXT PRIMARY KEY, gateway_id TEXT NOT NULL, app_id TEXT, to_host TEXT, until TIMESTAMPTZ NOT NULL);
CREATE TABLE p_app_gateway.people (
  id TEXT PRIMARY KEY,                                   -- per_…, one per workspace and person
  workspace_id TEXT NOT NULL, account_id TEXT, email TEXT, name TEXT, kind TEXT NOT NULL CHECK (kind IN ('member','guest','admitted')),
  status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('invited','active','paused','removed')), first_gateway TEXT, updated_at TIMESTAMPTZ NOT NULL
);                                                       -- unique (workspace_id, account_id)
CREATE TABLE p_app_gateway.grants (
  id TEXT PRIMARY KEY,                                   -- gnt_…
  gateway_id TEXT NOT NULL, app_id TEXT NOT NULL, environment TEXT NOT NULL,
  subject TEXT NOT NULL,                                 -- S2 §5 rule 0: per_…, grp_…, admins, members, source:<id>, app:<id>, agt_…, svc_…
  mail_domain TEXT,                                      -- only with source:<id>
  role TEXT NOT NULL, until TIMESTAMPTZ, issued_by TEXT, request_id TEXT, created_at TIMESTAMPTZ NOT NULL
);
CREATE TABLE p_app_gateway.invitations (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, gateway_id TEXT NOT NULL, email TEXT NOT NULL, token_hash BYTEA NOT NULL,
  grants JSONB NOT NULL, issued_by TEXT NOT NULL, expires_at TIMESTAMPTZ NOT NULL, used_at TIMESTAMPTZ, used_by TEXT, canceled_at TIMESTAMPTZ
);
CREATE TABLE p_app_gateway.requests (
  id TEXT PRIMARY KEY,                                   -- acr_…
  gateway_id TEXT NOT NULL, app_id TEXT NOT NULL, environment TEXT NOT NULL, person_id TEXT NOT NULL, line TEXT,
  state TEXT NOT NULL CHECK (state IN ('waiting','approved','refused','canceled','expired')), answered_by TEXT, grant_id TEXT,
  created_at TIMESTAMPTZ NOT NULL, answered_at TIMESTAMPTZ
);                                                       -- unique (gateway_id, app_id, environment, person_id) where state = 'waiting'
CREATE TABLE p_app_gateway.sources (id TEXT PRIMARY KEY, gateway_id TEXT NOT NULL, kind TEXT NOT NULL, shown JSONB NOT NULL, state TEXT NOT NULL);
CREATE TABLE p_app_gateway.policies (gateway_id TEXT, version BIGINT, head JSONB NOT NULL, signature BYTEA NOT NULL, parts JSONB NOT NULL,
  created_at TIMESTAMPTZ NOT NULL, confirmed_at TIMESTAMPTZ, PRIMARY KEY (gateway_id, version));   -- last 50 kept
CREATE TABLE p_app_gateway.signin_codes (code_hash BYTEA PRIMARY KEY, gateway_id TEXT NOT NULL, account_id TEXT NOT NULL, session_id TEXT NOT NULL,
  challenge TEXT NOT NULL, nonce TEXT, expires_at TIMESTAMPTZ NOT NULL);                           -- the `account` source
CREATE TABLE p_app_gateway.shadow (gateway_id TEXT, route TEXT, old TEXT, new TEXT, why TEXT, count BIGINT, last_at TIMESTAMPTZ,
  PRIMARY KEY (gateway_id, route, old, new, why));
```

`sources` holds what the gateway reported (kind, name, address, rules), never a secret. `email` is kept because invitations and
administrators need it; it leaves with the person (30 days after removal).

## 2. The gateway's store

Same names in SQLite, PostgreSQL and the edge's SQL store; only column types differ
(`crates/app-gateway-server/migrations/{sqlite,postgres}`, `crates/app-gateway-worker/migrations`). Every table starts with `gtw`.

| Table | Content | Part |
|---|---|---|
| `meta` | schema version, highest policy version, last local change, sealing key versions | strong |
| `keys` | id, use (`identity`, `id-rs256`, `control`), state (`published`, `signing`, `retired`, `withdrawn`), sealed private part, times | strong |
| `sessions` | hash, `sid`, kind (`home`, `app`), host, person, source, signed in at, fresh until, seen at (written at most every 5 minutes), ends at, device text | strong |
| `once` | hash, kind (`handoff`, `state`, `mail`, `invite`, `claim`, `link`, `device`, `oauth`), bound values, ends at, tries | strong |
| `counters` | scope, window, count | strong |
| `policy` | version, head, signature, part by hash, pending widening | rest (head version strong) |
| `persons`, `identities` | person id, status seen; source, subject, address, verified, linked at | rest |
| `passkeys`, `time_codes`, `recovery` | public key and counter; sealed secret; hash and used at | rest |
| `clients`, `chains` | OAuth client, approval, consent; refresh chain with last hash and spent hashes | strong for `chains` |
| `tokens` | `eva_` and `evk_` hash, owner, apps, prefixes, mode, ends at, last use by day | strong |
| `sources` | kind, description id, sealed client secret, admission rules | rest |
| `local_changes` | number, random id, kind, object, who, at, acknowledged | strong |
| `audit` | S2 §7 fields; index by time, person, app, action | rest |

```rust
/// What the core asks a shell. Each store operation is atomic; there is no other way to the store.
pub enum Need { Store(StoreOp), Sign { key: KeyId, bytes: Vec<u8> }, Verify { jwk: Jwk, alg: Alg, bytes: Vec<u8>, sig: Vec<u8> },
                MakeKey(Alg), Seal(Vec<u8>), Open(Sealed), Http(SourceCall), Notice(Notice), Log(Event) }
pub enum StoreOp { SessionGet(Hash), SessionPut(Session), SessionsEnd(Who), OncePut(Once), OnceTake { hash: Hash, kind: OnceKind },
                   Count { scope: Scope, window: u32, max: u32 }, PolicyPut { head: Head, if_newer_than: u64 }, ChainRotate { seen: Hash, next: Hash },
                   TokenGet(Hash), LocalChange(Change), AuditPut(Vec<Line>), /* … about 40 in all, one per use */ }
pub enum Decision { Answer(Response), Forward(Forward), Upgrade { forward: Forward, recheck_s: u16 } }
pub struct Forward { to: Upstream, path: String, set: Vec<(Name, Value)>, remove: Vec<Name>, body_limit: u64, answer_rules: AnswerRules }
impl Core { pub fn start(&mut self, e: Event, now: Millis, random: [u8; 64]) -> Step; pub fn resume(&mut self, id: StepId, a: Vec<Answered>) -> Step; }
```

`OnceTake` deletes and returns in one step; `ChainRotate` answers `Rotated | Spent | Unknown`, and `Spent` ends the chain inside the same
step. `Upgrade` and long answers are re-checked by the shell sending `Event::StillOpen` with the same session hash; the core answers go on
or close.

**Store access for new sessions**

When a session is missing from memory, the gateway reads from the store. A slow store can cause a
request to time out with `503 gateway_unavailable`.

Today (decision 16; `session.rs` and `keys.rs` in `app-gateway-core`), a session read from the store is kept in memory at this
copy for 30 seconds (`KEPT`). Its end is checked there on each use, and the person's state comes from the policy in memory. The
keys are kept for 60 seconds. So a request takes:

- no store step when its session was read at this copy in the last 30 seconds;
- one read (`SessionGet`) when it was not;
- and one write (`SessionSeen`) at most once per session every 5 minutes.

A sign-out at this copy forgets the session at once. One at another copy is believed here for up to 30 seconds, or until a
`SessionSeen` answers `Stale`.

A cold-cache test can require a read for every request. When seeding takes long enough for the
five-minute interval to elapse, `SessionSeen` writes can also overlap the measurement. Measure cold
and warm caches separately and record whether the interval elapsed during the run.

What can still shed traffic when the store is slow, with a proposal for each:

1. **The memory empties at once.** When 10,000 sessions (`MOST`) were read at one copy within 30 seconds, `remember` drops
   them all, and every next request reads. Proposal: drop only the oldest reads.
2. **No shared read.** Requests that come together for a session not in memory (a page and its parts, just after the 30
   seconds) each read it. Proposal: one read per session at a time; the others wait for it.
3. **`SessionSeen` waits before the answer.** A slow store holds such a request up to the step's limit; it is never turned
   away for it. Proposal: write it beside the answer, not before it.
4. **Many new sessions at once** (a restart, or a copy that takes over): bounded by the 8 connections. To measure: sessions
   read a second on a quiet and on a loaded node; then decide the pool's size.
5. **The delay test.** Open: whether A-H67-31 also measures sessions already in memory, and whether the test's clock should
   stay clear of the 5 minutes of `SessionSeen` however long the seeding takes.

## 3. Contract `crates/contracts/app-gateway`

```rust
pub struct Policy { /* S2 §5, typed; serde keeps unknown keys out: deny_unknown_fields in the signed head's version 1 */ }
#[async_trait] pub trait GatewayApps: Send + Sync {        // filled by the plugin; called by `resources` and H68's deploy step
    async fn publish(&self, app: AppRoute, yes: Option<ApprovalId>) -> Result<Published, OneError>;   // host, route, access, sign-in mode; `yes`: an approved app.rights
    async fn withdraw(&self, app: &AppId, env: &str, keep_days: u16) -> Result<(), OneError>;
    async fn told(&self, app: &AppId, env: &str, state: AppState) -> Result<(), OneError>;
}
#[async_trait] pub trait GatewayHosts: Send + Sync {       // one per target kind: target-node, kubernetes, target-edge
    fn forms(&self) -> Forms;  async fn plan(&self, g: &GatewayWish) -> Result<Vec<PlanLine>, OneError>;
    async fn apply(&self, g: &GatewayWish, step: &str) -> Result<HostState, OneError>; async fn look(&self, g: &GatewayId) -> Result<HostState, OneError>;
    async fn reset_first_admin(&self, g: &GatewayId, hash: [u8; 32]) -> Result<(), OneError>;
}
#[async_trait] pub trait GatewayLink: Send + Sync { async fn nudge(&self, g: &GatewayId, version: u64) -> Result<(), OneError>; }
#[async_trait] pub trait AppProbe: Send + Sync {           // filled by the plugin; called by every target
    async fn call(&self, q: ProbeCall /* app, environment, version, path, with or without the test identity */) -> Result<ProbeResult /* status, ms, body hash */, OneError>;
}
#[async_trait] pub trait GatewayServices: Send + Sync {    // filled by the plugin for services; absent: the policy has no services
    async fn part(&self, g: &GatewayId) -> Result<ServicesPart, OneError>;             // `services` and `limits` of S2 §5
    async fn reported(&self, g: &GatewayId, lists: ServiceReport) -> Result<Acks, OneError>;
}
```

`GatewayApps::publish` answers `Accepted`, `Proposed` (S1 §4 V2-10; H68 raises the request) or `Refused(reason)`. It checks `yes` through
`Approvals` (`crates/contracts/approvals`): approved, this app, same hash of rights. Fake: `app-gateway-fake` inside the contract
crate, an in-memory host, link and probe.

Between gateway and One (`/v1/app-gateway/link/*`, each request signed by the control key over method, path, time and body hash; 60
seconds): `GET policy?after=` (held 45 seconds, L5; it also carries waiting orders of spec decision 77), `GET parts/{hash}`, `POST report`
(version in force, digest, state, measures, results of orders), `POST changes` (local changes, requests, used invitations, audit copy).
The worker form takes an order at `/.ever/control/probe`.

Link signature rules

- **L1. What a request signs.** The text `ever-app-gateway-link/2` and then one line for each of: the gateway's id, the
  control key's id (its thumbprint), the audience (One's origin as the gateway was installed with it, such as
  `https://one.example.com`), the method, the request target with its query exactly as sent
  (`/v1/app-gateway/link/policy?after=412`), the time in whole seconds, the nonce, and `sha256:` with the base64url hash of
  the body. A value with a line break is refused. So a request signed for one gateway, key, control plane, path or query is good
  for no other. The field `ever-link` carries the gateway, the key, the time, the nonce, the body's hash (`body=sha256:…`) and
  the signature, so One checks the signature before it reads any byte of a body (form 2; form 1 carried no hash, so One had
  to read the body first). The audience is written as an origin is: the host in small letters, a default port left out
  (`https://One.example.com:443` signs as `https://one.example.com`), on both sides.
- **L2. Nothing twice within the window.** Each request carries a nonce of 16 random bytes. One takes a time from 60 seconds
  before its own clock to 10 seconds after it (so a gateway's clock may be 10 seconds ahead or 60 behind), keeps every nonce it
  took for 70 seconds per gateway, and refuses one it has had, on every method. A report also carries its rising number, and One
  refuses a number it has had (a set of numbers, not the highest: copies of one gateway report in any order).
- **L3. The control key's private half.** The gateway makes it (decision 27). It is sealed with the gateway's sealing keys, like
  the token keys but at a place of its own (`control/<id>`), and kept in the gateway's store: a file of mode 0600 in a folder that
  only the gateway's user reads. It is never logged, never in a `Debug` output, a report or an answer; only the public JWK and its
  thumbprint leave the gateway. A test holds the `Debug` output free of key bytes.
- **L4. A bad signature at One.** Every failed check (field, `Host`, time, nonce, key, signature, body, a report number
  seen before) is answered with the same plain 401. Which check failed is written to One's own log as one word, never into the
  answer, and the log holds no value of the request; once the key is found it also names the gateway, whose id One gave it, so
  an operator sees which gateway has a wrong clock or key.
- **L5. One number for the hold.** One holds a question for a newer policy at most 45 seconds (`LINK_HOLD_S`, in the core,
  read by both sides) and then answers 204; the gateway waits 60 (`LINK_WAIT_S`: the hold and `LINK_HOLD_MARGIN_S`, 15, for the
  way), and the agent's relay 75. A quiet minute is an answer, never a question that failed.
- **L6. Plain HTTP stays on the computer.** The current `--link port:` option takes a loopback address only, so reports
  and changes never cross a network in clear and nobody between can hold policies back unseen. A gateway on a node speaks over
  the agent's socket. A part is asked for only when its digest has the documents' form (`sha256:` and 64 small hexadecimal
  digits), so an offer cannot shape the request.

One's side of the link is the crate `ever-one-app-gateway-link` (T2, beside the gateway's own crates: the checks need the core's
text of L1 and the ES256 check of `ever-one-crypto`, which the contract, at T1, may not use). Its router proves each request in
this order: field, `Host` and time (the head alone), the key, then the text with the body's hash that the field carries, the
signature and the nonce, and last the body. A body is read only for a request whose signature holds and whose nonce is new, at
most 1 MiB and only on `report` (a question with a body is refused), within `BODY_WAIT` (20 seconds), and its hash must be the
one signed. So a stranger, who knows the gateway's id and key thumbprint but not the key, makes One read no byte, and a request
taken once is not read again. `Host` matches the audience's host, or the same with its default port, in any case. Only then
does it ask the contract's slot `GatewayControls`: the key the installation gave One, a newer document (held `LINK_HOLD_S`), a part, a
report. The nonces are
kept per gateway for 70 seconds, at most 1,024 per gateway at a time, and only after a request is proven, so no key, known or not,
makes One's memory grow. A report's number counts once by its value, not its order: two copies of a gateway share one counter,
so their reports come in any order. The `app-gateway` plugin will fill the slot and mount the router, keeping the path the
request came on (the text is made from it); it keeps the report numbers it has seen for 24 hours, as long as the gateway keeps
its reports, so the set stays bounded. The router is currently unmounted. A report may lag the newest policy decision by one
report: its refusal count comes from the store and `policy.last` from the gateway's note of the decision, so a report the timer
sends between the two has the count with `last: null`; the report the decision wakes has both. One takes such a report as it
is, never as an error.

On a node the gateway has no way out (only internal networks), so the agent carries the link. The gateway runs with
`--link socket:` to the agent's socket `link/one.sock` in the gateway's state, 0600 and the gateway's user's: that user's
primary group is the edge's, which Caddy has too, so no group may connect; only the gateway's container mounts that state. The
relay adds nothing: it takes only `GET` and `POST` on a plain path under `/v1/app-gateway/link/` (anything else is a 404 from
the agent, and nothing is sent), sends on only `ever-link`, `content-type` and the length with `Host` set to One's origin (the
audience), uses a client of its own with no credential of the agent's, so the gateway's signature is the only proof One gets,
and passes back only the status, `content-type` and the body. It waits `LINK_WAIT_S` and 15 seconds more, asserted at build
time to exceed the gateway's own wait. It holds at most 32 connections (another is closed at once) and keeps none open after
an answer; a request's head has 10 seconds from the connection's first moment and its body 20 (408), and the body is read
before the request takes one of the 16 places for requests at once, so a stalled body holds no place. A whole connection
ends after its head's, its body's and One's waits and 20 seconds more for the gateway to read the answer, so one that never
reads it frees its place. It goes to One over plain `http` only on this computer
(loopback or `localhost`). `app_gateway.apply { digest, config: { gateway, workspace, home, pin } }` names the
image by digest; the agent keeps the pin of the first apply (another is `conflict`), makes one sealing key on the node at the
first apply (the gateway's user's, 0400), and keeps what One asked for in `config/wanted.json` (0600, with nothing of the
keys) to serve it again after a restart, with the gateway's id beside it in `config/gateway`. Both are written and synced
under other names before the switch, so a node that cannot write them fails the apply while the generation before
still serves, and take their places after it. A keys file found wider than 0400 or with another owner is narrowed first
(anything but a plain file is refused); a `wanted.json` that cannot be read is set aside as `wanted.unread`, logged, and
counts as nothing asked, so One's next apply mends it, while `config/gateway` still refuses another gateway and the pin
stays fixed. Once the switch (or a resume) succeeded, the apply serves: what serves is written down first, and a failure
to join the apps' networks comes back as the answer's `warning`, which the 30-second rejoin mends (the rejoin goes on
past a container it cannot connect); a rename of the two files that failed even so is a `warning` too, which One's next
apply mends. The renames and `pin.json` and `keys` are followed by a sync of `config/`, so they outlast a power loss. Each
generation's container is labelled with its image (`ever.app-gateway.image`); after a restart, the resume takes only a
generation of the image `wanted.json` names (or one made before the label), and when only others run (the agent stopped
between a switch and the renames), the next switch starts that image and drains them, so what serves is what the file says.
To put another gateway on a node, an operator removes the gateway, then `config/` (the pin, `gateway`, `wanted.json` and any
`wanted.unread`): while one of them is left, another gateway or pin is refused.

**Integration work still pending**

- Cache negative control-key lookups and bound logging of rejected requests.
- Bound concurrent verified requests per gateway at the control plane.
- Report skipped ambiguous upstreams in `app_gateway.look` or the gateway report.

The gateway's services listener (`--services`) answers only the key set (`/.well-known/ever-apps/jwks.json`), on a TCP
address inside the container; it is the gateway's one TCP listener, since the front, the inner listener and the link are
sockets. The core sees the home as the host and no field of the request; one address holds at most a quarter of the
listener's connections, so one container alone cannot keep the key set from the others (four can; the listener's cap on
connections is the real limit). The gateway is never on an environment's own network, a bridge with a way out and every port of its processes. It
is made on `ever-app-gateway`, an internal bridge labelled `ever.edge=app-gateway` (not `ever.managed`) where it is alone.
For each environment network with processes that its routes (`auth: app`) lead to, `ever-<prj>-<env>`, the agent makes the
internal network `ever-gw-<prj>-<env>`, with the same label and `ever.edge.serves=<the environment network>`, where only the
gateway (as `gateway.ever.internal:8787`) and the containers of those processes are: an internal network per environment,
with the gated processes alone. Every network of One's starts `ever-prj_`, so no environment's own network has such a name;
and a network of the gateway's names that is not internal or not labelled so is refused, and nothing joins it. The
networks and the containers of a route's process are found from the same process: an upstream that names no environment and
whose process runs in two environments joins neither, with a warning in the log. The gateway's own namespace has IPv4
forwarding off (`net.ipv4.ip_forward=0`; IPv6's is off in every new namespace), so it routes nothing between them. A new
generation joins them before it starts; under the apply's lock, after each `edge.apply` and `apply` and every 30 seconds,
the agent makes and removes these networks and connects and disconnects their members, and a network goes only once its
members left. When the engine does not answer for the containers of an app, the run fails and changes nothing, rather than
take the apps off. The workloads' reconcile leaves these networks alone, and a container it removes leaves them with it.
`app_gateway.apply` answers `privateNetwork` and `networks` (the environment networks), and `app_gateway.look` (read-only)
answers them with what serves: `privateNetwork` is false when a published host port, a layer-4 route or an HTTP route of
another gate reaches a process on one of those environment networks (spec decision 9). It is reported, never refused on the
node.

## 4. Changes in what exists

| Where | Change |
|---|---|
| `crates/edge-caddy/src/compile.rs` | remove `X-Ever-Account` and the cookie `ever_gate` on every path of a gated route (first pull request); option `apps_socket`; server `inner` on a socket, routes matched by `X-Ever-Route`; a gated route compiles to the gateway when the state says so |
| `crates/contracts/edge/src/state.rs` | `EdgeState.gateway: Option<GatewayFront { socket, mode }>`; `Auth::App` |
| `crates/contracts/deploy/src/workload.rs` | `RouteAuth::App`, serialised `"app"`; golden hashes of old releases do not change |
| `crates/contracts/node-proto` | commands `app_gateway.apply { digest, config }`, `app_gateway.shadow`; the agent's desired state gains the platform container |
| `crates/runner-agent/src/edge/` | new `app_gateway.rs` (container, sockets, switch, drain, copy); `gate.rs` sends its question also to the gateway in `shadow`; answers `edge.gate` for decision 23 |
| `crates/k8s-render/src/routes.rs` | backend of a gated route; new `app_gateway.rs` (Deployment, Service, PDB, NetworkPolicy, probe) |
| `crates/plugins/domains/src/gate.rs`, `sso-oidc/src/gate.rs` | unchanged; used until `mode` is `on` |
| `crates/crypto/src/es256.rs` | `Es256Signer`, 64-byte signatures, public JWK, thumbprint |
| `deny.toml` | the reason at RUSTSEC-2026-0459, or its removal (spec decision 15) |

On a node: gateway configuration `/etc/ever/app-gateway/config.json` (gateways, policy public keys, sockets), sealing key file mode 0400,
store `/var/lib/ever/app-gateway/`. For the services of apps the agent joins the gateway's container to the network of each environment with an app behind
it, name `gateway.ever.internal`, port 8787; other platform containers are not joined.

## 5. Programs (H02)

| Program | Steps | Semaphore |
|---|---|---|
| `app-gateway.install` | `plan` → `resources` → `start` → `pin` → `policy` → `claim` (waits for a person) → `check` | gateway |
| `app-gateway.update` | `fit` → `new` → `self-check` → `switch` → `watch` → `done`, or `return` | gateway |
| `app-gateway.mode` | `list` (path differences) → `apply` → `verify` | target |
| `app-gateway.move` | `add-domain` → `apps` (one redeploy each) → `home` → `redirect` → `done` | gateway |
| `app-gateway.publish` | `compile` → `sign` → `nudge` → `confirm` (30 s, then shown as late, tried again) | gateway, newest wins |

Jobs: `app-gateway.sweep` every 5 minutes (ended grants, invitations, requests, old hosts, late gateways).

## 6. Pages

Gateway: `crates/app-gateway-core/src/pages/`: typed templates, one style sheet, one script of at most 4 KB for passkeys and the waiting
page; texts in `texts/<locale>.json`; a test holds each page under 30 KB and without a foreign address. Console package
`packages/plugins/app-gateway`: `AccessApps`, `AppAccessTab`, `People`, `Groups` (H23's list), `Requests`, `Gateways`, `GatewayPage`
(state, digest, version, promises that do not hold, shadow list, update), `Sources` (read only, link to the gateway's page), `AuditAll`.

## 7. Tests

- **Core:** traces (native and WebAssembly), property tests for path normal form (decide(path) = decide(normal(path))), cookies, origin
  rules, policy difference; fuzz targets for request head, path, cookie, policy, return address.
- **Stores:** one suite over three adapters: each operation, 50 parallel `OnceTake` with exactly one winner, crash between write and
  answer, upgrade and two releases back.
- **Shells:** the shared black-box suite of S2 §9 as CI job `gateway-suite` against node (`tools/edge-sandbox` grown by the
  gateway), cluster (`tools/kube-sandbox`), plain process, worker runtime.
- **Migration:** `e2e/link/edge_gate*.rs` run in each mode; a generated matrix of 400 cases old against new; load during the switch.
- **End to end:** new `crates/server/src/e2e/app_gateway/`: install, claim, invitations, requests, emergency, move, rename, control plane
  away, two writers. Browsers: sign-in, hand-off, passkey with a virtual authenticator, home.
- **Attacks:** one test per row of the threat table, with a build flag that switches the defence off; the job fails if the test still
  passes.
- **Conformance:** the OpenID Connect suite for code flow with PKCE, in a nightly job.
- **Load:** `ever-one loadtest --gateway`: 500 requests per second, 10,000 sessions, 2,000 open connections, 200 apps; budgets of
  A-H67-31. The edge numbers come from the weekly account.

## 8. Phases

1. Repairs of today's wall (useful alone). 2. Core and server form on a node, `shadow`, then `on`. 3. Clusters. 4. People, requests,
   emergency, home, authorisation server. 5. Review. 6. Update, move. 7. Worker form, after the edge cloud target.
8. Second phase of sign-in (SAML, SCIM).
