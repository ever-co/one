//! Configuration — environment variables with safe defaults (constitution VIII).

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context as _;
use ever_one_db::roles::{DomainMap, RoleKey, RoleMode, RoleNames};

/// Everything the binary reads from the environment.
#[derive(Debug, Clone)]
pub(crate) struct Config {
    /// `DATABASE_URL` — required.
    pub(crate) database_url: String,
    /// `ONE_BIND` — where to listen. Default `0.0.0.0:8080`.
    pub(crate) bind: SocketAddr,
    /// `ONE_WEB_DIR` — the built SPA. Default `apps/app/dist`. Missing is allowed (API-only).
    pub(crate) web_dir: PathBuf,
    /// `ONE_PUBLIC_URL` — the origin users reach the app on, for links in mail and redirects.
    pub(crate) public_url: String,
    /// `ONE_DB_MAX_CONNECTIONS` — pool size. Default 20.
    pub(crate) db_max_connections: u32,
    /// `ONE_PLUGIN_CONFIG` — a JSON object `{ "<plugin-id>": { ...config } }`. Default `{}`.
    pub(crate) plugins: serde_json::Value,
    /// `ONE_SEAL_KEYS` — `kid:base64(32 bytes)[,kid:…]`; the first seals, all open. Required off
    /// loopback (a random per-process key would make every replica unable to read the others').
    pub(crate) seal_keys: Option<String>,
    /// Per-plugin database roles (spec 010): `ONE_DB_ROLES` and the settings that go with it.
    pub(crate) db_roles: DbRolesConfig,
    /// `ONE_TRUSTED_PROXIES` and `ONE_CLIENT_IP_HEADER` — which peers may name the client address,
    /// in which header ([`ever_one_http_api::ClientAddressRule`]). Off loopback, `serve` needs
    /// `ONE_TRUSTED_PROXIES`.
    pub(crate) client_address: ever_one_http_api::ClientAddressRule,
    /// `ONE_LOGIN_PROVIDERS` — the sign-in providers to offer, by id, in button order
    /// (`ever-id,rauthy`). Unset or blank: every configured provider (`login-*` plugins), as before.
    /// A configured provider it leaves out stays dormant; a listed id nothing registers is logged.
    pub(crate) login_providers: Option<Vec<String>>,
}

/// `ONE_DB_ROLES=off|split|isolated` and its settings (spec 010 §2.10). With `ONE_DB_ROLES`
/// unset nothing changes: `DATABASE_URL`'s user does everything, as it always has.
#[derive(Debug, Clone)]
pub(crate) struct DbRolesConfig {
    /// `ONE_DB_ROLES` — `off` (default), `split` or `isolated`.
    pub(crate) mode: RoleMode,
    /// `ONE_DB_ROLE_KEY` — 32 bytes, base64; login passwords derive from it. Required in the
    /// role modes.
    pub(crate) key: Option<RoleKey>,
    /// `ONE_DB_ROLE_PREFIX` — role names start with it. Default `one`.
    pub(crate) prefix: String,
    /// `ONE_DB_MIGRATE_URL` — the migrator's URL: `ever-one migrate`, and migrating at boot
    /// (otherwise the runtime only checks that migrations are current). Its password, when
    /// absent, is derived.
    pub(crate) migrate_url: Option<String>,
    /// `ONE_DB_ADMIN_URL` — a superuser, for `db-roles bootstrap`, `retire-legacy` and `revert`.
    pub(crate) admin_url: Option<String>,
    /// `ONE_DB_PLUGIN_URL` — where the plugin domains connect (a transaction pooler); default
    /// `DATABASE_URL`'s address.
    pub(crate) plugin_url: Option<String>,
    /// `ONE_DB_DOMAINS` — which plugins share a login and a pool; default one each.
    pub(crate) domains: DomainMap,
    /// `ONE_DB_PLUGIN_MAX_CONNECTIONS` — each domain pool's size. Default 2.
    pub(crate) plugin_max_connections: u32,
    /// `ONE_DB_PLUGIN_IDLE_SECONDS` — a domain pool closes connections idle this long. Default 30.
    pub(crate) plugin_idle_seconds: u64,
    /// `ONE_DB_CONNECTION_BUDGET` — refuse to start when the pools could open more connections.
    pub(crate) connection_budget: Option<u32>,
}

