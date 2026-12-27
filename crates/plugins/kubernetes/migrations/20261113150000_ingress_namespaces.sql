-- The namespaces a cluster's route controller runs in (spec 028 / H07 decision 12): a managed
-- namespace's default-deny NetworkPolicy admits traffic from them, so routes (and cert-manager's
-- HTTP-01 challenges) reach the pods. Empty: the named Gateway's namespace when routes attach to
-- a Gateway, else none.
ALTER TABLE p_kubernetes.clusters
    ADD COLUMN IF NOT EXISTS ingress_namespaces JSONB NOT NULL DEFAULT '[]';
