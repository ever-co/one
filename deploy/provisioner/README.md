# Provisioner configuration (spec 015)

Examples of what an installation gives the `provisioner` plugin and its backends. Both files are
checked by `ever-one-plugin-provisioner`'s unit tests, so they stay valid.

| File | What |
|---|---|
| `targets.example.json` | `ONE_PLUGIN_CONFIG` entries: the registered callers (`ever-ops`, the operator caller `ever-one-ops`), the platform targets `hetzner-eu`, `hetzner-us` and `proxmox-1` with their backend `config`, the default policy and the static policy file, and the two backends enabled. Credentials are **referenced by variable name** (`token_env`, `token_id_env`, …), never written here. |
| `targets.example.json` → `archive` | Spec 019: the object stores for workspace exports, chosen by the target's residency (`*` = any). Buckets need versioning, a rule deleting non-current versions after 7 days and one aborting incomplete multipart uploads after a day; the access key is the provisioner's alone. The archive identities live in OpenBao (`bao.archive_mount` / `bao.archive_path`). |
| `tenant-policies.example.json` | The static per-tenant policy file (`provisioner.static_policy_file`, spec 015 decision 23): per tenant its quota, its tenant-layer target policy and client layers. Every layer named here is config-managed: the API answers `409 conflict {reason: config_managed}` to a `PUT` of it. |

## Operating machines

`ever-one provision` is the operator CLI over the Provisioner API: it creates, reads, stops, starts
and destroys machines, and the quotas, target policy, idempotency, audit and export gate apply to
it exactly as to every other caller. It authenticates as the registered caller `ever-one-ops` with
a client certificate from the platform CA (development:
`ever-one platform dev-ca --callers ever-one-ops`):

```sh
export ONE_PROVISION_URL=https://127.0.0.1:9443 ONE_PROVISION_CA=.platform-dev-ca/ca.pem \
       ONE_PROVISION_CERT=.platform-dev-ca/caller-ever-one-ops.pem \
       ONE_PROVISION_KEY=.platform-dev-ca/caller-ever-one-ops.key \
       ONE_PROVISION_SUBJECT=staff:you@ever.co
ever-one provision create --tenant provider-1 --client client-internal --agent test-echo --tier senior \
  --engagement eng-1 --residency homelab --mint-token ./enroll.token --dry-run   # where would it go?
ever-one provision create … --mint-token ./enroll.token --ledger ./provision-ledger.csv  # waits for running
ever-one provision status <machine> | list --tenant provider-1 | events | job <pjob>
ever-one provision stop <machine> [--force] | start <machine>
ever-one provision destroy <machine> --mode destroy-now --reason eval_runner --approval apr-1   # an eval machine
ONE_PLUGIN_CONFIG="$(cat targets.json)" ever-one provision verify-target hetzner-eu  # staff, in-process
```

The enrollment token is never a flag and never printed: `--token-file` reads one the controller minted,
`--mint-token` writes a new one (owner-only file) and prints only its SHA-256. Exit codes: `0` done, `2`
refused (validation, policy, quota, protection), `3` backend error, `4` timeout. An archive destroy (and
a Hetzner `:hibernate`) is refused with `423 protected {reason: export_not_verified}` unless it names a verified
export of the instance opened in the machine's last running period (spec 019: the gate is registered when
`provisioner.archive` names a store; without one every such request is refused); `destroy-now` is only for a machine that never held a workspace: `eval_runner` for an eval machine,
`provision_failed` for a failed machine that never ran. One machine per instance: a fresh token for an instance
that still has a machine is refused (`409 instance_has_machine`).

The live targets need the operator's setup (a Hetzner project and token, the Proxmox pool,
role, token and board claim, the Tailscale policy and OAuth client).
