//! The `sites.apache` probe: every `<VirtualHost>` of Apache httpd's enabled sites.
//!
//! The files are `/etc/apache2/sites-enabled/*` and `/etc/httpd/conf.d/*.conf`, sorted, at most
//! [`MAX_FILES`](crate::MAX_FILES); `Include` lines inside them are not followed. Directive and
//! section names are case-insensitive, `#` starts a comment line, a `\` at the end of a line
//! continues it, and arguments may be quoted. `<Proxy balancer://name>` groups are read from
//! every file first, so a `ProxyPass` to a balancer resolves to its members.

use std::collections::BTreeMap;

use async_trait::async_trait;
use ever_one_discovery_api::{Host, Item, Probe, Skip};

use crate::files::{authority, scheme_port, with_port};
use crate::site::{Listen, Site, items};
use crate::{MAX_FILES, MAX_SITES};

/// The directories Apache's sites are read from, and whether only `*.conf` files count.
const DIRS: [(&str, bool); 2] = [
    ("/etc/apache2/sites-enabled", false),
    ("/etc/httpd/conf.d", true),
];

/// The most members one balancer lists.
const MAX_MEMBERS: usize = 100;

/// Reports Apache's virtual hosts (`site` items with `proxy: "apache"`) and the certificate
/// files they name. Skips when neither `/etc/apache2/sites-enabled` nor `/etc/httpd/conf.d`
/// exists.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApacheSites;

#[async_trait]
impl Probe for ApacheSites {
    fn id(&self) -> &'static str {
        "sites.apache"
    }

    async fn scan(&self, host: &Host) -> Result<Vec<Item>, Skip> {
        if !DIRS.iter().any(|(dir, _)| host.is_dir(dir)) {
            return Err(Skip::because("no Apache sites directory on this host"));
        }
        let mut files = Vec::new();
        for (dir, conf_only) in DIRS {
            for name in host.list(dir) {
                if files.len() >= MAX_FILES {
                    break;
                }
                let conf = name
                    .rsplit_once('.')
                    .is_some_and(|(_, extension)| extension == "conf");
                if name.starts_with('.') || (conf_only && !conf) {
                    continue;
                }
                let path = format!("{dir}/{name}");
                if let Some(text) = host.read(&path) {
                    files.push((path, text));
                }
            }
        }
        let found = sites(&files);
        Ok(items("apache", self.id(), &found, host))
    }
}

/// One logical line of an Apache file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    /// `<Name args…>`; the name in lower case.
    Open(String, Vec<String>),
    /// `</Name>`; the name in lower case.
    Close(String),
    /// `Name args…`; the name in lower case.
    Directive(String, Vec<String>),
}

/// The logical lines of an Apache text: continuations joined, comments and blank lines left out.
fn lines(text: &str) -> Vec<Line> {
    let mut out = Vec::new();
    let mut pending = String::new();
    for raw in text.lines() {
        if let Some(head) = raw.strip_suffix('\\') {
            pending.push_str(head);
            pending.push(' ');
            continue;
        }
        pending.push_str(raw);
        out.extend(line(pending.trim()));
        pending.clear();
    }
    out.extend(line(pending.trim()));
    out
}

fn line(text: &str) -> Option<Line> {
    if text.is_empty() || text.starts_with('#') {
        return None;
    }
    if let Some(inner) = text.strip_prefix("</") {
        let name = inner.trim_end_matches('>').trim();
        return Some(Line::Close(name.to_ascii_lowercase()));
    }
    if let Some(inner) = text.strip_prefix('<') {
        let inner = inner.strip_suffix('>').unwrap_or(inner);
        let mut words = words(inner).into_iter();
        let name = words.next()?.to_ascii_lowercase();
        return Some(Line::Open(name, words.collect()));
    }
    let mut words = words(text).into_iter();
    let name = words.next()?.to_ascii_lowercase();
    Some(Line::Directive(name, words.collect()))
}

/// The arguments of a line: words split on whitespace, `"…"` and `'…'` quoted with `\` escapes.
fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(first) = chars.next() else {
            break;
        };
        let mut word = String::new();
        if first == '"' || first == '\'' {
            while let Some(c) = chars.next() {
                match c {
                    '\\' => word.extend(chars.next()),
                    c if c == first => break,
                    c => word.push(c),
                }
            }
        } else {
            word.push(first);
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                word.push(c);
            }
        }
        out.push(word);
    }
    out
}

