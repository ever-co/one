# Ever One — common tasks. `just` with no argument lists them.
set windows-shell := ["bash", "-cu"]

db_url := "postgres://one:one@localhost:55441/one"
# Local development keeps a copy of every email (sign-in links) at GET /v1/mail/captured; the mail
# plugin refuses this off loopback. The Ever One platform backends (spec 014) register in development
# so the provisioner's boot line shows them; without platform targets they are never called
# (`just api-machines` runs machines on the Hetzner double).
dev_plugins := '{"mail":{"capture":true},"provisioner-k8s":{"enabled":true},"provisioner-hetzner":{"enabled":true},"provisioner-proxmox":{"enabled":true}}'
# Machines v0 (spec 015) on the Hetzner Cloud double of `just mocks`: the caller `ever-one-ops` for
# `ever-one provision`, and `ever-ops`. The double accepts its own test token (ONE_HETZNER_TOKEN below).
machines_plugins := '{"mail":{"capture":true},"provisioner-k8s":{"enabled":true},"provisioner-hetzner":{"enabled":true,"action_poll_ms":200},"provisioner-proxmox":{"enabled":true},"provisioner":{"callers":{"ever-one-ops":{},"ever-ops":{"required_labels":["engagement"]}},"platform_targets":[{"target_id":"hetzner-dev","backend":"hetzner","locations":["fsn1","nbg1"],"regions":["eu-central"],"residency_codes":["eu"],"cost_model":{"kind":"provider_pricing"},"config":{"api_url":"http://127.0.0.1:9551/v1","env":"dev"}}],"default_policy":{"allowed_backends":["hetzner"],"default_backend":"hetzner"},"driver":{"poll_ms":500}}}'
# Per-plugin database roles (spec 010), development only: login passwords derive from this key.
# Loopback, like the database's one/one password; never use it anywhere else.
role_key := "Y2xvYy1vbmUtZGV2LXJvbGUta2V5LWxvb3BiYWNrISE="
db_at := "localhost:55441/one"
# A fixed seal key for local development ONLY. The local stack and the e2e tests share this
# database and its job queue, and each opens the other's queued mail, so both use the e2e key
# (crates/server/src/e2e.rs). It is public: never use it anywhere but this machine.
dev_seal_keys := "e2e:AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA="

# Read only by the hosting e2e's app (against a stand-in Kubernetes API). A test value, public.
hosting_url_key := "e2e-only-hosting-url-key-not-a-secret"

default:
    @just --list

# Start the local Postgres (port 55441).
db:
    docker compose up -d postgres

# Build the web app and run the server + worker on :8970 against the local Postgres.
stack: db
    pnpm --filter @ever-one/app build
    DATABASE_URL={{db_url}} ONE_BIND=127.0.0.1:8970 ONE_PUBLIC_URL=http://localhost:8970 ONE_PLUGIN_CONFIG='{{dev_plugins}}' ONE_SEAL_KEYS='{{dev_seal_keys}}' ONE_WEB_DIR=apps/app/dist cargo run -p ever-one-server -- serve --with-worker

# Vite dev server on :5173 (proxies /v1 and /rt to :8970 — run `just api` beside it).
web:
    pnpm --filter @ever-one/app dev

# API + worker only, on :8970 (links in mail point at the Vite dev server on :5173).
api: db
    DATABASE_URL={{db_url}} ONE_BIND=127.0.0.1:8970 ONE_PUBLIC_URL=http://localhost:5173 ONE_PLUGIN_CONFIG='{{dev_plugins}}' ONE_SEAL_KEYS='{{dev_seal_keys}}' cargo run -p ever-one-server -- serve --with-worker

# The Hetzner Cloud and Proxmox VE API doubles (spec 015) on :9551 / :9552 (loopback, test values).
mocks:
    cargo run -p ever-one-provisioner-mocks

