-- Spec 044 / H23 decision 22: the request a change came with (`req_…`, the id the server
-- answered as `x-request-id`) and the caller's network (an IPv4 /24 or IPv6 /48, never the
-- address), so an entry leads to its request's logs and shows where a change came from.
-- Expand-only; older rows, and changes no request made (jobs, programs), keep NULL.
ALTER TABLE one_audit ADD COLUMN IF NOT EXISTS request_id TEXT;
ALTER TABLE one_audit ADD COLUMN IF NOT EXISTS client_net TEXT;