/// The virtual hosts of `files` (path, text), in order. At most [`MAX_SITES`](crate::MAX_SITES).
pub(crate) fn sites(files: &[(String, String)]) -> Vec<Site> {
    let parsed: Vec<(&str, Vec<Line>)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), lines(text)))
        .collect();
    let balancers = balancers(&parsed);
    let mut out = Vec::new();
    for (path, lines) in &parsed {
        let mut current: Option<VirtualHost> = None;
        for line in lines {
            if out.len() >= MAX_SITES {
                return out;
            }
            match line {
                Line::Open(name, args) if name == "virtualhost" => {
                    if let Some(open) = current.take() {
                        out.push(open.finish());
                    }
                    current = Some(VirtualHost::new(path, args));
                }
                Line::Close(name) if name == "virtualhost" => {
                    if let Some(open) = current.take() {
                        out.push(open.finish());
                    }
                }
                Line::Open(name, args) => {
                    if let Some(open) = current.as_mut() {
                        open.sections
                            .push((name.clone(), args.first().cloned().unwrap_or_default()));
                    }
                }
                Line::Close(_) => {
                    if let Some(open) = current.as_mut() {
                        open.sections.pop();
                    }
                }
                Line::Directive(name, args) => {
                    if let Some(open) = current.as_mut() {
                        open.directive(name, args, &balancers);
                    }
                }
            }
        }
        if let Some(open) = current.take()
            && out.len() < MAX_SITES
        {
            out.push(open.finish());
        }
    }
    out
}

