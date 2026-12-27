# Plan H06: edge, domains and TLS

Spec: [spec.md](spec.md).

## 1. Data (`domains` plugin)

```sql
ALTER TABLE p_domains.domains ADD COLUMN wildcard BOOLEAN NOT NULL DEFAULT false,
  ADD COLUMN redirect TEXT NOT NULL DEFAULT 'none' CHECK (redirect IN ('none','to-www','to-apex')),
  ADD COLUMN hsts BOOLEAN NOT NULL DEFAULT false, ADD COLUMN dns_provider_id TEXT,
  ADD COLUMN tls_mode TEXT NOT NULL DEFAULT 'acme' CHECK (tls_mode IN ('acme','custom','upstream-terminated'));
CREATE TABLE p_domains.bindings (id TEXT PRIMARY KEY, domain_id TEXT NOT NULL, host TEXT NOT NULL,
  resource_id TEXT NOT NULL, route TEXT NOT NULL, path TEXT NOT NULL DEFAULT '/', created_by TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE UNIQUE INDEX bindings_host_path ON p_domains.bindings (host, path);
CREATE TABLE p_domains.certificates (id TEXT PRIMARY KEY, domain_id TEXT, host TEXT NOT NULL, source TEXT NOT NULL
    CHECK (source IN ('node-http01','node-tlsalpn01','one-dns01','installation-wildcard','uploaded')),
  status TEXT NOT NULL, not_after TIMESTAMPTZ, issuer TEXT, last_error TEXT, chain_pem TEXT, key_sealed TEXT,
  trust_scope TEXT NOT NULL DEFAULT 'workspace',   -- 'installation' certificates go to platform nodes only (spec 10b)
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_domains.route_flags (resource_id TEXT NOT NULL, route TEXT NOT NULL, maintenance BOOLEAN NOT NULL,
  message TEXT, set_by TEXT NOT NULL, set_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (resource_id, route));
CREATE TABLE p_domains.dns_providers (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, provider TEXT NOT NULL,
  zone TEXT NOT NULL, token_sealed TEXT NOT NULL, created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_domains.managed_records (id TEXT PRIMARY KEY, dns_provider_id TEXT NOT NULL, name TEXT NOT NULL,
  type TEXT NOT NULL, value TEXT NOT NULL, provider_ref TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_domains.node_ports (target_id TEXT, port INT, protocol TEXT, resource_id TEXT, process TEXT,
  PRIMARY KEY (target_id, port, protocol));
```

(Table names follow the `domains` schema; the plan's column set is the contract.)

## 2. Edge state compilation

`edge::compile(target) → EdgeState`: every resource placed on the target × its routes × bound hosts (+ generated
hosts) → `http_routes` (with `route_flags` overlaid); exposures → `l4_routes`; per host the certificate source
(node ACME, or a stored certificate from `p_domains.certificates` sealed to the receiving node's key; installation
wildcards only when the target's trust domain is Ever's own, spec 10b; upstream-terminated). Sent with `edge.apply` on
every change of: placement, routes, bindings, route flags, certificate source or renewal, readiness (upstream sets
come from the agent's own readiness state, not from One — One sends process keys, the agent resolves addresses).

## 3. `edge-caddy`

Generates the provider's JSON config (servers per listener: :80, :443, L4 listeners via the provider's layer-4 app
when L4 routes exist — confirm its module licence is Apache-2.0 at build time; otherwise L4 is served by an
agent-native TCP/UDP forwarder, which is simple and avoids the module). Applies with `POST /load` on the admin unix
socket; upstream changes use targeted `PATCH` on the route's upstream list for graceful removal. Sign-in gates use the
provider's forward-auth handler pointed at the agent, which answers from its 60 s verdict cache or asks
`/v1/domains/forward-auth` over the link; maintenance and error pages are static responses compiled into the route;
access logs go to a unix socket the agent reads. Certificates from One are loaded into the provider's certificate
store (tmpfs-backed) through the admin API; certificates the provider obtains itself are read back after issuance and
sent to One sealed.

## 4. Programs

- `domains.verify` (a program with retries for automatic DNS: write record → wait for propagation via `dns-doh` →
  verify).
- `domains.certificate` per host: HTTP-01/TLS-ALPN-01 → request on the node (via `edge.apply`), poll the agent's
  report, store the sealed result; DNS-01 → order in One with `instant-acme` (Apache-2.0), write the TXT record
  through the `dns` contract, wait for propagation (`dns-doh`), finalise, store; back-off on failure; renewal at
  two-thirds of lifetime; installation wildcards renewed 30 days ahead.
- `edge.redeliver` (reconcile per target): every node gets the stored certificates for the hosts it serves after
  enrolment, reinstall, pool join or renewal elsewhere.
- `dns.sync` per provider: reconcile `managed_records` with the provider (create missing, delete stale managed ones,
  never touch others; a foreign record with the same name waits for a confirmed replace); also writes generated-host
  `A`/`AAAA`/`CNAME` records into the installation's zones (spec 12a).

## 5. Phases

1. Contract + fake + route model + compile + `edge-caddy` HTTP routes with HTTP-01/TLS-ALPN-01, HTTP/3, access logs;
   certificate store and re-delivery (A-H06-1 partial, 2 partial, 6, 12, 17 partial).
2. Generated domains + generated-host DNS records (IPv4/IPv6) + bindings + conflicts + verified-only rule (A-H06-3, 4,
   8, 9, 15).
3. DNS providers + One-side DNS-01 + wildcards + installation wildcards + custom certificates + `deliver_to` +
   conflict handling (A-H06-2, 5, 13, 16, 17).
4. Auth (basic, platform, OIDC), redirects, headers, rate limits, IP allow-lists, maintenance flag and error pages,
   upstream-terminated mode (A-H06-1, 7, 11, 14).
5. L4 routes + node ports (SNI sharing) + firewall integration; relay tunnels (A-H06-10).
6. Console Networking tab, Domains page; docs `docs/platform/domains.md` updated (automatic DNS, wildcard, TLS).
