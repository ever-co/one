-- Test credit only. The workspace journal is locked before any reservation.
-- A restart keeps its resource ID but has a new operation and quote.
CREATE TABLE p_compute.rental_reservations (
    workspace_id TEXT NOT NULL REFERENCES p_compute.rental_simulations (workspace_id),
    operation_id TEXT NOT NULL,
    quote_id TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    rate_version TEXT NOT NULL,
    maximum_nano_usd BIGINT NOT NULL CHECK (maximum_nano_usd BETWEEN 1 AND 100000000000),
    rate_nano_usd BIGINT NOT NULL CHECK (rate_nano_usd BETWEEN 1 AND 100000000000),
    duration_seconds BIGINT NOT NULL CHECK (duration_seconds BETWEEN 1 AND 2678400),
    phase TEXT NOT NULL,
    billed_seconds BIGINT,
    -- An open reservation includes the accrued portion. Never add it again.
    committed_nano_usd BIGINT GENERATED ALWAYS AS (
        CASE phase
            WHEN 'reserved' THEN maximum_nano_usd
            WHEN 'delivered' THEN duration_seconds * rate_nano_usd
            ELSE billed_seconds * rate_nano_usd
        END
    ) STORED NOT NULL,
    PRIMARY KEY (workspace_id, operation_id),
    UNIQUE (workspace_id, quote_id),
    CHECK (rate_nano_usd * duration_seconds <= maximum_nano_usd),
    CHECK (
        (phase IN ('reserved', 'delivered') AND billed_seconds IS NULL)
        OR (phase = 'settled' AND billed_seconds IS NOT NULL AND billed_seconds BETWEEN 0 AND duration_seconds)
        OR (phase IN ('cancelled', 'failed') AND billed_seconds IS NOT NULL AND billed_seconds = 0)
    )
);
