# Spec H06: Edge, domains and TLS — traffic reaches every workload, securely

**Parents:** [H03](../024-compute-targets/spec.md), [H04](../025-node-agent/spec.md) (`edge.apply` command),
[H05](../026-node-runtime/spec.md) (rollouts switch upstreams), [target architecture](../hosting/01-target-architecture.md) §7.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The `edge` contract** (per-node reverse proxy) with providers `edge-caddy` (default) and `edge-fake`; `edge-native` (Rust) reserved | `crates/contracts/edge` (T1); agent module `edge`; plugin `edge-caddy` (config generation) |
| **Routes for workloads**: hosts, paths, upstream processes, redirects, headers, basic auth, IP allow-lists, rate limits, body limits, timeouts, SSE/WebSocket, compression | H01 `Route` extended; `edge` config compiler |
| **TCP/UDP exposure** of a process port on a node port (databases, game servers, MQTT) | `edge` (layer 4) |
| **Certificates**: ACME HTTP-01/TLS-ALPN-01 on the node, DNS-01 issued by One, wildcard, custom uploaded certificates, renewals, status; **certificate storage and re-delivery** (kept sealed by One, so a replaced node gets them back without re-issuing) | edge provider (on-node ACME) + `domains` plugin (records, DNS-01 issuance, custom certs, the certificate store) |
| **Route flags**: `maintenance` (a maintenance page while set) and error pages | `edge` route model |
| **Domains**: the existing pool gains wildcard domains, apex handling, binding to resource routes, and **optional automatic DNS** through connected DNS providers | `domains` plugin; `dns` contract providers `dns-cloudflare`, `dns-hetzner`, `dns-digitalocean`, `dns-route53`, `dns-fake` |
| **Generated domains**: `one-<resource>-<env>-<project>.ever.app` / `one-<resource>-<project>.ever.app`, and a self-hoster's own wildcard | `domains` plugin settings |
| **Tunnels for nodes without public ingress** (home labs, NAT) | `edge` provider option `tunnel` (H06 v1: through One's relay; a tunnel provider contract for later) |
| **Kubernetes**: Gateway API/Ingress + cert-manager rendering is H07; this spec defines the shared route model both use | — |

## 2. User scenarios

1. **Generated domain (P1).** A deployed resource `web` in `development` of project `shop` gets
   `one-web-development-shop.ever.app` (self-host: `web-development-shop.<install wildcard>`) with a valid certificate
   within 60 s of first readiness. *Test:* `edge-sandbox` with a local ACME server and DNS fake.
2. **Custom domain with automatic DNS (P1).** A workspace connects its Cloudflare account (DNS write scope only),
   adds `shop.acme.com`, binds it to `web`'s route in `production`; One writes the record, verifies ownership, the
   edge obtains a certificate, `https://shop.acme.com` answers. *Test:* `dns-fake` + local ACME; then the live tier
   against a real zone.
3. **Custom domain by hand (P1).** Without a DNS provider, the console shows the exact records (A/AAAA to the node or
   pool address, or CNAME to the generated domain, plus the existing ownership TXT), verifies honestly, and only then
   requests a certificate. *Test:* `dns-fake` states: missing, partial, propagated.
4. **Wildcard for a per-tenant app (P1).** Ever Ops binds `*.ops.ever.co`; tenants get `<tenant>.ops.ever.co`
   (H20). Certificates use DNS-01 through the connected DNS provider. *Test:* DNS-01 against the fake.
5. **Redirects and apex (P2).** `acme.com` → `https://www.acme.com` 308; `http` → `https` always; path redirect rules.
6. **Protect a staging site (P2).** Basic auth or "Ever sign-in required" (platform auth: only workspace members) on
   every route of the `staging` environment, with path exemptions for webhooks. *Test:* 401 without, 200 with; an
   exempt path answers anonymously.
7. **Expose Postgres over TCP (P2).** A database (H14) is exposed on node port 15432 with TLS; the firewall baseline
   (H04) opens exactly that port. *Test:* `psql` with `sslmode=verify-full` against the sandbox.
8. **A home-lab node (P2).** A node with no inbound access serves `web` through a tunnel. *Test:* sandbox with
   inbound blocked.

## 3. Decisions

### 3.1 The edge contract

1. **`edge` is a contract with an on-node provider.** The node agent receives `edge.apply { generation, http_routes[],
   l4_routes[], certificates[], tunnels[] }` (full state, generation-guarded like H05 decision 7) and drives the
   provider. Default provider **`edge-caddy`**: Caddy (Apache-2.0) runs as a labelled container with host networking,
   configured **only through its admin API** bound to a unix socket (never a TCP admin port), with its storage on a
   labelled volume. `edge-native` (a Rust proxy) is a reserved provider id for a later spec; the conformance suite is
   written so it can be added without contract changes. HTTP/2 and HTTP/3 (QUIC on UDP 443) are on by default.
   The configuration is **compiled, never hand-edited**: every option is a typed route field pushed atomically
   through the admin API, so there are no files or container labels that can drift (Q-H06-6).
2. **Upstreams are local container addresses** on the environment network (H05); multi-node pools route across the
   mesh (H26). During a rollout the agent adds/removes upstreams through the same API with **graceful upstream
   removal** (in-flight requests finish; new requests go to the remaining upstreams), giving H05's zero-downtime
   guarantee.
3. **Readiness gates traffic:** an upstream is added only after its readiness probe passes (H05 decision 8); a failing
   readiness removes it. Active health checks in the proxy are off (the agent is the single source of readiness),
   passive checks (retry another upstream on connect failure, once) are on.
3a. **Access logs:** the provider writes one structured line per request (route, host, path without query string,
    method, status, bytes, duration, upstream, client address as resolved by decision 11) to a local socket the agent
    reads; the agent ships them in log batches (H16 owns their storage, search and the `request` records) and counts
    in-flight requests per upstream, which H05's drain uses.

### 3.2 Routes

4. **`Route` (extends H01 decision 12):** `{ name, hosts[], path (prefix, default /), strip_prefix bool, add_prefix,
   process, port, protocol: http|h2c|grpc, sse, websocket (default true), body_limit (default 10 MiB), timeouts {
   read, write, idle } (defaults 60 s; SSE 3600 s), compression (gzip+zstd, default on except SSE), headers {
   request_set, response_set, response_remove }, redirects[] { from_path, to, status 301|302|307|308 }, auth: none |
   basic { users_secret_ref } | platform { roles[] } | oidc { issuer, client_id, client_secret_ref, allowed_emails[],
   allowed_groups[] }, public_paths[] (exempt from auth), ip_allow[] (CIDRs), rate_limit { requests_per_minute,
   burst, key: ip|header }, error_pages { 502|503|504 → page } }`. Routes are part of the workload, so redirect rules
   and every other option are versioned with the release and roll back with it. The route flag `maintenance`
   (decision 7a) is the exception: runtime state kept by `domains` per (resource, route), outside the release.
4a. **Sign-in gates (`platform`, `oidc`)** are forward-auth checks served by One (`/v1/domains/forward-auth`), not
    code in the proxy: an anonymous request is redirected through Ever sign-in (`platform`: workspace members with
    one of the roles) or the named OIDC issuer, and returns with a host-scoped, signed, short-lived session cookie.
    The agent caches positive verdicts for 60 s per session, so a lost link does not sign people out. `public_paths`
    (webhooks, health) skip the check. This replaces the hand-made gate in front of Ever's own hosts and is free on
    every plan.
5. **Host rules:** every route host is either generated (decision 12), a verified pool domain bound to the route, or a
   subdomain of a verified wildcard domain. Unverified hosts are never configured (the existing "verified only" rule).
6. **Conflicts are refused globally:** no `(host, path)` pair is served twice on one target or across targets of one
   installation (the spec 021 cross-check, generalised); the conflict names the other resource when the caller may
   see it, otherwise "already in use".
7. **HTTP → HTTPS** redirect is always on for TLS-enabled hosts; HSTS (`max-age=31536000`) is opt-in per domain.
   `www`/apex redirect is a per-domain setting (`none`, `to-www`, `to-apex`). Generated hosts of non-production
   environments answer with `X-Robots-Tag: noindex` by default (a route header can override it).
7a. **Maintenance flag and error pages:** while a route's `maintenance` flag is set (by a person, by `resources.stop`,
    or by H30's suspension), the edge answers every non-exempt path with the maintenance page (HTTP 503 with
    `Retry-After`) without contacting upstreams, so it works while the workloads are down; `public_paths` keep
    reaching upstreams when any are ready. `error_pages` replace the provider's bodies for 502/503/504 with a page from
    the release (a static file path) or the installation default. Setting or clearing the flag is an `edge.apply`, not
    a deploy.

