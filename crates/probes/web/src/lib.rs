//! `ever-one-probe-web` — discovery probes for web servers and reverse proxies (spec 080 / H59):
//! virtual hosts and their upstreams from the servers' own configuration files, and the
//! certificates they use.
//!
//! A scan answers "which domain is served by what, with which certificate" so a person can adopt
//! what already runs without changing anything.
//!
//! # Probes
//!
//! | id | reads | skips when |
//! |---|---|---|
//! | `sites.nginx` | `/etc/nginx/nginx.conf` (else `/usr/local/nginx/conf/nginx.conf`) and what it includes | neither file exists |
//! | `sites.caddy` | `/etc/caddy/Caddyfile` and what it imports | it does not exist |
//! | `sites.apache` | `/etc/apache2/sites-enabled/*`, `/etc/httpd/conf.d/*.conf` | neither directory exists |
//! | `certificates` | `/etc/letsencrypt/live/<name>/cert.pem` (else `fullchain.pem`) | `/etc/letsencrypt/live` does not exist |
//!
//! Every probe **only reads files** through [`Host`](ever_one_discovery_api::Host): it never
//! writes, never runs a program and never opens a socket. **No private key is ever read**: a file
//! named `privkey*` or `*.key` is refused before it is opened, and of a PEM file only the
//! `CERTIFICATE` blocks are decoded. Anything URL-like passes through
//! [`redact::url`](ever_one_discovery_api::redact::url), so credentials in an upstream URL never
//! leave the host.
//!
//! # Items
//!
//! ## `site` ([`kinds::SITE`](ever_one_discovery_api::kinds::SITE))
//!
//! One per nginx `server { }` (of `http { }` and `stream { }`), Caddy site block, and Apache
//! `<VirtualHost>`.
//!
//! - key `site:<server>/<first name or _>/<listen ports joined by ,>`; when two blocks of one
//!   server would share it, `#2`, `#3` … are appended in file order;
//! - name: the first name, `default` when there is none, `:<port>` for an nginx stream server;
//! - state: unknown (a refiner sets it from the proxy's own state);
//! - attrs (configuration facts only):
//!   - `proxy`: `"nginx"`, `"caddy"` or `"apache"`;
//!   - `names`: array of the names it answers to, in order, without duplicates (nginx's `_` left
//!     out);
//!   - `listen`: array of `{ "port": n, "tls": bool, "default": bool }`, with `"address"` when the
//!     listener binds one (`127.0.0.1`, `[::]`, `unix:/run/x.sock` with port 0);
//!   - `tls`: bool, any TLS listener or certificate;
//!   - `root`: the document root, when set;
//!   - `upstreams`: array of the distinct upstream addresses, `host:port` or `unix:/path`, named
//!     upstream groups (nginx `upstream`, Apache `balancer://`) resolved to their servers, nginx
//!     variables kept as written;
//!   - `locations`: array of `{ "path", "to" }` for the parts that proxy somewhere (nginx
//!     `location`, Caddy `handle`/matcher, Apache `ProxyPass`/`<Location>`/`SetHandler`);
//!   - `certificate`: the certificate file's host path, when configured;
//!   - `redirect`: the target, when the block only redirects;
//!   - `file`: the configuration file that defines the block;
//!   - `stream`: `true` for an nginx `stream` server (absent otherwise);
//!   - `tls_internal`: `true` for Caddy's `tls internal` (absent otherwise);
//!   - `truncated`: `true` when lists were cut to fit the inventory's 32 KiB per item (absent
//!     otherwise).
//! - links: `secured_by` → `certificate:<path>` for each configured certificate file.
//!
//! ## `certificate` ([`kinds::CERTIFICATE`](ever_one_discovery_api::kinds::CERTIFICATE))
//!
//! From the `certificates` probe, and from the site probes for every certificate file their
//! configuration names (see [`certificate_item`]); reports of one path are one item.
//!
//! - key `certificate:<host path of the file>`; name the first DNS name, else the subject's
//!   common name, else the file name; state unknown;
//! - attrs: `names` (DNS subject alternative names, sorted; the common name when there are
//!   none), `issuer` (issuer organisation, else issuer common name), `not_before` and `not_after`
//!   (RFC 3339 UTC, `2027-02-11T09:30:00Z`), `self_signed` (issuer equals subject), `path`,
//!   `renewal` (`"certbot"` when `/etc/letsencrypt/renewal/<name>.conf` exists), `key_type`
//!   (`rsa`, `ec`, `ed25519`, `ed448`, `dsa`), `key_bits`, `serial` (lower-case hex).
//!
//! # Bounds
//!
//! At most [`MAX_FILES`] configuration files per server, includes and imports
//! [`MAX_INCLUDE_DEPTH`] deep, [`MAX_SITES`] sites per server, [`MAX_LOCATIONS`] locations per
//! site, [`MAX_CERTIFICATES`] certificates, strings of [`MAX_TEXT`] characters; files are read up
//! to the contract's [`MAX_FILE`](ever_one_discovery_api::probe::MAX_FILE) bytes.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::sync::Arc;

use ever_one_discovery_api::ProbeSet;

mod apache;
mod caddy;
mod certificates;
mod files;
mod nginx;
mod site;

pub use apache::ApacheSites;
pub use caddy::CaddySites;
pub use certificates::{Certificates, certificate_item};
pub use nginx::NginxSites;

/// The most configuration files one server's probe reads.
pub const MAX_FILES: usize = 400;

/// How deep includes and imports nest.
pub const MAX_INCLUDE_DEPTH: usize = 10;

/// The most sites one server's probe reports.
pub const MAX_SITES: usize = 2_000;

/// The most locations one site lists.
pub const MAX_LOCATIONS: usize = 50;

/// The most certificates the `certificates` probe reports.
pub const MAX_CERTIFICATES: usize = 500;

/// The longest text an attribute carries, in characters.
pub const MAX_TEXT: usize = 500;

/// The probes of this crate, in order: `sites.nginx`, `sites.caddy`, `sites.apache`,
/// `certificates`.
#[must_use]
pub fn probes() -> ProbeSet {
    ProbeSet::new()
        .with(Arc::new(NginxSites))
        .with(Arc::new(CaddySites))
        .with(Arc::new(ApacheSites))
        .with(Arc::new(Certificates))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_probes_come_in_order() {
        assert_eq!(
            super::probes().ids(),
            vec!["sites.nginx", "sites.caddy", "sites.apache", "certificates"]
        );
    }
}
