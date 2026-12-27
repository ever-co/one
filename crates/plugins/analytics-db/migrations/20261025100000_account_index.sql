-- The beacon's daily per-account cap counts an account's recent events.
CREATE INDEX IF NOT EXISTS events_account_at ON p_analytics.events (account_id, at)
    WHERE account_id IS NOT NULL;
