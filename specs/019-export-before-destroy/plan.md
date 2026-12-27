# Plan 019

Spec: [spec.md](spec.md).

## Phases

1. **Exports, the gate, hand-over, retention and wipe:**
   - `crates/contracts/workspace-export`: the format (tar → zstd → age), `pack` / `verify` / `reencrypt` / `unpack`,
     the manifest, unit tests with every corruption as a known-bad control;
   - `crates/provisioner-mocks`: the S3 double (multipart, presigned checks, versions, delete markers);
   - `provisioner`: `archive` (seam, `s3` client), `bao` (archive keys, shred, existence), migration
     `20261026100000_exports.sql`, `exports` (open, complete, the verification job, reads, hand-over job, the gate),
     `wipe` (legal hold, `:wipe`, the report, `exports.retention`), `running_since`; configuration;
   - `platform-api` 1.1.0 (additive fields, the OpenAPI golden), `provisioner-api` (`running_since`);
   - `platform-fake` (upload endpoint, real verification) and `platform-conformance` (`export_then_destroy`);
   - e2e on the Hetzner and Proxmox doubles: refusals, corruptions, hand-over, legal hold, the retention wipe with a
     forced clock, prod approvals, the audit row.
2. **The runtime side:** `instance-proto` 1.2.0 (`export_workspace`, `restore_workspace`, `command.result`, the
   `archive` item), `instance-agent` (`export` module and the commands), `instance-fakes`; the e2e "restore into a fresh
   instance" through the real provisioner, the fake controller and the S3 double.

## Test strategy

- Unit: the format (round trip, determinism, excludes, every corruption), SigV4 presigning against the AWS example
  vectors, the S3 double's checks, the gate's qualification rules, the wipe's approval rules, the report signature.
- `crates/server/src/e2e/platform.rs` (real Postgres, the mTLS listener, the Hetzner, Proxmox and S3 doubles, the
  memory secrets backend): the conformance suite and the A13-1…A13-7 scenarios; the retention clock is forced by
  moving `retention_until` back in the test database.
- Runtime: the commands against `instance-fakes` (controller, secrets edge) and the S3 double, on temporary export
  roots.
