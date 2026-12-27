# Spec H67: App gateway — one front door, in the customer's own place, that signs people in and lets nobody else reach an app

**Contract:** [S2, the gateway protocol](contracts/S2-gateway-protocol.md): what every gateway does in front of every app. Ever One and
Ever Works each build a gateway of their own against it. Where this spec and S2 differ, S2 counts.

**Parents:** [H06](../027-edge-domains-tls/spec.md), [H07](../028-kubernetes-targets/spec.md), [H23](../044-access-control/spec.md),
[H40](../061-traffic-management/spec.md), [H41](../062-edge-security/spec.md), [H55](../076-single-machine-home-mode/spec.md). The
contracts S1 (App document) and S6 (App package) are in [H68](../089-app-document-release/spec.md). The edge cloud target, services for
apps (connections, money, mail, events), tools for agents, approvals, and the desktop app are described by later specs, named here by what they do.

---

## 1. What this adds

Today a route on an own server can ask One whether a visitor may pass. It works on nodes only, it stops when One is away, and the app gets
an account id in a plain header. H67 puts one gateway in front of all apps of a workspace on a target. The gateway signs people in,
decides alone from a signed policy, and gives each app a signed identity. It runs on nodes, on clusters and on the edge cloud.

| Piece | Where |
|---|---|
| **The decision core**: hosts, paths, headers, sessions, policy, tokens, authorisation server, pages. No I/O | new crate `crates/app-gateway-core` (T2) |
| **The server form**: one program, own image, for nodes, clusters and this computer | new crate `crates/app-gateway-server` (T2), binary `ever-app-gateway` |
| **The worker form** for the edge cloud | new crate `crates/app-gateway-worker` (T2, WebAssembly) |
| **The control side**: gateways, apps, grants, invitations, requests, sources, policy, install, update, move | new plugin `crates/plugins/app-gateway` (T4), schema `p_app_gateway` |
| **The seam**: policy types, `GatewayApps`, `GatewayHosts`, `GatewayLink`, `AppProbe`, `GatewayServices` | new contract `crates/contracts/app-gateway` (T1), with a fake |
| **Console pages**: access per app, people, requests, sources, gateways | new package `packages/plugins/app-gateway` |

## 2. User scenarios

1. **The same wall, better (P1).** An app on a server has `auth: { platform: { roles: [admin] } }`. The workspace switches the server
   to the gateway. Nobody signs in again, the app still gets `X-Ever-Account`, and it now also gets a signed identity. With One switched
   off, people keep working. *Test:* node sandbox, switch under load, then One stopped for an hour of fake time.
2. **A private app on a cluster (P1).** A route with a gate is deployed on a cluster, where it was refused before. A stranger gets the
   sign-in page, a member the app, and a pod outside the gateway cannot reach the app. *Test:* `kube-sandbox`.
3. **Invite a partner (P1).** Dana invites `lee@partner.example` as guest of one app for 30 days. Lee signs in with a verified address,
   sees one app on the home page and gets 404 for every other. On day 31 the app is closed to Lee. *Test:* e2e with the fake clock.
4. **Ask for access (P1).** A member opens an app without a grant, writes one line, and an app admin says yes as `editor`. *Test:* e2e.
5. **A removed person (P1).** Dana removes Sam. Sam's open WebSocket closes within 60 seconds; sessions, tokens and clients are dead.
   *Test:* e2e.
6. **The control plane is away (P1).** One is off for two days. People sign in with a passkey and work. An administrator removes a person
   at the gateway. When One returns, the removal is still there. *Test:* e2e with a blocked link.
7. **An open-source app (P1).** An app that knows only OpenID Connect gets its client and secret at install; its users sign in without a
   second password. *Test:* a real app image from the catalogue fixtures.
8. **The customer's cloud (P1).** A person approves a plan; the gateway runs in their account; the first administrator is claimed by
   a link that works once. *Test:* the edge fake in CI, a real throwaway account weekly.
9. **Update and back (P1).** A new gateway version fails its check after the switch; the old one serves again and no request of any app
   was lost. *Test:* load during both switches.
10. **A closed app (P2).** An app marked `adminsMayOpen: false` refuses a workspace admin. The admin writes a reason, signs in again and
    gets 60 minutes. The app's own admins see it at once. *Test:* e2e, audit rows on both sides.

## 3. Decisions

### 3.1 Core without I/O, two shells

1. **The core is a state machine.** `Core::start(event)` and `Core::resume(answer)` return a list of `Need` or one final `Decision`
   (`Answer`, `Forward`, `Upgrade`). A `Need` is a store operation, a signature, a check of a foreign signature, an HTTP call to a named
   source, or a notice. The core has no clock, no random source, no async and no socket: each event carries the time and 64 random bytes.
   At most 8 rounds per request; a ninth is a defect and ends the request with 500 (test: no recorded trace needs more than 6).
2. **What is in the core:** all of S2 §2 to §7, the pages (3.12), the authorisation server (3.10), the policy check and its difference,
   the audit lines, the names of cookies and headers. **What is in a shell:** sockets, TLS towards sources, streaming of bodies, the store
   adapter, keys in the platform's crypto, timers. A shell may not decide. A lint test fails when a shell crate reads a cookie, a role or
   an `X-Ever-` name by itself. **Shared, not written here:** `ever-app-route` (hosts, paths, public routes, headers and cookies of S2 §2),
   `ever-app-token` (S2 §4) and `ever-app-policy` (S2 §5: check and difference), each a Rust crate and a TypeScript package on the same
   vectors in `ever-co/primitives`. Calls to sources go through the existing
   `ever-outbound-guard`, log lines through `ever-redaction`.
3. **Bodies never enter the core**, except forms and JSON of the gateway's own pages, at most 64 KiB.
4. **The same traces run on both.** `crates/app-gateway-core/fixtures/` holds recorded traces (events, needs, answers, decision). CI runs
   them natively and in the WebAssembly build; the two outputs are equal byte for byte. Contract fixtures S2 §9 are turned into traces
   too.
5. **Cryptography.** ES256 in the fixed 64-byte form of JOSE. `crates/crypto/src/ecdsa.rs` signs images in ASN.1 form only, so a new
   module `es256.rs` is added there for the server form (on `ring`, already in the tree). The worker uses the platform's own crypto.
   SHA-256 and the constant-time comparison are pure Rust inside the core. Foreign tokens are checked as `crates/crypto/src/jws.rs` does:
   RS256 and ES256 only, the key set decides, never the token.

### 3.2 Server form

6. **One program, many gateways** (S2 §5). `ever-app-gateway serve` holds one logical gateway (`gtw_`) per workspace, target and home
   host. Every row, key, cookie hash and audit line carries the gateway id. A node runs one process; a cluster one Deployment. An
   installation with fifty workspaces on one cluster therefore runs one program and fifty gateways, each with its own signing keys and
   policy key.
7. **Three listeners.** `front` (a unix socket or a port, plain HTTP, only from the edge proxy), `services` (private, for apps: the key
   set and the services of the platform), `admin` (a unix socket: agent, recovery command). The gateway never ends public TLS; that stays with the edge proxy or the
   ingress.
8. **On a node.** The agent runs the program as a platform container labelled `ever.edge=app-gateway`, beside the proxy container
   (`ever.edge=caddy`). The proxy keeps certificates, the HTTPS redirect, redirects of the route and the maintenance flag. A route with a
   gate goes public listener → `unix//run/ever-edge/apps.sock` → gateway → the proxy's **new inner listener**
   `unix//run/ever-edge/inner.sock` → the route's handlers and upstreams as compiled today. So timeouts, path rules, balancing and later
   H38, H39 and H40 parts stay where they are, and the gateway never needs a container address. The inner listener picks the route by a
   header that only the gateway can send: the socket belongs to a group that holds the agent, the proxy and the gateway, and S2 §2 step 2
   removes the header from outside.
9. **On a cluster.** A Deployment with two replicas on different nodes, a PodDisruptionBudget, a Service.
   `crates/k8s-render/src/routes.rs` refuses every `auth` except none today; with a gateway on the target it renders the route's backend
   as the gateway's Service instead (Gateway API with a `ReferenceGrant`, or Ingress). A NetworkPolicy on each app lets in only the
   gateway's pods and the app's own environment. A probe pod tests that the cluster enforces it; if not, the target reports
   `privateNetwork: false` (S1 §6) and the mode `headers` is refused. On nodes and on the edge the probe `direct-reach` (TM-4) gives the
   same answer. On a node the gateway is never on an environment's own network: it is alone on an internal network of its own, and for
   each environment with processes behind it the agent makes an internal network for that environment, where only the gateway and the
   containers of those processes are. The agent also reports the field, with `app_gateway.apply` and the read-only `app_gateway.look`:
   it is false when any way into the processes of such an environment skips the gateway. That is a container port published on the host
   by a container on the environment's network, a layer-4 route to one of its processes, or an HTTP route without `auth: app` to one of
   them, which Caddy sends straight to the app. Routes through the gateway, its public routes included, do not count. The agent reports
   the field and refuses nothing for it. Nothing else sets this field to true.
