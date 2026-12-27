# Plan H47: connectivity

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_connectivity
CREATE TABLE p_connectivity.gateways (                    -- gwy_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, name TEXT NOT NULL, target_id TEXT NOT NULL,
  roles TEXT[] NOT NULL DEFAULT '{egress,networks}',
  address_mode TEXT NOT NULL DEFAULT 'node' CHECK (address_mode IN ('node','floating','declared')),
  on_failure TEXT NOT NULL DEFAULT 'block' CHECK (on_failure IN ('block','direct')),
  dedicated BOOLEAN NOT NULL DEFAULT false, platform BOOLEAN NOT NULL DEFAULT false, generation BIGINT NOT NULL DEFAULT 1,
  status TEXT NOT NULL DEFAULT 'creating', last_check JSONB,      -- creating|ready|degraded|down|deleting
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ, UNIQUE (workspace_id, name)
);
CREATE TABLE p_connectivity.gateway_nodes (
  gateway_id TEXT NOT NULL REFERENCES p_connectivity.gateways(id), server_id TEXT NOT NULL, tunnel_ip INET NOT NULL,
  public_key TEXT, state TEXT NOT NULL DEFAULT 'joining', PRIMARY KEY (gateway_id, server_id)   -- joining|active|unhealthy|leaving
);
CREATE TABLE p_connectivity.egress_addresses (
  id TEXT PRIMARY KEY, gateway_id TEXT NOT NULL, server_id TEXT, address INET NOT NULL UNIQUE, provider_ref TEXT,
  state TEXT NOT NULL DEFAULT 'active', retire_at TIMESTAMPTZ, released_at TIMESTAMPTZ           -- active|retiring|released
);
CREATE TABLE p_connectivity.egress_attachments (
  scope_kind TEXT NOT NULL CHECK (scope_kind IN ('workspace','project','environment','resource')), scope_id TEXT NOT NULL,
  gateway_id TEXT NOT NULL, workspace_id TEXT NOT NULL, builds BOOLEAN NOT NULL DEFAULT false, PRIMARY KEY (scope_kind, scope_id)
);
CREATE TABLE p_connectivity.external_networks (           -- xnt_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, gateway_id TEXT,
  remote_cidrs CIDR[] NOT NULL, dns_zones JSONB NOT NULL DEFAULT '[]', translate JSONB NOT NULL DEFAULT '[]',
  snat BOOLEAN NOT NULL DEFAULT true, probe JSONB, config JSONB NOT NULL, secret_refs JSONB NOT NULL DEFAULT '{}',
  status TEXT NOT NULL DEFAULT 'pending', status_detail JSONB, generation BIGINT NOT NULL DEFAULT 1,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ, UNIQUE (workspace_id, name)
);
CREATE TABLE p_connectivity.network_attachments (network_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  access JSONB NOT NULL DEFAULT '"environment"', PRIMARY KEY (network_id, environment_id));
CREATE TABLE p_connectivity.private_endpoints (           -- pep_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, environment_id TEXT NOT NULL, name TEXT NOT NULL, resource_id TEXT NOT NULL,
  process TEXT NOT NULL, port INT NOT NULL, protocol TEXT NOT NULL, UNIQUE (environment_id, name)
);
CREATE TABLE p_connectivity.endpoint_grants (
  endpoint_id TEXT NOT NULL, grantee_kind TEXT NOT NULL, grantee_id TEXT NOT NULL, listen_ip INET, listen_port INT,
  state TEXT NOT NULL DEFAULT 'offered', accepted_by TEXT, PRIMARY KEY (endpoint_id, grantee_kind, grantee_id)  -- offered|accepted|revoked
);
CREATE TABLE p_connectivity.private_services (            -- pvs_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, name TEXT NOT NULL, site_server_id TEXT NOT NULL, target_host TEXT NOT NULL,
  target_port INT NOT NULL, protocol TEXT NOT NULL, allow JSONB NOT NULL, max_connections INT NOT NULL DEFAULT 64,
  status TEXT NOT NULL DEFAULT 'unknown', last_test JSONB, UNIQUE (workspace_id, name)
);
CREATE TABLE p_connectivity.relays (server_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, platform BOOLEAN NOT NULL DEFAULT false,
  tls_default TEXT NOT NULL DEFAULT 'passthrough', state TEXT NOT NULL DEFAULT 'healthy', addresses INET[] NOT NULL);