### 3.3 Certificates

8. **ACME.** HTTP-01 and TLS-ALPN-01 run **on the node** by the edge provider, for single names whose traffic
   reaches that node (default). DNS-01 — for wildcards, for hosts whose node cannot receive ports 80/443, and for
   hosts served by several nodes — is **issued by One** in the `domains.certificate` program through the connected
   DNS provider (`dns` contract), so the DNS token never leaves One (Q-H06-7). Issuers: Let's Encrypt (default),
   ZeroSSL, any ACME directory URL (self-hosters with their own CA). Rate-limit safety: one issuance attempt per host
   per 10 minutes with back-off, staging directory in tests.
9. **Custom certificates**: upload PEM chain + key (key sealed in `secrets-ever`), validated (chain, expiry, names
   match); expiry warnings at 30/14/7 days (H17 events).
10. **Certificate status** (issued, renewing, failed with the ACME problem detail, expires_at) is reported by the
    agent per host and shown on the domain and resource pages. Renewal at two-thirds of lifetime.
10a. **Certificate store and re-delivery:** every certificate in use — issued on a node, issued by One, or uploaded —
     is kept by One in `p_domains.certificates` (chain in clear, key sealed in `secrets-ever`). A node that obtains a
     certificate by HTTP-01/TLS-ALPN-01 sends it over the link, sealed, right after issuance and after each renewal.
     `edge.apply` carries `certificates[]` (sealed to the receiving node, unsealed only in the agent's memory and the
     provider's tmpfs-backed store), so a replaced or reinstalled node, a second replica's node, or a pool member gets
     the existing certificate back without a new ACME order. There is nothing node-local to back up; One's own backup
     (H15) covers the store.
10b. **Shared certificates, never shared keys across trust domains:** on the hosted installation, generated hosts on
     **platform** nodes are served with the installation's wildcard certificates for its zones (`*.ever.app`;
     issued by One by DNS-01, renewed ahead of time), so a first deploy never waits on ACME. Those keys
     are delivered only to nodes in Ever's own trust domains (H30), **never to BYO nodes**: a BYO node gets a
     certificate per host. A workspace's own wildcard domain gets one certificate shared by every node of that
     workspace that serves it.
