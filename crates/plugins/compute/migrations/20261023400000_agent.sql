-- Enrolment for servers the platform creates: cloud-init carries a single-use, short-lived
-- enrolment token (cloud metadata is readable from inside the machine), exchanged for the real
-- server token on first connect. The agent's boot id lets the platform end jobs an agent restart
-- lost, and `end_sent_at` sends each end request once.
ALTER TABLE p_compute.servers ADD COLUMN IF NOT EXISTS enroll_hash TEXT;
ALTER TABLE p_compute.servers ADD COLUMN IF NOT EXISTS enroll_expires_at TIMESTAMPTZ;
ALTER TABLE p_compute.servers ADD COLUMN IF NOT EXISTS boot_id TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS servers_enroll ON p_compute.servers (enroll_hash)
    WHERE enroll_hash IS NOT NULL;
ALTER TABLE p_compute.server_jobs ADD COLUMN IF NOT EXISTS delivered_boot TEXT;
ALTER TABLE p_compute.server_jobs ADD COLUMN IF NOT EXISTS end_sent_at TIMESTAMPTZ;
