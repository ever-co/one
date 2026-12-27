# Spec H41: Edge security — one rule engine in front of every app, safe defaults, and private deployments that automation can still reach

**Parents:** [H06](../027-edge-domains-tls/spec.md) (routes, gates, trusted proxies),
[H40](../061-traffic-management/spec.md) (the director and its stage order), [H23](../044-access-control/spec.md)
(tokens, audit), [H12](../033-preview-environments/spec.md) (access modes), [H30](../051-security-isolation/spec.md)
(node firewall, bans), [H16](../037-observability/spec.md), [H17](../038-notifications/spec.md); the H41 row of the
[README](../hosting/README.md).

---

## 1. What this adds

H06 gives a route a few fixed controls: an IP allow-list, one rate limit, basic auth and sign-in gates. H41 turns them
into **one ordered rule engine** with scopes, versions and a dry run, adds a maintained baseline, a bot policy, a
challenge that needs no outside service and an attack switch, states what the edge does against floods, and protects
previews and private environments without locking out CI.

| Piece | Where |
|---|---|
| **The `waf` plugin**: rule sets, lists, managed bundles, bot policy, attack mode, posture, events and analytics | new plugin `crates/plugins/waf`, schema `p_waf` |
| **The `protection` plugin**: protection policies, passwords, bypass tokens, share links | new plugin `crates/plugins/protection`, schema `p_protection` |
| **Two director stages**: `rules` and `access` (H40 decision 2) | new T2 crate `crates/edge-rules`, linked into `ever-one director`; module `edge::rules` in `crates/contracts/edge` |
| **The `geo` contract**: country, region and network of an address | new `crates/contracts/geo` (T1); providers `geo-ranges`, `geo-mmdb`, `geo-fake` |
| **Route additions**: `Route.webhooks[]`; H06's `ip_allow`, `rate_limit` and `auth` become inputs of the engine | `crates/contracts/deploy::workload` (additive) |
| **Node floors**: connection and handshake limits, kernel settings, the ban set, origin lock | agent modules `firewall` and `guard` (H30, additive) |
| **Security events**: log source `security`, series `waf_*` | `LogSinks` and the `metrics` contract (H16, additive) |

## 2. User scenarios

1. **Block a path by country (P1).** A project rule denies `/admin*` outside two countries. It is
   published in log mode, its matches are read on the Firewall page, then it is switched to enforce; every edge node
   has it within 5 s. *Test:* `node-sandbox` with `geo-fake`; control: an allowed country passes.
2. **A password-protected preview that CI can reach (P1).** Pull request 42's preview asks visitors for the workspace
   sign-on; the end-to-end job sends a bypass token minted by its deploy token and passes; a reviewer opens a share link
   that works for 24 hours. *Test:* each path, plus an expired link.
3. **A rule set that would break checkout (P1).** A draft with a too-wide deny goes out to 5 % of clients; denials on
   paths that answered `2xx` before rise, the rollout stops, and "Roll back" restores the previous version at once.
   *Test:* staged publish on the fake with scripted traffic.
4. **Under attack (P1).** 40 times the usual request rate hits `shop`. The on-call developer switches attack mode on
   for one hour: browsers pass a two-second check once, the payment webhook passes on its signature, the flood gets
   `403`. *Test:* load generator without clearance against a webhook control.
5. **AI crawlers (P2).** A site allows search crawlers, denies training crawlers and limits assistants to one request
   per second; an impostor claiming to be a search crawler from an unrelated network is denied. *Test:* directory
   fixtures and `dns-fake` reverse lookups.
6. **Behind another network (P2).** A self-hoster puts a content network in front: One trusts its address ranges for
   the client address, and with origin lock the node accepts 80 and 443 from those ranges only. *Test:* spoofed header
   from an untrusted address (control: from a trusted one).
7. **Login wall on a home app (P2).** A catalog app with no login of its own is opened only after a one-time code sent
   to an allow-listed address; `/api/*` passes with a bearer token. *Test:* `mail` capture.

## 3. Decisions

### 3.1 Ownership and where it runs

1. **Two plugins, neither depending on the other or on `traffic`:** `waf` (ids `wrs_` rule-set version, `wrl_` rule,
   `wls_` list, `wbn_` bundle) and `protection` (`ppl_` policy, `pbt_` bypass token, `psl_` share link). No
   `token_prefixes`. They meet the edge in `crates/contracts/edge` (slot `EdgeParts`, stage tables in H40's
   `DirectorTable`) and each other nowhere: either may be off.
2. **Two stages of H40's director.** `rules` runs first of all stages, `access` second; both run before the release is
   chosen, before middleware, cache and compute, so nothing behind them sees a refused request. A request never leaves
   the node to be judged: tables are in memory, and the engine has no call to One on the request path. A route with an
   enforcing rule, a protection policy or an enforcing default is marked `fail` for H40 decision 3 (**fail closed**:
   `503` while the director is down); a route with only log-mode rules is `pass`. `waf.on_director_down: pass` is an
   opt-in per environment for teams that prefer availability.
3. **H06's controls become inputs of the one engine.** On a node whose agent advertises the `rules` stage, the
   provider no longer evaluates `Route.ip_allow`, `Route.rate_limit` and `Route.auth`; the engine compiles them into
   its tables at fixed places (decision 11), so there is one order and one event log. They stay fields of the release,
   with H06's semantics, and roll back with it. Without the plugins, or on a node without the stage, the provider
   evaluates them as H06 says. H30's edge guard (its decision 14) keeps its numbers as decision 28's defaults.