CREATE TABLE p_connectivity.ingress_tunnels (             -- itn_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, target_id TEXT NOT NULL UNIQUE, relays TEXT[] NOT NULL, tls TEXT NOT NULL,
  rate_mbit INT NOT NULL, max_connections INT NOT NULL DEFAULT 2000, rules JSONB NOT NULL DEFAULT '{}', status TEXT NOT NULL
);

-- p_hostnames
CREATE TABLE p_hostnames.zones (                          -- hzn_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, environment_id TEXT NOT NULL, resource_id TEXT NOT NULL, route TEXT NOT NULL,
  slug TEXT NOT NULL UNIQUE, issue TEXT NOT NULL DEFAULT 'on_demand', issuer TEXT NOT NULL,
  validation TEXT[] NOT NULL DEFAULT '{cname,txt,http}', fallback_origin JSONB, generation BIGINT NOT NULL DEFAULT 1,
  suspended BOOLEAN NOT NULL DEFAULT false, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_hostnames.hostnames (                      -- chn_…
  id TEXT PRIMARY KEY, zone_id TEXT NOT NULL REFERENCES p_hostnames.zones(id), workspace_id TEXT NOT NULL,
  hostname TEXT NOT NULL UNIQUE, wildcard BOOLEAN NOT NULL DEFAULT false, registered_domain TEXT NOT NULL, tenant TEXT,
  metadata JSONB NOT NULL DEFAULT '{}', origin JSONB, redirect_to TEXT,
  status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','validated','active','failed','suspended')),
  validation JSONB NOT NULL, next_check_at TIMESTAMPTZ, cert_status TEXT NOT NULL DEFAULT 'none', cert_not_after TIMESTAMPTZ,
  cert_error JSONB, attempts INT NOT NULL DEFAULT 0, next_attempt_at TIMESTAMPTZ, last_seen_at TIMESTAMPTZ,
  seq BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX hostnames_zone_seq ON p_hostnames.hostnames (zone_id, seq);            -- deltas and cursor paging
CREATE INDEX hostnames_tenant ON p_hostnames.hostnames (zone_id, tenant) WHERE tenant IS NOT NULL;
CREATE INDEX hostnames_due ON p_hostnames.hostnames (next_check_at) WHERE status = 'pending';
CREATE INDEX hostnames_renew ON p_hostnames.hostnames (cert_not_after) WHERE cert_status = 'issued';
CREATE TABLE p_hostnames.tombstones (zone_id TEXT, seq BIGINT, hostname TEXT NOT NULL, PRIMARY KEY (zone_id, seq));  -- 7 days
CREATE TABLE p_hostnames.ca_accounts (id TEXT PRIMARY KEY, issuer TEXT NOT NULL, directory_url TEXT NOT NULL, account_ref TEXT
  NOT NULL, budgets JSONB NOT NULL, priority INT NOT NULL DEFAULT 0, failures INT NOT NULL DEFAULT 0, paused_until TIMESTAMPTZ);
CREATE TABLE p_hostnames.ledger (account_id TEXT NOT NULL, bucket TEXT NOT NULL, key TEXT NOT NULL,
  window_start TIMESTAMPTZ NOT NULL, count INT NOT NULL, PRIMARY KEY (account_id, bucket, key, window_start));
CREATE TABLE p_hostnames.orders (                         -- iso_…; kept 90 days
  id TEXT PRIMARY KEY, hostname_id TEXT NOT NULL, account_id TEXT NOT NULL, reason TEXT NOT NULL, method TEXT NOT NULL,
  state TEXT NOT NULL, problem JSONB, started_at TIMESTAMPTZ NOT NULL DEFAULT now(), ended_at TIMESTAMPTZ   -- reason first|renew|eager
);
CREATE TABLE p_hostnames.operations (id TEXT PRIMARY KEY, zone_id TEXT NOT NULL, kind TEXT NOT NULL, total INT NOT NULL,
  done INT NOT NULL DEFAULT 0, results_key TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
```

Certificates stay in H06's store (`Certificates`, class `hostname`); uniqueness is also checked against H06's hosts in
the same transaction. Tunnel addresses: a /28 per gateway inside `100.96.0.0/16` (`ONE_GATEWAY_RANGE`), checked like H26's.

## 2. Contracts

- **`extnet`** (T1): `ExternalNetworkProvider { kind(), validate(&Spec) -> Vec<Problem>, plan(&Spec, &GatewayFacts) ->
  Plan, apply(cx, &Plan), status(cx, id) -> LinkStatus { state, tunnels[], bytes, since }, peer_config(id), remove(cx,
  id) }`; registry `ExternalNetworks`. Kit: plan is pure, apply is idempotent, remove leaves nothing, status follows
  loss. `extnet-fake`: scripted handshakes, loss, overlap.
- **`issuer`** (T1): `HostnameIssuer { order(cx, OrderRequest { names[], method, account }, &dyn ChallengeSink) ->
  IssuedCertificate, renew, revoke, directory() }`; `ChallengeSink::present(Challenge { host, kind: Http01 | TlsAlpn01
  | Dns01, … })`, `clear`. `issuer-fake`: scripted delays, problems and `Retry-After`; counts orders.
- **`edge`** (additive): `CertificateSource { ask(host) -> Known | Unknown | Wait, get(host, alpn) ->
  Option<CertifiedKey> }`, `EdgeState.private_listener`, `Route.visibility`, `Tunnel { relays[], tls }`, `RelayTable`;
  capabilities `on_demand_tls`, `alpn_challenge` (absent → the feature is refused at plan, older providers compile).
- **Slots filled:** `EgressAddresses::for_scope`, `PrivateServices::resolve(name, caller) -> ForwardTarget` (called by
  H44's `BindingResolver`), `HostnameDirectory::lookup(host)` and `hosts_of(tenant)` (H20, H51), `EdgeParts` (header
  injection, relay stages). **Used:** `WorkloadTargets`, `TargetDirectory`, `Certificates`, `DnsProviders`,
  `EgressPolicies`, `Quotas`, `ProtectionPolicies` (H41), `GeoReaders`.
- **`node-proto`** (advertised in `hello`; absent on older agents): `gateway.apply { generation, role, peers[],
  marks[], snat[], listeners[] }`, `extnet.apply`, `forward.apply { listeners[] }`, `forward.open { session, target }`,
  `relay.apply { tunnels[], rules }`, `tunnel.apply { relays[], hosts[] }`, `hostnames.apply`, `hostnames.challenge`,
  `hostnames.cert_invalidate`; requests `hostnames.ask`, `hostnames.cert_get`; frames `gateway.status`, `extnet.status`.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `connectivity.gateway_reconcile` | reconcile per gateway | tunnel addresses → `gateway.apply` to gateway and member nodes → handshakes → address check → `ready` |
| `connectivity.gateway_replace` | program | join new node → move the floating address (H27) → repin members → drain and remove the old node |
| `connectivity.egress_check` | schedule daily and after changes | probe from a workload namespace per member node → compare → event on mismatch |
| `connectivity.network_reconcile` | reconcile per network | `plan` (overlap refusal) → `apply` on the gateway → `extnet.apply` on member nodes → firewall association → probe |
| `connectivity.grant` | program per grant | allocate listener → apply → wait `accept` → live; revoke cuts |
| `connectivity.tunnel_reconcile` | reconcile per ingress tunnel | `relay.apply` and `tunnel.apply` → DNS records (H06) → probe |
| `hostnames.validate` | schedule every minute, 500 names by `next_check_at` | resolve (CNAME chain, TXT, HTTP) → status → `issue` when `eager` |
| `hostnames.issue` | program keyed by hostname (`Join`); hourly `hostnames.renew` queues names at two thirds of lifetime | budget wait → CAA → `order` with the fan-out sink → store → `cert_invalidate` |
| `hostnames.bulk` | program per operation | chunks of 100, one transaction each → results object |
| `hostnames.publish` | coalescer per zone (1 s) | deltas by `seq` to edge nodes; a snapshot every 10,000 changes |

## 4. Agent, edge and CLI

- **`gateway`**: `cgw-<id8>` over netlink; a policy routing table per gateway; marks set on workload namespaces by
  H05/H58 hooks and on H45 proxy sockets (`SO_MARK`); gateway side `inet ever_gw` (source translation, per-workload
  connection limits, endpoint listeners). Probe and repin run locally, without One.
- **`extnet`**: routes and nftables sets per attached environment; resolver forward zones with answer rewriting.
  `extnet-wireguard` uses interface `cxn-<id8>`; `extnet-overlay` runs the sidecar and reads its interface.
- **`forward`**: local listeners per bound service; relay sessions with `yamux`; remote side: file check, dial, splice.
- **`relay`**, **`tunnel`**: server-name router on 443, host router on 80, tunnel acceptor on 7444; token-bucket rate
  and connection cap per tunnel; address and country rules before the tunnel; `tls: relay` hands the request to the
  relay's own edge and director.
- **`hostnames`**: the table (hash map), the certificate cache (memory LRU and sealed disk cache), the HTTP-01 and
  `acme-tls/1` responders, the `CertificateSource` socket; `edge-caddy` points its on-demand hooks at that socket.
  The CLI's `net up` is a SOCKS5 server multiplexing streams on H18's channel.

## 5. Frontend (`packages/plugins/connectivity`, `packages/plugins/hostnames`)

Connectivity page with five tabs (live on `connectivity:<workspace>`): gateway wizard, network form with the peer
configuration and the overlap warning from `plan`, grant accept dialog, environment Network card. Hostnames tab:
virtualised table (kit `DataTable`) with server-side filters, add and bulk-import dialogs, DNS instructions, budget bar.

## 6. Tests

Unit: scope precedence, overlap and translation maths, budget windows, queue order, back-off, name normalisation and
public-suffix checks, header rendering. Integration on real Postgres with `extnet-fake`, `issuer-fake`, `dns-fake`,
`edge-fake`: every scenario of spec §2, crash injection in each program, grants, quotas. Conformance:
`extnet-conformance` on `extnet-wireguard` (two `node-sandbox` networks) and the fake; `edge` conformance gains
certificate-source and private-listener scenarios on `edge-caddy` and `edge-fake`. E2E on `node-sandbox`: egress
through one and two gateways with node loss; a private service with inbound blocked; relay pass-through with the
planted-key scan; `ever-one net up`. **Load:** `ever-one loadtest hostnames` (5,000 names, 50 first handshakes per
second, `issuer-acme` against the local ACME test server with test budgets; the 100,000-name table) and forwarder
throughput. Live tier (skipped without credentials): one floating address, one staging-directory issuance.

## 7. Phases

- **A:** private services and the binding; hostname zones, API, validation, on-demand issuance,
  budgets, distribution, headers (A-H47-9, 10, 14–20).
- **B:** gateways and static egress on nodes and pools; `extnet-wireguard` with DNS and translation; private endpoints
  and private routes; relay nodes and ingress tunnels; developer access (A-H47-2–8, 11–13).
- **C:** `extnet-overlay` presets, `extnet-ipsec`, `extnet-peering` (AWS), Kubernetes mappings, the direct forward path.
