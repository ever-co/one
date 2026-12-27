# Plan 020

Spec: [spec.md](spec.md).

## Phases

1. **The formats:** the profile switch in `scripts/`, `oci/Dockerfile`, `qemu.pkr.hcl`, `containerdisk/Dockerfile`,
   `tests/goss-sandbox.yaml`, `validate.sh`, the workflow's new jobs and the release trigger; the OCI image built and
   its sandbox tests run locally.
2. **The catalogue:** migration, `provisioner::images` (routes, promotion, the selection gate, gc), drift in the
   reconciler, `MachineStatus.image_id` on both backends, the contract additions, the client and `ever-one provision
   images`, `platform-fake` and the conformance read; e2e on the doubles.

## Test strategy

- Unit: the promotion rules (every missing item), the gate's choice, gc's selection, the profile switch (shellcheck
  runs both).
- `crates/server/src/e2e/platform.rs` (real Postgres, the mTLS listener, the Hetzner and Proxmox doubles with their
  seeded `ever-agent-base` snapshots and templates): A2-1…A2-5 and A2-8.
- Local: `docker build` of the OCI image from the repo, then goss (sandbox) and the version probes inside it (A2-6);
  `validate.sh` (A2-7).
