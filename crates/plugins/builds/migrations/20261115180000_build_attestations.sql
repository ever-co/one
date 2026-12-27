-- What the `attest` step writes (spec 032 decisions 31, 32): where the signature of the build's
-- image is (`<host>/<repository>@<digest>` of the signature artifact) and the image's SBOM in brief
-- (`{format, packages, licences}`, for H30's scanning). A reuse copies both.
ALTER TABLE p_builds.builds ADD COLUMN IF NOT EXISTS signature_ref TEXT;
ALTER TABLE p_builds.builds ADD COLUMN IF NOT EXISTS sbom_summary JSONB;