4. **What is on without anyone asking:** the floors of decision 28; the baseline of decision 18 with two groups
   enforcing and the rest logging; bot verification (impostors of verified crawlers are denied); protection of preview
   environments and release URLs (decision 34). Everything else is off. So with `waf` on, every routed request of the
   node passes the director (H40's budget of 1 ms at p99 is the price); `waf.defaults: off` on a workspace's own
   targets removes these defaults and the hop. Capability key `waf { rules, challenge, geo, tls_fingerprint:
   none|ja3|ja4, rate_sync, kernel_floors }` and `protection { methods[] }` (additive to H03 decision 7a). **An
   enforcing rule or a protection policy on a target that cannot enforce it is refused at placement, by name**;
   log-mode rules there are inactive with condition `RulesInactive`.

### 3.2 The rule model

5. **A rule:** `{ id, name, enabled, mode: enforce | log, when: Expr, then: Action, expires_at?, note }`. `Expr` is `{
   all: [...] }`, `{ any: [...] }`, `{ not: Expr }` or a condition `{ field, op, value | values[] | list }`; depth ≤
   4, ≤ 32 conditions. The whole thing is JSON with a published schema (`ever-rules/1`), editable as a form or as
   text, validated as a whole before it is saved.
6. **Fields:**

   | Group | Fields |
   |---|---|
   | Request | `path`, `method`, `host`, `scheme`, `protocol`, `query` (whole), `query.<name>`, `header.<name>`, `cookie.<name>`, `user_agent`, `content_type`, `content_length` (request size), `route`, `environment.kind` |
   | Client | `client.ip` (the address H06 decision 11 resolved), `client.country`, `client.continent`, `client.region` (ISO 3166-2), `client.asn`, `client.network` (a named list) |
   | Transport | `tls.version`, `tls.ja4`, `tls.ja3` (where the provider reports them, decision 40) |
   | Bot | `bot.class` (`verified`, `declared`, `impostor`, `automated`, `browser`, `unknown`), `bot.category`, `bot.name` |

7. **Operators:** `eq`, `neq`, `in`, `not_in`, `prefix`, `suffix`, `contains`, `glob` (`*`), `regex` (linear-time, ≤
   256 characters, ≤ 20 per scope; crate `regex`, MIT/Apache-2.0), `cidr`, `gt`, `gte`, `lt`, `lte`, `exists`. Text
   comparisons ignore case unless `case: true`; `path` is compared after percent-decoding and dot-segment removal.
   **Lists** (`p_waf.lists`: addresses and networks, countries, autonomous systems, strings; ≤ 10,000 entries,
   optional refresh from a URL through `crates/outbound`) are referenced by name.
8. **Actions:**

   | Action | Ends the rules? | Effect |
   |---|---|---|
   | `allow` | yes | no further custom rule runs; later phases still do |
   | `bypass { skip[] }` | yes | as `allow`, and skips the named later phases: `managed`, `bots`, `attack_mode`, `rate_limits`. Never the floors |
   | `deny { status 403 (400–499), block_seconds? }` | yes | answers with H06's error page for that status, or a JSON body for non-HTML clients |
   | `challenge { kind: silent \| interactive, ttl_seconds 3,600, block_seconds? }` | yes, until cleared | decision 24; a cleared client continues with the next rule |
   | `rate_limit { key[], window_seconds, limit, algorithm, on_exceed, block_seconds? }` | only when exceeded | decision 16 |
   | `redirect { to, status 307 (301, 302, 308) }` | yes | to a URL, or to a host keeping path and query |
   | `log` | no | records the match |

   `block_seconds` (≤ 86,400) is a **persistent action**: the client key is refused for that long even on requests
   that no longer match, through the ban table of decision 29.
9. **Unknown is not a match, in either direction.** A condition on a field the node cannot know (no geo data, no TLS
   fingerprint) is neither true nor false: the rule cannot match. So "deny everyone outside country X" on an
   installation without geo data denies nobody instead of everybody. Such a rule is saved with a warning and shown as
   `inactive: geo_unavailable`; a rule set with `require_geo: true` refuses to publish instead.
10. **Cost is bounded.** Per scope: ≤ 200 custom rules (plan quota 10 / 100 / 200 per project), ≤ 64 KiB of JSON. The
    engine compiles a set once (address tries, one multi-pattern matcher for `contains`, one regex set) and must
    evaluate a request in **≤ 100 µs at p99** with 200 rules; the validator runs the compiled set over 1,000 synthetic
    requests and refuses a set over budget (`cost_exceeded`, naming the costly rules). Only the request head is
    inspected; body inspection (first 64 KiB, form and JSON fields) exists only for baseline rules flagged `body` on
    routes that set `inspect_body: true`.

### 3.3 Order, scopes and versions

11. **Fixed phases on a request**, each recorded when it acts: (0) the floors of decision 28 → (1) the system bypass
    list and One's own traffic (decision 26, item a) → (2) the ban table → (3) custom rules, scope by scope, with the
    route's `rate_limit` compiled as the last rule of its resource → (4) managed rule sets → (5) the bot policy → (6)
    attack mode → `access` stage: (7) deployment protection → (8) the route's `ip_allow` and `auth`.
12. **Scopes:** installation (staff), workspace, project, environment, resource. **Outer scopes run first**, so a
    workspace-wide deny cannot be undone by a project; within a scope, list order. The first rule whose action ends
    the rules wins. A project page shows the inherited rules read-only, in place.
13. **Rule sets are versions.** Each scope has drafts and an ordered history `p_waf.rulesets (scope, version, rules,
    hash, note, created_by)` with one **active** pointer. Nothing a person types is live until published. **Two dry
    runs:** a rule in `mode: log` acts on nothing and records `would_<action>`; a whole draft published as `shadow` is
    evaluated beside the active version on live traffic, its outcomes recorded and compared, with no effect on any
    request.
14. **Publish, staged rollout, instant rollback.** `waf.rulesets.publish { rollout: all | staged }`: `staged` applies
    the new version to 5 %, then 50 %, then 100 % of client keys (the bucket function of H40 decision 12; 5 minutes
    per step) in program `waf.publish`, which stops and reverts when denials or challenges on paths that answered
    `2xx` under the old version rise by more than `abort_pct` (2). `waf.rulesets.rollback { to }` moves the pointer
    back in one transaction; the last 50 versions are kept. **Propagation bound:** every connected edge node applies a
    new pointer within 5 s at p95 and 15 s at most (`director.apply`, acknowledged by table hash);
    `waf.rulesets.status` lists the version each node runs; an offline node keeps its last version and applies the
    newest before it reports ready; a node more than 60 s behind raises `waf.node_lagging`. The same versioning
    carries managed-set pins, the bot policy and protection policies.
15. **Templates and a tester.** A catalogue in code (`waf.templates.list|instantiate`): block or allow countries,
    office network only for a path, rate-limit sign-in, deny scanners' paths, deny empty user agents, challenge
    non-browsers on a path, deny AI training crawlers, require an API key header, redirect an old host.
    `waf.rules.test { request, version? }` says which rule of which scope would decide a sample request, and "create a
    rule from this event" pre-fills one from a security event.

### 3.4 Rate limits and their counters

16. **A rate rule** counts requests per key: `key[]` (1–3 of `ip` (IPv6 by /64), `ja4`, `header:<name>`,
    `cookie:<name>`, `query:<name>`, `path`, `host`, `user_agent`, `bot.name`), `window_seconds` (1–3,600), `limit`,
    `algorithm: sliding` (default; two-bucket estimate) | `fixed` | `token_bucket { burst }`, `on_exceed: deny`
    (status `429` with `Retry-After`) | `challenge` | `log`. Every plan has all three algorithms and every key.
17. **Consistency across nodes: exact on one node, bounded overshoot on several.** Each director counts locally and
    exchanges its counts with the other edge nodes of the pool every second over the mesh (port 7420, mesh peers
    only); a node enforces on the sum it knows. The worst case over the limit is what the other nodes admit in one
    interval. When a peer's counts are older than 3 s the node falls back to `limit / edge nodes` (**fail safe**:
    never more than the limit in total). Counters live in memory with a snapshot every 5 s, so a director restart does
    not reset a window. Members of an H40 pool set count per pool. Persistent blocks travel as bans (decision 29), not
    as counters.