10c. **Certificates for processes:** a `certificates[]` entry may carry `deliver_to { process, path }` (H14: database
     TLS); the agent mounts the chain and key on tmpfs inside that process and refreshes them on renewal (the process
     reloads; H14 says how per engine).
11. **Behind a TLS-terminating edge** (the Ever fleet: Cloudflare in front, `ssl-redirect: false` in spec 021's
    render), the node edge may run with `tls: upstream-terminated` for a domain: it serves HTTP on 80 to the trusted
    edge ranges only, and trusts `X-Forwarded-*` from those ranges only (configurable CIDRs, the same rule as
    One's own `ONE_TRUSTED_PROXIES`).

### 3.4 Domains and DNS

12. **Generated domains:** production `<resource>-<project>.<prod zone>`, other environments
    `<resource>-<env>-<project>.<nonprod zone>`, previews `<resource>-<ref>-<project>.<nonprod zone>` (H12), each label
    ≤ 63 characters (hash-shortened deterministically when longer). Zone: `ever.app` for both on the hosted installation
    (spec 001 D17; every label there starts with the installation prefix `one-`), install settings elsewhere (`ONE_EDGE_PROD_ZONE`, `ONE_EDGE_NONPROD_ZONE`). Generated names are
    unique per installation (a slug clash is avoided by including the project slug and a 4-character workspace suffix
    when two workspaces share a project slug).
12a. **DNS for generated hosts and IPv6:** One writes the records of generated hosts into the installation's own zones
     through the installation's `dns` provider connection: `A` and `AAAA` to the serving node's or pool's public
     addresses, or a `CNAME` to the relay for tunnelled nodes (decision 17). A self-host with a wildcard record pointing
     at one server needs no writes. The edge listens on IPv4 and IPv6; IPv6-only nodes are supported (often the
     cheapest servers): their generated hosts get `AAAA` only, and IPv4 clients reach them through the relay when the
     workspace enables it (Q-H06-8). Custom-domain instructions (scenario 3) list both record types when the node has
     both.
13. **Wildcard pool domains** are allowed for verified owners of the apex: verification of `*.ops.ever.co` requires the
    `_ever-challenge.ops.ever.co` record. Public-suffix apexes stay refused (existing rule).
14. **Automatic DNS is opt-in.** The existing guarantee "Ever One only reads DNS" stays the default; a workspace may
    **connect a DNS provider** (`dns` contract; tokens sealed; least scope: one zone's DNS edit) and then One writes
    and removes only the records it manages, each tagged with a comment/ownership TXT `ever-managed=<record id>`, and
    never touches other records. Providers in this spec: Cloudflare, Hetzner DNS, DigitalOcean DNS, Amazon Route 53,
    plus `dns-fake`; more are plugins later.
14a. **Record conflicts and honest checks:** before writing, `dns.sync` reads the zone; a foreign record with the same
     name and type is never overwritten silently: the console asks "replace?" and the confirmation is audited (one
     writer per host at a time; a record is released when its binding is removed; an hourly sync removes stale managed
     records only). Verification explains what it sees: when a name resolves to addresses of a known CDN or proxy range
     instead of the node, the check says the domain is proxied and offers the upstream-terminated mode (decision 11)
     rather than a bare failure.
15. **Binding:** `domains.attach` binds a verified pool domain to a resource route (`(domain, resource, route)`); for
    Zero projects the Git-first registry write stays. One domain host may be bound to at most one route path prefix per
    installation (decision 6).

### 3.5 Layer 4 and tunnels

16. **TCP/UDP exposure:** `l4_routes[] { node_port, protocol, process, port, tls: none|terminate|passthrough,
    ip_allow[], proxy_protocol: none|v1|v2, upstreams[] (several, for H32 load balancers), health { tcp|http, interval,
    timeout, healthy, unhealthy } }`. Node ports come from a per-node range (default 10000–19999) allocated by One; the H04 firewall
    baseline opens exactly the allocated ports. TLS termination for TCP uses the domain's certificate (SNI). TLS
    routes (`terminate` or `passthrough`) may share one node port, routed by SNI host, so many TLS services
    (databases, brokers) need one open port instead of one each.
17. **Tunnels (v1):** a node without public ingress reaches the internet through One's relay (exists: `relay` used by
    runner PTYs; the hosted relay at `one-relay.ever.co`) with an outbound connection from the agent; the hosted edge
    forwards the host to it. Bandwidth through the relay is metered and capped per plan (H24). A `tunnel` provider
    contract for third-party tunnels is a later spec (Q-H06-4).

## 4. Plugin and crate surface

| Crate | Tier | Change |
|---|---|---|
| `crates/contracts/edge` | T1 | new: route/l4/certificate/tunnel types, `EdgeProvider` registry, conformance scenarios |
| `crates/plugins/edge-caddy` | T4 | new: compiles edge state to the provider's JSON config; agent-side applier |
| `crates/plugins/edge-fake` | T4 | new: in-memory edge for unit tests |
| `crates/plugins/domains` | T4 | wildcard pool domains, bindings to routes, custom certificates, DNS provider connections, generated domains, certificate status |
| `crates/plugins/dns-{cloudflare,hetzner,digitalocean,route53}` | T4 | new `dns` providers (write records, list managed records) |
| `crates/contracts/dns` | T1 | write operations (`upsert_record`, `delete_record`, `list_managed`) beside the existing read path |
| `crates/runner-agent` (agent) | — | `edge` module: provider container lifecycle, admin-socket applier, upstream switching, certificate reports |

## 5. Surfaces

REST, all under the `domains` plugin's prefix (the program's rule `/v1/<plugin id>/…`): `/v1/domains` (extended),
`/v1/domains/{id}/bindings`, `/v1/domains/{id}/certificate`, `/v1/domains/certificates?host=`,
`/v1/domains/dns-providers`, `/v1/domains/routes?resource={id}` (route state, generated URLs, `maintenance` toggle),
`/v1/domains/node-ports?target={id}`, `/v1/domains/forward-auth` (decision 4a; called by edges, not people); CLI
`ever-one domains add|verify|bind|unbind|cert upload`, `ever-one domains maintenance on|off <resource>`, `ever-one dns
connect`; MCP tools; console: resource Networking tab (routes, generated URL, custom domains, auth, rate limits,
maintenance, TCP ports), Domains page (pool, wildcard, DNS provider connections, certificate status).

