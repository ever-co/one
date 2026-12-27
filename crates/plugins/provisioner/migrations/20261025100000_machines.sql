-- Spec 015: machines v0. Every row is caller-scoped; no row holds a customer name or the
-- enrollment token (PS §2A.3: the token is write-only and never stored).

CREATE TABLE p_provisioner.machines (
  machine_id text PRIMARY KEY,
  caller text NOT NULL,
  tenant_id text NOT NULL,
  client_id text,
  instance_id text NOT NULL,
  labels jsonb NOT NULL DEFAULT '{}',
  managed boolean NOT NULL,
  mode text NOT NULL,
  target_id text NOT NULL,
  backend text NOT NULL,
  isolation text NOT NULL,
  size_class text NOT NULL,
  vcpu integer NOT NULL,
  disk_gb integer NOT NULL,
  image_channel text NOT NULL DEFAULT 'stable',
  image_version text,
  provider_server_id text,
  location text,
  size_name text,
  ipv4 text,
  state text NOT NULL,
  group_id text,
  batch_id text,
  identity_issued boolean NOT NULL DEFAULT false,
  est_cost_eur_hour numeric(12, 6),
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now(),
  last_running_at timestamptz,
  -- Set the first time the machine runs: from then on it may hold a client workspace (spec 015 decision 20).
  reached_running_at timestamptz,
  FOREIGN KEY (caller, tenant_id) REFERENCES p_provisioner.tenants (caller, tenant_id)
);
CREATE INDEX machines_tenant ON p_provisioner.machines (caller, tenant_id, state);
CREATE INDEX machines_instance ON p_provisioner.machines (caller, instance_id);
CREATE INDEX machines_group ON p_provisioner.machines (caller, group_id);
CREATE INDEX machines_target ON p_provisioner.machines (target_id, state);

-- One row per Provisioner API request that starts work (PS §2A.2, §7.2): `pjob_…`.
CREATE TABLE p_provisioner.machine_jobs (
  pjob_id text PRIMARY KEY,
  caller text NOT NULL,
  tenant_id text NOT NULL,
  kind text NOT NULL,
  machine_id text,
  state text NOT NULL,
  steps jsonb NOT NULL DEFAULT '[]',
  last_error text,
  lease_until timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX machine_jobs_running ON p_provisioner.machine_jobs (state, lease_until);
CREATE INDEX machine_jobs_machine ON p_provisioner.machine_jobs (machine_id, state);

-- PS §3.3: one row per backend step, written before the call and updated after.
CREATE TABLE p_provisioner.provider_ops (
  idem_key text PRIMARY KEY,
  pjob_id text NOT NULL,
  step text NOT NULL,
  backend text NOT NULL,
  target_id text NOT NULL,
  request_hash text NOT NULL,
  provider_op_id text,
  resource_id text,
  status text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);

-- PS §2A.4: the events, by cursor (`GET /v1/events?after=`).
CREATE TABLE p_provisioner.machine_events (
  seq bigserial PRIMARY KEY,
  id text NOT NULL UNIQUE,
  caller text NOT NULL,
  kind text NOT NULL,
  at timestamptz NOT NULL DEFAULT now(),
  machine_id text,
  instance_id text,
  tenant_id text NOT NULL,
  client_id text,
  target_id text,
  pjob_id text,
  batch_id text,
  labels jsonb NOT NULL DEFAULT '{}',
  data jsonb NOT NULL DEFAULT '{}',
  -- The writing transaction: a reader returns only events below its snapshot's xmin, so none can
  -- commit behind a cursor (the outbox's rule, ever_one_db::outbox::read_after).
  xid xid8 NOT NULL DEFAULT pg_current_xact_id()
);
CREATE INDEX machine_events_caller ON p_provisioner.machine_events (caller, xid, seq);
CREATE INDEX machine_events_machine ON p_provisioner.machine_events (machine_id, seq);

-- PS §7.10: a group's fan-out.
CREATE TABLE p_provisioner.batches (
  batch_id text PRIMARY KEY,
  caller text NOT NULL,
  group_id text NOT NULL,
  mode text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);

-- PS §7.8 D6: every destroy, with what it rested on.
CREATE TABLE p_provisioner.machine_destroy_audit (
  audit_id text PRIMARY KEY,
  caller text NOT NULL,
  caller_subject text,
  tenant_id text NOT NULL,
  instance_id text NOT NULL,
  machine_ids text[] NOT NULL,
  target_id text NOT NULL,
  reason text NOT NULL,
  mode text NOT NULL,
  export_id text,
  verified_sha256_ciphertext text,
  retention_until timestamptz,
  approval_refs text[] NOT NULL,
  provider_confirmed_absent boolean NOT NULL,
  destroyed_at timestamptz NOT NULL DEFAULT now()
);

-- Spec 015 decision 23: layers the installation's static policy file owns.
CREATE TABLE p_provisioner.config_managed (
  caller text NOT NULL,
  tenant_id text NOT NULL,
  scope text NOT NULL,
  PRIMARY KEY (caller, tenant_id, scope)
);
