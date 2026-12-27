-- A site being removed (its project or team deleted) is marked before its Kubernetes objects go.
-- An apply that sees the mark, or no row, writes nothing (or takes back what it just wrote), so no
-- objects outlive their row however the two interleave.
ALTER TABLE p_hosting.sites ADD COLUMN IF NOT EXISTS removing_at TIMESTAMPTZ;
