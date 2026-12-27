-- Spec 027 / H06 decision 12a with decision 17: a node without public ingress serves
-- through One's relay, so its hosts point at the relay's name (a `CNAME`), not at addresses.
--
-- `relay`  the relay's name the hosts point at; `NULL` for a node with public addresses (`v4`,
--          `v6`), which a relayed host has none of.
ALTER TABLE p_domains.served_hosts ADD COLUMN relay TEXT;