### 3.5 Managed rule sets

18. **The baseline `ever-baseline`** is a bundle of rules in the same format, written and maintained by us, in groups:
    `protocol` (malformed and smuggling-prone requests, null bytes, conflicting length headers), `known-bad-paths`
    (dotfiles, repository and credential files, leftover installers), `traversal`, `injection-sql`,
    `injection-command`, `script-injection`, `scanners` (tools that announce themselves). Every rule has a stable id
    (`CB-TRV-001`), a severity and a level (1–3; default 1). **Default:** `protocol` and `known-bad-paths` enforce,
    the other groups log; one switch enforces a group.
19. **Updates, versions, overrides.** Bundles are versioned (`ever-baseline@2026.11.1`), signed like agent releases
    (H30) and arrive with every One release and, between releases, from the release channel (`waf.bundles.sync`,
    daily; air-gapped installations import a file, H35). A scope follows `latest` (default) or pins a version. A new
    version first runs as `shadow` for 24 hours; it activates by itself unless its would-deny rate on paths that
    answer `2xx` is more than 0.1 points above the old version's, in which case it waits for a person
    (`waf.bundle_update_held`). **Overrides** survive updates because they name stable ids: per rule or group `off |
    log | deny | challenge`, and `exclude[] { rule | group, when: Expr }` for a false positive on one path.
20. **The format is our own, and open.** `ever-rules/1` is published as a JSON Schema with the baseline under
    Apache-2.0; a workspace may upload its own bundle. Candidates checked: the **OWASP Core Rule Set** (Apache-2.0)
    has the widest coverage, but it is written in a rule language of its own and needs that language's engine — Coraza
    (Apache-2.0, a Go library) or the older C++ engine (Apache-2.0). Neither can be linked into the Rust director, and
    a second engine in the request path would break decision 10's budget, so it is not embedded; an **inspector seam**
    (the director hands the request head and body prefix to a separate supervised process) is reserved for it as a
    later spec. Community block lists whose data terms restrict redistribution are never bundled; any list a workspace
    is entitled to can be imported by URL (decision 7).

### 3.6 Bots and crawlers

