# Plan 018

Spec: [spec.md](spec.md).

## Phases

The provisioner v1 is one phase:

- migration `20261025300000_provisioner_v1.sql`; configuration;
- `identity` (CSR signing with the Instance CA, the checks, `:issue-identity`, `:renew-identity`,
  `:rotate-identity`, `:revoke`), the `Bao` and `Tailnet` seams with `memory` fakes and HTTP clients tested
  against doubles, the ready watcher and batch readiness events;
- `:hibernate` and `:resume` jobs (volume kept and re-attached; a new machine on the sticky target);
- recovery adopting a created server; the reconciler (orphans, missing, off, drift, ready fallback, hibernate
  after 72 h) with its runs and findings, `ever-one provision reconcile`;
- cost accrual, the cost report, the signed cost statement, the `InferenceCosts` slot and the gateway's reader;
- conformance: the split of `machine_create_run_destroy`; the real service's skip list;
- e2e: the lifecycle through the API on the Hetzner and Proxmox doubles, the chaos run, hibernate after 72 h,
  costs.

## Test strategy

- Unit: the CSR signing and its refusals, the binding checks, the OpenBao and Tailscale clients against axum doubles,
  the reconcile classification, the cost arithmetic and canonical signing.
- `crates/server/src/e2e/platform.rs` (real Postgres, the mTLS listener, the Hetzner and Proxmox doubles): the
  conformance suite and the new lifecycle, chaos, timer and cost tests; a fixture export gate stands in for spec 019's
  gate where the test needs a verified export, and the default gate's refusal is asserted first.