10. **On this computer.** The same program, one gateway, S2 §8, started by the desktop app's shell as a child process: it takes its first key on
    standard input and ends with its parent. Store: a file (decision 15). `privateNetwork` is always false here (S1 §3.3).
11. **No request is lost at a restart.** A new process opens its own socket, reports ready after it has loaded its policy and keys, the
    proxy moves new requests to it, and the old one ends after its open connections, at most 15 minutes.

### 3.3 Worker form

12. **A thin shell** with a service binding per app, the SQL store, and the single-writer object of decision 15. Its JavaScript part is a loader of fixed text, about 20 lines, around the file that the toolchain writes: it names the entries (request, minute trigger, `AppDoor`) and starts the program anew after a crash or a forced
    end. No line of it decides. The toolchain's own entry is not used: it offers every exported function of the program as a method to any worker that has a binding to the gateway. The single-writer objects, the inner entry and
    the minute trigger come from the Rust build; only the name of the inner entry stands in the loader, because the binding library has no word for it. The map from app to binding comes from the policy's `route`. Bindings are
    changed only by the edge cloud target's driver, under its lease. The single-writer object lives in a system bundle of its own. The worker has one minute
    trigger for all apps: it calls the schedules of the apps,
    sends waiting deliveries and does the gateway's own timers. A release under test is called by decision 77 with the
    cloud's version header; the gateway removes that header from outside requests.
13. **Without an own domain** (S2 §1) each app has a front part of at most 20 lines, written from a template of this spec and uploaded by
    the edge cloud target's driver. It calls the gateway's inner entry `AppDoor` through a binding whose fixed properties hold app id and host. `AppDoor` reads them
    from the binding only; a request that reaches `AppDoor` without them is refused.
14. **Gate: a trial on the edge cloud.** The worker form starts only when all hold: at most 1.5 MiB compressed, start under 100 ms, a signed-in request at
    most 10 ms CPU at the 99th percentile, 100 MB request body and an endless event stream pass without buffering, a WebSocket stays in
    the path with a check every 60 seconds (or the answer is `maxLife`), ES256 through the platform, 50 parallel reservations on one
    object. **If one fails, we write a small TypeScript worker of our own** for the request path (S2 §2 and §4, session check, policy) on
    the shared packages of decision 2; it runs the same traces. The home (sign-in, authorisation server, pages) stays the core in a second
    worker, unless size, start or cryptography failed: then it moves too. The server form is not touched.
    **The gate is passed** with the policy as a binary form (decision 94) and the rules of decision 95; the fallback is not needed. The size of the full core is an estimate, 0.9 to 1.4 MiB:
    CI measures the packed bundle in every pull request, warns at 1.2 MiB and fails at 1.5. Above 1.2 the home becomes a bundle of its own from the same crates.

### 3.4 The store

15. **One set of named, atomic store operations** (`plan.md` §2), three adapters. Free SQL does not exist in the core.

    | Target | Strongly consistent part: sessions, codes, counters, approvals, key state, highest policy version | The rest: people, sources, clients, audit, usage |
    |---|---|---|
    | edge cloud | single-writer objects in a bundle of their own: one `root`, 16 for sessions by the first hash digit, one for money | the provider's SQL store |
    | cluster | PostgreSQL, own role and schema `app_gateway`: the product's server or one of H14 | the same |
    | node, this computer | one SQLite file, write-ahead log, by one process (`sqlx` with `sqlite`, as `crates/instance-agent` does) | the same |

    A late-consistent store may hold the public key set and nothing else. The file lies in a directory of the gateway's user only (mode
    0700). A copy is restored only by the agent, from H15's repository, after its signature is checked: the bundled engine has the open
    advisory RUSTSEC-2026-0459 about files written by somebody less trusted (`deny.toml` accepts it for one file today). The pull request
    that adds the adapter either takes the fixed version or extends that reason to this file.
16. **Read paths are short.** The policy is in memory; a worker's copy asks the `root` object for the current version at most every 10
    seconds. A session is read from the store and then kept in memory for at most 30 seconds. The person's state comes from the policy on
    every request and, on open connections, every 60 seconds. So a removed person is out within 60 seconds.
    In the worker form this also holds after a crash (decision 95).
17. **Sealed values** (source secrets, signing keys, connection secrets) use AES-256-GCM with a versioned key and the row's id as
    additional data, in the bound form of the shared crate `ever-crypto-envelope`. The sealing key is a file of the server form or a
    secret binding of the worker form. A new version is added beside the old one; rows are sealed again when read or by a job; a key is
    removed when no row names it. Sessions, codes and tokens are stored as SHA-256 only.
18. **Schema changes only add.** Each release runs against the schema of the two releases before it and after it. That is what makes the
    way back safe.
19. **Copies.** On a node the file is copied daily with the engine's own online copy and belongs to H15's platform state; a cluster's
    database is covered by H14 and H15; on the edge there is the provider's own point-in-time copy (the plan says how many days it holds)
    and the daily export of the edge cloud target, which has no private keys: after a restore from it the gateway makes new ones and apps learn them within 10
    minutes. A restored gateway reports its policy version and is shown as a fault until a person confirms (S2 §5).

### 3.5 The login wall of today moves

20. **First, two repairs of today's wall**, before any gateway exists. (a) On a public path the proxy skips the whole check, and with it
    the removal of a client's `X-Ever-Account`; from now on the header is removed on every path of a gated route. (b) The cookie
    `ever_gate` reaches the app; from now on it is removed before the app. Neither changes what a correct app sees.
21. **The settings stay valid.** `RouteAuth` keeps `none`, `basic`, `platform { roles }` and `oidc { … }`. It gains `app`: "who may open
    this is in the gateway's policy, not in the release". `app` is what H68 writes for an App document. `basic` stays a matter of the
    proxy.

    | Today | In the policy |
    |---|---|
    | `platform` without roles | `default: members` |
    | `platform { roles }` | `default: invited`, grants to the built-in groups `admins` and `members`; another workspace role becomes an ordinary group that One keeps equal to it |
    | `oidc { issuer, client_id, client_secret }` | a source of people of this workspace, one per issuer and client, sealed at the gateway |
    | `oidc.allowed_emails` | a whole domain: `source:<id>` with that mail domain; one address: an invited person |
    | `oidc.allowed_groups` | a group whose `claim` is that name |
    | `public_paths` | `publicRoutes`, all methods, prefix at a segment border |
    | `ip_allow`, `rate_limit`, `headers` | unchanged, in the proxy |

    A path that the old wall matched and S2 §2 would not (a prefix inside a segment) is listed by the check before the switch. It stays
    closed until a person accepts the new form.
22. **Running apps keep their header for one release.** A migrated route gets mode `headers` with `user: X-Ever-Account`, in today's form
    (`acc_…`, or `oidc:<email>`), plus the signed identity. If the workload also publishes its port on the host, the header could be
    forged before and still can; the route is marked so in the console and in the migration report. After that release the header is sent
    only where S1 §3.3 allows `headers`.
23. **People stay signed in.** For 24 hours after the switch a request with a valid `ever_gate` cookie and no new session is asked once at
    One, through the same `edge.gate` question the agent asks today. A yes becomes a normal app session and the old cookie is deleted.
    `/.ever/auth/callback` is answered for the same 24 hours, for browsers that were in the middle of signing in. If One is away, the
    person signs in again.
24. **Three positions per target**, `gateway.mode`: `off` (default in the first release), `shadow`, `on`. In `shadow` the old wall
    decides, the agent sends the same question to the gateway, and differences are counted and listed with both reasons. `on` is offered
    after seven days without a difference, or at once by a person who reads the list. Switching back is the same setting and one edge
    apply; people then sign in again.
25. **What leaves and when.** Release N: `off` by default. Release N+1: `on` for new targets. Release N+2: new targets have no old wall.
    The old code stays behind the setting while any target still uses it (constitution X).

### 3.6 Install, repair, update, move, rename

26. **Program `app-gateway.install`** (H02), one per gateway at a time: `plan` → `resources` → `start` → `pin` → `policy` → `claim` →
    `check`. Each step first looks at what exists and repeats safely, so "install", "resume" and "repair" are the same program. On the
    edge, `plan` and `resources` are the plan and ledger of the edge cloud target; on a node the agent's desired state; on a cluster the renderer. A refused step
    ends as `waiting` with the cause and what a person can do, and nothing is removed.
27. **`pin`.** The gateway makes its signing keys and its control key itself. One gets only the public halves. The gateway gets the public
    half of the workspace's policy key and shows its fingerprint on the claim page.
28. **`claim`: the first administrator.** A link that works once, for one hour, its secret behind the `#` so that no server log holds it;
    only the hash is stored. Before the claim the gateway answers every host with 503 `app_not_ready` ("not set up yet") and nobody can
    sign up. The claim page signs the person in, then shows ten recovery codes once. They are made at the gateway and One never sees them.
    A second claim needs decision 47.
