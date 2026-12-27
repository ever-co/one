//! The signature table: what a program or an image is, by its name.
//!
//! Data, not code: a row names the words a thing goes by, what it is for, and how sure the name
//! makes us. Matching is by exact word after normalising (lower case, no path, no tag, no
//! trailing version), so `postgres:16-alpine`, `/usr/lib/postgresql/16/bin/postgres` and
//! `docker.io/library/postgres@sha256:…` all find the same row, and `mypostgres-tool` finds none.

use ever_one_discovery_api::inventory::class;

/// One row of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signature {
    /// The names it goes by: program names and image names, lower case.
    pub names: &'static [&'static str],
    /// What it is for ([`class`]).
    pub class: &'static str,
    /// The product, as roles name it.
    pub product: &'static str,
    /// How sure the name alone makes us, 0 to 100.
    pub confidence: u8,
    /// The port it listens on by default, when it has one.
    pub port: Option<u16>,
}

const fn row(
    names: &'static [&'static str],
    class: &'static str,
    product: &'static str,
    confidence: u8,
    port: u16,
) -> Signature {
    Signature {
        names,
        class,
        product,
        confidence,
        port: if port == 0 { None } else { Some(port) },
    }
}

/// The table. Order matters only between rows that share a name (none do; a test checks).
pub const SIGNATURES: &[Signature] = &[
    // Databases.
    row(
        &[
            "postgres",
            "postgresql",
            "postmaster",
            "pgvector",
            "postgis",
            "timescaledb",
        ],
        class::DATABASE,
        "postgres",
        95,
        5432,
    ),
    row(
        &[
            "mysqld",
            "mysql",
            "mysql-server",
            "percona",
            "percona-server",
        ],
        class::DATABASE,
        "mysql",
        95,
        3306,
    ),
    row(
        &["mariadbd", "mariadb", "mariadb-server"],
        class::DATABASE,
        "mariadb",
        95,
        3306,
    ),
    row(
        &["mongod", "mongo", "mongodb", "mongodb-community-server"],
        class::DATABASE,
        "mongodb",
        95,
        27017,
    ),
    row(
        &["clickhouse", "clickhouse-server"],
        class::DATABASE,
        "clickhouse",
        90,
        8123,
    ),
    row(
        &["cockroach", "cockroachdb"],
        class::DATABASE,
        "cockroachdb",
        90,
        26257,
    ),
    row(
        &["influxd", "influxdb"],
        class::DATABASE,
        "influxdb",
        90,
        8086,
    ),
    row(
        &["cassandra", "scylla", "scylladb"],
        class::DATABASE,
        "cassandra",
        85,
        9042,
    ),
    row(&["couchdb"], class::DATABASE, "couchdb", 90, 5984),
    row(&["neo4j"], class::DATABASE, "neo4j", 90, 7687),
    row(
        &["surreal", "surrealdb"],
        class::DATABASE,
        "surrealdb",
        85,
        8000,
    ),
    row(&["etcd"], class::DATABASE, "etcd", 85, 2379),
    // Caches and key-value stores.
    row(
        &["redis-server", "redis", "redis-stack", "redis-stack-server"],
        class::CACHE,
        "redis",
        95,
        6379,
    ),
    row(
        &["valkey-server", "valkey"],
        class::CACHE,
        "valkey",
        95,
        6379,
    ),
    row(&["keydb-server", "keydb"], class::CACHE, "keydb", 90, 6379),
    row(&["dragonfly"], class::CACHE, "dragonfly", 90, 6379),
    row(&["memcached"], class::CACHE, "memcached", 95, 11211),
    // Queues and brokers.
    row(
        &["rabbitmq-server", "rabbitmq"],
        class::QUEUE,
        "rabbitmq",
        90,
        5672,
    ),
    row(&["kafka", "cp-kafka"], class::QUEUE, "kafka", 85, 9092),
    row(&["redpanda"], class::QUEUE, "redpanda", 90, 9092),
    row(&["nats-server", "nats"], class::QUEUE, "nats", 90, 4222),
    row(
        &["mosquitto", "eclipse-mosquitto"],
        class::QUEUE,
        "mosquitto",
        90,
        1883,
    ),
    // Web servers and proxies.
    row(
        &["nginx", "openresty", "tengine"],
        class::WEB,
        "nginx",
        95,
        80,
    ),
    row(
        &["apache2", "httpd", "apache"],
        class::WEB,
        "apache",
        95,
        80,
    ),
    row(&["lighttpd"], class::WEB, "lighttpd", 90, 80),
    row(&["caddy"], class::PROXY, "caddy", 95, 443),
    row(&["traefik"], class::PROXY, "traefik", 95, 443),
    row(&["haproxy"], class::PROXY, "haproxy", 95, 443),
    row(&["envoy"], class::PROXY, "envoy", 90, 0),
    row(
        &["nginx-proxy-manager", "nginx-proxy"],
        class::PROXY,
        "nginx",
        85,
        80,
    ),
    // Mail.
    row(
        &["postfix", "exim4", "exim", "dovecot", "opendkim", "rspamd"],
        class::MAIL,
        "mail",
        85,
        25,
    ),
    // Monitoring and logs.
    row(&["prometheus"], class::MONITORING, "prometheus", 90, 9090),
    row(
        &[
            "grafana",
            "grafana-server",
            "grafana-oss",
            "grafana-enterprise",
        ],
        class::MONITORING,
        "grafana",
        90,
        3000,
    ),
    row(
        &["alertmanager"],
        class::MONITORING,
        "alertmanager",
        90,
        9093,
    ),
    row(
        &[
            "node_exporter",
            "node-exporter",
            "cadvisor",
            "blackbox_exporter",
            "blackbox-exporter",
        ],
        class::MONITORING,
        "exporter",
        85,
        0,
    ),
    row(
        &[
            "loki",
            "promtail",
            "vector",
            "fluent-bit",
            "fluentd",
            "telegraf",
            "otelcol",
            "otel-collector",
            "opentelemetry-collector",
        ],
        class::MONITORING,
        "telemetry",
        80,
        0,
    ),
    row(
        &["netdata", "uptime-kuma", "zabbix_server", "zabbix_agentd"],
        class::MONITORING,
        "monitor",
        80,
        0,
    ),
    // Storage.
    row(&["minio"], class::STORAGE, "minio", 90, 9000),
    row(
        &["weed", "seaweedfs", "garage"],
        class::STORAGE,
        "object-store",
        80,
        0,
    ),
    // Search.
    row(&["elasticsearch"], class::SEARCH, "elasticsearch", 90, 9200),
    row(&["opensearch"], class::SEARCH, "opensearch", 90, 9200),
    row(&["meilisearch"], class::SEARCH, "meilisearch", 90, 7700),
    row(
        &["typesense", "typesense-server"],
        class::SEARCH,
        "typesense",
        90,
        8108,
    ),
    row(&["solr"], class::SEARCH, "solr", 85, 8983),
    // Tunnels and private networks.
    row(&["cloudflared"], class::TUNNEL, "cloudflared", 90, 0),
    row(
        &["tailscaled", "tailscale"],
        class::TUNNEL,
        "tailscale",
        90,
        0,
    ),
    row(
        &["openvpn", "wireguard", "wg-easy", "frpc", "frps"],
        class::TUNNEL,
        "tunnel",
        80,
        0,
    ),
    // The operating system's own services and host tooling.
    row(
        &[
            "sshd",
            "dockerd",
            "containerd",
            "podman",
            "systemd-resolved",
            "chronyd",
            "ntpd",
            "cupsd",
            "rpcbind",
            "avahi-daemon",
            "dnsmasq",
            "named",
            "unbound",
            "fail2ban",
            "fail2ban-server",
            "crowdsec",
            "watchtower",
            "cron",
            "crond",
            "snapd",
            "master",
        ],
        class::SYSTEM,
        "system",
        80,
        0,
    ),
    // Runtimes: the program is somebody's application.
    row(
        &["node", "nodejs", "bun", "deno", "pm2"],
        class::APP,
        "node",
        70,
        0,
    ),
    row(
        &[
            "python",
            "gunicorn",
            "uvicorn",
            "celery",
            "daphne",
            "hypercorn",
        ],
        class::APP,
        "python",
        70,
        0,
    ),
    row(&["php-fpm", "php", "frankenphp"], class::APP, "php", 70, 0),
    row(
        &["ruby", "puma", "unicorn", "sidekiq", "bundle"],
        class::APP,
        "ruby",
        70,
        0,
    ),
    row(&["java"], class::APP, "java", 65, 0),
    row(&["dotnet"], class::APP, "dotnet", 70, 0),
];