# `just api` with machines v0 on the Hetzner double (run `just mocks` beside it) and the platform
# listener on :9443 with a dev CA in .platform-dev-ca/ (callers ever-ops, ever-one-ops). Then, e.g.:
# ONE_PROVISION_URL=https://127.0.0.1:9443 ONE_PROVISION_CA=.platform-dev-ca/ca.pem
# ONE_PROVISION_CERT=.platform-dev-ca/caller-ever-one-ops.pem ONE_PROVISION_KEY=.platform-dev-ca/caller-ever-one-ops.key
# cargo run -p ever-one-server -- provision create --tenant t1 --client c1 --agent test-echo --tier senior --mint-token t1.token
api-machines: db
    cargo run -q -p ever-one-server -- platform dev-ca --callers ever-ops,ever-one-ops > /dev/null
    DATABASE_URL={{db_url}} ONE_BIND=127.0.0.1:8970 ONE_PUBLIC_URL=http://localhost:5173 ONE_PLUGIN_CONFIG='{{machines_plugins}}' ONE_SEAL_KEYS='{{dev_seal_keys}}' ONE_HETZNER_TOKEN=hcloud-mock-token ONE_PLATFORM_BIND=127.0.0.1:9443 ONE_PLATFORM_TLS_CERT=.platform-dev-ca/server.pem ONE_PLATFORM_TLS_KEY=.platform-dev-ca/server.key ONE_PLATFORM_CLIENT_CA=.platform-dev-ca/ca.pem ONE_PLATFORM_ENV=dev cargo run -p ever-one-server -- serve --with-worker

# Per-plugin database roles in the local database (spec 010): bootstrap as `one` (the compose
# superuser, which also stays the legacy owner, so `just api` keeps working unchanged), then
# migrate as the migrator. Re-runnable.
db-roles: db
    DATABASE_URL={{db_url}} ONE_DB_ADMIN_URL={{db_url}} ONE_DB_ROLE_KEY={{role_key}} cargo run -p ever-one-server -- db-roles bootstrap
    DATABASE_URL=postgres://one_login_core@{{db_at}} ONE_DB_ROLES=isolated ONE_DB_ROLE_KEY={{role_key}} ONE_DB_MIGRATE_URL=postgres://one_migrator@{{db_at}} cargo run -p ever-one-server -- migrate

# `just api` with every plugin on its own database login (`ONE_DB_ROLES=isolated`; run
# `just db-roles` once first). It migrates at boot as the migrator.
api-isolated: db
    DATABASE_URL=postgres://one_login_core@{{db_at}} ONE_DB_ROLES=isolated ONE_DB_ROLE_KEY={{role_key}} ONE_DB_MIGRATE_URL=postgres://one_migrator@{{db_at}} ONE_BIND=127.0.0.1:8970 ONE_PUBLIC_URL=http://localhost:5173 ONE_PLUGIN_CONFIG='{{dev_plugins}}' cargo run -p ever-one-server -- serve --with-worker

# The server e2e suite with per-plugin database roles (`split` or `isolated`), in its own
# database `one_e2e_<mode>` beside the dev one. Each app also holds a pool per plugin domain, so
# fewer run at once.
e2e-roles mode="isolated": db
    DATABASE_URL={{db_url}} ONE_E2E_HOSTING_URL_KEY={{hosting_url_key}} ONE_E2E_DB_ROLES={{mode}} ONE_E2E_APPS_AT_ONCE=2 ONE_DB_PLUGIN_MAX_CONNECTIONS=1 cargo test -p ever-one-server --bin ever-one e2e

# Apply migrations.
migrate: db
    DATABASE_URL={{db_url}} cargo run -p ever-one-server -- migrate

fmt:
    cargo fmt --all
    pnpm exec biome format --write .

lint:
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy -p ever-one-server --all-targets --features live -- -D warnings
    node tools/check-crate-tiers.mjs
    pnpm exec biome check .

# Licence, ban and source policy.
deny:
    cargo deny check licenses bans sources

# Everything CI runs: lint, Rust tests (against real Postgres), TS typecheck + tests, web build.
verify: db lint
    DATABASE_URL={{db_url}} ONE_E2E_HOSTING_URL_KEY={{hosting_url_key}} cargo test --workspace
    pnpm -r --filter "./packages/**" --filter "./apps/app" typecheck
    pnpm -r --filter "./packages/**" --filter "./apps/app" --if-present test
    pnpm --filter @ever-one/app build