## 6. Acceptance criteria

- **A-H06-1** `edge` conformance passes on `edge-caddy` (sandbox) and `edge-fake`: route add/remove, graceful upstream
  removal, redirects, headers, basic/platform auth with exemptions, IP allow-list, rate limit, body limit, SSE,
  WebSocket, gRPC, compression, L4 TCP and UDP, TLS terminate/passthrough.
- **A-H06-2** Certificate issuance via HTTP-01 and DNS-01 against a local ACME server; renewal at two-thirds of
  lifetime under a fake clock; failure detail shown.
- **A-H06-3** No unverified host is ever configured on an edge (property test over random bind/verify orders; a known
  bad order as control).
- **A-H06-4** Global `(host, path)` conflicts refused; message reveals nothing across workspaces.
- **A-H06-5** Automatic DNS touches only `ever-managed` records (fake zone with foreign records unchanged after
  add/remove cycles).
- **A-H06-6** The admin API is reachable only through the unix socket (port scan of the sandbox shows no admin port).
- **A-H06-7** Behind a trusted edge, forwarded headers are honoured only from configured ranges (spoof test).
- **A-H06-8** Generated domains are unique and ≤ 63 characters per label for 10,000 random project/resource names.
- **A-H06-9** Zero `hosting` and its domain behaviour are unchanged (its domain tests pass; the "reads DNS only" default
  holds when no provider is connected).