impl DbRolesConfig {
    /// Roles off: today's behaviour.
    pub(crate) fn off() -> Self {
        Self {
            mode: RoleMode::Off,
            key: None,
            prefix: RoleNames::DEFAULT_PREFIX.to_owned(),
            migrate_url: None,
            admin_url: None,
            plugin_url: None,
            domains: DomainMap::default(),
            plugin_max_connections: 2,
            plugin_idle_seconds: 30,
            connection_budget: None,
        }
    }

    fn from_lookup(get: &impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let set = |name: &str| get(name).filter(|v| !v.trim().is_empty());
        let number = |name: &str| -> anyhow::Result<Option<u64>> {
            set(name)
                .map(|v| v.trim().parse::<u64>())
                .transpose()
                .with_context(|| format!("{name} must be a number"))
        };
        let defaults = Self::off();
        let roles = Self {
            mode: RoleMode::parse(&set("ONE_DB_ROLES").unwrap_or_default())?,
            key: set("ONE_DB_ROLE_KEY")
                .map(|k| RoleKey::parse(&k))
                .transpose()?,
            prefix: set("ONE_DB_ROLE_PREFIX").unwrap_or(defaults.prefix),
            migrate_url: set("ONE_DB_MIGRATE_URL"),
            admin_url: set("ONE_DB_ADMIN_URL"),
            plugin_url: set("ONE_DB_PLUGIN_URL"),
            domains: DomainMap::parse(&set("ONE_DB_DOMAINS").unwrap_or_default())?,
            plugin_max_connections: number("ONE_DB_PLUGIN_MAX_CONNECTIONS")?
                .map(u32::try_from)
                .transpose()
                .context("ONE_DB_PLUGIN_MAX_CONNECTIONS is too large")?
                .unwrap_or(defaults.plugin_max_connections)
                .max(1),
            plugin_idle_seconds: number("ONE_DB_PLUGIN_IDLE_SECONDS")?
                .unwrap_or(defaults.plugin_idle_seconds),
            connection_budget: number("ONE_DB_CONNECTION_BUDGET")?
                .map(u32::try_from)
                .transpose()
                .context("ONE_DB_CONNECTION_BUDGET is too large")?,
        };
        RoleNames::new(&roles.prefix)?;
        if roles.mode != RoleMode::Off && roles.key.is_none() {
            anyhow::bail!(
                "ONE_DB_ROLES={} needs ONE_DB_ROLE_KEY (32 bytes, base64): the database logins' \
                 passwords derive from it",
                roles.mode.as_str()
            );
        }
        Ok(roles)
    }

    /// The role names under the configured prefix.
    pub(crate) fn names(&self) -> anyhow::Result<RoleNames> {
        Ok(RoleNames::new(&self.prefix)?)
    }

    /// The role key, or an error saying it is needed.
    pub(crate) fn key(&self) -> anyhow::Result<&RoleKey> {
        self.key
            .as_ref()
            .context("ONE_DB_ROLE_KEY is not set (32 bytes, base64)")
    }

    /// The login the core runtime connects as (`None` in `off`).
    pub(crate) fn core_login(&self) -> anyhow::Result<Option<String>> {
        let names = self.names()?;
        Ok(match self.mode {
            RoleMode::Off => None,
            RoleMode::Split => Some(names.login_all()),
            RoleMode::Isolated => Some(names.login_core()),
        })
    }
}

/// The user a database URL names (`None` when it names none).
pub(crate) fn url_user(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .map(|u| u.username().to_owned())
        .filter(|u| !u.is_empty())
}

/// Whether a public URL points at this machine (local development): the plugins' own rule,
/// [`PublicUrl::is_loopback`](ever_one_http_api::PublicUrl::is_loopback), so the server's
/// development behaviour follows the same answer as theirs. Its host, as a browser parses it, is
/// `localhost`, a `.localhost` name or a loopback address, over `http` or `https`. A URL with a
/// user name or password in it (`https://127.0.0.1@app.example.com` is `app.example.com`), another
/// scheme, or one that does not parse, is not.
pub(crate) fn is_loopback(public_url: &str) -> bool {
    ever_one_http_api::PublicUrl(public_url.to_owned()).is_loopback()
}

