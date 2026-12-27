-- The caller a device code was asked for by: a hash of its rate key (an IPv4 address or an IPv6
-- /64), so the table lists no addresses. One caller may have only a few codes waiting, so filling a
-- network's share takes many addresses in it, and people who share a network (a carrier's NAT, a
-- cloud provider's range) are not locked out by one of them (security review of S2).
ALTER TABLE p_cli.device_codes ADD COLUMN IF NOT EXISTS requester TEXT;