/// `<Proxy balancer://name>` groups of every file: name (lower case) → member addresses.
fn balancers(files: &[(&str, Vec<Line>)]) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (_, lines) in files {
        let mut current: Option<String> = None;
        for line in lines {
            match line {
                Line::Open(name, args) if name == "proxy" => {
                    current = args
                        .first()
                        .and_then(|url| url.split_once("://"))
                        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("balancer"))
                        .map(|(_, rest)| authority(rest).to_ascii_lowercase());
                }
                Line::Close(name) if name == "proxy" => current = None,
                Line::Directive(name, args) if name == "balancermember" => {
                    if let (Some(group), Some(url)) = (&current, args.first()) {
                        let members = out.entry(group.clone()).or_default();
                        for address in upstreams(url, &BTreeMap::new()) {
                            if !members.contains(&address) && members.len() < MAX_MEMBERS {
                                members.push(address);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// A `<VirtualHost>` being read.
struct VirtualHost {
    site: Site,
    /// The sections open inside it: lower-case name and first argument.
    sections: Vec<(String, String)>,
    /// A catch-all `RewriteRule` that redirects (certbot's HTTP-to-HTTPS rule).
    rewrite: Option<String>,
}

impl VirtualHost {
    fn new(file: &str, addresses: &[String]) -> Self {
        let mut site = Site::in_file(file);
        for address in addresses {
            site.add_listen(listen(address));
        }
        if site.listen.is_empty() {
            site.add_listen(Listen::port(80, false));
        }
        Self {
            site,
            sections: Vec::new(),
            rewrite: None,
        }
    }

    /// The path of the innermost `<Location>`, `<LocationMatch>`, `<Files>` or `<FilesMatch>`
    /// section, when inside one.
    fn section_path(&self) -> Option<&str> {
        self.sections
            .iter()
            .rev()
            .find(|(name, _)| {
                matches!(
                    name.as_str(),
                    "location" | "locationmatch" | "files" | "filesmatch"
                )
            })
            .map(|(_, path)| path.as_str())
    }

    fn directive(
        &mut self,
        name: &str,
        args: &[String],
        balancers: &BTreeMap<String, Vec<String>>,
    ) {
        let first = args.first().map(String::as_str);
        match (name, first) {
            ("servername", Some(name)) => self.site.add_name(server_name(name)),
            ("serveralias", _) => {
                for alias in args {
                    self.site.add_name(alias);
                }
            }
            ("documentroot", Some(root)) => self.site.set_root(root),
            ("sslengine", Some(on)) if on.eq_ignore_ascii_case("on") => self.site.tls = true,
            ("sslcertificatefile", Some(path)) => self.site.add_certificate(path),
            ("proxypass" | "proxypassmatch", Some(_)) => {
                let (path, url) = match self.section_path() {
                    Some(path) => (path.to_owned(), first),
                    None => (
                        first.unwrap_or_default().to_owned(),
                        args.get(1).map(String::as_str),
                    ),
                };
                if let Some(url) = url.filter(|url| *url != "!") {
                    self.site.add_location(&path, url);
                    for upstream in upstreams(url, balancers) {
                        self.site.add_upstream(&upstream);
                    }
                }
            }
            ("sethandler", Some(handler)) => {
                if let (Some(scheme), Some(target)) = (handler.get(..6), handler.get(6..))
                    && scheme.eq_ignore_ascii_case("proxy:")
                    && !target.is_empty()
                {
                    let path = self.section_path().unwrap_or("/").to_owned();
                    self.site.add_location(&path, target);
                    for upstream in upstreams(target, balancers) {
                        self.site.add_upstream(&upstream);
                    }
                }
            }
            ("redirect" | "redirectpermanent" | "redirecttemp", Some(_)) => {
                let rest = match args.split_first() {
                    Some((status, rest)) if name == "redirect" && is_status(status) => rest,
                    _ => args,
                };
                if let [path, url, ..] = rest
                    && path == "/"
                    && self.section_path().is_none()
                {
                    self.site.set_redirect(url);
                }
            }
            ("rewriterule", Some(pattern)) => {
                if let [_, target, flags, ..] = args
                    && self.rewrite.is_none()
                    && matches!(
                        pattern,
                        "^" | "^/?(.*)$" | "^(.*)$" | "^/(.*)$" | ".*" | "^/?(.*)" | "(.*)" | "^/"
                    )
                    && (target.starts_with("http://") || target.starts_with("https://"))
                    && flags.trim_matches(['[', ']']).split(',').any(|flag| {
                        let flag = flag.trim().to_ascii_uppercase();
                        flag == "R" || flag.starts_with("R=")
                    })
                {
                    self.rewrite = Some(target.clone());
                }
            }
            _ => {}
        }
    }

    fn finish(mut self) -> Site {
        if self.site.redirect.is_none()
            && self.site.upstreams.is_empty()
            && let Some(target) = &self.rewrite
        {
            self.site.set_redirect(target);
        }
        self.site.finish();
        self.site
    }
}

/// Whether the first argument of `Redirect` is its status.
fn is_status(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "permanent" | "temp" | "seeother" | "gone"
    ) || word.bytes().all(|b| b.is_ascii_digit())
}

/// A `ServerName` without its scheme and port.
fn server_name(text: &str) -> &str {
    let host = text.split_once("://").map_or(text, |(_, rest)| rest);
    match host.rsplit_once(':') {
        Some((name, port))
            if !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && (!name.contains(':') || name.ends_with(']')) =>
        {
            name
        }
        _ => host,
    }
}

/// A `<VirtualHost>` address: `*:80`, `_default_:443`, `192.0.2.1:8080`, `[2001:db8::1]:443`,
/// `*` (port 80). Port 443 is TLS.
fn listen(text: &str) -> Listen {
    let (host, port) = if text.starts_with('[') {
        match text.split_once("]:") {
            Some((host, port)) => (&text[..=host.len()], Some(port)),
            None => (text, None),
        }
    } else {
        match text.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (text, None),
        }
    };
    let port: u16 = port.and_then(|port| port.parse().ok()).unwrap_or(80);
    let default = host.eq_ignore_ascii_case("_default_");
    Listen {
        address: (host != "*" && !default && !host.is_empty()).then(|| host.to_owned()),
        port,
        tls: port == 443,
        default,
    }
}

/// The addresses a proxy URL reaches: `unix:/path` for `unix:/path|scheme://…`, the members of
/// a `balancer://` group, else `host:port` with the scheme's port when it names none.
fn upstreams(url: &str, balancers: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    if let (Some(scheme), Some(rest)) = (url.get(..5), url.get(5..))
        && scheme.eq_ignore_ascii_case("unix:")
    {
        let socket = rest.split('|').next().unwrap_or_default();
        return vec![format!("unix:{socket}")];
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Vec::new();
    };
    let host = authority(rest);
    if scheme.eq_ignore_ascii_case("balancer") {
        return balancers
            .get(&host.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default();
    }
    vec![with_port(host, scheme_port(scheme))]
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::{Host, Probe};

    use super::{ApacheSites, Line, lines, listen, sites, words};
    use crate::certificates::tests::{SHOP, fixture, put};
    use crate::site::{Listen, Location};

    fn location(path: &str, to: &str) -> Location {
        Location {
            path: path.into(),
            to: to.into(),
        }
    }

    #[test]
    fn lines_join_continuations_and_drop_comments() {
        let text = "# a comment\n  ProxyPass / \\\n    http://a:1/  \r\n<VirtualHost *:80>\n\nservername \"x y\"\n</virtualhost>";
        assert_eq!(
            lines(text),
            vec![
                Line::Directive("proxypass".into(), vec!["/".into(), "http://a:1/".into()]),
                Line::Open("virtualhost".into(), vec!["*:80".into()]),
                Line::Directive("servername".into(), vec!["x y".into()]),
                Line::Close("virtualhost".into()),
            ]
        );
        assert_eq!(words(r#"a "b \"c\"" 'd e'"#), vec!["a", "b \"c\"", "d e"]);
    }

    #[test]
    fn virtual_host_addresses() {
        assert_eq!(listen("*:80"), Listen::port(80, false));
        assert_eq!(
            listen("_default_:443"),
            Listen {
                address: None,
                port: 443,
                tls: true,
                default: true
            }
        );
        assert_eq!(
            listen("192.0.2.1:8080").address.as_deref(),
            Some("192.0.2.1")
        );
        assert_eq!(
            listen("[2001:db8::1]:443").address.as_deref(),
            Some("[2001:db8::1]")
        );
        assert_eq!(listen("*"), Listen::port(80, false));
    }

    const SHOP_CONF: &str = r#"# Two virtual hosts in one file.
<VirtualHost *:80>
    ServerName shop.example
    ServerAlias www.shop.example shop.example
    DocumentRoot /var/www/shop
    RewriteEngine on
    RewriteCond %{SERVER_NAME} =shop.example [OR]
    RewriteCond %{SERVER_NAME} =www.shop.example
    RewriteRule ^ https://%{SERVER_NAME}%{REQUEST_URI} [END,NE,R=permanent]
</VirtualHost>

<IfModule mod_ssl.c>
<virtualhost *:443>
    servername shop.example:443
    SERVERALIAS www.shop.example
    DocumentRoot "/var/www/shop"
    SSLEngine On
    SSLCertificateFile /etc/letsencrypt/live/shop.example/fullchain.pem
    SSLCertificateKeyFile /etc/letsencrypt/live/shop.example/privkey.pem
    ProxyPass /api/ http://deploy:hunter2@127.0.0.1:3000/
    ProxyPassReverse /api/ http://127.0.0.1:3000/
    ProxyPass /static/ !
    ProxyPassMatch ^/ws/(.*)$ ws://127.0.0.1:3001/$1
    <Location /admin>
        ProxyPass balancer://admins/
    </Location>
    <FilesMatch \.php$>
        SetHandler "proxy:unix:/run/php/php8.3-fpm.sock|fcgi://localhost"
    </FilesMatch>
</virtualhost>
</IfModule>
"#;

    const OTHER_CONF: &str = "<Proxy \"balancer://admins\">
    BalancerMember http://10.0.0.21:8080 route=a
    BalancerMember http://10.0.0.22:8080 route=b
</Proxy>
<VirtualHost 192.0.2.10:8080 _default_:8080>
    ServerName legacy.example
    <Directory /srv/legacy>
        SetHandler proxy:fcgi://127.0.0.1:9000
    </Directory>
</VirtualHost>
<VirtualHost *:80>
    ServerName old.example
    Redirect permanent / https://new.example/
</VirtualHost>
";

    fn files() -> Vec<(String, String)> {
        vec![
            (
                "/etc/apache2/sites-enabled/shop.conf".into(),
                SHOP_CONF.into(),
            ),
            (
                "/etc/apache2/sites-enabled/other.conf".into(),
                OTHER_CONF.into(),
            ),
        ]
    }

    #[test]
    fn two_virtual_hosts_in_one_file_with_aliases_and_a_redirect() {
        let found = sites(&files());
        assert_eq!(found.len(), 4);
        let http = &found[0];
        assert_eq!(http.names, vec!["shop.example", "www.shop.example"]);
        assert_eq!(http.listen, vec![Listen::port(80, false)]);
        assert_eq!(http.root.as_deref(), Some("/var/www/shop"));
        assert_eq!(
            http.redirect.as_deref(),
            Some("https://%{SERVER_NAME}%{REQUEST_URI}")
        );
        assert!(!http.uses_tls());
        let old = &found[3];
        assert_eq!(old.redirect.as_deref(), Some("https://new.example/"));
    }

    #[test]
    fn the_tls_host_proxies_and_hands_php_to_fastcgi() {
        let found = sites(&files());
        let tls = &found[1];
        assert_eq!(
            tls.names,
            vec!["shop.example", "www.shop.example"],
            "case-insensitive"
        );
        assert_eq!(tls.listen, vec![Listen::port(443, true)]);
        assert_eq!(
            tls.certificates,
            vec!["/etc/letsencrypt/live/shop.example/fullchain.pem"]
        );
        assert_eq!(
            tls.upstreams,
            vec![
                "127.0.0.1:3000",
                "127.0.0.1:3001",
                "10.0.0.21:8080",
                "10.0.0.22:8080",
                "unix:/run/php/php8.3-fpm.sock",
            ],
            "the balancer defined in another file resolves"
        );
        assert_eq!(
            tls.locations,
            vec![
                location("/api/", "http://***@127.0.0.1:3000/"),
                location("^/ws/(.*)$", "ws://127.0.0.1:3001/$1"),
                location("/admin", "balancer://admins/"),
                location("\\.php$", "unix:/run/php/php8.3-fpm.sock|fcgi://localhost"),
            ]
        );
        assert_eq!(tls.redirect, None);
        let text = format!("{tls:?}");
        assert!(
            !text.contains("hunter2") && !text.contains("privkey"),
            "{text}"
        );
        assert!(text.contains("127.0.0.1:3000"), "control: {text}");
    }

    #[test]
    fn default_hosts_and_fastcgi_handlers() {
        let found = sites(&files());
        let legacy = &found[2];
        assert_eq!(legacy.listen.len(), 2);
        assert_eq!(legacy.listen[0].address.as_deref(), Some("192.0.2.10"));
        assert!(legacy.listen[1].default);
        assert_eq!(legacy.upstreams, vec!["127.0.0.1:9000"]);
        assert_eq!(
            legacy.locations,
            vec![location("/", "fcgi://127.0.0.1:9000")]
        );
    }

    #[tokio::test]
    async fn the_probe_reads_both_layouts_and_reports_certificates() {
        let root = fixture("apache-probe");
        put(&root, "/etc/apache2/sites-enabled/shop.conf", SHOP_CONF);
        put(
            &root,
            "/etc/apache2/sites-enabled/.hidden",
            "<VirtualHost *:80>\nServerName hidden.example\n</VirtualHost>",
        );
        put(&root, "/etc/httpd/conf.d/other.conf", OTHER_CONF);
        put(
            &root,
            "/etc/httpd/conf.d/ssl.conf.disabled",
            "<VirtualHost *:443>\nServerName off.example\n</VirtualHost>",
        );
        put(
            &root,
            "/etc/letsencrypt/live/shop.example/fullchain.pem",
            SHOP,
        );
        let host = Host::at(&root);
        let items = ApacheSites.scan(&host).await.unwrap();
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "site:apache/shop.example/80",
                "site:apache/shop.example/443",
                "site:apache/legacy.example/8080",
                "site:apache/old.example/80",
                "certificate:/etc/letsencrypt/live/shop.example/fullchain.pem",
            ]
        );
        assert_eq!(items[1].attrs["proxy"], "apache");
        assert_eq!(
            items[1].attrs["file"],
            "/etc/apache2/sites-enabled/shop.conf"
        );
        assert_eq!(
            items[1].linked("secured_by").collect::<Vec<_>>(),
            vec!["certificate:/etc/letsencrypt/live/shop.example/fullchain.pem"]
        );
        assert_eq!(items[2].attrs["file"], "/etc/httpd/conf.d/other.conf");
        assert!(
            ApacheSites
                .scan(&Host::at(root.join("empty")))
                .await
                .is_err()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_enabled_site_linked_to_an_absolute_path_resolves_inside_the_root() {
        let root = fixture("apache-links");
        put(&root, "/etc/apache2/sites-available/shop.conf", SHOP_CONF);
        std::fs::create_dir_all(root.join("etc/apache2/sites-enabled")).unwrap();
        std::os::unix::fs::symlink(
            "/etc/apache2/sites-available/shop.conf",
            root.join("etc/apache2/sites-enabled/shop.conf"),
        )
        .unwrap();
        let items = ApacheSites.scan(&Host::at(&root)).await.unwrap();
        assert_eq!(items[0].key, "site:apache/shop.example/80");
        assert_eq!(items.len(), 2, "no certificate file in this fixture");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