impl Config {
    pub(crate) fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(&|name| std::env::var(name).ok())
    }

    /// The configuration from any source of variables (the environment, or a test's map).
    pub(crate) fn from_lookup(get: &impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let database_url = get("DATABASE_URL")
            .unwrap_or_else(|| "postgres://one:one@localhost:55441/one".to_owned());
        let bind = get("ONE_BIND")
            .unwrap_or_else(|| "0.0.0.0:8080".to_owned())
            .parse()
            .context("ONE_BIND must be host:port")?;
        let web_dir =
            get("ONE_WEB_DIR").map_or_else(|| PathBuf::from("apps/app/dist"), PathBuf::from);
        let public_url =
            get("ONE_PUBLIC_URL").unwrap_or_else(|| "http://localhost:8080".to_owned());
        let db_max_connections = get("ONE_DB_MAX_CONNECTIONS")
            .map(|v| v.parse())
            .transpose()
            .context("ONE_DB_MAX_CONNECTIONS must be a number")?
            .unwrap_or(20);
        // A durable consumer's pass holds one connection for its lock and borrows another, and a
        // discovery adoption holds three at once: its guard, a resource's creation and the project
        // lookup the creation makes inside it. With one pool for every plugin (`ONE_DB_ROLES=off`,
        // the default) a pool of two times out every creation of an adoption (H59).
        anyhow::ensure!(
            db_max_connections >= 3,
            "ONE_DB_MAX_CONNECTIONS must be at least 3: a discovery adoption holds three \
             connections at once (its guard, a resource's creation and the creation's project \
             lookup)"
        );
        // Spec 056 decision 28a's bound, read again by each replica (`Replica::new`): a bad value
        // stops the process here, before it serves or works.
        crate::replica::hold_max_of(get("ONE_CONSUMER_HOLD_MAX").as_deref())?;
        let plugins = get("ONE_PLUGIN_CONFIG")
            .map(|v| serde_json::from_str(&v))
            .transpose()
            .context("ONE_PLUGIN_CONFIG must be a JSON object")?
            .unwrap_or_else(|| serde_json::json!({}));
        let db_roles = DbRolesConfig::from_lookup(get)?;
        if let Some(login) = db_roles.core_login()?
            && let Some(user) = url_user(&database_url)
            && user != login
        {
            anyhow::bail!(
                "ONE_DB_ROLES={}: DATABASE_URL's user must be `{login}` (or none), not `{user}`; \
                 migrations run through ONE_DB_MIGRATE_URL",
                db_roles.mode.as_str()
            );
        }
        Ok(Self {
            database_url,
            bind,
            web_dir,
            public_url,
            db_max_connections,
            plugins,
            seal_keys: get("ONE_SEAL_KEYS").filter(|v| !v.trim().is_empty()),
            db_roles,
            client_address: ever_one_http_api::ClientAddressRule::parse(
                get("ONE_CLIENT_IP_HEADER").as_deref(),
                get("ONE_TRUSTED_PROXIES").as_deref(),
            )
            .map_err(|e| anyhow::anyhow!("ONE_TRUSTED_PROXIES: {e}"))?,
            login_providers: get("ONE_LOGIN_PROVIDERS")
                .and_then(|v| ever_one_identity_provider_api::parse_offer(&v)),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_db::roles::RoleMode;

    use super::{Config, is_loopback};

    const KEY: &str = "Y2xvYy1vbmUtZGV2LXJvbGUta2V5LWxvb3BiYWNrISE=";

    fn load(vars: &[(&str, &str)]) -> anyhow::Result<Config> {
        let vars: BTreeMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Config::from_lookup(&|name| vars.get(name).cloned())
    }

    #[test]
    fn db_roles_default_to_off() {
        let config = load(&[]).unwrap();
        assert_eq!(config.db_roles.mode, RoleMode::Off);
        assert!(config.db_roles.key.is_none(), "off needs no key");
        assert_eq!(config.db_roles.prefix, "one");
        assert_eq!(config.db_roles.plugin_max_connections, 2);
        assert_eq!(config.db_roles.plugin_idle_seconds, 30);
        assert_eq!(
            config.database_url, "postgres://one:one@localhost:55441/one",
            "off keeps DATABASE_URL's meaning"
        );
        assert!(load(&[("ONE_DB_ROLES", "sideways")]).is_err());
    }

    /// The core pool has room for a consumer pass (two connections) and for one discovery adoption
    /// (three at once, H59): two is refused, with the reason.
    #[test]
    fn the_core_pool_has_room_for_an_adoption() {
        assert_eq!(load(&[]).unwrap().db_max_connections, 20);
        for small in ["1", "2"] {
            let error = load(&[("ONE_DB_MAX_CONNECTIONS", small)]).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("a discovery adoption holds three"),
                "{small}: {error}"
            );
        }
        assert_eq!(
            load(&[("ONE_DB_MAX_CONNECTIONS", "3")])
                .unwrap()
                .db_max_connections,
            3
        );
    }

    #[test]
    fn role_modes_require_a_role_key() {
        let url = ("DATABASE_URL", "postgres://localhost/one");
        for mode in ["split", "isolated"] {
            let error = load(&[("ONE_DB_ROLES", mode), url]).unwrap_err();
            assert!(error.to_string().contains("ONE_DB_ROLE_KEY"), "{error}");
            let ok = load(&[("ONE_DB_ROLES", mode), ("ONE_DB_ROLE_KEY", KEY), url]).unwrap();
            assert!(ok.db_roles.key.is_some());
        }
        assert!(
            load(&[
                ("ONE_DB_ROLES", "split"),
                ("ONE_DB_ROLE_KEY", "c2hvcnQ="),
                url
            ])
            .is_err(),
            "a key must be 32 bytes"
        );
        assert!(
            load(&[("ONE_DB_ROLE_PREFIX", "Not-A-Prefix")]).is_err(),
            "prefixes are checked in every mode"
        );
    }

    #[test]
    fn the_database_url_user_must_be_the_core_login() {
        let roles = |mode: &str, url: &str| {
            load(&[
                ("ONE_DB_ROLES", mode),
                ("ONE_DB_ROLE_KEY", KEY),
                ("DATABASE_URL", url),
            ])
        };
        let error = roles("split", "postgres://one:one@db/one").unwrap_err();
        assert!(error.to_string().contains("one_login_all"), "{error}");
        assert!(roles("split", "postgres://one_login_all@db/one").is_ok());
        assert!(roles("isolated", "postgres://one_login_all@db/one").is_err());
        assert!(roles("isolated", "postgres://one_login_core:pw@db/one").is_ok());
        assert!(
            roles("isolated", "postgres://db/one").is_ok(),
            "no user: derived"
        );
        assert!(
            load(&[
                ("ONE_DB_ROLES", "isolated"),
                ("ONE_DB_ROLE_KEY", KEY),
                ("ONE_DB_ROLE_PREFIX", "one_stage"),
                ("DATABASE_URL", "postgres://one_stage_login_core@db/one"),
            ])
            .is_ok()
        );
        assert!(
            load(&[("DATABASE_URL", "postgres://anyone@db/one")]).is_ok(),
            "off takes any user"
        );
    }

    /// `ONE_LOGIN_PROVIDERS`: unset or blank offers every configured provider (as before);
    /// otherwise the listed ids, in order.
    #[test]
    fn the_sign_in_provider_switch() {
        assert_eq!(load(&[]).unwrap().login_providers, None);
        assert_eq!(
            load(&[("ONE_LOGIN_PROVIDERS", " ")])
                .unwrap()
                .login_providers,
            None
        );
        for (value, ids) in [
            ("ever-id", vec!["ever-id"]),
            ("rauthy", vec!["rauthy"]),
            ("ever-id,rauthy", vec!["ever-id", "rauthy"]),
            ("rauthy, ever-id", vec!["rauthy", "ever-id"]),
        ] {
            assert_eq!(
                load(&[("ONE_LOGIN_PROVIDERS", value)])
                    .unwrap()
                    .login_providers,
                Some(ids.into_iter().map(str::to_owned).collect()),
                "{value}"
            );
        }
    }

    #[test]
    fn only_this_machine_is_loopback() {
        for url in [
            "http://localhost:8970",
            "http://LOCALHOST:8970/",
            "http://one.localhost",
            "http://127.0.0.1:5173",
            "http://127.0.0.2",
            "http://[::1]:8970",
        ] {
            assert!(is_loopback(url), "{url}");
        }
        for url in [
            "https://one-app.ever.co",
            "https://[::1]@one-app.ever.co",
            "https://127.0.0.1:8970@one-app.ever.co",
            "https://user:pw@localhost",
            "http://[::1].attacker.com",
            "http://127.0.0.1.attacker.com",
            "https://localhost.evil.com",
            "localhost:8970",
            "not a url",
            // The plugins' rule takes `http` and `https` only.
            "ftp://localhost",
        ] {
            assert!(!is_loopback(url), "{url}");
        }
    }
}