29. **Update by digest.** A release names a digest, the S2 version, the suite version it passed and the schema range. The wanted digest is
    a setting of the gateway; One proposes, a person accepts (default), or the workspace turns on automatic updates with a window. Program
    `app-gateway.update`: fit check between control plane and gateway → new beside old → ten self-checks → switch → five minutes of
    watching → done. If the share of 5xx answers or the delay is worse than before by a set factor, the program returns to the previous
    digest and says why. The last three digests stay ready. On the edge the way back is always our own release by digest, with the
    bindings of now, never the provider's older version.
30. **One gateway, one control plane** (S2 §5 `owner`). A second one may read. Taking over needs a fresh sign-in at the gateway.
31. **Move the base domain.** Program `app-gateway.move`: the new domain is added beside the old one; hosts answer on both; each app is
    redeployed with its new `EVER_*` values, one after the other; until then the gateway signs with the `iss` that the app's running
    deployment knows. Then the home moves, old hosts redirect for 30 days, and people sign in again. Passkeys are bound to the home's
    host: the plan names everybody who has nothing else, and the move waits until they have added another way or an administrator goes on
    without them.
32. **Rename an app.** Only the host changes; the app id, grants, data, `aud` and `sub` stay. The old host answers 308 to the same path
    for 30 days; after a deletion `app_gone`. In that time no other app gets it (S2 §6).
33. **Remove a gateway.** Its apps must be moved or closed first. The store is exported, offered for download, and kept 30 days. Nothing
    of the customer's is deleted.

### 3.7 Policy: written by One, decided by the gateway

34. **One compiles** the document of S2 §5 from its tables with a pure function. Same tables, same bytes. It is signed with the
    workspace's policy key, kept in the workspace's secrets backend (H09). A change in One is at a connected gateway within 10 seconds, a
    removal in force within 60.
35. **The gateway asks.** Server form: a held request to One, signed with the gateway's control key. Worker form: One posts the document
    to `/.ever/control/policy`; the document's own signature is the proof (at most 1 MiB, ten wrong ones an hour per address), and the
    gateway asks by itself, once an hour, in its one minute trigger (decision 12). **It reports back** every 60 seconds and after a change,
    exactly the fields of S2 §5 point 7: applied or refused version, program digest, protocol range, acts of administrators, counts per app
    and minute. H16 and the app's page read them; never a path, an address or a name.
36. **Widening** is computed in the core from the old and the new document: new administrator, wider `default`, new public or `tokenOnly`
    route, new foreign origin or `frameable` origin, new source, new grant to a source or to another app, an app that loses
    `adminsMayOpen: false`, a path that leaves `closedPaths`, `resourcePolicy: cross-origin`, `cors: app`, more methods on a public route, a grant that gives `admin`,
    a longer lifetime, a weaker second factor, `failClosed` switched off, a new or changed `claim` of a group, a route that another app has, and
    a person or an app that a local change had taken away (this one always waits, S2 §5 rule 5). **Grants:** one to a person or a group is not a widening, because that is the usual way to let somebody in; one to
    `members` in an app with `default: invited` is, because it does the same as `default: members`. One to a source or an app counts as new also when its role changes (unless the old one gave
    `admin` or the new one gives only `user`), when its mail domain goes or becomes another one, and when it ends later or never; while it waits, the subject has only what the old and the new one both give.
    **A shared route:** an app (an id in one environment) whose `route` is also the route of another one, in force, in the new document or among the entries of the last 30 days (apps that are gone or moved to another route), because it would open the
    other one's data under its own access; not when it was already in force and open with this route. While it waits it is `off`. So a port is given to
    another app only after 30 days, like a host (an app may use its own ports again at any time; with no unused port left, the one that has been free longest). **The claim of a group:** while a new one waits, the group has none. **A host** that is still kept for another app (S2 §6) is checked by the gateway from its own store and never waits for a setting: the app that takes it is `off` and reported.
    **In a new app** a waiting change leaves `default: members`, no public route, no foreign or `frameable` origin and no grant to a source. Its check paths are shown and do not wait: the first
    release is proven through them, and nobody's data is in the app yet. An app that was removed and comes back is not new: it is compared with its last entry, which the gateway keeps for 30
    days with its old host. Every widening is shown on the gateway's own page. With the setting "confirm at the gateway" (default off; only the
    gateway can switch it off) the rest of the document takes effect at once and the widening entries wait for an administrator with a
    fresh sign-in, at most seven days.
37. **Local changes** (S2 §5 point 5) get a number and are sent to One. Until One's document names that number, the gateway lays them over
    what it received. If One and the gateway change the same thing at once, the narrower state holds and both administrators see a notice.

### 3.8 Signing in

38. **Sources.** `account` (the person's Ever account), `oidc` (the workspace's own provider), `social` (a provider with the workspace's
    own client), `email-code`, `passkey`. Default at install: `account` and `passkey`. `email-code` appears when mail works.
    - `account`: One is the OpenID provider for its gateways at `/v1/app-gateway/signin/*` (code flow, PKCE, the gateway's control key
      instead of a secret, one exact return address). So Ever ID, team single sign-on and every other way into One work, and no gateway
      needs a client of its own there.
    - `social`: provider descriptions are data in the core (address, scopes, where the subject and the verified address stand). First
      ones: Google, Microsoft, GitHub, Apple. Client id and secret are typed in on the gateway's page and never pass through One.
    - A source may bind to a cloud account's own sign-in where the provider speaks OpenID Connect; it is then an `oidc` source.
39. **Changing a source** needs an owner, a fresh sign-in, and the gateway's own page. One's console, its API, agents and access tokens
    can read a source's state, never change it.
40. **Second factor.** A passkey with user verification counts as two. Otherwise the workspace may require one more (`off`, `admins`
    (default), `everyone`): a passkey or a time code; a source that states strong sign-in in its claims counts, if the owner trusts it for
    that.
41. **One person, several ways in.** An identity is (source, subject). It joins an existing person by itself only when both addresses are
    verified by a stated claim, the owner trusts this source for this mail domain, and the person has no identity there yet. Otherwise the
    person signs in the known way and adds the new one on their page: a fresh sign-in on one side, a completed sign-in on the other.
42. **Invitations** name one exact address, a role or groups, an end date, and work for 7 days by mail or by link. They are redeemed only
    by an identity with that verified address. A cancelled or used link and an unknown one give the same answer. One holds the invitation,
    the gateway its hash.
43. **Sessions** follow S2 §3. `sid` is the same for the home session and the app sessions made from it, so ending one person, one device
    or all is one store operation. The fresh sign-in has its own time stamp and is never extended by use.
44. **Never tell who exists.** Wrong code, unknown address, removed person, expired link: one answer, the same status, the same delay
    within 50 ms.
45. **Floods.** Sign-in starts: 10 per minute per address, 5 per 15 minutes per person; a mail code has 6 digits, 10 minutes, 5 tries;
    registration of clients 20 per hour per address. A request above the limit gets 429. On the edge the counters that protect accounts
    are in the single-writer object, the others in the worker's memory. Counts go to H30 as abuse signals, without addresses of people.
46. **Deactivate, reactivate, remove.** Deactivation ends sessions, access tokens, clients, waiting requests and consents at once;
    grants stay for the way back. Removal deletes the grants too. Both are possible at One and at the gateway.
47. **Recovery,** in this order: another way in; a recovery code (administrators); a sign-in link from an administrator for exactly that
    person, one use, one hour, audited, sent to the person's verified address. Only without mail it is shown to the administrator; then
    the person is told at the next sign-in and the session of that link opens no app with `adminsMayOpen: false`. Last comes the owner of
    the place: `ever-app-gateway recover` as root on the server, a Job in the cluster, or a one-time reset that the edge cloud target writes into the
    customer's cloud account. It opens decision 28's claim again and is shown to all administrators.
48. **Several organisations.** One home belongs to one workspace. A person who belongs to several sees a switch on each home to the others
    their Ever account knows. Nothing crosses: other cookie, other `per_`, other keys.
49. **The cloud's own access product** can stand in front as an outer ring (edge cloud only, off). The gateway then also checks that
    product's signed header, its issuer and audience. The plan says that it costs per person above 50 and breaks WebSockets when it is
    bound to the worker instead of the host.
50. **SAML, SCIM and directory groups** come in the second phase, as amendment to H23: One turns them into people and groups of the
    policy. Token and document stay as they are.

### 3.9 Who may open what

51. **Roles in the workspace** are H23's. Guards, checked at One and again at the gateway: nobody changes their own role, the last owner
    stays, and what a person has issued (invitations, tokens, clients, links) ends when the right to issue it ends.
52. **Access to an app** is `default` plus grants, each with a role and an optional end, to the subjects of S2 §5 rule 0: person, group,
    `admins`, `members`, a source with or without a mail domain (only addresses the source states as verified), another app, an agent, a
    service. Several grants add up. The roles are `user`, `admin` and those the app declares; the workspace maps groups to them. The check
    reads the policy in memory on every request.
