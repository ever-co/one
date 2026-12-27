-- The network a device code was asked for from: an IPv4 /24 or an IPv6 /48, never the address.
-- Codes waiting are limited per network as well as per address, so whoever holds many addresses
-- can tie up only their own networks' share (security review of S2).
ALTER TABLE p_cli.device_codes ADD COLUMN IF NOT EXISTS network TEXT;
CREATE INDEX IF NOT EXISTS device_codes_waiting_by_network ON p_cli.device_codes (network, expires_at)
    WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS device_codes_waiting ON p_cli.device_codes (expires_at)
    WHERE status = 'pending';