- **A-H06-10** A NAT-ed sandbox node serves its route through the relay tunnel.
- **A-H06-11** With `maintenance` set, every non-exempt path answers 503 with the maintenance page while all upstreams
  are stopped; exempt paths still reach a ready upstream; clearing the flag restores traffic without a deploy; error
  pages replace 502/503/504 bodies.
- **A-H06-12** A node is replaced (sandbox wiped and re-enrolled): its hosts serve the stored certificates again
  with zero new ACME orders (the local ACME server counts orders); a renewal on one node reaches the other nodes
  serving the host.
- **A-H06-13** The installation's wildcard key is never in any `edge.apply` sent to a BYO node (protocol capture over a
  mixed fleet; control: a platform node receives it); DNS tokens never appear in any frame sent to a node.
- **A-H06-14** `platform` and `oidc` gates: anonymous → redirect, wrong member/group → 403, allowed → 200; exempt paths
  answer anonymously; a link outage under 60 s keeps signed-in sessions working.
- **A-H06-15** IPv4, IPv6 and IPv6-only nodes: generated hosts get the right `A`/`AAAA` records (DNS fake); the edge
  answers over both families; HTTP/3 answers on UDP 443.
- **A-H06-16** A foreign record with the same name is never overwritten without a recorded confirmation; a proxied
  domain's verification names the proxy case instead of failing bare.
- **A-H06-17** `deliver_to` mounts the certificate on tmpfs inside the named process only and refreshes it on renewal
  (fake clock); access log lines reach the agent's log batches without query strings.

## 7. Not in this spec

Kubernetes ingress/Gateway rendering (H07); multi-node load balancing and pool-level edges (H26); VM-layer load
balancers and floating IPs (H32); domain registration (never: add-existing only); CDN/caching (later); WAF rules
beyond IP allow-lists and rate limits (H30 decides); access log storage, search and edge metrics (H16); the
suspension that sets the maintenance flag (H30); preview host templates (H12).

## 8. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H06-1 | Edge provider default | Caddy via admin unix socket; native Rust edge later as a second real provider. |
| Q-H06-2 | Automatic DNS writes | Opt-in per workspace by connecting a provider; without one, One only reads DNS. |
| Q-H06-3 | Generated domain shapes | As decision 12 says. |
| Q-H06-4 | Third-party tunnel providers | Not in v1: tunnels go through One's relay, metered. |
| Q-H06-5 | Default ACME issuer | Let's Encrypt; ZeroSSL and custom directories selectable. |
| Q-H06-6 | A raw provider-config escape hatch | None: typed route fields only; a missing option is a feature request. |
| Q-H06-7 | Where DNS-01 runs | In One (`domains.certificate`), so DNS tokens stay in One; HTTP-01/TLS-ALPN-01 stay on the node. |
| Q-H06-8 | Relay for IPv4 clients of IPv6-only nodes | Off by default; a workspace setting, metered like other relay traffic (H24 `EgressBytes`). |
| Q-H06-9 | Installation wildcard certificates for generated hosts | On for platform nodes on the hosted installation; never delivered to BYO nodes. |

## 9. Constitution check

I (edge and dns contracts with real + fake providers) ✓ · II (Caddy Apache-2.0, runs as a separate process;
`instant-acme` Apache-2.0 for One-side DNS-01) ✓ · III (DNS records tagged and removable; certificates exportable) ✓ · IV
(certificate and route status live) ✓ · VII ✓ · VIII (self-host with a wildcard needs nothing else) ✓ · IX ✓ · XII ✓ ·
XIII (D-H0; the read-only DNS default kept, Q-H06-2) ✓. Additional constraint "vendor-neutral copy": DNS provider names
appear only in each provider plugin's own UI.