53. **Access requests** (`acr_`). The refusal page lets a signed-in person ask with one line. One open request per person and app, five
    per day. Admins of the app are told (H17, or the gateway's mail). The answer sets a role and an end: none for members, 30 days for
    guests. When One is away the request waits at the gateway and says so.
54. **A guest** is a person of the gateway without a workspace membership. A guest sees only granted apps and no names of others.
55. **Apps closed to admins** (S1 §3.3). Emergency access needs a fresh sign-in and a reason of at least 20 characters, lasts 60 minutes,
    gives the role `admin`, and is shown at once to the app's admins and in the audit list. For other apps an admin who opens without a
    grant is written down as such.
56. **What the document opens** (S1 §3.3): public routes, `tokenOnly` routes, `foreignOrigins`, `frameable`, `resourcePolicy`. Each is listed
    on the deployment, on the app's access page and in the gateway's own list; a static app follows the same rule. `GatewayApps::publish`
    takes a wider value only with the id of an approved `app.rights` request (H68 decision 25) whose hash fits, or from a person's own
    action in One; else the old value stays and the answer is `Proposed`. A `tokenOnly` route looks at no session, gets `nobody` and at
    most 600 requests a minute per app (changeable); the app checks the caller. Cookies stay `SameSite=Lax`, so a foreign origin or frame of
    another site carries no session: it works with a token, on a public route, or from a host of the same site, and the page says so.
57. **States.** The gateway answers with what it was told or what it saw itself, in the codes of S2 §6: deploying `app_starting`, needs
    setup `app_not_ready`, paused or off `app_closed`, removed `app_gone`, no connection `app_unreachable`, too slow `app_too_slow`. It
    never guesses: without a told state, a refused connection is `app_unreachable` and nothing more. `mode: readOnly` (S2 §5; a move of
    H68) lets `GET`, `HEAD` and `OPTIONS` pass, refuses upgrades, ends open connections within 60 seconds, starts no schedule or delivery
    and answers the rest `app_read_only`. A page for a person says what happens next and tries again by itself.
58. **Speed.** Files with a build hash of a static app get one year, `private` unless the route is public. Opening an app on the home page
    sends a wake first (H38) while the next page loads.

### 3.10 Identity for apps, and the one authorisation server

59. **Identity tokens** are S2 §4, made by the gateway's own key. Rotation is a timer in the core: make, publish for 24 hours, sign, keep
    for 24 hours after the last use, remove. "Withdraw now" is a local action with a fresh sign-in. Apps read keys through the private
    `services` listener or binding.
60. **`oidc` mode.** Install makes a client with the app's exact return addresses, secret sealed and given through H09, and changes them
    with the host. ID tokens are ES256; a client that can only check RS256 gets it, with a key made at first need. No consent page for
    clients made by us. Standard endpoints: discovery, key set, authorise, token, user info, end of session.
61. **The same server for AI clients, native apps and tools**: registration, code flow with PKCE, the code for devices without a browser,
    refresh with rotation, revocation, the resource document for tools. What a person may choose on the consent page (organisation, apps,
    read or write) is the content of the later spec on services, on this spec's page. A used-again refresh token ends the chain and tells the person. The desktop app
    is the built-in client `ever-one-desktop`: `/authorize` accepts a bearer token of this client and no other, never from a page
    (a request with `Origin` is refused), and answers with the address instead of a redirect. The code in it is S2 §3's.
62. **Other tokens in, never mixed.** Personal access tokens (`eva_`, shown once, hash stored, apps and path prefixes, read only or read
    and write, end date required: 90 days, at most 365) and workspace keys for machines (`evk_`, kind `service`, with an end date and a
    list of apps and tools). A build job exchanges its own platform's identity token, made for this gateway as audience, for a
    15-minute token when a trust rule of H23 matches. A token outside its scope gets 403 and opens nothing else.
63. **The gateway's credentials end at the gateway.** Its cookies are removed (S2 §2 step 8). An `Authorization` value with one of our
    prefixes or our issuer is removed too, also when it is expired or withdrawn. Any other value is the app's own and passes (S2 §2 step
    2), but it signs nobody in: a private route without a session answers 401.

### 3.11 Pages: which are the gateway's, which the console's

64. **Rule.** The gateway serves what must work without One, and what must never pass through One. The console serves the rest.

    | Gateway home | Console |
    |---|---|
    | sign-in, invitation, code, passkey, sign-out, claim, recovery | install, update, move, repair, remove a gateway |
    | refusal, request for access, every app state | apps and their access, roles, groups, people, invitations, answers to requests |
    | home: apps, search, pins, state, help when empty | public routes, deploy list, outer ring |
    | my page: ways in, devices, access tokens, AI clients, connections | usage and limits, events, mail settings |
    | sources and their secrets, confirm a widening, keys, recovery codes | audit with filters over all gateways, export |
    | remove a person, close an app, end sessions, emergency access, waiting tool calls, local audit | everything above as read only |

65. **The gateway's pages** are plain HTML from the core: no framework, no script or font from elsewhere, at most 30 KB each, a strict
    content policy. Everything except passkeys works without script. Light and dark, keyboard, screen reader, the workspace's name and
    logo, texts in the languages of the product. The home has a web manifest, so it installs on a phone.
66. **Everything has an HTTP API.** The console's actions are One's action layer. The gateway's own actions are under `/.ever/admin/v1/`
    on the home host, described by an OpenAPI file inside the image. They accept a session with a fresh sign-in, never a token. The
    person's list of apps is also there as JSON for the desktop app and the console: icon, state, release, the document's `desktop` block, the review
    state (S6 §5), the workspace's settings for the desktop app and waiting notices. The desktop app's own client may read this list with its token.

### 3.12 Audit, measures, failure, off

67. **Audit** is S2 §7, written in the gateway's store in the same step as the change; if it cannot be written, the change does not happen
    (a plain request is served, and the gap is counted). Append-only, filters by person, app, action and time, export as JSON lines.
    Retention 90 days, 7 to 730, changed by an owner. Old rows are removed when new ones are written, not by a schedule. One receives a
    copy for its own list (H23), without page addresses of apps.
68. **Measures:** requests, delay added, decisions by code, sessions, sign-ins by source and result, policy version and age, key age,
    store errors, open long connections. They go to H16 and H54. Named log events, no secrets, no addresses of people.
69. **When something fails:**

    | What | What people see |
    |---|---|
    | One away | nothing, up to 30 days; new apps, invitations and wider rights wait (S2 §5) |
    | the gateway's store away | people with a session in memory for 30 seconds, then 503 with `Retry-After`; never an open door |
    | a source away | the other ways in; the page names the source that is down |
    | no valid policy | 503 `policy_refused` on every host; public routes too |
    | key lost (restored from a copy) | new keys at once, apps learn them within 10 minutes |
    | cluster without network rules, or a right withdrawn in the cloud account | the gateway goes on; the console shows which promise does not hold |
    | two administrators at once | second writer gets 409 with the other's change; for removals the narrower one holds |

70. **Off.** Per target `gateway.mode: off`; per app "close"; per gateway "close all apps" (people see "closed for now"). With the plugin
    off nothing is built in and routes with `auth: app` are refused at deploy with the reason.
71. **Customers without a cloud account** get the same program on our clusters, chosen by one setting at install (`place: yours | ours`),
    on our generated hosts. S2 §1's notice about a shared suffix is shown and apps marked sensitive are not offered it.

### 3.13 Threat model

