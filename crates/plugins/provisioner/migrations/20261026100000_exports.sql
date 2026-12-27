-- Spec 019: exports, hand-overs, legal holds and wipes. No row holds key material, plaintext
-- or a customer name: a recipient is a public key, the archive identity lives only in OpenBao.

-- When the machine's last running period began (decision 9): an export opened at or after it covers
-- what the machine wrote. Running machines start their period now.
ALTER TABLE p_provisioner.machines ADD COLUMN running_since timestamptz;
UPDATE p_provisioner.machines SET running_since = now() WHERE state = 'running';

-- PS §7.6: one row per export, with Ever One's own verification figures.
CREATE TABLE p_provisioner.exports (
  export_id text PRIMARY KEY,
  caller text NOT NULL,
  tenant_id text NOT NULL,
  client_id text,
  instance_id text NOT NULL,
  machine_id text NOT NULL,
  reason text NOT NULL,
  -- pending | verifying | verified | failed | wiped
  state text NOT NULL,
  retention_days integer NOT NULL,
  retention_until timestamptz NOT NULL,
  store text NOT NULL,
  object_key text NOT NULL,
  upload_id text,
  part_size bigint NOT NULL,
  part_count integer NOT NULL,
  -- The instance's age public recipient the export was opened for.
  recipient text NOT NULL,
  manifest jsonb,
  verification jsonb,
  failed_check text,
  failed_detail text,
  -- The verifier's lease (one verification at a time; recovery takes over an expired one).
  lease_until timestamptz,
  attempts integer NOT NULL DEFAULT 0,
  created_at timestamptz NOT NULL DEFAULT now(),
  completed_at timestamptz,
  verified_at timestamptz,
  wiped_at timestamptz,
  FOREIGN KEY (caller, tenant_id) REFERENCES p_provisioner.tenants (caller, tenant_id)
);
CREATE INDEX exports_instance ON p_provisioner.exports (caller, instance_id, created_at DESC);
CREATE INDEX exports_state ON p_provisioner.exports (state, lease_until);

-- PS §7.8 D3: re-encrypted copies (customer, caller_held, restore).
CREATE TABLE p_provisioner.export_handovers (
  handover_id text PRIMARY KEY,
  export_id text NOT NULL REFERENCES p_provisioner.exports (export_id),
  caller text NOT NULL,
  recipient_kind text NOT NULL,
  -- A public key, kept for the re-encryption job; the audit names its fingerprint.
  recipient text NOT NULL,
  recipient_fingerprint text NOT NULL,
  object_key text NOT NULL,
  -- pending | ready | failed
  state text NOT NULL,
  failed_detail text,
  expires_at timestamptz NOT NULL,
  lease_until timestamptz,
  subject text,
  created_at timestamptz NOT NULL DEFAULT now(),
  ready_at timestamptz
);
CREATE INDEX export_handovers_export ON p_provisioner.export_handovers (export_id);
CREATE INDEX export_handovers_state ON p_provisioner.export_handovers (state, lease_until);

-- PS §2A.3: a legal hold per caller's instance; while set, nothing is wiped.
CREATE TABLE p_provisioner.instance_holds (
  caller text NOT NULL,
  instance_id text NOT NULL,
  legal_hold boolean NOT NULL,
  reason text NOT NULL,
  case_ref text,
  set_by text NOT NULL,
  set_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (caller, instance_id)
);

-- PS §8.5: every wipe and its signed report.
CREATE TABLE p_provisioner.wipe_reports (
  wipe_id text PRIMARY KEY,
  caller text NOT NULL,
  tenant_id text NOT NULL,
  instance_id text NOT NULL,
  -- caller | retention
  initiated_by text NOT NULL,
  subject text,
  approval_refs text[] NOT NULL DEFAULT '{}',
  -- running | passed | failed
  state text NOT NULL,
  report jsonb,
  lease_until timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  finished_at timestamptz
);
CREATE INDEX wipe_reports_instance ON p_provisioner.wipe_reports (caller, instance_id, created_at DESC);
CREATE INDEX wipe_reports_state ON p_provisioner.wipe_reports (state, lease_until);