/// The row a thing called `name` matches. `name` may be a program path, a program name with a
/// version suffix (`php-fpm8.3`, `python3.12`), or an image reference with registry, tag and
/// digest.
#[must_use]
pub fn lookup(name: &str) -> Option<&'static Signature> {
    let word = normalise(name);
    if word.is_empty() {
        return None;
    }
    find(&word).or_else(|| {
        // `php-fpm8.3` → `php-fpm`, `python3.12` → `python`, `postgres-16` → `postgres`.
        let bare =
            word.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '-' || c == '_');
        (bare.len() >= 3 && bare != word)
            .then(|| find(bare))
            .flatten()
    })
}

fn find(word: &str) -> Option<&'static Signature> {
    SIGNATURES.iter().find(|row| row.names.contains(&word))
}

/// The bare lower-case word of a program path or an image reference.
#[must_use]
pub fn normalise(name: &str) -> String {
    let name = name.trim();
    // An image digest, then a tag (a colon after the last slash), then the path.
    let name = name.split('@').next().unwrap_or(name);
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let last = last.split(':').next().unwrap_or(last);
    last.to_ascii_lowercase()
}

/// The version an image reference's tag states: `postgres:16.3-alpine` → `16.3`, `x:v1.2.0` →
/// `1.2.0`, `x:latest` and `x` → nothing.
#[must_use]
pub fn tag_version(image: &str) -> Option<String> {
    let image = image.split('@').next().unwrap_or(image);
    let last = image.rsplit('/').next().unwrap_or(image);
    let tag = last.split_once(':')?.1;
    let tag = tag.strip_prefix('v').unwrap_or(tag);
    let version: String = tag
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let version = version.trim_end_matches('.');
    (!version.is_empty() && version.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .then(|| version.to_owned())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use ever_one_discovery_api::inventory::class;

    use super::{SIGNATURES, lookup, normalise, tag_version};

    #[test]
    fn no_name_is_in_two_rows_and_every_row_is_well_formed() {
        let mut seen = BTreeSet::new();
        for row in SIGNATURES {
            assert!(!row.names.is_empty() && !row.product.is_empty());
            assert!(row.confidence <= 100);
            for name in row.names {
                assert_eq!(*name, name.to_ascii_lowercase(), "{name} is lower case");
                assert!(seen.insert(*name), "{name} is listed twice");
            }
        }
    }

    #[test]
    fn programs_and_images_find_their_row() {
        let product = |name: &str| lookup(name).map(|row| row.product);
        assert_eq!(product("postgres:16-alpine"), Some("postgres"));
        assert_eq!(
            product("docker.io/library/postgres@sha256:abcd"),
            Some("postgres")
        );
        assert_eq!(
            product("/usr/lib/postgresql/16/bin/postgres"),
            Some("postgres")
        );
        assert_eq!(product("ghcr.io/org/Redis:7"), Some("redis"));
        assert_eq!(
            product("registry.example:5000/team/valkey:8"),
            Some("valkey")
        );
        assert_eq!(product("php-fpm8.3"), Some("php"));
        assert_eq!(product("python3.12"), Some("python"));
        assert_eq!(product("/usr/sbin/nginx"), Some("nginx"));
        assert_eq!(
            lookup("mariadbd").map(|row| row.class),
            Some(class::DATABASE)
        );
        // Controls: a name that only contains a known word finds nothing.
        assert_eq!(product("mypostgres-tool"), None);
        assert_eq!(product("shop-web"), None);
        assert_eq!(product(""), None);
        assert_eq!(product("16"), None);
    }

    #[test]
    fn normalise_strips_path_tag_and_digest() {
        assert_eq!(normalise("Registry.Example:5000/a/B:1.2@sha256:ff"), "b");
        assert_eq!(normalise(r"C:\tools\Caddy"), "caddy");
        assert_eq!(normalise("  nginx  "), "nginx");
    }

    #[test]
    fn a_tag_gives_a_version_only_when_it_states_one() {
        assert_eq!(tag_version("postgres:16.3-alpine").as_deref(), Some("16.3"));
        assert_eq!(tag_version("ghcr.io/x/y:v1.2.0").as_deref(), Some("1.2.0"));
        assert_eq!(tag_version("redis:7").as_deref(), Some("7"));
        assert_eq!(
            tag_version("registry:5000/redis"),
            None,
            "a port is not a tag"
        );
        assert_eq!(tag_version("nginx:latest"), None);
        assert_eq!(tag_version("nginx:stable-alpine"), None);
        assert_eq!(tag_version("nginx"), None);
    }
}