72. **Boundaries:** (B1) internet → gateway, (B2) gateway → app, (B3) app → gateway's services, (B4) One → gateway, (B5) browser between
    two hosts, (B6) person ↔ administrator, (B7) the place itself (server, cluster, cloud account). **Not defended against:** whoever is
    root on the server or owns the cloud account; a person who gives their own unlocked device away.

    | Id | Threat | B | Defence | Test |
    |---|---|---|---|---|
    | TM-1 | identity header, forwarding header or route header sent from outside | 1 | S2 §2 step 2 before anything is decided | S2 `hosts and headers` |
    | TM-2 | two readings of one request (length and encoding both present, odd folding) | 1 | strict parser in the shell, refusal before the core; the proxy and the gateway run the same cases | S2 `hosts and headers` |
    | TM-3 | a path that the gateway and the app read differently | 1, 2 | one normal form is decided on and forwarded | S2 `paths` |
    | TM-4 | reaching the app past the gateway (container port, pod, cloud address) | 2 | private network, policy on the cluster, no public address on the edge; a probe from outside after each install and each deploy | probe `direct-reach` |
    | TM-5 | token of app A, of a preview, or an old one used at app B | 2, 3 | `aud` per app and environment, two minutes, no use after `exp` | S2 `tokens` |
    | TM-6 | another kind of token used as identity | 3 | own `typ` and `aud` per kind | S2 `tokens` |
    | TM-7 | signature tricks (`none`, other algorithm, foreign key) | 2, 4 | ES256 only, key by `kid` from the gateway's own set | S2 `tokens` |
    | TM-8 | theft of the hand-off code, replay, use on another host | 5 | one use, 60 seconds, bound to app, state cookie and return path | S2 `sessions` |
    | TM-9 | signing a victim in as the attacker | 5 | state cookie per host, refusal of doubled cookies | S2 `sessions` |
    | TM-10 | a cookie planted by a sibling host | 5 | `__Host-` names, doubled names refused, gateway names dropped from app answers | S2 `sessions` |
    | TM-11 | one app acting in another with the person's session | 5 | exact `Origin`, no "same site" rule, grant between apps | S2 `origins` |
    | TM-12 | a foreign page opening a WebSocket | 5 | the same check on the upgrade | S2 `origins` |
    | TM-13 | open redirect after sign-in or rename | 5 | return path rule, only hosts of the policy | S2 `sessions` |
    | TM-14 | guessing codes, links, accounts | 1 | 256-bit secrets, few tries, one answer | `guess` |
    | TM-15 | taking over an account through an unverified address | 6 | decision 41, invitation by exact verified address | `link-steal` |
    | TM-16 | an administrator who opens what is closed to them | 6 | decision 55, visible to the app's admins | `emergency` |
    | TM-17 | an agent or a stolen console session that widens access | 4, 6 | decision 39, confirmation at the gateway, fresh sign-in, no token accepted | `widening` |
    | TM-18 | a taken-over control plane | 4 | where One holds no right to change the gateway's program: it cannot read secrets or sign identities; widening is shown and may need confirmation; a person can cut it off. Where One holds that right (a connected cloud account, a node agent), it can replace the program: decision 86 | `hostile-control` |
    | TM-26 | a page of an app that sends a changing request to the home or to `/.ever/…` with the visitor's cookie, or shows the home in a frame | 1, 2 | decision 79: own origin, form token, no frame | `sibling-post` |
    | TM-19 | an old or forged policy, or a restored gateway | 4 | signature, rising version in the strong store, fault shown | S2 `policy` |
    | TM-20 | a removed person with an open connection or token | 1 | the person's state on every request, a check every 60 seconds on open connections | S2 `policy` |
    | TM-21 | an app that harms the gateway (giant headers, endless answer, cookies of the gateway) | 2 | limits on heads, time limits, names dropped | `bad-app` |
    | TM-22 | a malicious client registration with a trusted name | 1, 6 | no rights before approval, the name shown as a claim, 24 hours | fixtures of the tools contract |
    | TM-23 | reading the store or a backup | 7 | sealed values, hashes, key outside the store | `sentinel` |
    | TM-24 | a changed gateway image | 7 | install by digest, signed release, digest reported and compared | `digest` |
    | TM-25 | a forged or repeated order for a test call, used as a way in | 1, 4 | decision 77: signed, one use, 60 seconds, one app, environment, version and path, no content back | `probe-order` |

73. **Independent review.** Before the first customer's data passes a gateway, people or agents who wrote none of its code review core,
    both shells, the migration and this table, with the running server form and later the worker form in front of them. Every finding is
    fixed with a test or accepted in writing by the maintainers, with a reason and a date. The worker form gets its own review. A change in the
    core's sign-in, token or policy part later needs a second reader who did not write it.

### 3.14 Surfaces (constitution IX)

74. **Actions:** `app-gateway.gateways.list|get|install|repair|update|rollback|move|remove|set_mode|shadow_report`,
    `.apps.list|get|set_access|close|open|rename`, `.grants.list|create|delete`, `.people.list|get|pause|resume|remove|end_sessions`,
    `.invitations.list|create|cancel`, `.requests.list|approve|refuse`, `.sources.list` (read only, decision 39), `.roles.map`,
    `.audit.list|export`, `.policy.show|diff`. REST under `/v1/app-gateway/…`; MCP tools for all; CLI `ever-one gateway …` and `ever-one
    access …`. No action returns or takes a secret. Not for agents: `install`, `update`, `move`, `remove`, `set_access` to a wider value,
    `grants.create` with role `admin`, `requests.approve`.
75. **Rights** (H23 verbs): `app-gateway:read` (member and above, own apps), `app-gateway:approve` (admins of the app, for its requests),
    `app-gateway:manage` (workspace admin; project admin for their apps), `app-gateway:install` (workspace owner and admin),
    `app-gateway:audit` (extra verb at level `view-sensitive`). A guest has none of them.
76. **Live topics:** `app-gateway:<workspace>` with gateway state, requests and people changes; ids only.
77. **The test call** (slot `AppProbe`) is how every target proves a release. One sends an order signed with the workspace's
    policy key, with its own `typ`: one use, 60 seconds, one app, environment, version and path. The gateway calls exactly that version as
    the built-in test identity (`kind: service`, role `user`, no address) and answers status, time and the hash of the body, never the
    body. A second call without a session must be refused. Both are audited. No sign-in, token or grant from outside gives this identity.
78. **Who counts.** A member of the workspace counts for the plan once, whatever number of apps they open. Guests (decision 54) never count
    and are free up to the limit `guests` of the plan; above it new guests are refused and existing ones keep access. The gateway reports
    only the number of members and guests of the month, no names. Without One the gateway counts and never blocks.

### 3.15 Further decisions

79. **The gateway's own pages take changes only from themselves.** Apps are sibling hosts of the home, so the browser sends the home's cookie along with a request that a page
    of an app starts; `SameSite=Lax` does not stop that between hosts of one site. Therefore every request that changes something on the home host or under `/.ever/` of any
    host (sign-in steps, consent, sign-out, the administration API, answers to waiting calls) is accepted only when its `Origin` is that same host and it carries the form
    token bound to the session; a request marked by the browser as coming from another host or site answers `origin_refused`. JSON routes accept only `application/json`. A
    `GET` changes nothing. Every such page sends `frame-ancestors 'none'`. The rule is one check in the core, in front of the route table, so a new route cannot forget it.
80. **Whose address (S2 §2 step 9).** Node: the edge proxy is the gateway's only peer (unix socket), and the proxy takes the address from the connection; when the customer has
    an entry in front of the proxy, its address ranges are named at installation and only then the last address that entry added is taken. Cluster: the same with the ranges of
    the ingress. Worker form: the cloud's own header for the connecting address, which no client can set. The app gets `X-Forwarded-For` with exactly that one address. A
    forwarded header from any other peer is never believed. Changing the named ranges is shown to administrators like a widening.
