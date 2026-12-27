-- SSH bootstrap (spec 025 / H04 decisions 4–7): how One reaches a server over SSH, its pinned
-- host key, the key in two slots (rotation), and the last validation report.
--
-- `ssh`                 {host, port, user, jump, host_key}: no secret.
-- `ssh_key_sealed`      the private key, sealed (a `sealed_columns` entry, aad compute:ssh:{id}).
-- `ssh_key_public`      its public line, shown to the person to add to `authorized_keys`.
-- `ssh_key_generated`   Ever generated it (removed after enrolment unless kept, decision 5a).
-- `ssh_key_next_*`      the second slot during a rotation: the old key stays until the new one logs in.
-- `ssh_report`          the last validation report (decision 3; scenario 4).
ALTER TABLE p_compute.servers
    ADD COLUMN ssh                  JSONB,
    ADD COLUMN ssh_key_sealed       TEXT,
    ADD COLUMN ssh_key_public       TEXT,
    ADD COLUMN ssh_key_generated    BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN ssh_key_next_sealed  TEXT,
    ADD COLUMN ssh_key_next_public  TEXT,
    ADD COLUMN ssh_report           JSONB;
