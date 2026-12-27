# Spec H47: Connectivity — fixed outbound addresses, private paths to other networks, public entry for nodes without an address, and customers' hostnames by the tens of thousands

**Parents:** [H06](../027-edge-domains-tls/spec.md) (edge, certificates, DNS providers, decision 17 tunnels),
[H26](../047-node-pools/spec.md) (mesh, internal DNS), [H04](../025-node-agent/spec.md) (the link),
[H44](../065-bindings-app-primitives/spec.md) (kind `private-service`, reserved for this spec),
[H45](../066-sandboxes/spec.md) (the egress proxy), H30, H32, H41; the H47 row of the [README](../hosting/README.md).

---

## 1. What this adds

One covers traffic inside a pool (H26) and public HTTP in (H06). H47 covers the paths that are left.

| Piece | Where |
|---|---|
| **Gateways** and **static outbound addresses** per workspace, project, environment or resource | new plugin `connectivity` (`p_connectivity`); agent module `gateway`; H45's proxy and H26's mesh |
| **External networks**: site-to-site tunnels, cloud network peering, an overlay joined as a member; routes, DNS zones, firewall | contract `extnet`; providers `extnet-wireguard`, `extnet-ipsec`, `extnet-peering`, `extnet-overlay`, `extnet-fake` |
| **Private endpoints** and private HTTP load balancing | `connectivity`; H06 route field `visibility` |
| **Private services**: a service on another site reached through `ever-node`'s outbound link, as binding kind `private-service` | `connectivity`; agent module `forward`; the relay |
| **Tunnelled public ingress** for nodes with no public address, through relay nodes of Ever or of the user | node role `relay`; agent modules `relay`, `tunnel` |
| **Developer access**: `ever-one net up`, a user-mode tunnel to private services by name | CLI; H18 session kind `net` |
| **Custom hostnames at scale**: zones, validation, certificates on demand, metadata headers | new plugin `hostnames` (`p_hostnames`); contract `issuer` with `issuer-acme`, `issuer-fake` |

## 2. User scenarios

1. **A database in a customer's network (P1).** A connector agent in the customer's office allows
   `10.1.4.20:5432`. Resource `api` declares binding `LEGACY_DB` (kind `private-service`) and connects with
   `LEGACY_DB_URL`; the office opens no port. *Test:* sandbox with inbound blocked; control: an unlisted target.
2. **A thousand customer hostnames (P1).** A vendor creates a hostname zone on `web`'s route and posts
   1,000 names in one call; each customer adds one CNAME; the first HTTPS request to each name gets a valid
   certificate and `web` reads `Ever-Hostname-Tenant`. *Test:* `dns-fake`, the local ACME test server.
3. **An allow-listed partner API (P1).** `production` is attached to gateway `out`; every outbound connection leaves
   from one of two published addresses, also after a gateway node is replaced. *Test:* an echo server.
4. **A site-to-site tunnel (P1).** External network `hq` (WireGuard, `10.50.0.0/16`, zone `corp.example`) is attached
   to `production`: `erp.corp.example` answers from a container; `staging` cannot reach it. *Test:* two sandboxes.
5. **A home server with a public domain (P1).** A PC behind NAT serves `photos.example.org` through a relay node the
   user rents; the certificate key stays on the PC. *Test:* sandbox with inbound blocked; key scan on the relay.
6. **A developer reaches staging (P2).** `ever-one net up --env staging`, then `psql -h db.staging.internal` through
   the local proxy. *Test:* CLI e2e; a name of another environment is refused.
7. **A wildcard for one customer (P2).** `*.shop.example.com` is validated by one CNAME on `_acme-challenge` and gets
   a wildcard certificate without the customer's DNS token. *Test:* `dns-fake` delegation zone.

## 3. Decisions

### 3.1 Ownership and gateways

