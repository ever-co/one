//! The `s3` provider's presets (decision 5): what fills a destination's endpoint pattern and
//! addressing for the S3-compatible stores One supports by name, and the neutral fallbacks that
//! take any S3-compatible endpoint. `{region}`, `{account}` and `{host}` in an endpoint are filled
//! in on the form; an empty endpoint is typed in whole.

use ever_one_backup_api::Preset;

fn preset(id: &str, label: &str, endpoint: &str, path_style: bool, region: Option<&str>) -> Preset {
    Preset {
        id: id.to_owned(),
        label: label.to_owned(),
        endpoint: endpoint.to_owned(),
        path_style,
        region: region.map(str::to_owned),
    }
}

/// Every preset, in the order a form offers them.
#[must_use]
pub fn presets() -> Vec<Preset> {
    vec![
        // Hosted stores.
        preset(
            "aws-s3",
            "Amazon S3",
            "https://s3.{region}.amazonaws.com",
            false,
            None,
        ),
        preset(
            "r2",
            "Cloudflare R2",
            "https://{account}.r2.cloudflarestorage.com",
            true,
            Some("auto"),
        ),
        preset(
            "b2",
            "Backblaze B2",
            "https://s3.{region}.backblazeb2.com",
            false,
            None,
        ),
        preset(
            "hetzner",
            "Hetzner Object Storage",
            "https://{region}.your-objectstorage.com",
            false,
            None,
        ),
        preset(
            "wasabi",
            "Wasabi",
            "https://s3.{region}.wasabisys.com",
            false,
            None,
        ),
        preset(
            "digitalocean-spaces",
            "DigitalOcean Spaces",
            "https://{region}.digitaloceanspaces.com",
            false,
            None,
        ),
        preset(
            "scaleway",
            "Scaleway Object Storage",
            "https://s3.{region}.scw.cloud",
            false,
            None,
        ),
        preset(
            "ovhcloud",
            "OVHcloud Object Storage",
            "https://s3.{region}.io.cloud.ovh.net",
            false,
            None,
        ),
        // Self-hosted stores.
        preset("minio", "MinIO", "https://{host}", true, None),
        preset("garage", "Garage", "https://{host}", true, None),
        preset(
            "ceph-rgw",
            "Ceph Object Gateway",
            "https://{host}",
            true,
            None,
        ),
        preset("seaweedfs", "SeaweedFS", "https://{host}", true, None),
        // Any S3-compatible endpoint.
        preset(
            "s3-virtual-host",
            "Any S3 endpoint (virtual-hosted)",
            "https://{host}",
            false,
            None,
        ),
        preset(
            "s3-path-style",
            "Any S3 endpoint (path-style)",
            "https://{host}",
            true,
            None,
        ),
        preset("custom", "Custom endpoint", "", true, None),
    ]
}
