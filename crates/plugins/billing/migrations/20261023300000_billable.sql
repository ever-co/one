-- Whether a usage row is billed by the provider (recorded on a live paid plan), and why a row the
-- provider refused was set aside. Only billable rows are reported, so Hobby usage never reaches a
-- provider after an upgrade, and one refused row cannot stall everyone's reporting.
ALTER TABLE p_billing.usage ADD COLUMN IF NOT EXISTS billable BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE p_billing.usage ADD COLUMN IF NOT EXISTS report_error TEXT;
DROP INDEX IF EXISTS p_billing.usage_unreported;
CREATE INDEX IF NOT EXISTS usage_to_report ON p_billing.usage (recorded_at)
    WHERE reported_at IS NULL AND billable;
