-- Spec 033 / H12 decision 11: an instance made for an untrusted head (a fork's pull
-- request, or an author without write access). Its builds and releases get no secrets, its
-- builds run only on isolated builders, and no deploy hook deploys it. Once set it stays set.
ALTER TABLE p_resources.resources
    ADD COLUMN IF NOT EXISTS untrusted BOOLEAN NOT NULL DEFAULT false;
