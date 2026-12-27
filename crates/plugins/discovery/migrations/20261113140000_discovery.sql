-- Discovery and adoption in place (spec 080 / H59, plan §2). What scans of a workspace's places
-- found, how that changed from scan to scan, and which found things the workspace adopted. Every
-- row holds facts about configuration and names, never a secret value (the inventory is redacted
-- where it is made, and the plugin stores nothing else).

-- One scan of one place. `running` while the source is being asked (claimed in a short
-- transaction of its own, so no transaction is open across the scan), then `ok`, `partial` (a
-- probe failed or timed out, or the place found more than an inventory carries) or `failed` (the
-- source did not answer with a valid inventory). At most 30 are kept per place.
CREATE TABLE IF NOT EXISTS p_discovery.scans (
    id            TEXT        PRIMARY KEY,               -- scn_<ULID>
    workspace_id  TEXT        NOT NULL,
    source_kind   TEXT        NOT NULL,
    source_id     TEXT        NOT NULL,
    -- The account that asked, or `schedule`.
    requested_by  TEXT        NOT NULL,
    started_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at   TIMESTAMPTZ,
    status        TEXT        NOT NULL DEFAULT 'running'
                      CHECK (status IN ('running', 'ok', 'partial', 'failed')),
    -- Why it failed: a reason code and a sentence for a person (never a value from the place).
    error_reason  TEXT,
    error         TEXT,
    -- What each probe did (id, version, status, items, took_ms, note).
    probes        JSONB       NOT NULL DEFAULT '[]',
    items         INT         NOT NULL DEFAULT 0,
    found         INT         NOT NULL DEFAULT 0,
    changed       INT         NOT NULL DEFAULT 0,
    gone          INT         NOT NULL DEFAULT 0,
    back          INT         NOT NULL DEFAULT 0,
    -- The place's first scan: what it found is recorded and nobody is told about it.
    first_scan    BOOLEAN     NOT NULL DEFAULT false,
    truncated     BOOLEAN     NOT NULL DEFAULT false,
    -- The scanner's own clock and duration.
    scanned_at_ms BIGINT,
    took_ms       BIGINT
);
CREATE INDEX IF NOT EXISTS scans_source
    ON p_discovery.scans (workspace_id, source_kind, source_id, started_at DESC);
CREATE INDEX IF NOT EXISTS scans_workspace
    ON p_discovery.scans (workspace_id, started_at DESC);

-- The current inventory of each place: one row per item key, kept when the item goes (`gone_at`)
-- so it can come back under the same id and its history stays readable.
CREATE TABLE IF NOT EXISTS p_discovery.items (
    id            TEXT        PRIMARY KEY,               -- dsi_<ULID>
    workspace_id  TEXT        NOT NULL,
    source_kind   TEXT        NOT NULL,
    source_id     TEXT        NOT NULL,
    -- `<kind>:<native name>`: the identity at the place, the same in every scan.
    key           TEXT        NOT NULL,
    kind          TEXT        NOT NULL,
    name          TEXT        NOT NULL,
    state         TEXT        NOT NULL DEFAULT 'unknown'
                      CHECK (state IN ('running', 'stopped', 'failed', 'unknown')),
    class         TEXT,
    product       TEXT,
    version       TEXT,
    confidence    SMALLINT,
    -- Ever One's own ownership labels are on it: nothing to adopt.
    managed       BOOLEAN     NOT NULL DEFAULT false,
    attrs         JSONB       NOT NULL DEFAULT '{}',
    links         JSONB       NOT NULL DEFAULT '[]',
    notes         JSONB       NOT NULL DEFAULT '[]',
    -- Recomputed by the platform from the facts above (a sender's is never trusted).
    fingerprint   TEXT        NOT NULL,
    -- The probe that reported it last: it is aged only by scans in which that probe ran `ok`.
    probe         TEXT        NOT NULL DEFAULT '',
    first_seen    TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen     TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_scan     TEXT,
    -- Scans in a row, with its probe `ok`, that did not carry it; two make it gone.
    missed        SMALLINT    NOT NULL DEFAULT 0,
    gone_at       TIMESTAMPTZ,
    UNIQUE (workspace_id, source_kind, source_id, key)
);
CREATE INDEX IF NOT EXISTS items_source
    ON p_discovery.items (workspace_id, source_kind, source_id, gone_at);
CREATE INDEX IF NOT EXISTS items_kind
    ON p_discovery.items (workspace_id, kind);

-- What changed, item by item (`found`, `changed` with the names of the facts that changed,
-- `gone`, `back`). Kept 90 days.
CREATE TABLE IF NOT EXISTS p_discovery.item_events (
    id            BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    item_id       TEXT        NOT NULL REFERENCES p_discovery.items (id) ON DELETE CASCADE,
    scan_id       TEXT        REFERENCES p_discovery.scans (id) ON DELETE SET NULL,
    kind          TEXT        NOT NULL CHECK (kind IN ('found', 'changed', 'gone', 'back')),
    changed       TEXT[]      NOT NULL DEFAULT '{}',
    -- Recorded on the place's first scan: no one is told about it.
    first_scan    BOOLEAN     NOT NULL DEFAULT false,
    at            TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS item_events_workspace
    ON p_discovery.item_events (workspace_id, at DESC);
CREATE INDEX IF NOT EXISTS item_events_item
    ON p_discovery.item_events (item_id, at DESC);

-- Adoptions: "this found thing is ours". A record on the platform's side only: adopting changes
-- nothing at the place (effect `none`). Keyed by place and item key (through the item row, which
-- is never removed while an adoption names it), so it survives rescans, agent reinstalls and
-- recreated containers. A released adoption stays as history.
CREATE TABLE IF NOT EXISTS p_discovery.adoptions (
    id            TEXT        PRIMARY KEY,               -- adp_<ULID>
    workspace_id  TEXT        NOT NULL,
    item_id       TEXT        NOT NULL REFERENCES p_discovery.items (id),
    source_kind   TEXT        NOT NULL,
    source_id     TEXT        NOT NULL,
    item_key      TEXT        NOT NULL,
    -- The resource (spec 022 / H01) the adopted item becomes. NULL until the `adopted` resource
    -- kind is wired through the resource model's slots.
    resource      TEXT,
    name          TEXT        NOT NULL,
    -- Where the resource goes; NULL = the defaults (project "Imported", environment
    -- `production`), applied when the resource is made.
    project       TEXT,
    environment   TEXT,
    -- What the adopted item answers to at its place, as planned.
    verbs         TEXT[]      NOT NULL DEFAULT '{}',
    effect        TEXT        NOT NULL DEFAULT 'none' CHECK (effect IN ('none', 'metadata', 'restart')),
    -- Items adopted along with it (a stack's containers), by key.
    includes      TEXT[]      NOT NULL DEFAULT '{}',
    adopted_by    TEXT        NOT NULL,
    adopted_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    released_at   TIMESTAMPTZ,
    released_by   TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS adoptions_active
    ON p_discovery.adoptions (item_id) WHERE released_at IS NULL;
CREATE INDEX IF NOT EXISTS adoptions_workspace
    ON p_discovery.adoptions (workspace_id, adopted_at DESC);