1. **Two plugins, depending on no plugin:** `connectivity` (ids `gwy_` gateway, `xnt_` external network, `pep_`
   private endpoint, `pvs_` private service, `itn_` ingress tunnel) and `hostnames` (`hzn_` zone, `chn_` hostname,
   `iso_` order). They use slots only: `WorkloadTargets` (H03), `EdgeParts` (H40), `EgressPolicies` (H45),
   `BindingResolver` (H44), `Certificates` (H06's store), `DnsProviders`, `Quotas`.
2. **A gateway** is one or two member nodes of one target (`node`, `node-pool`; clusters: decision 9), labelled
   `ever.gateway=<id>`, with roles `egress` and `networks`. A single `node` target is its own gateway. Gateway
   nodes keep running workloads unless `dedicated: true`.
3. **Data path.** Each member node gets a WireGuard interface `cgw-<id8>` (kernel WireGuard, GPL-2.0, configured over
   netlink as in H26 decision 15; nothing linked) whose peers are the gateway nodes. Packets of attached workloads
   carry a firewall mark and a policy route sends them there. H26's `ever0` is untouched: one interface can give
   `0.0.0.0/0` to one peer only.
4. **Two gateway nodes are both active.** A member node pins to one by `sha256(node id ‖ gateway id)`, probes it
   every 2 s and after 3 failures switches to the other within 10 s (back 60 s after recovery). A switch resets
   open connections, which the gateway page states. One is never in the path.

### 3.2 Static outbound addresses

5. **Attachment.** `connectivity.egress.attach { gateway, scope: workspace | project | environment | resource }`;
   the most specific scope wins. Previews inherit their template environment's attachment, sandboxes and machines
   (H45, H58) their environment's; builds only with `builds: true`. Runtime state: in effect in 5 s, no redeploy.
6. **What leaves through the gateway:** all outbound IPv4 and IPv6 of attached processes except `.internal` names,
   environment peers, external networks and the node resolver. A process behind H45's proxy keeps its policy: the
   proxy opens its outbound sockets with the workload's mark, so allow-lists, logs and `inject[]` still apply.
7. **Addresses.** `address_mode: node` (the gateway nodes' own public addresses; the published set holds both nodes')
   or `floating` (one floating IPv4 per gateway node, H27 capability `floating_ip`, moved to a replacement node).
   The gateway source-translates (nftables table `inet ever_gw`) to exactly the published addresses. With a public
   IPv6 it translates IPv6 to one stable address; without one, attached IPv6 connects fail fast and never leave
   from another address.
8. **Stability guarantee.** A published address changes only through `connectivity.egress.replace_address`, which
   keeps the old one active for an overlap (default 30 days). In `node` mode, recycling or removing a gateway node
   (H26) is refused until a person confirms "the address will change". On Ever-managed capacity a released
   address is not given to another workspace for 30 days.
9. **Kubernetes targets**, by capability key `egress_gateway`: `cni` (the network plugin has an egress-gateway
   object: One renders it for the labelled nodes), `proxy` (H45's cluster proxy pinned to the gateway nodes; HTTP
   and `CONNECT` only, stated), `declared` (the cluster already leaves through fixed provider addresses: One
   records, publishes and verifies them). No key: attach is refused naming it.
10. **Ever-managed capacity** ("Ever cloud only"): a gateway is a pair of dedicated platform nodes whose floating
    addresses belong to one workspace and are never shared (Q-H47-8). On customer nodes nothing of Ever's is needed.
11. **Failure and proof.** `on_failure: block` (default: with no healthy gateway attached traffic is dropped and
    `connectivity.egress_down` fires) or `direct`. `connectivity.egress.check` connects from a workload namespace
    to `/v1/connectivity/echo` and compares the address seen with the published set, after every change and daily.
    `connectivity.addresses` also lists the installation's own outbound addresses, for customers' allow-lists.
12. **Limits.** Per gateway node 262,144 tracked flows; per workload 4,096 concurrent connections (≤ 65,536); about
    1 Gbit/s per pair of member node and gateway (one tunnel queue). More needs more gateways.

### 3.3 External networks

13. **An external network** (`xnt_…`): `{ name, kind: wireguard | ipsec | peering | overlay, gateway, remote_cidrs[]
    (≤ 64), dns_zones[] { zone, resolvers[] }, translate[], snat: true, probe { host, port } }`, attached with
    `connectivity.networks.attach { environment, access: environment | resources[] }`. Contract `extnet`:
    `ExternalNetworkProvider { kind, validate, plan, apply, status, remove }`; every provider passes
    `extnet-conformance`; `extnet-fake` scripts links and failures.
14. **`extnet-wireguard` (v1).** The gateway node makes the key (it never leaves the node); the console shows a
    ready peer configuration for the other side, which may be the dialling side. With two gateway nodes the remote
    adds two peers, one per gateway tunnel address, and both tunnels are active.
15. **`extnet-ipsec` (phase C).** IKEv2, route-based, for appliances that speak nothing else: strongSwan
    (GPL-2.0-or-later) runs as a container on the gateway node, driven through its control socket and never linked
    (H14's operated-software policy; Q-H47-1).
16. **`extnet-peering` (phase C).** Where the pool's provider network (H27 decision 15) and the customer's network
    are with one provider, One peers them through additive `cloud` verbs `peering_create|accept|delete|status`
    (capability `network_peering`); AWS first. No gateway is in the path; the console says this traffic is outside
    the mesh encryption. VM networks (H32) attach the same way.
17. **`extnet-overlay`: bring your own overlay through a generic sidecar.** The workspace gives an image digest, its
    secrets (H09) and `mode: tun | proxy`; One runs it as a labelled container on the gateway node in its own
    network namespace. `tun`: One forwards `remote_cidrs` into the interface the sidecar creates. `proxy`: the
    sidecar offers SOCKS5 and only H45-proxied workloads use it. **Licence rule:** One ships no overlay client or
    coordination server; presets are data naming an upstream image for clients under BSD-3-Clause; a
    coordination server under AGPL-3.0 is never bundled, embedded or started by One.
18. **Addressing.** By default outbound traffic is source-translated to the gateway's tunnel address, so the remote
    side needs one route and container ranges never appear there; `snat: false` needs non-overlapping ranges and a
    single gateway node. `remote_cidrs` that overlap the pool's ranges (H26 decision 16), node routes or another
    network of the same environment are refused at plan, naming the prefix, unless `translate[] { remote, as }`
    maps the remote range one-to-one onto a free range.
19. **Routes and DNS** reach every node that runs a process of an attached environment as `extnet.apply {
    generation, networks[{ id, cidrs[], via, dns_zones[], sources[] }] }` (additive). The agent's resolver (H26
    decision 23) forwards the listed zones to the listed resolvers through the tunnel and rewrites answers in a
    translated range; these names never go to a public resolver.
20. **Firewall (H30).** An attachment is an association between an environment's subnets and the remote ranges: the
    node firewall admits exactly those sources, the gateway forwards only them, and H45's policy gains `networks[]
    { name, ports[] }`. Traffic from the remote side is dropped except to private endpoints (decision 22).
21. **Health.** `up`, `degraded` (one of two tunnels) or `down`, from the handshake or security-association age
    (> 180 s) and the optional TCP probe every 10 s; series `ever_extnet_up`, `ever_extnet_bytes_total`.

### 3.4 Private endpoints and private load balancing

22. **A private endpoint** (`pep_…`): `{ resource, process, port, protocol: tcp | http, expose_to[]: { network } |
    { workspace } | { environment } }`. *To an external network:* the gateway listens on its tunnel address and an
    allocated port and forwards to the service address (H26 decision 24), which balances over ready replicas. *To
    another environment or workspace:* the consumer accepts the grant (both sides audited) and sees
    `<endpoint>.peer.internal`: a firewall association on one pool, a private service (decision 24) across pools.
    Revoking a grant cuts its connections within 2 s.
23. **Private HTTP load balancing.** `Route.visibility: public | private` (additive, default `public`). A private
    route is compiled only onto the edge's private listener (mesh and environment gateway addresses, certificate of
    H26 decision 27a) as `<resource>.<env>.lb.internal`, so internal callers get H38's wake, H40's splits and H41's
    rules. It has no public record and no public listener.

### 3.5 Private services over the agent link

24. **A private service** (`pvs_…`): `{ name, site (a server or a connector), target { host, port }, protocol: tcp |
    tls | http, allow { environments[], resources[] } }`. A **connector** is the node agent with role `connector`
    (`ever-one connect --role connector`): it runs no workloads and only forwards.
25. **Two allow-lists.** One's `allow` says who may call. The site's own file `/etc/ever-one/forward.yaml` (or
    `--forward-allow <cidr>:<ports>`) says which targets that agent will ever dial; default none. The agent refuses
    anything else, so a compromised control plane cannot scan the site.
26. **The binding** `{ name, kind: "private-service", target }` gives containers `<NAME>_HOST`, `<NAME>_PORT` and
    `<NAME>_URL` pointing at a listener of the local agent, and functions `env.<NAME>.fetch()` and `connect()`
    through H44's gateway. The binding stores no credential of the remote service.
27. **Data path.** The local agent opens a relay session (`/rt/forward/{id}`, the relay of H04 decision 9); One sends
    `forward.open { session, target }` on the remote agent's link; that agent checks its file, dials and joins. One
    session per (node, service) carries up to 256 streams (`yamux`, Apache-2.0/MIT); bytes are spliced, never
    stored. Phase C adds a direct mutual-TLS path when the remote agent is reachable.
28. **Limits, and when to use a tunnel instead.** A private service reaches one host and port, needs only the agent
    and outbound 443 on the site, and is expected to carry 50 Mbit/s, with the detour through One added to latency;
    64 connections per service (≤ 1,024), idle 10 minutes. Whole ranges, UDP, more throughput or more than about
    ten services on one site call for an external network. Bytes through a relay Ever runs are `EgressBytes` at
    cost (H24); a self-hosted installation meters nothing.

### 3.6 Tunnelled public ingress

29. **Relay nodes.** A node with role `relay` (label `ever.relay=true`) listens on 80, 443 and tunnel port 7444.
    Ever runs relays for the hosted offer; a workspace or self-hoster turns one of its own nodes into a relay with
    `connectivity.relays.enable`. For traffic this replaces the single relay of H06 decision 17; H06's `tunnels[]`
    stays the node-side declaration, and DNS for tunnelled hosts points at the relays (H06 decision 12a).
30. **The tunnel.** The node's agent dials out to the relay (mutual TLS with node identities, HTTP/2 streams;
    WebSocket on 443 as fallback) and keeps two connections open. A target may name two relays; DNS (TTL 60 s)
    carries the healthy ones, probed as in H26 decision 29.
31. **TLS ends on the node by default** (`tls: passthrough`): the relay reads only the server name, forwards the
    bytes and prepends a PROXY protocol v2 header that the node's edge trusts from the tunnel only. The node gets
    certificates by TLS-ALPN-01 or HTTP-01 through the same tunnel, or by DNS-01 in One. `tls: relay` terminates on
    the relay; it is the default only on relays the workspace owns.
32. **Checks at the relay (seam to H41).** In `passthrough` the relay applies address rules only (allow and deny
    lists, countries through H41's `geo`, connection rate) and identity checks (password, single sign-on, one-time
    code) run in H41's `access` stage on the node. With `tls: relay` both stages run on the relay, so an
    unauthenticated request never enters the tunnel. `protection.required: true` hides a route until a policy covers it.
33. **Limits.** Per tunnelled node: 10 / 100 Mbit/s (Hobby / Pro; Enterprise and own relays: a setting), 2,000
    concurrent connections, HTTP and TCP only (no UDP, so no HTTP/3 through a relay in v1). Bytes on Ever relays
    are `EgressBytes` at cost under the plan's cap (H06 decision 17). H55 uses exactly this object.

### 3.7 Developer access

34. **`ever-one net up --env <environment>`** starts a user-mode tunnel with no driver and no admin rights: a local
    SOCKS5 proxy (`127.0.0.1:1080`) and optional fixed forwards (`--forward 5432=db:5432`). A stream names an
    internal name or private endpoint and a port; One resolves it inside that environment and the agent opens it
    (H18's `tcp.open`, grown with `service`). Session kind `net` on H18's channel takes its limits and byte
    accounting; one audit line per destination.
35. **Permission** `connectivity:dev-access` per environment (members: non-production by default); only names of that
    environment and its granted endpoints resolve.

### 3.8 Custom hostnames at scale

36. **A hostname zone** (`hzn_…`) binds customers' hostnames to one route of one resource: `{ resource, route, issue:
    on_demand | eager, issuer, validation[], fallback_origin }`. Customers point a CNAME at its **target name**
    `<zone slug>-<ws4>.hosts.<production zone>`, which resolves to the edge addresses of the resource's target.
37. **A custom hostname** (`chn_…`): `{ hostname, tenant?, metadata{} (≤ 16 keys, ≤ 4 KiB), origin?, redirect_to?,
    status: pending | validated | active | failed | suspended, validation {…}, certificate {…} }`. Names are
    lower-case, IDNA-encoded, ≤ 253 bytes; public-suffix apexes, the installation's own zones and names on the
    staff deny-list are refused.
38. **The API:** `add`, `get`, `list` (cursor; filters `status`, `tenant`, `metadata.<key>`), `update`, `verify`,
    `remove`; `bulk_add` and `bulk_remove` (≤ 1,000 names per call, idempotent by name, answered with an operation
    whose result lists each name's outcome); `export` (NDJSON). 100 writes per second per zone. A scoped API token
    (H23) may be limited to one zone, for the vendor's back end.
39. **Ownership validation.** `cname` (default): the name resolves through its CNAME chain to the target name or its
    published addresses. `txt`: `_ever-hostname.<hostname>` holds the token (before the traffic switch, or behind
    another proxy). `http`: the current origin serves `/.well-known/ever-hostname/<token>`. A name active in another
    zone or bound in H06's pool moves only with `txt` proof (H06 decision 6's uniqueness spans both tables). Checks
    retry at 1, 5 and 30 minutes, then hourly for 7 days, then the name is `failed`.
40. **Certificates are issued by One, on demand, behind an ask check.** At a handshake for a name without a
    certificate the edge provider asks the agent (contract addition `CertificateSource`, capability
    `on_demand_tls`). The agent answers from its hostname table; on a miss it asks One once (`hostnames.ask`, 2 s,
    negative answers cached 60 s). **Known and validated:** the agent loads the certificate (decision 44) or signals
    `hostnames.issue` and holds the handshake up to 8 s. **Otherwise** the handshake fails and nothing is ordered.
41. **One order per hostname.** `hostnames.issue` is an H02 program keyed by the name (duplicates join it). One runs
    the ACME client (`instant-acme`, Apache-2.0, as in H06) behind contract `issuer` (`HostnameIssuer { order,
    renew, revoke }`). Challenge answers go to every edge node of the target as `hostnames.challenge` within 1 s,
    so whichever node the authority reaches can answer: **HTTP-01** from the agent's responder, **TLS-ALPN-01** by
    passing `acme-tls/1` handshakes for that name to it (capability `alpn_challenge`; without it HTTP-01 only). CAA
    records are checked first.
42. **Wildcard hostnames** (`*.shop.example.com`, one level) use DNS-01 by delegation: the customer adds `CNAME
    _acme-challenge.shop.example.com → <chn id>.acme.<delegation zone>` and One writes the challenge into its own
    zone through the installation's `dns` provider. A self-host sets `ONE_HOSTNAMES_ACME_ZONE`; without it a
    wildcard is refused naming the setting. Wildcards and metadata are on every plan.
43. **Budgets and back-off.** `p_hostnames.ca_accounts` holds the accounts per issuer with their budgets as settings
    (defaults: 300 new orders per 3 hours per account, 50 certificates per registered domain per week, 5 failed
    validations per name per hour). One counts in sliding windows and orders only when every budget has room. Queue
    order: renewals, names with a waiting handshake, `eager` names. A failing name backs off 1 min, 5 min, 30 min,
    2 h, 12 h, then daily, and honours `Retry-After`; three account-level failures move issuance to the next
    account, then to the fallback issuer. Caches are keyed by the directory URL (staging never serves production).
44. **Storage and distribution.** Certificates live in H06's store, class `hostname`, and are **not** carried in
    `edge.apply`: a node pulls one over the link at the first handshake (`hostnames.cert_get`, sealed to that
    node), keeps it in memory (least recently used, 10,000 by default) and in a disk cache sealed with the node's
    key, so a restart without One still serves. Renewal at two thirds of the lifetime sends
    `hostnames.cert_invalidate`; names with traffic in the last 24 hours are fetched ahead.
45. **The table on nodes.** `hostnames.apply { zone, generation, snapshot { url, checksum } | delta[] }`: name →
    `{ status, tenant, metadata, origin, redirect_to }`, about 200 bytes per name; a change arrives within 5 s.
46. **Metadata reaches the workload as request headers:** `Ever-Hostname`, `Ever-Hostname-Id`,
    `Ever-Hostname-Tenant` and `Ever-Hostname-Meta-<Key>` (keys `^[a-z][a-z0-9-]{0,31}$`, values ≤ 256 printable
    bytes); client copies are removed. H40's middleware and H51's dispatch read the same values; H20 stores a
    tenant's custom domain as a hostname with `tenant` set when the app has a zone.
47. **Origins.** A zone's hostnames are served by its route; `origin { resource, route }` on a hostname overrides it
    inside the same environment (a tenant on its own instance); `fallback_origin` serves a validated name whose
    origin has no ready instance; a `pending` name answers `404 hostname_pending` over HTTP.
48. **Apex domains.** A CNAME cannot sit at an apex, so `hostnames.zones.addresses` gives two ways: an ALIAS, ANAME or
    flattened CNAME to the target name, or A and AAAA records to the zone's addresses, marked `stable` only when
    the target's edge mode is `floating-ip`, `provider-lb` or a single node. `redirect_to` serves apex → `www`.
49. **Kubernetes targets** without One's edge serve at most 1,000 hostnames per zone, as route hostnames and
    certificate objects in batches (H07); more is refused naming the limit (a node pool in front is the way).
50. **Relation to other specs.** H06 keeps pool domains (the workspace's own, bound per resource); a custom hostname
    is a customer's name and never in the pool. H20 keeps the tenant lifecycle, H51 dispatch to tenants' code.

### 3.9 Limits, meters, events

51. **Quotas** (Hobby / Pro / Enterprise; self-host: settings): `connectivity.gateways` 0 / 2 / 20,
    `external_networks` 0 / 5 / 50, `private_services` and `private_endpoints` 2 / 20 / 200, `ingress_tunnels` 1 /
    10 / 100; `hostnames.zones` 1 / 10 / 100, `hostnames.per_zone` 100 / 10,000 / 100,000.
52. **Meters, by time** (H24, at cost): `GatewayHours` (a gateway on Ever-managed capacity) and H32's `Ipv4Hours`
    per address held. Hostnames and certificates have no meter; on customer nodes nothing here is metered.
53. **Events** (H17 category `connectivity`; topics `connectivity:<workspace>`, `hostnames:<workspace>`; each also an
    outgoing webhook type, H36): `connectivity.egress_down` and `network_down` [critical], `network_up`,
    `egress_address_changed`, `tunnel_down`, `service_unreachable`, `grant_changed`; `hostname.validated`,
    `validation_failed`, `certificate_issued|failed|renewed`, `suspended`, `removed`, `budget_low`. Fields: `id, name,
    kind, status, gateway, zone, hostname, tenant, reason, at`. Creates, attachments, grants and removals are audited.

### 3.10 Surfaces (constitution IX)

54. **Actions:** `connectivity.gateways.create|get|list|update|delete|replace_node`, `connectivity.egress.attach|
    detach|list|check|replace_address`, `connectivity.addresses`, `connectivity.networks.create|get|list|update|
    delete|attach|detach|status|peer_config`, `connectivity.endpoints.create|get|list|delete|grant|accept|revoke`,
    `connectivity.services.create|get|list|update|delete|test`, `connectivity.relays.enable|disable|list`,
    `connectivity.tunnels.create|get|list|delete`, `connectivity.dev.open`; `hostnames.zones.create|get|list|update|
    delete|addresses`, `hostnames.add|get|list|update|verify|remove|bulk_add|bulk_remove|operation|export`,
    `hostnames.issuance.status`, `hostnames.suspend` (staff). **REST** `/v1/connectivity/{gateways|egress|addresses|
    networks|endpoints|services|relays|tunnels|echo}…`, `/v1/hostnames/zones[/{zone}[/hostnames[/{name}]|/bulk|
    /addresses|/export]]`, `/v1/hostnames/operations/{id}`, `/v1/hostnames/issuance`. **CLI** `ever-one net
    gateways|egress|networks|endpoints|services|relays|tunnels|up`, `ever-one hostnames zones|add|list|verify|
    remove|import|export`. **MCP** tools for each (`destructiveHint` on delete, detach, revoke, `replace_address`,
    `bulk_remove`). **Permissions** `connectivity:read|write|manage|dev-access`, `hostnames:read|write|manage`.
55. **Console** (`packages/plugins/connectivity`, `packages/plugins/hostnames`): a workspace **Connectivity** page
    (tabs Gateways with published addresses and the last check, Networks with peer configuration, Private
    services, Endpoints, Relays), an environment Network card, and a **Hostnames** tab on the resource page: target
    name and addresses, a searchable table with status chips and each customer's record, bulk import, budget bar.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/connectivity` | T4 | new: gateways, egress, networks, endpoints, services, relays, tunnels; fills `EgressAddresses`, `PrivateServices` |
| `crates/contracts/extnet`, `crates/extnet-conformance` | T1 / T6 | new: `ExternalNetworkProvider`, registry, the kit |
| `crates/plugins/extnet-{wireguard,ipsec,peering,overlay,fake}` | T4 | new providers (`ipsec`, `peering`: phase C) |
| `crates/plugins/hostnames` | T4 | new: zones, hostnames, validation, issuance, budgets; fills `HostnameDirectory` |
| `crates/contracts/issuer`, `crates/plugins/issuer-{acme,fake}` | T1 / T4 | new: `HostnameIssuer`, the challenge sink |
| `crates/contracts/edge`; `edge-caddy`, `edge-fake` | T1 / T4 | `CertificateSource`; `Route.visibility`; private listener; relay and tunnel types; capabilities `on_demand_tls`, `alpn_challenge`; both providers implement them |
| `crates/contracts/deploy`, `bindings`, `cloud` | T1 | capability keys `egress_gateway`, `external_networks[]`, `forward`, `ingress_tunnel`, `relay`; kind `private-service`; `peering_*` verbs |
| `crates/contracts/node-proto` | T1 | `gateway.apply`, `extnet.apply`, `forward.apply`, `forward.open`, `relay.apply`, `tunnel.apply`, `hostnames.apply`, `hostnames.challenge`, `hostnames.cert_invalidate`; requests `hostnames.ask`, `hostnames.cert_get`; role `connector` |
| `crates/runner-agent` | T2 | modules `gateway`, `extnet`, `forward`, `relay`, `tunnel`, `hostnames` |
| `crates/server` (CLI); `packages/plugins/{connectivity,hostnames}` | — | `ever-one net …`, `ever-one hostnames …`, the user-mode proxy; decision 55 |

## 5. Surfaces

See decisions 54–55. Lists are cursor-paged; every status shown comes from the topics of decision 53.

## 6. Acceptance criteria

- **A-H47-1** With both plugins off every existing edge, mesh and domain test passes; golden edge files are unchanged.
- **A-H47-2** Scenario 3: 10,000 outbound connections from three nodes are all seen from published addresses (IPv4
  and IPv6); control: an unattached environment is seen from its node's address.
- **A-H47-3** Killing one of two gateway nodes moves its member nodes within 10 s; with both down and `block`, zero
  packets leave (capture) and `connectivity.egress_down` fires; `direct` is the control.
- **A-H47-4** `floating`: a replaced gateway node keeps the address. `node`: recycling is refused without the
  confirmation. `replace_address` keeps the old address for the overlap (fake clock).
- **A-H47-5** A process behind H45's proxy keeps its allow-list and `inject[]` and leaves from the published address.
- **A-H47-6** `extnet-conformance` passes on `extnet-wireguard` and `extnet-fake`; removal leaves no interface or rule.
- **A-H47-7** Scenario 4; an overlapping range is refused naming the prefix and works with `translate[]`; names of
  the network's zones resolve only in attached environments and never reach a public resolver (capture).
- **A-H47-8** A private endpoint and a private route have no public listener (port scan); a revoked grant cuts in 2 s.
- **A-H47-9** Scenario 1; a target outside the site's file is refused by the agent while One's `allow` permits it.
- **A-H47-10** A private service carries 50 Mbit/s for 60 s and 64 connections; the 65th is refused with `limit`;
  killing the One replica that holds the session reconnects within 5 s.
- **A-H47-11** Scenario 5 in `passthrough`: no private key on the relay (scan for a planted key), the node sees the
  client address, certificates arrive through the tunnel by both challenge types.
- **A-H47-12** A denied country or address is refused before the tunnel; with `tls: relay` an unauthenticated request
  to a protected route never reaches the node; caps hold under load; stopping one of two relays moves DNS in 90 s.
- **A-H47-13** Scenario 6; a name outside the environment is refused; one audit line per destination.
- **A-H47-14** Hostname API: every call of decision 38; a repeated bulk call of 1,000 names changes nothing; a name
  active elsewhere moves only with `txt` proof; an apex is accepted by A and AAAA records to the zone's addresses.
- **A-H47-15** Ask check: a handshake for an unknown name places zero orders (the ACME test server counts); a
  validated name is served within 8 s; 50 simultaneous first handshakes for one name place one order.
- **A-H47-16** Load: 5,000 names with first requests at 50 per second against the local ACME test server with test
  budgets: every name is served, no budget is exceeded, the queue order holds, p95 time to certificate is reported.
- **A-H47-17** On a three-node pool whichever node is asked answers the challenge (both types); the other nodes load
  the certificate at their first handshake with zero new orders.
- **A-H47-18** Scenario 7; without the delegation-zone setting a wildcard is refused naming it.
- **A-H47-19** A node holding 100,000 names answers the ask check in under 1 ms at p99 with under 64 MiB for the
  table; a metadata change shows in request headers within 5 s; client-sent `Ever-Hostname*` headers are removed.
- **A-H47-20** A node restarted with the link down serves cached hostname certificates; a renewal invalidates them
  on every node; back-off steps, account fallback and directory-keyed caches behave as decision 43 says.
- **A-H47-21** Quotas refuse the next object naming the key and remove nothing that runs; `GatewayHours` spans open
  and close with a gateway on Ever-managed capacity only.
- **A-H47-22** Every action works from REST, CLI and MCP; events carry allow-listed fields only; axe and keyboard pass.

## 8. Not in this spec

The pool mesh, its relay fallback and internal DNS (H26); public routes and pool domains (H06); the egress policy and
proxy (H45); VM networks and load balancers (H32); rules and protection (H41); dispatch to tenants' code (H51);
regions (H56); a development tunnel on a generated domain (H48); home mode (H55); domain registration (H53); provider
endpoint services ("private link"), device networks with posture checks, UDP through relays, shared egress pools (later).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H47-1 | IPsec, and operating GPL-2.0-or-later software for it | WireGuard in v1; IPsec in phase C as an operated container, never linked (as Q-H58-9). |
| Q-H47-2 | Where TLS ends for a tunnelled node | On the node (pass-through); on the relay by choice, default for own relays. |
| Q-H47-3 | Traffic while a gateway is down | Blocked; leaving from the node's own address (`direct`) is a setting. |
| Q-H47-4 | When a hostname's certificate is issued | On the first request (`on_demand`); `eager` per zone. |
| Q-H47-5 | Wildcard hostnames and metadata as plan features | They are on every plan; only counts are limited. |
| Q-H47-6 | Overlays that can be joined | Any client that runs as a container (`tun` or `proxy`); presets for BSD-3-Clause clients; nothing bundled. |
| Q-H47-7 | Private service data path, and how people reach private services | One's relay first, a direct mutual-TLS path in phase C; people use the CLI's user-mode proxy (a device network is a later spec). |
| Q-H47-8 | A shared pool of outbound addresses on Ever-managed capacity | Not in v1: dedicated addresses only. |
| Q-H47-9 | The ACME client for custom hostnames | One (budgets and accounts in one place); nodes only answer challenges. |
| Q-H47-10 | Hostnames on Kubernetes targets | Up to 1,000 per zone with the cluster's own certificates; beyond that a node pool in front. |

## 10. Constitution check

I (two plugins; `extnet` and `issuer` are contracts with a fake and a real provider each; slots only) ✓ · II
(`instant-acme`, `yamux`, `hickory`, `publicsuffix`: MIT or Apache-2.0; kernel WireGuard over netlink; strongSwan and
overlay clients are operated, never linked or bundled) ✓ · III (keys stay on nodes or in `secrets-ever`; time-only
meters; hostnames export as NDJSON) ✓ · IV (every state change through the outbox) ✓ · V (A-H47-16, A-H47-19) ✓ · VI
✓ · VII (a control for every refusal; fake and real provider) ✓ · VIII (own relay, own gateway, own delegation zone:
no service of Ever's needed) ✓ · IX (decision 54) ✓ · XII (phase C is marked) ✓ · XIII (D-H0) ✓.

## 11. Additions to other specs

| Spec | What is added (additive) |
|---|---|
| H01, H03 | `Route.visibility`; capability keys `egress_gateway`, `external_networks[]`, `forward`, `ingress_tunnel`, `relay`, `on_demand_tls`, `alpn_challenge` |
| H04, H05, H58 | role `connector`; the `node-proto` commands of §4; relay path `/rt/forward/{id}`; the site file `forward.yaml`; the firewall mark on attached workloads' namespaces (containers and machines) |
| H06 | `CertificateSource` and the private listener; store class `hostname` with lazy delivery; host rule "an active custom hostname of a bound zone"; `tunnels[]` may name relay nodes and `tls: passthrough \| relay` |
| H07, H09, H18 | rendering of `egress_gateway: cni` and hostname batches; reserved variables `EVER_ONE_EGRESS_ADDRESSES` and `<NAME>_HOST\|PORT\|URL`; session kind `net` and `tcp.open { service }` |
| H20, H51, H55 | a tenant's custom domain is a hostname with `tenant` set; dispatch reads hostname headers; home mode uses ingress tunnels |
| H24, H17, H36 | meter `GatewayHours`; quota keys of decision 51; event and webhook types of decision 53 |
| H26 | interface `cgw-<id8>` beside `ever0`; gateway nodes are not recycled without confirmation; the resolver forwards external zones; the mesh's relay fallback (15/L-172) may ride relay nodes |
| H27, H32 | `cloud` verbs `peering_*`, capability `network_peering`; floating addresses for gateways; external networks attach to VM networks |
| H30 | table `inet ever_gw`; the association rules of decision 20; port 7444 on relays |
| H40, H41 | the director adds decision 46's headers and removes client copies; relay-side `rules` and `access` stages |
| H44, H45 | binding kind `private-service`; `EgressPolicy.networks[]`; proxy sockets carry the workload's mark; SOCKS upstream for `extnet-overlay` |
