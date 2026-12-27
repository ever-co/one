-- Device codes approved but not yet exchanged for a key are denied once, on upgrade. Before the
-- Facebook implied-email fix (security walkthrough S3), a session Facebook opened could approve a
-- code from someone else's CLI; the core migration ends those sessions and revokes the keys, and
-- this ends approvals still waiting to become a key. A code lives 15 minutes, so the cost is that
-- anyone in the middle of `0 login` runs it again.
UPDATE p_cli.device_codes SET status = 'denied' WHERE status = 'approved';