21. **Classes.** `verified`: the client proved an identity in the directory. `declared`: it claims one and the proof
    is pending (≤ 300 ms on the first request from an address, then cached 24 h). `impostor`: the claim failed.
    `automated`: no claim, and it does not look like a browser (no or library user agent, missing navigation headers,
    a fingerprint on the tools list). `browser`, `unknown`. **Proof** is one of: forward-confirmed reverse DNS (the
    name ends in a listed suffix and resolves back, through the node's resolver), membership of address ranges the
    operator publishes, or an HTTP message signature (RFC 9421) against a published key directory.
22. **The directory `ever-bots`** is a signed bundle like the baseline: `{ name, category, user_agent pattern, proof
    }` with categories `search`, `ai-search`, `ai-training`, `ai-assistant` (a fetch a person triggered), `preview`
    (link unfurlers), `monitor`, `feed`, `archive`, `seo`, `security-scan`, `webhook`. One fetches the operators'
    published ranges daily through `crates/outbound` and ships them in the bundle; **a node never calls a third
    party**. The AI categories start from the `ai.robots.txt` list (MIT), reviewed before each bundle. H38's constant
    crawler list (its decision 26) is replaced by this directory when `waf` is on.
23. **The policy** (per resource, defaults per environment, project and workspace; versioned like rules): `bots {
    <category>: allow | deny | rate_limit { per_second } | challenge, names { <bot>: … }, impostor: deny, automated:
    allow | challenge | deny, robots_txt: off | append | serve }`. **Defaults:** every verified category `allow`,
    `impostor: deny`, `automated: allow`; non-production environments deny every crawler category. The AI choice is
    three named switches on the Bots tab (search, training, assistants), not a rule to write. `robots_txt: append`
    adds the matching `Disallow` groups to the app's file, `serve` answers one when the app has none: what the policy
    enforces is also declared.
24. **The challenge needs no outside service.** The director serves one self-contained page (inline script, no
    external request, `Cache-Control: no-store`): a SHA-256 proof of work in a worker (adaptive, 16–22 bits: about
    0.1–2 s on a phone) plus proof that script and cookies work; `interactive` adds one click. Success sets
    `__ever_clear` (HMAC over scope, client network, user-agent hash and expiry; `Secure; HttpOnly; SameSite=Lax`) and
    reloads. There is no picture puzzle: people only wait. **Only navigations are challenged** (`GET` accepting HTML,
    status `403` with the page); any other request without clearance gets `403` with `X-Ever-Challenge: required`, so
    a challenge on an API path is a denial for anything that is not a browser session or a bypass token. Written by
    us; an AGPL challenge server was excluded by licence, and an MIT proof-of-work widget (ALTCHA) may replace the
    page's solver later. **Invisible check (phase B):** `/_ever/check.js` runs the same proof in the background and
    attaches a short-lived token to requests for `bots.sensitive[]` routes; the edge verifies it and either enforces
    or passes `X-Ever-Check: pass | fail | missing` to the app.

### 3.7 Attack mode

25. **A switch** on a resource, environment, project or workspace: `waf.attack_mode.set { scope, on, hours: 1 (3, 12,
    24, or until off), level: standard | strict }`. While on, phase 6 challenges every request without clearance
    (`strict` uses the interactive kind and a 30-minute clearance). It needs `waf:deploy`, so whoever may deploy may
    defend. It reaches every edge node within decision 14's bound and expires by itself.
26. **What always passes attack mode:** (a) One's own traffic, recognised by where it enters and never by a header a
    client could send: agent and pool probes, H10's `probe.http`, forward-auth, ACME, and H16's uptime checks (signed
    by the installation key); (b) **webhooks with a valid signature**: `Route.webhooks[] { path, scheme, secret_ref,
    header?, tolerance_seconds 300 }` (part of the release; schemes `hmac-sha256-hex`, `hmac-sha256-base64`,
    `sha256-prefixed`, `timestamped` and the open "standard webhooks" triple; the secret is an H09 reference leased to
    the node; the body is read to 1 MiB) — a request that fails the signature is denied, attack mode or not; (c) a
    valid bypass token (decision 35) or deploy-token override; (d) verified bots of categories `search`, `monitor` and
    `webhook` (each switchable); (e) clients matched by a `bypass` rule naming `attack_mode`; (f) the networks of
    `ip_allow` and of protection's trusted networks.
27. **Automatic triggers are off by default.** `attack_mode.auto { when { rate_over_baseline: 10, min_rps: 200,
    for_seconds: 60 }, hours: 1 }` is judged **on the node** against its own hour-of-week baseline (168 buckets, kept
    on disk), because an attack is exactly when One may be unreachable. The node switches on locally, tells One, One
    tells the other nodes; it switches off after the period once the rate is under twice the baseline. Every automatic
    switch is a critical event (`waf.attack_detected`) with the numbers that caused it.

### 3.8 The denial-of-service posture

28. **What every edge enforces by default** (floors on platform nodes; defaults a workspace may change on its own):

    | Control | Default |
    |---|---|
    | Concurrent connections per client address; new connections per second per address | 200; 50 |
    | TLS handshakes per second per address (IPv6 by /64) | 50 |
    | Requests per address per node | 1,000 per 10 s, then `429` |
    | HTTP/2 concurrent streams per connection; stream resets | 128; a connection with 100 resets in 10 s is closed |
    | Header read; body stall; idle keep-alive; write stall | 10 s; 60 s without progress (`408`); 60 s; 60 s |
    | URL; all headers; header count; body | 16 KiB; 128 KiB; 100; the route's `body_limit` |

    A request that hits a floor is counted and never metered. The **system bypass list** (addresses only; installation
    or workspace scope; `waf:manage`) is the one thing that lifts a floor: for a shared office proxy or a planned load
    test.
29. **On the node (seam to H30).** H30 owns table `inet ever` and the baseline; H41 adds to them, through H30's
    modules: SYN cookies and backlog sizes in the kernel settings, a drop of invalid connection states, a per-source
    limit on new connections to 80 and 443 before they reach the proxy, a sized connection-tracking table, and the set
    `ever_ban` with timeouts. The director writes persistent blocks into that set through the agent within 1 s (banned
    packets are dropped in the kernel, not in the proxy) and H30's shared bans carry them to the other nodes within 10
    s. Addresses in `ip_allow`, the system bypass list and One's own are never banned.
30. **What only an upstream network can do:** absorb a flood larger than the node's link, scrub layer 3 and 4 floods
    before they arrive, and answer from many locations. **Ever cloud only:** Ever's hosted edge sits behind such a
    network, and traffic it or the edge refuses is not billed. **Bring your own upstream** for self-hosting: any proxy
    or content network in front, through decision 31. One says this in the product: the posture page shows "node
    floors only" until an upstream is configured or detected.
31. **Behind another proxy** (extends H06 decision 11). `trusted_proxies` per installation, workspace or domain:
    networks, and named range lists of common networks that One refreshes daily and ships to nodes. The client address
    is taken, from trusted peers only, from `Forwarded`, the right-most untrusted hop of `X-Forwarded-For`, a
    configured single-address header, or PROXY protocol on the HTTP listeners. A trusted proxy's country and
    fingerprint headers may be named (`geo_header`, `ja4_header`). **Origin lock** (`origin_lock: true`) makes H30's
    firewall accept 80 and 443 from the trusted ranges only, so the upstream cannot be walked around; it may also
    require the proxy's client certificate (`client_ca_ref`). Verification of a domain (H06 decision 14a) suggests the
    matching range list when it sees one.

### 3.9 Deployment protection

32. **A policy per environment**, with an override per resource: `{ scope: all | generated_hosts | paths { include[],
    exclude[] }, methods[], combine: any (default) | all, exempt_paths[], allow_preflight: true, pass_bearer: false,
    session_hours: 24 (≤ 720), forward_identity: false }`. It is runtime state (not part of a release), versioned and
    published like rules. It works on any environment, production included: with `scope: paths` it is the login wall
    for an app that has none.
33. **Methods:** `sso` (workspace members holding `protection:view` there, through H06's `platform` gate), `oidc` (the
    customer's own issuer, H06's fields), `password` (one per policy, stored as an Argon2id hash, checked on the node;
    also as a short PIN), `email_code` (a six-digit code, valid 10 minutes, mailed through the `mail` contract to an
    address or domain on the policy's list; needs One reachable), `trusted_networks` (no prompt). `pass_bearer` lets
    requests that carry an `Authorization: Bearer` header through to the app, which checks them itself (APIs and
    mobile clients behind a wall for browsers).
34. **Defaults.** Preview environments and H40's release URLs: **protected, `sso`** (H12's default access, now
    enforced here). Other non-production environments: unprotected unless the workspace sets
    `protection.default_nonprod: sso` (apps under development often need public callbacks). Production: unprotected.
    An untrusted preview (H12 decision 11) is always `sso` and cannot be opened up.
35. **Bypass tokens for automation.** `X-Ever-Protection-Bypass: <token>` (or `?ever-protection-bypass=`, which the
    edge can turn into a cookie for a browser-driven test with `&ever-protection-cookie=1`). A token is signed
    (Ed25519, the environment's protection key; nodes verify offline) and names its environment or resource, its
    expiry and what it skips (`protection`, `challenge` and `attack_mode` by default; never deny rules or floors).
    Long-lived tokens (`protection.bypass.create`, 90 days, ≤ 365, optional networks, `protection:manage`) are listed
    and revocable (revocations reach nodes inside decision 14's bound); **short-lived ones**
    (`protection.bypass.mint`, ≤ 24 h) need `protection:deploy`, so an H23 deploy token or keyless CI identity gets
    one per run. `inject: true` puts a token in `EVER_ONE_PROTECTION_BYPASS` for the environment's own workloads.
36. **Share links.** `protection.share.create { resource | environment, path_prefix?, hours: 24 (1–720), max_visitors?
    }` returns a URL with `?ever-share=<signed token>`; the edge sets a host cookie and removes the parameter. Links
    are listed, revocable and audited with their creator. H41 owns this mechanism; invitations by email, access
    requests and the review flow on top of it are H57's.
37. **How it composes.** A request must satisfy the protection policy **and** the route's own `auth`. Equal kinds
    merge into one prompt (`sso` with `platform { roles }`: one sign-in, both role sets must hold); `password` with
    `basic` asks twice, and saving that combination warns. `exempt_paths` lift protection only, `public_paths` lift
    the route's `auth` only. A bypass token or share link satisfies protection, never the route's own `auth`. **H12:**
    `previews.access` stays H12's setting; with `protection` on it is written as a policy through slot
    `ProtectionPolicies` (`platform` → `sso`, `basic` → `password`, `public` → off). Without the plugin H12 and H06
    behave as written.
38. **What the visitor sees.** `sso`: One's sign-in and back; a signed-in person without access gets a `403` page
    naming the workspace and offering "Request access" when H57 is present. `password` and `email_code`: one small
    page from the director (no third-party asset; the installation's name and logo, H35), five attempts per minute per
    address, then decision 29's ban. Non-HTML clients: `401` with `WWW-Authenticate: Ever-Protection` and a JSON body
    listing the methods. Every such page is `noindex` and `no-store` and carries the request id. With
    `forward_identity` the app receives `X-Ever-Identity`, a signed token with the verified subject, email and method.

### 3.10 Geo data and fingerprints

39. **Contract `geo`** (T1): `GeoReader { lookup(ip) -> GeoInfo { country, continent, region?, asn?, as_name? },
    metadata() }`, registry `GeoReaders`, one active per installation. Providers: **`geo-ranges`** reads sorted range
    files that One builds from the `iptoasn` country and network sets, which are **public domain (PDDL-1.0)** and so
    the only data One downloads by itself (weekly, through `crates/outbound`, when the installation switches it on;
    never bundled in the image); **`geo-mmdb`** reads any MMDB file the operator uploads with the `maxminddb` crate
    (ISC): attribution-licensed sets (CC BY 4.0) show their credit line on the Firewall page, and sets under a
    share-alike licence or an end-user agreement are the operator's to obtain and never fetched by One;
    **`geo-fake`**. One distributes the active file to edge nodes (checksum, ≤ 200 MiB). **Without data:** decision 9
    applies, the Firewall page offers the two ways to get it, and H16's country breakdown stays empty. The public-domain
    set knows countries and networks by registration, not cities, and says so.
40. **TLS fingerprints where available.** JA4 and JA3 are both BSD-3-Clause; the other fingerprints of the JA4 family
    are under a licence that forbids product use and are not implemented. `edge-caddy` reports `tls_fingerprint: none`
    in v1 (the provider does not expose the handshake); `edge-native` will compute JA4; a trusted upstream may supply
    it (decision 31). Rules on `tls.*` follow decision 9 until then.

### 3.11 Security events, analytics, audit

41. **The event.** Every outcome other than a plain pass is one record: `{ at, request_id, scope ids, host, path (no
    query), method, client address, country, asn, ja4, user_agent (≤ 256), bot { class, name }, phase, rule { scope,
    set version, id, name }, action, outcome, mode: enforce | log | shadow }`. The agent ships them in H16's log
    batches with source `security` (no body, ever). **Retention** 7 / 30 / 90 days by plan
    (`waf.events_retention_days`, installation cap 365). **Under flood** a node records at most 100 events per second
    per rule in full and counts the rest in the per-minute series, so an attack cannot fill the store. The client
    address is kept in full here whatever H16's address mode says (`waf.events.client_address: full | anonymised`): an
    address is what a person acts on.
42. **Reading them.** Search with H16's query language over these fields; live tail; `waf.events.export` (JSON lines)
    and H16's drains; series `waf_requests_total{action}`, `waf_rule_matches_total{rule,action,mode}`,
    `waf_challenges_total{result}`, `waf_rate_limited_total{rule}`, `waf_eval_us{q}`. **Per-rule analytics:** matches
    over time and the top paths, countries, networks and clients of a rule, from per-minute aggregates. **Alerts** are
    H17 events (category `firewall`): `waf.attack_detected`, `waf.attack_mode_on|off`, `waf.rule_spike` (ten times a
    rule's seven-day level), `waf.ruleset_published|rolled_back`, `waf.publish_aborted`, `waf.bundle_update_held`,
    `waf.node_lagging`, `protection.bruteforce`, `protection.token_expiring`; H16 alert rules may use the series.
43. **Audit and permissions.** Every draft save, publish, rollback, override, list change, attack-mode switch, posture
    change, token and link creation or revocation is an audit row with H23's scope columns and the hash of the change.
    Tokens (`hosting_verbs`): `waf:read`, `waf:write` (drafts, lists, bot policy), `waf:deploy` (publish, rollback,
    attack mode), `waf:manage` (installation scope, system bypass, bundles, posture, geo data), extra verb
    `waf:events-read` at level `view-sensitive`; `protection:read`, `protection:view` (may pass an `sso` wall),
    `protection:write` (policies), `protection:deploy` (mint a short token), `protection:manage` (long tokens, share
    links, passwords).

### 3.12 Kubernetes, single node, self-hosting

44. **Kubernetes.** With H40's cluster director (`agent` and `in-cluster` modes) both stages run in it and everything
    above works, with these exceptions: no kernel floors, ban set or origin lock (the cluster's own gateway and load
    balancer own connections; the posture page says "not managed by One"), no TLS fingerprint, and the client address
    comes from the gateway's forwarded headers (its pod network is the trusted range). Counters sync between the
    director's replicas. Without the cluster director (`token` mode) only H07's `route_features` exist (`ip_allow`,
    rate limit and `basic` where the controller has them); a rule, bot policy, attack mode or protection method beyond
    them is refused at plan, named. `gitops` targets render no rule.
45. **A single node** runs it all with exact counters and no peer. **Self-hosting needs nothing of ours:** the
    baseline and the bot directory ship with the release, the challenge is local, geo data is optional, an upstream is
    optional. Only bundle refreshes between releases and the public-domain geo download reach out, and both can be
    off.

### 3.13 Meters and limits

46. **No meter.** Refused, challenged and rate-limited requests are never counted for billing, on any capacity, and
    their response bytes are left out of `EgressBytes` on Ever-managed capacity. Quotas (Hobby / Pro / Enterprise):
    `waf.rules_per_project` 10 / 100 / 200; `waf.lists` 2 / 20 / 200; `waf.events_retention_days` 7 / 30 / 90;
    `protection.bypass_tokens` 2 / 20 / 200; `protection.share_links` 5 / 100 / 1,000. No protection method and no
    rule action is plan-gated.

### 3.14 Surfaces (constitution IX)

47. **Actions:** `waf.rulesets.get|draft|validate|publish|rollback|history|status`, `waf.rules.test`,
    `waf.lists.list|get|put|delete`, `waf.templates.list|instantiate`, `waf.managed.get|set|versions`,
    `waf.bundles.list|sync|import`, `waf.bots.get|set|directory`, `waf.attack_mode.get|set`, `waf.posture.get|set`,
    `waf.geo.status|enable|upload`, `waf.events.list|get|export`, `waf.analytics`; `protection.policies.get|set|
    history`, `protection.check` (what a URL would ask of a given visitor), `protection.bypass.list|create|mint|
    revoke`, `protection.share.list|create|revoke`. **REST:** `/v1/waf/rulesets/{scope}[/draft|/validate|/publish|
    /rollback|/history|/status]`, `/v1/waf/rules/test`, `/v1/waf/lists`, `/v1/waf/templates`, `/v1/waf/managed/
    {scope}`, `/v1/waf/bundles`, `/v1/waf/bots/{scope}`, `/v1/waf/attack-mode/{scope}`, `/v1/waf/posture`,
    `/v1/waf/geo`, `/v1/waf/events[/export]`, `/v1/waf/analytics`; `/v1/protection/policies/{environment}`,
    `/v1/protection/check`, `/v1/protection/bypass-tokens[/mint]`, `/v1/protection/share-links`. **CLI:** `ever-one
    waf rules get|edit|validate|publish|rollback|test`, `ever-one waf attack-mode on|off|status`, `ever-one waf
    lists|bots|managed|events|geo|posture …`, `ever-one protect get|set|check`, `ever-one protect bypass
    create|mint|revoke`, `ever-one protect share create|revoke`. **MCP** tools for each (`destructiveHint` on an
    enforcing publish, rollback, attack mode on, posture changes and revocations). Topics `waf:<workspace>` and
    `protection:<workspace>` with allow-listed fields (`id, scope, version, action, rule, node, at`).
48. **Console.** `packages/plugins/waf`: a **Firewall** page per project (also at workspace scope): *Overview* (the
    traffic view: allowed, denied, challenged, limited and logged requests over time, filters, top rules, countries
    and networks, the attack-mode switch with its countdown), *Rules* (the ordered list per scope with inherited rules
    in place, drag to reorder, draft against active as a diff, Publish with the staged option, History with Roll back,
    the template gallery, the JSON editor, the tester), *Managed rules*, *Bots* (the category matrix and the three AI
    switches), *Events* (search, live tail, a detail drawer with "create a rule from this"), *Settings* (posture,
    trusted proxies, origin lock, geo data). `packages/plugins/protection`: a **Protection** card in environment
    settings (scope, methods, password, trusted networks, exempt paths, bypass tokens, share links) and a Share button
    on preview and release-URL rows. The resource Networking tab shows the effective protection and rules of each
    route and answers "why was this request refused?" from a request id.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/waf` | T4 | new: `p_waf`, rule-set versions and pointers, validator, bundles, bot policy, attack mode, posture, programs, events and analytics queries, actions, HTTP surface, topic |
| `crates/plugins/protection` | T4 | new: `p_protection`, policies, password hashes, signing keys, tokens, share links, the `ProtectionPolicies` slot provider, actions, HTTP surface |
| `crates/edge-rules` | T2 | new: compiler and evaluator, the phases, rate counters and their sync, bot classifier, challenge page and verifier, protection checks, baseline anomaly detector; stages `rules` and `access` |
| `crates/contracts/edge` | T1 | module `rules` (`Rule`, `Expr`, `Action`, `RuleSetTable`, `BotPolicy`, `ProtectionTable`, `PostureState`, `SecurityEvent`); capability keys; `EdgeProvider::tls_fingerprint()`; constants; conformance R1–R26 |
| `crates/contracts/geo`, `crates/plugins/geo-{ranges,mmdb,fake}` | T1 / T4 | new contract, registry, conformance kit; three providers |
| `crates/contracts/deploy`, `crates/contracts/resources` | T1 | `Route.webhooks`, `Route.inspect_body`; slot `ProtectionPolicies`; capability keys `waf`, `protection` |
| `crates/contracts/node-proto`, `crates/runner-agent` | T1 / T2 | `guard.ban_local`, `firewall.apply` additions (floors, `ever_ban`, origin lock), `geo.apply`; frames `security` batches and `waf.status` |
| `crates/plugins/{edge-caddy,edge-fake,domains,previews,logs}` | T4 | gates left to the engine when the stage is advertised; PROXY protocol and client-certificate options; forward-auth reused by `access`; `previews` writes policies; log source `security` |
| `packages/plugins/waf`, `packages/plugins/protection` | — | Firewall page; Protection card, Share button |

## 5. Surfaces

See decisions 47 and 48. Lists are keyset-paginated; the traffic view reads H16's metrics store and is live on
`waf:<workspace>`.

## 6. Acceptance criteria

- **A-H41-1** Additive: with both plugins off, or on a node without the stage, H06's `ip_allow`, `rate_limit` and
  `auth` behave as before (H06's conformance unchanged); golden workload hashes hold; with the stage on, the same
  three controls give the same answers through the engine (differential test over H06's cases).
- **A-H41-2** The evaluator equals a reference interpreter over 10,000 generated rule sets and requests; every field,
  operator and action of decisions 6–8 has a case; a condition on an unknown field never matches, in both polarities
  (control: with `geo-fake` data it does).
- **A-H41-3** 200 rules evaluate in ≤ 100 µs at p99 on the CI machine class; a set over budget is refused with the
  costly rules named; limits (depth, conditions, size, regex count) are enforced at save.
- **A-H41-4** The phase order and the scope order of decisions 11–12 hold case by case: an outer deny beats an inner
  allow; `bypass` skips exactly the named phases and never a floor (control: the system bypass list does).
- **A-H41-5** Scenario 1: log mode records `would_deny` and refuses nothing; enforce refuses; a shadow draft changes
  no response while its outcomes are recorded.
- **A-H41-6** Scenario 3: a staged publish stops and reverts on the abort signal; rollback restores the previous
  version; a crash at every step of `waf.publish` leaves one active version.
- **A-H41-7** Propagation: 20 sandbox nodes apply a pointer within 5 s at p95 and 15 s at most; a node that was
  offline applies the newest version before it reports ready; `status` shows each node's version.
- **A-H41-8** Rate limits: exact on one node for each algorithm; on three nodes the total admitted stays within the
  stated bound; with sync cut each node admits at most `limit / 3`; a director restart keeps the window; a persistent
  block refuses the key on every node within 10 s.
- **A-H41-9** The baseline's own regression suite (one positive and one negative request per rule) passes; overrides
  and exclusions survive a bundle update; a bundle with a bad signature is refused; an update whose shadow result is
  over the threshold waits for a person.
- **A-H41-10** Bots: each proof method on fixtures; an impostor is denied by default; the pending window never exceeds
  300 ms; the policy matrix acts per category and per name; `robots_txt` in each mode; no node opens a connection to
  any third party (network capture).
- **A-H41-11** Challenge: a headless client without script gets `403`; a browser passes once and is not asked again
  inside the period; a clearance cookie replayed from another network or user agent is refused; a non-navigation
  request gets the `required` answer; the page loads no external resource.
- **A-H41-12** Scenario 4: with attack mode on, every item of decision 26 passes (each with a failing control: a
  webhook with a wrong signature, an expired token, an impostor bot) and everything else is challenged; it expires by
  itself; an automatic trigger fires on the node with the link to One cut and is reported on reconnect.
- **A-H41-13** Floors: each row of decision 28 with a control just under the limit; a slow-header and a slow-body
  client are closed at their timeouts; a reset flood closes the connection.
- **A-H41-14** Node seam: the kernel settings and rules of decision 29 are present after `firewall.apply` and absent
  after opt-out on a BYO node; a persistent block is in `ever_ban` within 1 s; allow-listed addresses are never
  banned.
- **A-H41-15** Scenario 6: a forwarded header from an untrusted peer is ignored (control: trusted); each client
  address source of decision 31; with origin lock a direct connection to 443 is dropped.
- **A-H41-16** Scenario 2 and each method of decision 33: anonymous → prompt, wrong credential → refusal with the
  attempt limit, right one → pass for the session; `exempt_paths`, `allow_preflight` and `pass_bearer` behave as
  written; non-HTML clients get the `401` body.
- **A-H41-17** Bypass tokens and share links: valid passes; forged, expired, revoked and wrong-environment ones do
  not; a revocation reaches every node inside the bound; a deploy token mints, a viewer cannot; a token never passes a
  deny rule or the route's own `auth`.
- **A-H41-18** Composition: `sso` with `platform` asks once; `password` with `basic` asks twice and warns at save;
  H12's three access modes produce the three policies; an untrusted preview cannot be made public; with `protection`
  off H12's e2e suite is unchanged.
- **A-H41-19** `geo` conformance passes for `geo-ranges`, `geo-mmdb` and `geo-fake`; the image contains no geo data;
  the download is off until enabled; a rule on country with no data is `inactive` and publish with `require_geo`
  fails.
- **A-H41-20** Events: every acting phase produces one record with the fields of decision 41 and no query string or
  body (planted values); under a flood of 10,000 matches per second the store receives ≤ 100 per second per rule and
  the series count them all; retention prunes by plan.
- **A-H41-21** Kubernetes: with the cluster director scenarios 1, 2 and 4 pass on `kube-sandbox`; without it an
  enforcing rule is refused at plan by name; the posture page marks the unmanaged items.
- **A-H41-22** Every action answers on REST, CLI and MCP; events carry only allow-listed fields; `waf:events-read` is
  required for addresses; a refused request produces no usage row (control: an allowed one does where a meter exists).

## 8. Not in this spec

The director, its stage order and the edge proxy's lifecycle (H40); routes, certificates, trusted-proxy basics and the
sign-in flow (H06); node hardening, the SSH guard, abuse quarantine and staff bans (H30); the egress proxy and
outbound rules (H45); log and metric storage, drains and alert rules (H16, H54); sharing UX, access requests and
review of previews (H57); the tunnel for sites with no public address (H47, H55); a script inventory with
content-security reporting, file tamper protection on hosts, an external rule-language engine behind the inspector
seam, machine-learned bot scores, an app-side rate-limit call (all later).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H41-1 | Rule format | One's own JSON format with a published schema; the open core rule set stays possible behind an inspector seam. |
| Q-H41-2 | Blocking by the baseline by default | Two low-risk groups enforce; injection and traversal groups log until a person enforces them. |
| Q-H41-3 | When the director is down | Fail closed for routes with enforcing rules or protection; an environment may choose open. |
| Q-H41-4 | Protection by default | Previews and release URLs are protected by workspace sign-on. Other non-production environments are not, with a workspace switch. |
| Q-H41-5 | Default policy for AI crawlers | Allow (nothing changes silently); three switches to deny or limit; non-production denies all crawlers. |
| Q-H41-6 | Automatic attack mode | Off; opt-in per scope with node-local thresholds. |
| Q-H41-7 | Geo data | None in the image; the public-domain range sets on request; any MMDB file the operator brings. |
| Q-H41-8 | Rate-limit consistency across nodes | Counts exchanged every second with a fail-safe division; no shared store in the request path. |
| Q-H41-9 | Plan gates | None on an action, method or managed rule; only counts and retention differ by plan. |
| Q-H41-10 | An API for app code to consume a named rate limit | Not in v1 (it would be a binding of H44); the rule key `header:` covers per-user limits. |
| Q-H41-11 | Invisible check and TLS fingerprints | Not in v1: the check is phase B, fingerprints arrive with `edge-native` or a trusted upstream header. |
| Q-H41-12 | Who may switch attack mode on | Anyone who may deploy there (`waf:deploy`); publishing rules needs the same token, drafting only `waf:write`. |

## 10. Constitution check

I (two plugins; `geo` and `edge` are contracts with a fake and real providers; the engine is a library behind H40's
stage seam) ✓ · II (`regex`, `aho-corasick`, `argon2`, `ed25519-dalek`, `hmac`, `maxminddb`: MIT, Apache-2.0, BSD or
ISC; data: PDDL-1.0 downloaded on request, nothing copyleft bundled; the AGPL challenge server and the restricted
fingerprints are excluded) ✓ · III (events hold addresses and paths, never bodies or query strings; no request meter;
policies export with the workspace) ✓ · IV (publishes, switches and token changes through the outbox) ✓ · V (A-H41-3,
A-H41-7) ✓ · VI ✓ · VII (a control for every refusal and every pass; planted values) ✓ · VIII (works on one node with
nothing of ours) ✓ · IX (decision 47) ✓ · XII (phase B and "where available" are marked; the posture page says what
One does not do) ✓ · XIII (D-H0; H06 and H12 behaviour unchanged without the plugins) ✓.

## 11. Additions to other specs

| Spec | What is added (additive) |
|---|---|
| H06 | `Route.webhooks[]`, `Route.inspect_body`; `ip_allow`, `rate_limit`, `auth` evaluated by the engine where the stage runs; trusted range lists, single-address header, PROXY protocol and client certificate on HTTP listeners; `EdgeProvider::tls_fingerprint()`; domain verification suggests a range list |
| H07 | both stages in the cluster director; the refusals of decision 44 |
| H09 | secret leases to nodes for webhook secrets; reserved variable `EVER_ONE_PROTECTION_BYPASS`; header `X-Ever-Identity` documented for apps |
| H12 | `previews.access` written through `ProtectionPolicies` when `protection` is on; untrusted previews fixed to `sso` |
| H16, H17 | log source `security`; the `waf_*` series; the events retention class; category `firewall` and decision 42's events; uptime checks signed by the installation key |
| H23 | the `waf:*` and `protection:*` tokens; extra verb `events-read`; deploy tokens and federated CI keys may mint bypass tokens |
| H24, H25 | quota keys of decision 46; refused traffic excluded from `EgressBytes`; project navigation entry Firewall; environment settings card Protection |
| H26, H30 | director counter sync on mesh port 7420; kernel settings, connection limits, `ever_ban`, origin lock in the `firewall` and `guard` modules; H30 decision 14's numbers are decision 28's defaults |
| H35 | bundles in the release channel and as importable files; white-label on challenge and protection pages |
| H38, H39 | the crawler list comes from the bot directory; refusals and challenges never wake a workload and are never cached |
| H40 | stages `rules` and `access` registered in the director; release URLs take their access from the protection policy; override tokens count as bypass in decision 26 |
| H44, H55, H57 | a later `ratelimit` binding; the login wall of home apps is a protection policy; sharing UX builds on share links |
