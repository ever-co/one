-- Spec 044 decision 26a: whether an account holds a confirmed second factor, kept
-- by the account plugin as factors are confirmed and removed, so a team that requires one is
-- checked without reading the plugin's tables. Service accounts never hold one and are exempt.
ALTER TABLE one_accounts ADD COLUMN IF NOT EXISTS has_second_factor BOOLEAN NOT NULL DEFAULT false;