81. **The answer to a report carries the newest version (with decision 35).** In the worker form One answers each 60-second report of the gateway with the newest version number
    of the policy and, when the gateway's is lower, with the document. So a removed person is out within 60 seconds also when One's own call to the gateway's address is refused
    (the cloud's bot check on a free address). The hourly question stays as the last net.
82. **A new owner (with decision 30; S6 §4 rule 7).** The gateway pins its owner's policy key. It accepts another key only in a document signed by the old and the new owner, or
    after an administrator's fresh sign-in on the gateway's own page, which names the new owner and its key, and only when the ledger holds the release record (edge) or the
    installer's file names the new owner (server). The new owner's first document is compared with what the gateway holds and shown as a difference of access before it
    applies (decision 36). The gateway's own audit list keeps the take-over.
83. **The test call is narrow (with decisions 36 and 77; S2 "Test call" and §5 rule 6).** An order is accepted only with `GET` or `HEAD` on the paths that the app's document
    names for health and for the check after a release, and in the form `tools` of decision 92. Everything else answers `test_path_refused` and is audited. A new check path,
    a public app, a public route and a new sign-in source are widening, shown to administrators also when One is silent. Whether such a change must be confirmed is a setting in
    the gateway's own store; it is switched off only there, with a fresh sign-in. A waiting change keeps its old value and the rest of the document applies.
84. **People outside the workspace are asked first (with decision 38; S2 §3).** The source `account` tells a gateway who a person is without a question only when that person
    has a part in the gateway's workspace. Anybody else first sees one page of the account service that names the workspace and the values, and says yes. The yes is kept per
    person and workspace and can be taken back on the person's account page. So a gateway cannot learn who somebody is by sending them a link.
85. **The desktop program is a built-in client (with decisions 43 and 61; S2 §3 "Desktop shells").** `ever-one-desktop` is public, uses PKCE, returns only to the program's own
    scheme, has no secret and is never removed as unapproved. Its token is a desktop session of one person at this gateway, changes at each use, and opens nothing but
    `/authorize` for an app: no administration, no service, no tool. A token used a second time ends the chain and tells the person; there is no time of grace (the
    desktop app signs in again). An app session made with it carries the `sid` of that chain. The request may carry `device` and `device_name`; "my page → devices" shows them. A control
    message of the owning installation that names a device ends its chain and its app sessions within 60 seconds; the next request answers `device_ended`. The page that ends
    this client's sign-in names the computer and shows the code as ten characters, good for 5 minutes and 5 tries.
86. **What a taken-over control plane can do, place by place (with TM-18).** Where One holds a right to change the gateway's program, taking over One is taking over the
    gateway. That is so on the edge while the account is connected (the driver may replace the worker, and it wrote the sealing key as a secret), and on a node through the
    agent's orders. The defences there stand outside the gateway. Edge: "disconnect between deploys", so that One holds no token most of the time. Node: the
    agent starts only a gateway release whose signature it checked against the key built into the agent, and refuses an order that mounts the gateway's data directory into
    another container or changes its user (section 10). A gateway that the customer installs and updates by hand gives One no such right; only there does TM-18 hold without
    this sentence. The docs page "what is not defended" says it in these words.
87. **The first administrator again, without One (with decision 47).** Server form: the recovery command on the `admin` socket. Worker form: a secret written with the cloud's
    own tools; the gateway offers the first-administrator page once for that hash and then forgets it. Both stand in the docs and on the recovery page.
88. **The trial measures more, and what its fallback covers (with decision 14).** Added to the gate: the inner entry `AppDoor` with the fixed properties of a binding, the
    single-writer object and the minute trigger from the Rust build (the cloud's page on Rust names only the request, schedule and queue entries); the start with a policy of 200
    apps and 2,000 people; processor time against the free plan's 10 ms a request. If entries, object or trigger cannot be written in Rust, the shell of decision 12 becomes a
    TypeScript file of fixed text that exports them and calls the core: no line of it decides, so this stays inside decision 12. **The fallback of decision 14 is complete for the
    request path only.** If size, start or cryptography fail, the home moves too, and that is a second full sign-in and authorisation server, for which this spec has no task and
    no review. Then the worker form stops, and the maintainers get the numbers and the choice.
    The worker form is offered on the paid plan. The first request of a new copy, and a run of the minute trigger with many due calls, can take more than the 10 ms
    of processor time that the free plan allows. So the check of a target says for the free plan: the gateway needs the paid plan.
89. **Removing a gateway is proven (with decision 33).** It is one program with the steps of decision 33; A-H67-50 proves it.
90. **People only (with decision 74).** What decision 74 keeps from agents is also refused for the stored sign-in of the command line, for the desktop program's session and
    for a key. It needs a session that a person signed in to in a browser. The command line makes the request, prints the address of its page, waits and reports.
91. **The minute trigger on the small plan (with decision 12).** One run may make as many calls as the report says (`timerCallsPerMinute`). Order: the
    gateway's own timers, then schedules, then the deliveries of services for apps. What is left waits for the next minute, and the measure `gateway_timer_left` counts it.
92. **The tool list of a staged release (with decision 77).** For an app that serves its tools itself, One cannot build the list from the package, and a test
    call gives no body back. So an order has a second form, `tools`: the gateway asks the staged version the protocol's opening message and the list question on the document's
    tool path, keeps the list as waiting in its own store, and reports names, texts, schemas and hashes to One through `GatewayServices` (at most 200 tools and 2 MiB, else
    `tool_list_too_large`). One compares and asks `tool.change`. Nothing else of an answer leaves the gateway.
93. **Rules of S2 §2, §5 and §10.** Built as the contract says:
    - header names: `_` read as `-`, other characters removed, headers named in `Connection` removed; every `X-Ever-*` name from outside removed except the list in `pass.json`. One's
      own trust headers (`X-Ever-Subject`, `-Workspace`, `-Scopes`, `-Wake`, `-Wake-Target`, `-Origin`, `-Origin-Release`, `-Route-Release`) are not on that list;
    - the gateway answers a browser's preflight itself, and its own answers can be read by an origin that is allowed;
    - who may read an answer of the app is decided by the gateway too (S2 §2 step 11): the app's own `Access-Control-Allow-Origin` and `-Credentials` never pass, unless the document says `access.cors: app`;
    - a change made at the gateway keeps a number and survives a later document until the document has taken it in; giving back what it took needs a yes at the gateway;
    - a lost policy key is replaced only by an administrator at the gateway;
    - reports are signed and numbered, and fetched when One cannot be reached from outside;
    - tokens of this gateway start with `evg_`; paths of events, mail and schedules answer 404 from outside; a client is approved for named apps;
    - the page for administrators shows the digest that runs and since when. No text of One says that One cannot replace the gateway: it holds the credential that deploys it.

94. **The policy in the worker form (with decisions 14 and 16).** The signed document stays the only source. The `root` object checks it, puts the gateway's
    own changes on top, leaves waiting changes out, and writes the result once as one **compact binary form** that a request searches without unpacking it.
    - **Why:** unpacking the JSON of 200 apps and 2,000 people takes a new copy more than the 10 ms of decision 14 at the 99th percentile. The form stays well below it and has less
      than a third of the size.
    - **Layout:** fields, order and indexes stand in the docs of the crate that builds it. Groups stay groups:
      resolved to people they would be larger than the JSON. It must also hold sources, agents and services as subjects, `until` of a read-only app, limits, sign-in settings.
      A subject or a field the reader does not know gives no right.
    - **Stamp:** every form carries 128 random bits, new with each writing, and copies compare these. The version, or a counter of the store, is not enough: both can come back to a number
      they had, after a change at the gateway or after a restore, and a removed person would stay in.
    - **One question, one answer:** a copy asks at most every 10 seconds with its stamp; the object says "the same" or sends the whole form. One request reads for all others of the copy;
      they look again every 4 ms and wait for no promise of another request; after 2 seconds the next one reads itself.
    - **A request keeps the form it started with** until its answer ends. Looking the app up again later could find another app at the same place.
    - **Broken in any way** (length, check, layout, other stamp than announced): the whole form is refused, 503 `policy_refused`. Never 200, never 403.
    - **Two layouts at a release:** gateway and object are two bundles. The question names the layouts the copy can read, newest first; the object answers with the newest it can write too and
      writes its own and the one before. The object is released first. No layout in common: 503 and a fault in the report; the release's check (decision 77) finds it before any traffic.
    - The server form keeps the policy in memory as today and does not need this form.

95. **A crash and a forced end in the worker form (with decisions 12 and 16).**
    - The cloud ends a request that uses too much processor time in the middle of a step. The program then refuses every later call. The loader starts it anew before it hands the next request in. The start-up work that only saves time (the
      warm-up) runs at the first start of a copy, never at a restart, because there it counts for a visitor's request.
    - **An open connection ends when the program that checks it is gone.** After a restart the old program's timers never run again, while the platform goes on passing the bytes. So each open stream and socket has a timer of the platform that
      ends it within 5 seconds of a restart (socket: code 1012). Without it a removed person kept the stream.
    - A crash answers 500 to every request the copy is working on, not only to the one that caused it. So core and shell are built with the lints that refuse `unwrap`, `expect`, `panic`, indexing and unchecked arithmetic, and the parsers are fuzzed.
    - Work of a request whose caller has gone is neither finished nor dropped. Nothing may wait for it.
    - Long answers pass through the platform's own stream class that changes nothing. The standard one costs about 9 ms of processor time for each MiB.
    - **The server form** has the same duty in another shape: when the task that checks a stream ends by a fault, the stream ends with it. One test with the same words covers both.

## 4. Plugin and crate surface

| Crate | Tier | Content |
|---|---|---|
| `crates/app-gateway-core` | T2 | state machine, policy, sessions, tokens, authorisation server, pages, traces; builds for `wasm32-unknown-unknown` |
| `crates/app-gateway-server` | T2 | binary `ever-app-gateway`: `serve`, `init`, `recover`, `export`, `self-check`, `version`; adapters for SQLite and PostgreSQL |
| `crates/app-gateway-worker` | T2 | WebAssembly shell, single-writer object, template of the front part |
| `crates/contracts/app-gateway` | T1 | policy types, `AccessSummary` (who can open an app and what is public, for the plan of the edge cloud target); slots `GatewayApps` (H68 and `resources` publish apps), `GatewayHosts` (a target installs a gateway), `GatewayLink` (a target carries control messages), `AppProbe` (decision 77), `GatewayServices` (filled by services for apps); fake |
| `crates/plugins/app-gateway` | T4 | schema `p_app_gateway`, programs, actions, the `account` source, policy compiler, `AppProbe`; fills the edge cloud target's slot `SystemBundles` (gateway and front part by digest) |
| `crates/crypto` | T2 | new module `es256.rs` |
| `crates/contracts/deploy`, `edge`, `node-proto` | T1 | `RouteAuth::App`; `HttpRoute` upstream "gateway" and the inner listener; commands `app_gateway.apply`, `app_gateway.shadow` and read-only `app_gateway.look` |
| `crates/edge-caddy`, `crates/runner-agent`, `crates/k8s-render` | T2 | inner listener, gateway container, gateway backend for gated routes |
| `packages/plugins/app-gateway` | — | console pages |

Shared crates: decisions 2 and 17. Third-party code: `sqlx` with `sqlite` (in the tree), the `worker` crate for the edge cloud
(Apache-2.0), nothing else new.

## 5. Surfaces

REST, MCP and CLI: decision 74. Console: Workspace → Apps access (apps, people, groups, requests), Workspace → Gateways, App page → tab
Access, Deployment page → "Public routes". Gateway pages: decision 64. Docs: `docs/platform/app-gateway.md`,
`docs/platform/app-access.md`, and "Sign-in gates" in `docs/platform/networking.md` rewritten.

## 6. Acceptance criteria

- **A-H67-1** The trace set gives equal decisions natively and as WebAssembly (and in decision 14's TypeScript worker, if it is built), and
  every S2 §9 fixture is a trace. A shell that reads a role fails the lint (control case in the test).
- **A-H67-2** The shared black-box suite passes against the server form on a node, on a cluster, as a plain process and in the local
  profile of S2 §8 as a child process that ends with its parent; the release names the suite version.
- **A-H67-3** Today's wall: on a public path a client's `X-Ever-Account` does not reach the app, and `ever_gate` reaches no app;
  `crates/runner-agent/src/edge/sandbox.rs` and the `edge_gate*` e2e tests stay green.
- **A-H67-4** Each row of decision 21's table gives the same verdict in the old wall and in the gateway, for a matrix of people, roles,
  groups, addresses and paths; the one known difference (prefix inside a segment) is listed before the switch.
- **A-H67-5** Switching a node to the gateway under 200 requests per second loses none; a browser with `ever_gate` is not asked to sign
  in; the app gets the same `X-Ever-Account` value as before, plus a valid identity token. The switch to a node's first gateway
  changes its routes, so it is one load of the edge proxy's configuration, and a load closes the callers' idle kept connections: the
  load test counts apart the requests that clients which do not send again on such a connection lose. At most one per kept
  connection open at the load may be lost that way, none by a client that sends again (a browser does), and none at any later
  switch of the gateway (it moves a link and loads nothing, A-H67-11).
- **A-H67-6** Switching back to the old wall takes one edge apply and no redeploy.
- **A-H67-7** Shadow mode changes no verdict and finds a planted difference.
- **A-H67-8** A gated route deploys on a cluster through Gateway API and through Ingress; a pod outside the gateway is refused; without
  enforcement, with a published host port on a node, and on this computer the target reports `privateNetwork: false` and mode `headers` is
  refused.
- **A-H67-9** Install, killed after each step and started again, ends in the same state with nothing made twice; a refused step ends as
  `waiting` with a cause.
- **A-H67-10** The claim link works once, for an hour, appears in no log (sentinel), and before it no page signs anybody up; the recovery
  codes appear in no answer of One.
- **A-H67-11** Update and the way back under load lose no request; an older release works on the newer schema; a planted bad release
  returns by itself and names the reason.
- **A-H67-12** Adding and removing an app changes no other app's connections; an unknown host and a foreign app give the same answer; no
  credential is read before the host is known.
- **A-H67-13** Base domain move: both domains answer, each app sees the issuer its deployment knows, the plan lists people with only a
  passkey, old hosts redirect for 30 days.
- **A-H67-14** Rename keeps app id, grants, `sub` and `aud`; the old host redirects, then `app_gone`, and is refused to another app for 30
  days.
- **A-H67-15** Sign-in with the Ever account, an `oidc` source, each named social provider (recorded answers), mail code, passkey, and a
  required second factor.
- **A-H67-16** A source cannot be changed through One, by a token, by an agent or without a fresh sign-in; its state is readable.
- **A-H67-17** An invitation works only for its verified address, once, until its end; cancelled, used and unknown links answer the same;
  linking needs proof on both sides; the planted unverified address takes nothing over.
- **A-H67-18** One sign-in opens two apps without a second prompt, each with its own session; sign-out at home ends both; a reset ends
  all.
- **A-H67-19** Recovery by code, by an administrator's link, and as root on the server; each is audited and shown to the administrators; a
  link that the administrator saw opens no app closed to admins.
- **A-H67-20** Guard rails: own role, last owner, and an ended issuer whose invitations, tokens and clients stop on the next request.
- **A-H67-21** Grants to each subject of decision 52 with roles and end dates; an address the source does not state as verified gets
  nothing from a mail domain; a role change is seen by the next request after the policy arrives.
- **A-H67-22** Request for access end to end; the 31st day closes a guest; a guest sees no other name; two administrators answering at
  once give one result.
- **A-H67-23** Emergency access needs reason and fresh sign-in, ends after 60 minutes, and is on the app admins' page within 10 seconds.
- **A-H67-24** Deactivation and removal: sessions, tokens, clients and an open WebSocket end within 60 seconds; reactivation brings grants
  back, not sessions.
- **A-H67-25** A person in two workspaces switches between homes; no cookie, `sub` or key is shared.
- **A-H67-26** Access tokens and workspace keys: wrong app, wrong path, a tool not on the key's list, write with a read-only token, expired,
  shown once, only the hash stored; a build job's exchange works for its rule only; the app never sees a token of the gateway, not even an
  expired one, and does get its own `Authorization` value, which opens no private route.
- **A-H67-27** Key rotation on the fake clock with an app that caches for 10 minutes: no valid request is refused; a withdrawn key is dead
  after 10 minutes.
- **A-H67-28** Public, static and `tokenOnly` routes, foreign origins and framing: closed unless listed; the list on the deployment equals
  the policy; a wider value without an approved request, or with another hash, stays out of the policy and answers `Proposed`; the default
  headers are there unless the document opts out; a `tokenOnly` route ignores a valid session.
- **A-H67-29** With One blocked for 48 hours sign-in, opening, and a local removal work; when it returns the removal holds; after 30 days
  the promised things wait.
- **A-H67-30** A widening is shown at the gateway; with confirmation on it waits while the rest of the document applies; a policy with an
  older version, wrong key or foreign owner is refused and reported.
- **A-H67-31** Added delay at most 15 ms (median) and 50 ms (99th percentile) on the same network, at 500 requests per second and 10,000
  sessions, on seeded data, each request sent straight to the app and through the gateway at the same moment. A measurement counts only
  when the direct median is at most 5 ms and the direct 99th percentile is at most 20 ms. If either limit is exceeded, the test retries
  once after 30 seconds. A second overloaded run fails as inconclusive and reports both direct times and any non-200 responses. In a
  measurement that counts, every answer through the gateway is 200. 2,000 open WebSockets and event streams pass without buffering; a
  5 GiB upload passes the server form with flat memory.
- **A-H67-32** Limits: sign-in, code, registration; answers for existing and unknown people differ in nothing and by less than 50 ms.
- **A-H67-33** An open-source app in `oidc` mode (ES256 and RS256) and one in `headers` mode sign a person in; `headers` is refused where
  the app can be reached past the gateway.
- **A-H67-34** Authorisation server: the OpenID Connect conformance profile for code flow with PKCE, device code, rotation; a used-again
  refresh token ends the chain and tells the person; unapproved clients are gone after 24 hours; `/authorize` refuses the bearer token of
  any client but `ever-one-desktop`, and that one too when the request has an `Origin`.
- **A-H67-35** Every state of decision 57 gives its page and its code; a planted crash is not called "deploying"; opening from the home
  wakes a sleeping app; in `readOnly` a write and an upgrade are refused, an open WebSocket ends within 60 seconds and no schedule runs.
- **A-H67-36** Audit: each listed event once, nothing forbidden in it (sentinel), filters and export, retention changed to 7 days removes
  older rows; with the audit store blocked a grant change fails.
- **A-H67-37** Sentinels for source secret, signing key, session and token appear in no table in clear, no log, no metric, no answer, no
  policy; after a sealing key change the old key is not needed.
- **A-H67-38** The store away for a minute never opens a private app.
- **A-H67-39** Home page: search, pins, states, empty page, web manifest; every gateway page at most 30 KB, no foreign request, works
  without script except passkeys. *A person looks at* sign-in, home, refusal and my page on a phone and with a screen reader.
- **A-H67-40** Every change in the console has an action and an HTTP route (the parity test of H36); every local action is in the OpenAPI
  file of the image.
- **A-H67-41** Threat table: each row's test exists and fails when its defence is switched off. **The maintainers read** the review report: no
  open finding, accepted ones have a reason and a date.
- **A-H67-42** Worker form: the same suite on the edge fake in CI and weekly on a real account, with an own domain, then without one;
  the numbers of decision 14 hold on the released build.
- **A-H67-43** The outer ring on: a request without that product's header is refused, WebSockets work with the host-bound form, the plan
  names cost and limits.
- **A-H67-44** The same image serves `place: yours` and `place: ours`; on a shared suffix the notice is shown and a sensitive app is
  refused.
- **A-H67-49** A member who opens five apps counts once; guest number limit + 1 is refused with `guest_limit_reached`, the earlier guests keep
  access, and with One away nobody is blocked. The report holds two numbers and no name.
- **A-H67-48** After 200 requests of known status and delay the counts in One match within two minutes, and the report holds no path,
  query, address or name; a refused policy shows its reason in One.
- **A-H67-45** With the plugin off the build is green, nothing of it ships, and today's wall works as before.
- **A-H67-46** Second phase: a SAML sign-in and a SCIM group change arrive as people and groups of the policy; token and document format
  do not change.
- **A-H67-47** The test call reaches exactly the ordered version on node, cluster and edge and returns no content; an order that is forged,
  used twice, 61 seconds old or for another app, version or path is refused; a person, token or app cannot get the test identity.

- **A-H67-50** Removing a gateway: refused while an app is open on it; the export is offered and kept 30 days; afterwards nothing answers at its hosts and the ledger shows
  it; a second run changes nothing.
- **A-H67-51** A page of app A that posts to the home, or to `/.ever/…` of app B, with the visitor's cookies is refused with `origin_refused` on every changing route (the test
  is generated from the route table); a request without the form token is refused; the home does not load in a frame.
- **A-H67-52** A forwarded header from a peer outside the named ranges is not believed; the app sees exactly one address; proven on node, cluster and the edge fake.
- **A-H67-53** A test order with `POST`, or on a path the document does not name, answers `test_path_refused`; a new check path shows as widening while One is blocked; the
  confirm setting cannot be switched off through One.
- **A-H67-54** A person outside the workspace sees the question of the `account` source first, and no value reaches the gateway before the yes; taking it back works.
- **A-H67-55** The desktop client: its bearer token opens an app at `/authorize` and is refused there with an `Origin`; a token used twice ends the chain; the token is refused
  at the administration API, the services and the tool path; a device ended by a control message is out within 60 seconds.
- **A-H67-56** Another owner's key is refused without both signatures, and without the fresh sign-in and the record; the first document's difference is shown before it applies.
- **A-H67-57** Worker form with One's calls to the gateway blocked: a removed person loses access within 60 seconds.
- **A-H67-58** Every act of decision 74's last sentence is refused for the command line's session, the desktop session and a key; the command line prints an address and waits.
- **A-H67-59** The tool list of a staged app with its own tool server arrives in One as waiting, with hashes; a list above the limit is refused; no other body leaves the gateway.
- **A-H67-60** The node agent refuses an order that mounts the gateway's data directory elsewhere, and a gateway image whose signature fails (one planted case each).
- **A-H67-61** The fixtures of S2 §9 for names, preflight, `local-remove-then-old-document` and a lost key pass in both forms; a report with an old number or a wrong signature is refused;
  an administrator's page shows the running digest.
- **A-H67-65** Worker form: a request is ended by the cloud for its processor time; of the next 100 normal requests to the same copy at least 98 are answered right. The program crashes in a request, and in a task no request waits for: the next 30 requests are answered right.
- **A-H67-66** Worker form: 10 event streams and 10 sockets are open, the copy crashes: all 20 have ended 10 seconds later. A person is removed while their streams and sockets are open: all have ended within 60 seconds, those of others stay open. 100 MiB out cost at most 50 ms of processor time.
- **A-H67-63** Worker form, 200 apps and 2,000 people: p99 at most 10 ms over all requests at 50 at once, new copies included. Under load 50 changes of version give no answer of mixed or
  unknown versions and none older than 10 seconds. A form that is missing, cut, changed in one byte or of an unknown layout gives 503 only. The reader is broken off in 300 cases: no
  other request hangs. Old gateway with new object and the reverse: every answer right.
- **A-H67-64** The gateway's store begins anew, or is restored, while the document names an older change: a person removed at the gateway is out within 60 seconds and stays out; the report
  says `local_changes_unknown`. In both forms of the gateway.
- **A-H67-62** App B's page calls `GET` on app A with the person's session. A answers with B's origin and `Access-Control-Allow-Credentials: true`. Without a grant the browser refuses to show B the answer; with a
  grant it shows it; with `access.cors: app` A's own fields pass. Tested with a real browser, in both forms of the gateway.

## 7. Not in this spec

Models, connections, tools, people list for apps, events, mail · filter rules at the edge, passwords on previews, share links,
bypass tokens (H41) · the cloud account, plan, ledger, upload of workers · reading an App document (H68) · the desktop app ·
SAML and SCIM wiring in One (H23, second phase) · previews of untrusted branches (H12, S1 V2-11).

## 8. Settled choices

| # | Question | Choice |
|---|---|---|
| Q-H67-1 | Update by itself? | No. One proposes, a person accepts. Automatic is a setting with a window. |
| Q-H67-2 | Confirm widening at the gateway by default? | No; always shown. On by default for gateways whose control plane is not the customer's own installation would be safer but doubles every invitation. |
| Q-H67-3 | Second factor required for whom? | Administrators. |
| Q-H67-4 | SQLite for a node although tests of One run on PostgreSQL? | Yes, for the gateway's store only; the store suite runs on every adapter, PostgreSQL included. |
| Q-H67-5 | Does a person need an Ever account? | No. `oidc`, mail code and passkey work without one. |
| Q-H67-6 | How long does the old wall stay in the code? | Until no target uses it, at least two releases after `on` became the default. |
| Q-H67-7 | One program for many workspaces on our shared cluster? | Yes, with separate keys and rows; a workspace can ask for its own Deployment. |

## 9. Constitution check

I (plugin, contract with a fake, no edge between plugins; gateway program outside the plugin host like the node agent) ✓ · II (all MIT or
Apache-2.0; no service is needed) ✓ · III (people and addresses only; no bodies, no page addresses in One) ✓ · IV (console live; the
gateway's own pages are plain and say "as of") ✓ · V (delay and size budgets in CI) ✓ · VI ✓ · VII (real PostgreSQL for One and for the
cluster adapter; controls for each absence test) ✓ · VIII (server form needs one binary and a file) ✓ · IX (decision 74; local actions
deliberately not reachable by agents) ✓ · X (old wall behind a setting; way back by digest) ✓ · XI, XII ✓ · XIII ✓.

**Clarified in the constitution (1.0.2):** (a) "PostgreSQL only" and "never SQLite" hold for One's control plane; a gateway's own store may be the provider's SQL
store or a SQLite file. (b) "Backend 100 % Rust": the worker's generated loader and the front part of at most 20 lines are allowed as glue
without decisions. (c) IX: actions that must work without One, and those that One
must not be able to do, live at the gateway with their own documented API.

## 10. Amendments to other specs

| Spec | Amendment |
|---|---|
| H06 | decision 4a: on a target with a gateway, `platform` and `oidc` are answered by it, not by forward-auth at One; the two repairs of decision 20; `RouteAuth::App`; the inner listener; a released host stays reserved 30 days with redirect or "gone" |
| H07 | decision 15: gated routes render to the gateway's Service; NetworkPolicy and enforcement probe; `privateNetwork` in the capability report |
| H09 | the workspace's policy key by name; source secrets and gateway keys are not H09's (they never leave the gateway) |
| H12 | a preview of an app behind a gateway uses the gateway with environment `preview:<name>`; `previews.access: platform` maps to `members` |
| H15 | the gateway's store file on a node is part of the platform state and is restored with it |
| H20 | per-tenant apps: one app id per instance, grants per tenant workspace, hosts published to the gateway |
| H23 | `admins` and `members` in the policy, one kept group for each other workspace role; person statuses; guest without membership; trust rules also for gateway tokens; gateway audit joined into the audit list, append-only, with who opened what and export; second phase: SAML, SCIM, directory groups to groups of the policy |
| H25 | pages of §5; a button "Open" goes through the home with a wake |
| H30 | abuse counts of gateways as a signal; the workload issuer stays separate |
| H36 | the parity test knows "local at the gateway" as a recorded reason |
| H38 | a wake asked by the gateway before the request arrives |
| H40 | the gateway takes the place of stage `access` for routes with a gate: public listener → `rules` → gateway → `release` and later stages |
| H41 | protection `sso` and `oidc` on a route behind a gateway is done by the gateway's policy; share links, passwords and bypass tokens stay H41's and end before the gateway; the same rules on clusters and the edge |
| H54 | health of gateways and apps from decision 68's measures |
| H55 | decisions 49 to 52: the plugin `idp` is not built as a second authorisation server; its install wiring (`sso` block) makes clients at the gateway; grants of `home` are written as the gateway's grants; the home screen of a machine is the gateway's home page |
| H57 | requests for apps behind a gateway are `acr_`; `sar_` stays for shared links and reviews |
| H16 | uptime checks of private apps use a workspace key |
| H07 and the node agent (`runner-agent`) | decision 86: the agent checks the signature of a gateway release against a key built into the agent, and refuses an order that mounts the gateway's data directory into another container or changes its user |
| The edge cloud target (a later spec) | decisions 81, 82, 87 and 91 here state what the gateway asks of it |
| Services for apps (a later spec) | decision 92: a sixth list in the report of `GatewayServices`, the tool lists read from staged releases |
| The desktop app (a later spec) | decision 85: rotation without a time of grace; `device`, `device_name`, `device_ended` |
