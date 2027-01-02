//! The `sites.nginx` probe: every `server { }` of nginx's `http { }` and `stream { }` blocks.
//!
//! The configuration is read from `/etc/nginx/nginx.conf` (else
//! `/usr/local/nginx/conf/nginx.conf`) and every file it includes, the way nginx reads it: words,
//! quoted strings with escapes, `{ }` blocks, `;`-terminated directives and `#` comments.
//! `include` takes an absolute path or one relative to the entry file's directory, with `*` and
//! `?` in the last segment. At most [`MAX_FILES`](crate::MAX_FILES) distinct files are read,
//! includes nest at most [`MAX_INCLUDE_DEPTH`](crate::MAX_INCLUDE_DEPTH) deep, and a file that
//! is already being included (a loop) is not included again. A snippet included from several
//! places applies in each of them, as in nginx; it is read once.

use std::collections::BTreeMap;
use std::rc::Rc;

use async_trait::async_trait;
use ever_one_discovery_api::{Host, Item, Probe, Skip};

use crate::files::{Files, authority, matching, parent, scheme_port, with_port};
use crate::site::{Listen, Site, items};
use crate::{MAX_FILES, MAX_INCLUDE_DEPTH, MAX_SITES};

/// Where nginx's main configuration file is, in the order they are tried.
const ENTRIES: [&str; 2] = ["/etc/nginx/nginx.conf", "/usr/local/nginx/conf/nginx.conf"];

/// The directives that send a request to an upstream.
const PASSES: [&str; 5] = [
    "proxy_pass",
    "fastcgi_pass",
    "uwsgi_pass",
    "scgi_pass",
    "grpc_pass",
];

/// How deep blocks nest before the rest of a block is skipped.
const MAX_NESTING: usize = 32;

/// The most directives an expanded configuration holds.
const MAX_DIRECTIVES: usize = 200_000;

/// The most times files are included in one configuration (a snippet counts once per include).
const MAX_EXPANSIONS: usize = 4_000;

/// The most servers one upstream group lists.
const MAX_GROUP: usize = 100;

/// Reports nginx's virtual hosts (`site` items with `proxy: "nginx"`) and the certificates they
/// name. Skips when neither `/etc/nginx/nginx.conf` nor `/usr/local/nginx/conf/nginx.conf`
/// exists.
#[derive(Debug, Clone, Copy, Default)]
pub struct NginxSites;

#[async_trait]
impl Probe for NginxSites {
    fn id(&self) -> &'static str {
        "sites.nginx"
    }

    async fn scan(&self, host: &Host) -> Result<Vec<Item>, Skip> {
        let entry = ENTRIES
            .iter()
            .find(|path| host.is_file(path))
            .ok_or_else(|| Skip::because("no nginx configuration on this host"))?;
        let found = sites(host, entry);
        Ok(items("nginx", self.id(), &found, host))
    }
}

/// One token of an nginx configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// A word or a quoted string, unescaped.
    Word(String),
    /// `{`.
    Open,
    /// `}`.
    Close,
    /// `;`.
    End,
}

/// The tokens of an nginx configuration text.
fn tokens(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '#' => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '{' => out.push(Token::Open),
            '}' => out.push(Token::Close),
            ';' => out.push(Token::End),
            '"' | '\'' => {
                let mut word = String::new();
                while let Some(next) = chars.next() {
                    match next {
                        '\\' => {
                            if let Some(escaped) = chars.next() {
                                unescape(&mut word, escaped);
                            }
                        }
                        next if next == c => break,
                        next => word.push(next),
                    }
                }
                out.push(Token::Word(word));
            }
            c if c.is_whitespace() => {}
            c => {
                let mut word = String::new();
                let mut current = c;
                loop {
                    match current {
                        '\\' => {
                            if let Some(escaped) = chars.next() {
                                unescape(&mut word, escaped);
                            }
                        }
                        // `${name}`: the braces belong to the variable.
                        '$' if chars.peek() == Some(&'{') => {
                            word.push('$');
                            for c in chars.by_ref() {
                                word.push(c);
                                if c == '}' {
                                    break;
                                }
                            }
                        }
                        current => word.push(current),
                    }
                    match chars.peek() {
                        Some(&next)
                            if !next.is_whitespace() && !matches!(next, ';' | '{' | '}') =>
                        {
                            current = next;
                            chars.next();
                        }
                        _ => break,
                    }
                }
                out.push(Token::Word(word));
            }
        }
    }
    out
}

/// Appends the character `c` that followed a backslash, as nginx unescapes it.
fn unescape(word: &mut String, c: char) {
    match c {
        '"' | '\'' | '\\' => word.push(c),
        't' => word.push('\t'),
        'r' => word.push('\r'),
        'n' => word.push('\n'),
        c => {
            word.push('\\');
            word.push(c);
        }
    }
}

/// One directive, with its block when it has one.
#[derive(Debug, Clone)]
struct Directive {
    name: String,
    args: Vec<String>,
    block: Option<Vec<Directive>>,
    /// The file it was read from.
    file: Rc<str>,
}

/// The directives of one configuration text read from `file`. A stray `}` at the top is
/// ignored; a block left open ends with the text.
fn parse(text: &str, file: &Rc<str>) -> Vec<Directive> {
    let tokens = tokens(text);
    let mut at = 0;
    block(&tokens, &mut at, file, 0)
}

fn block(tokens: &[Token], at: &mut usize, file: &Rc<str>, depth: usize) -> Vec<Directive> {
    let mut out = Vec::new();
    let mut words: Vec<String> = Vec::new();
    while let Some(token) = tokens.get(*at) {
        *at += 1;
        match token {
            Token::Word(word) => words.push(word.clone()),
            Token::End => push(&mut out, std::mem::take(&mut words), None, file),
            Token::Open => {
                let inner = if depth < MAX_NESTING {
                    block(tokens, at, file, depth + 1)
                } else {
                    skip(tokens, at);
                    Vec::new()
                };
                push(&mut out, std::mem::take(&mut words), Some(inner), file);
            }
            Token::Close if depth == 0 => words.clear(),
            Token::Close => break,
        }
    }
    out
}

/// Skips the rest of a block whose `{` was just read.
fn skip(tokens: &[Token], at: &mut usize) {
    let mut open = 1_usize;
    while let Some(token) = tokens.get(*at) {
        *at += 1;
        match token {
            Token::Open => open += 1,
            Token::Close => {
                open -= 1;
                if open == 0 {
                    return;
                }
            }
            Token::Word(_) | Token::End => {}
        }
    }
}

fn push(
    out: &mut Vec<Directive>,
    words: Vec<String>,
    block: Option<Vec<Directive>>,
    file: &Rc<str>,
) {
    let mut words = words.into_iter();
    if let Some(name) = words.next() {
        out.push(Directive {
            name,
            args: words.collect(),
            block,
            file: Rc::clone(file),
        });
    }
}

/// Reads a configuration and replaces each `include` with what it names.
struct Loader<'a, F: Files> {
    files: &'a F,
    /// The entry file's directory: relative includes start there.
    base: String,
    /// Every file read so far (`None`: unreadable), parsed once.
    parsed: BTreeMap<String, Option<Rc<Vec<Directive>>>>,
    expansions: usize,
    directives: usize,
}

impl<F: Files> Loader<'_, F> {
    fn load(&mut self, path: &str) -> Option<Rc<Vec<Directive>>> {
        if let Some(done) = self.parsed.get(path) {
            return done.clone();
        }
        if self.parsed.len() >= MAX_FILES {
            return None;
        }
        let parsed = self
            .files
            .read(path)
            .map(|text| Rc::new(parse(&text, &Rc::from(path))));
        self.parsed.insert(path.to_owned(), parsed.clone());
        parsed
    }

    /// `directives` with their includes expanded; `chain` is the files being included, the
    /// entry first.
    fn expand(&mut self, directives: &[Directive], chain: &mut Vec<String>) -> Vec<Directive> {
        let mut out = Vec::new();
        for directive in directives {
            if self.directives >= MAX_DIRECTIVES {
                break;
            }
            if directive.name == "include" && directive.block.is_none() {
                let Some(pattern) = directive.args.first() else {
                    continue;
                };
                if chain.len() > MAX_INCLUDE_DEPTH {
                    continue;
                }
                for path in matching(self.files, &self.base, pattern) {
                    if chain.contains(&path) || self.expansions >= MAX_EXPANSIONS {
                        continue;
                    }
                    self.expansions += 1;
                    let Some(included) = self.load(&path) else {
                        continue;
                    };
                    chain.push(path);
                    let expanded = self.expand(&included, chain);
                    out.extend(expanded);
                    chain.pop();
                }
                continue;
            }
            self.directives += 1;
            let block = directive
                .block
                .as_ref()
                .map(|block| self.expand(block, chain));
            out.push(Directive {
                name: directive.name.clone(),
                args: directive.args.clone(),
                block,
                file: Rc::clone(&directive.file),
            });
        }
        out
    }
}

/// What a `server` block inherits from its `http` or `stream` block.
struct Context {
    /// `upstream <name> { server …; }` groups: name → addresses.
    groups: BTreeMap<String, Vec<String>>,
    root: Option<String>,
    certificate: Option<String>,
    stream: bool,
}

/// The servers of the configuration whose main file is `entry`, in file order: `http` servers
/// as sites, `stream` servers as sites with `stream` set. At most
/// [`MAX_SITES`](crate::MAX_SITES).
pub(crate) fn sites(files: &impl Files, entry: &str) -> Vec<Site> {
    let mut loader = Loader {
        files,
        base: parent(entry).to_owned(),
        parsed: BTreeMap::new(),
        expansions: 0,
        directives: 0,
    };
    let Some(top) = loader.load(entry) else {
        return Vec::new();
    };
    let tree = loader.expand(&top, &mut vec![entry.to_owned()]);
    let mut out = Vec::new();
    for directive in &tree {
        let stream = match directive.name.as_str() {
            "http" => false,
            "stream" => true,
            _ => continue,
        };
        if let Some(block) = &directive.block {
            context(block, stream, &mut out);
        }
    }
    out
}

fn context(block: &[Directive], stream: bool, out: &mut Vec<Site>) {
    let mut context = Context {
        groups: groups(block, stream),
        root: None,
        certificate: None,
        stream,
    };
    for directive in block {
        match (directive.name.as_str(), directive.args.first()) {
            ("root", Some(root)) if !stream => context.root = Some(root.clone()),
            ("ssl_certificate", Some(path)) if context.certificate.is_none() => {
                context.certificate = Some(path.clone());
            }
            _ => {}
        }
    }
    for directive in block {
        if out.len() >= MAX_SITES {
            return;
        }
        if directive.name == "server"
            && let Some(inner) = &directive.block
        {
            out.push(server(inner, &directive.file, &context));
        }
    }
}

/// The `upstream` groups of an `http` or `stream` block. `backup` and `down` servers are kept:
/// they are still where traffic can go.
fn groups(block: &[Directive], stream: bool) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for directive in block {
        if directive.name != "upstream" {
            continue;
        }
        let (Some(name), Some(inner)) = (directive.args.first(), &directive.block) else {
            continue;
        };
        let servers = inner
            .iter()
            .filter(|server| server.name == "server")
            .filter_map(|server| server.args.first())
            .map(|address| {
                if address.starts_with("unix:") || stream {
                    address.clone()
                } else {
                    with_port(address, Some(80))
                }
            })
            .take(MAX_GROUP)
            .collect();
        out.insert(name.clone(), servers);
    }
    out
}

fn server(block: &[Directive], file: &str, context: &Context) -> Site {
    let mut site = Site::in_file(file);
    site.stream = context.stream;
    let mut location_root = None;
    for directive in block {
        let first = directive.args.first().map(String::as_str);
        match (directive.name.as_str(), first) {
            ("server_name", _) if !context.stream => {
                for name in &directive.args {
                    site.add_name(name);
                }
            }
            ("listen", Some(_)) => {
                if let Some(listen) = listen(&directive.args) {
                    site.add_listen(listen);
                }
            }
            ("root", Some(root)) => site.set_root(root),
            ("ssl_certificate", Some(path)) => site.add_certificate(path),
            ("ssl", Some("on")) => site.tls = true,
            ("return", Some(_)) => {
                if let Some(target) = redirect(&directive.args) {
                    site.set_redirect(target);
                }
            }
            ("location", _) => location(directive, &mut site, context, 0, &mut location_root),
            ("if", _) => {
                if let Some(inner) = &directive.block {
                    passes(inner, None, &mut site, context);
                }
            }
            (name, Some(_)) if PASSES.contains(&name) => pass(directive, None, &mut site, context),
            _ => {}
        }
    }
    if site.listen.is_empty() && !context.stream {
        // A server without `listen` listens on port 80.
        site.add_listen(Listen::port(80, false));
    }
    if let Some(root) = location_root.as_ref().or(context.root.as_ref()) {
        site.set_root(root);
    }
    let tls = site.tls || site.listen.iter().any(|listen| listen.tls);
    if site.certificates.is_empty()
        && tls
        && let Some(path) = &context.certificate
    {
        site.add_certificate(path);
    }
    site.finish();
    site
}

/// A `location` block (and one level of `location` inside it).
fn location(
    directive: &Directive,
    site: &mut Site,
    context: &Context,
    depth: usize,
    root: &mut Option<String>,
) {
    let Some(block) = &directive.block else {
        return;
    };
    let path = directive.args.join(" ");
    for inner in block {
        match inner.name.as_str() {
            "location" if depth == 0 => location(inner, site, context, 1, root),
            "if" | "limit_except" => {
                if let Some(nested) = &inner.block {
                    passes(nested, Some(&path), site, context);
                }
            }
            "root" if path == "/" && root.is_none() => *root = inner.args.first().cloned(),
            name if PASSES.contains(&name) => pass(inner, Some(&path), site, context),
            _ => {}
        }
    }
}

fn passes(block: &[Directive], path: Option<&str>, site: &mut Site, context: &Context) {
    for inner in block {
        if PASSES.contains(&inner.name.as_str()) {
            pass(inner, path, site, context);
        }
    }
}

/// A `*_pass` directive: its target is a location's `to` and its addresses are upstreams.
fn pass(directive: &Directive, path: Option<&str>, site: &mut Site, context: &Context) {
    let Some(target) = directive.args.first() else {
        return;
    };
    if let Some(path) = path {
        site.add_location(path, target);
    }
    for upstream in upstreams(target, &context.groups) {
        site.add_upstream(&upstream);
    }
}

/// The addresses a pass target reaches: `host:port` (the scheme's port when it names none),
/// `unix:/path`, the servers of a named upstream group, or the target as written when it holds
/// a variable.
fn upstreams(target: &str, groups: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let (scheme, rest) = target
        .split_once("://")
        .map_or((None, target), |(scheme, rest)| (Some(scheme), rest));
    if let Some(socket) = rest.strip_prefix("unix:") {
        // `http://unix:/run/app.sock:/uri` names the socket up to the `:` before the URI.
        let path = if scheme.is_some() {
            socket.split_once(':').map_or(socket, |(path, _)| path)
        } else {
            socket
        };
        return vec![format!("unix:{path}")];
    }
    let host = authority(rest);
    if host.contains('$') {
        return vec![host.to_owned()];
    }
    if let Some(servers) = groups.get(host) {
        return servers.clone();
    }
    vec![with_port(host, scheme.and_then(scheme_port))]
}

/// A `listen` directive: `80`, `127.0.0.1:8080`, `[::]:443`, `localhost` (port 80),
/// `unix:/run/x.sock` (port 0), with `ssl`, `quic`, `default_server` among its flags.
fn listen(args: &[String]) -> Option<Listen> {
    let (first, flags) = args.split_first()?;
    let flag = |names: &[&str]| flags.iter().any(|flag| names.contains(&flag.as_str()));
    let (address, port) = if first.starts_with("unix:") {
        (Some(first.clone()), 0)
    } else if let Some(rest) = first.strip_prefix('[') {
        match rest.split_once("]:") {
            Some((host, port)) => (Some(format!("[{host}]")), port.parse().ok()?),
            None => (Some(first.clone()), 80),
        }
    } else if let Some((host, port)) = first.rsplit_once(':') {
        (
            Some(host.to_owned()).filter(|h| h != "*"),
            port.parse().ok()?,
        )
    } else if first.bytes().all(|b| b.is_ascii_digit()) {
        (None, first.parse().ok()?)
    } else {
        (Some(first.clone()).filter(|h| h != "*"), 80)
    };
    Some(Listen {
        address,
        port,
        tls: flag(&["ssl", "quic"]),
        default: flag(&["default_server", "default"]),
    })
}

/// The target of a server-level `return` that redirects (`return 301 https://…`).
fn redirect(args: &[String]) -> Option<&str> {
    match args {
        [code, target, ..] if matches!(code.as_str(), "301" | "302" | "303" | "307" | "308") => {
            Some(target)
        }
        [target]
            if target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("$scheme") =>
        {
            Some(target)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::rc::Rc;

    use ever_one_discovery_api::{Host, Probe};

    use super::{NginxSites, Token, parse, sites, tokens};
    use crate::certificates::tests::{SHOP, fixture, put};
    use crate::site::{Listen, Location};

    fn word(text: &str) -> Token {
        Token::Word(text.to_owned())
    }

    #[test]
    fn the_tokenizer_knows_quotes_escapes_comments_and_variables() {
        let text = r#"log_format main '$remote_addr "$request" {$status};'; # a comment { ; }
return 200 "ok\"\\;{}";
set $x ${host}_a#b;
location ~ \.php$ {}"#;
        assert_eq!(
            tokens(text),
            vec![
                word("log_format"),
                word("main"),
                word("$remote_addr \"$request\" {$status};"),
                Token::End,
                word("return"),
                word("200"),
                word("ok\"\\;{}"),
                Token::End,
                word("set"),
                word("$x"),
                word("${host}_a#b"),
                Token::End,
                word("location"),
                word("~"),
                word("\\.php$"),
                Token::Open,
                Token::Close,
            ]
        );
    }

    #[test]
    fn the_parser_builds_blocks_and_tolerates_strays() {
        let file: Rc<str> = Rc::from("/x.conf");
        let parsed = parse("} a 1; b { c 2; d { e; } } f", &file);
        assert_eq!(parsed.len(), 2, "the trailing `f` has no `;`");
        assert_eq!(parsed[0].name, "a");
        let b = parsed[1].block.as_ref().unwrap();
        assert_eq!(b[0].args, vec!["2"]);
        assert_eq!(b[1].block.as_ref().unwrap()[0].name, "e");
        assert_eq!(&*b[0].file, "/x.conf");
    }

    /// A configuration with includes, globs, groups, snippets, a loop and a stream block.
    fn config() -> BTreeMap<&'static str, &'static str> {
        [
            (
                "/etc/nginx/nginx.conf",
                r#"user www-data;  # the workers' user
worker_processes auto;
events { worker_connections 768; }
http {
    include mime.types;
    # include /etc/nginx/disabled/*.conf;
    log_format main '$remote_addr - "$request" {$status}';
    upstream app_servers {
        server 10.0.0.11:3000 weight=5;
        server 10.0.0.12:3000 backup;
        server app3.internal down;
        keepalive 16;
    }
    ssl_certificate /etc/ssl/default.pem;
    include /etc/nginx/conf.d/*.conf;
    include sites-enabled/*;
}
stream {
    upstream pg { server 10.0.0.20:5432; server 10.0.0.21:5432; }
    server { listen 5432; proxy_pass pg; }
    server { listen 6379; proxy_pass cache.internal:6379; }
}
"#,
            ),
            ("/etc/nginx/mime.types", "types { text/html html; }"),
            (
                "/etc/nginx/disabled/old.conf",
                "server { server_name disabled.example; }",
            ),
            (
                "/etc/nginx/conf.d/redirect.conf",
                "server {
    listen 80 default_server;
    listen [::]:80 default_server;
    server_name shop.example www.shop.example;
    return 301 https://$host$request_uri;
}",
            ),
            (
                "/etc/nginx/conf.d/notes.txt",
                "server { server_name notes.example; }",
            ),
            (
                "/etc/nginx/sites-enabled/shop",
                r#"server {
    listen 443 ssl default_server;
    listen [::]:443 ssl;
    http2 on;
    server_name shop.example;
    server_name "www.shop.example" shop.example;
    root /var/www/shop/public;
    ssl_certificate /etc/letsencrypt/live/shop.example/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/shop.example/privkey.pem;
    include snippets/proxy.conf;
    location / { try_files $uri $uri/ /index.php?$query_string; }
    location ~ \.php$ {
        include snippets/fastcgi-php.conf;
        fastcgi_pass unix:/run/php/php8.3-fpm.sock;
    }
    location /api/ {
        proxy_pass http://app_servers;
        location /api/admin/ { proxy_pass http://admin:s3cr3t@10.0.0.5:8080/; }
    }
    location = /health { return 200 "ok;{}"; }
}
"#,
            ),
            (
                "/etc/nginx/sites-enabled/api.conf",
                "server {
    listen 127.0.0.1:8080;
    server_name _;
    location / { proxy_pass http://$backend_host:9000; }
    location /grpc { grpc_pass grpc://127.0.0.1:50051; }
}
server {
    server_name api.example;
    location / { proxy_pass http://unix:/run/api.sock:/; }
    location /ws { proxy_pass http://localhost; }
}",
            ),
            (
                "/etc/nginx/snippets/proxy.conf",
                "proxy_set_header Host $host; include /etc/nginx/snippets/loop.conf;",
            ),
            (
                "/etc/nginx/snippets/loop.conf",
                "include /etc/nginx/snippets/proxy.conf; proxy_set_header X-Loop 1;",
            ),
        ]
        .into_iter()
        .collect()
    }

    fn location(path: &str, to: &str) -> Location {
        Location {
            path: path.into(),
            to: to.into(),
        }
    }

    #[test]
    fn servers_come_from_every_included_file_in_order() {
        let found = sites(&config(), "/etc/nginx/nginx.conf");
        let summary: Vec<(Vec<String>, Vec<u16>, &str)> = found
            .iter()
            .map(|s| {
                (
                    s.names.clone(),
                    s.listen.iter().map(|l| l.port).collect(),
                    s.file.as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    vec!["shop.example".into(), "www.shop.example".into()],
                    vec![80, 80],
                    "/etc/nginx/conf.d/redirect.conf"
                ),
                (vec![], vec![8080], "/etc/nginx/sites-enabled/api.conf"),
                (
                    vec!["api.example".into()],
                    vec![80],
                    "/etc/nginx/sites-enabled/api.conf"
                ),
                (
                    vec!["shop.example".into(), "www.shop.example".into()],
                    vec![443, 443],
                    "/etc/nginx/sites-enabled/shop"
                ),
                (vec![], vec![5432], "/etc/nginx/nginx.conf"),
                (vec![], vec![6379], "/etc/nginx/nginx.conf"),
            ],
            "commented-out and non-matching includes add nothing"
        );
    }

    #[test]
    fn a_redirect_only_server_says_where_it_sends_everyone() {
        let found = sites(&config(), "/etc/nginx/nginx.conf");
        let redirect = &found[0];
        assert_eq!(
            redirect.redirect.as_deref(),
            Some("https://$host$request_uri")
        );
        assert_eq!(
            redirect.listen,
            vec![
                Listen {
                    address: None,
                    port: 80,
                    tls: false,
                    default: true
                },
                Listen {
                    address: Some("[::]".into()),
                    port: 80,
                    tls: false,
                    default: true
                },
            ]
        );
        assert!(!redirect.uses_tls());
        assert!(
            redirect.certificates.is_empty(),
            "a plain server inherits no certificate"
        );
    }

    #[test]
    fn the_tls_server_has_its_names_root_certificate_and_upstreams() {
        let found = sites(&config(), "/etc/nginx/nginx.conf");
        let shop = &found[3];
        assert_eq!(
            shop.listen[0],
            Listen {
                address: None,
                port: 443,
                tls: true,
                default: true
            }
        );
        assert_eq!(shop.root.as_deref(), Some("/var/www/shop/public"));
        assert_eq!(
            shop.certificates,
            vec!["/etc/letsencrypt/live/shop.example/fullchain.pem"]
        );
        assert_eq!(
            shop.upstreams,
            vec![
                "unix:/run/php/php8.3-fpm.sock",
                "10.0.0.11:3000",
                "10.0.0.12:3000",
                "app3.internal:80",
                "10.0.0.5:8080",
            ],
            "the group resolves; backup and down servers stay"
        );
        assert_eq!(
            shop.locations,
            vec![
                location("~ \\.php$", "unix:/run/php/php8.3-fpm.sock"),
                location("/api/", "http://app_servers"),
                location("/api/admin/", "http://***@10.0.0.5:8080/"),
            ]
        );
    }

    #[test]
    fn a_credential_in_a_pass_url_never_reaches_the_site() {
        let found = sites(&config(), "/etc/nginx/nginx.conf");
        let text = format!("{:?}", found[3]);
        assert!(!text.contains("s3cr3t"), "{text}");
        assert!(!text.contains("admin:"), "{text}");
        // Control: the address behind the credential is there.
        assert!(text.contains("10.0.0.5:8080"), "{text}");
    }

    #[test]
    fn variables_sockets_and_scheme_ports_are_normalised() {
        let found = sites(&config(), "/etc/nginx/nginx.conf");
        let local = &found[1];
        assert!(local.names.is_empty(), "`_` is not a name");
        assert_eq!(local.listen[0].address.as_deref(), Some("127.0.0.1"));
        assert_eq!(
            local.upstreams,
            vec!["$backend_host:9000", "127.0.0.1:50051"]
        );
        let api = &found[2];
        assert_eq!(
            api.listen,
            vec![Listen::port(80, false)],
            "no listen: port 80"
        );
        assert_eq!(api.upstreams, vec!["unix:/run/api.sock", "localhost:80"]);
    }

    #[test]
    fn stream_servers_are_sites_without_names() {
        let found = sites(&config(), "/etc/nginx/nginx.conf");
        assert!(found[4].stream && found[5].stream);
        assert_eq!(found[4].upstreams, vec!["10.0.0.20:5432", "10.0.0.21:5432"]);
        assert_eq!(found[5].upstreams, vec!["cache.internal:6379"]);
        assert_eq!(found[4].locations, [] as [crate::site::Location; 0]);
    }

    #[test]
    fn includes_stop_ten_deep() {
        let mut files: BTreeMap<String, String> = BTreeMap::new();
        files.insert(
            "/etc/nginx/nginx.conf".into(),
            "http { include d1.conf; }".into(),
        );
        for depth in 1..=11 {
            files.insert(
                format!("/etc/nginx/d{depth}.conf"),
                format!(
                    "server {{ server_name level{depth}.example; }} include d{}.conf;",
                    depth + 1
                ),
            );
        }
        let files: BTreeMap<&str, &str> = files
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let names: Vec<String> = sites(&files, "/etc/nginx/nginx.conf")
            .into_iter()
            .flat_map(|s| s.names)
            .collect();
        assert_eq!(names.len(), 10);
        assert_eq!(names.last().map(String::as_str), Some("level10.example"));
    }

    #[test]
    fn a_snippet_applies_wherever_it_is_included() {
        let files: BTreeMap<&str, &str> = [
            (
                "/etc/nginx/nginx.conf",
                "http { server { server_name a.example; location / { include p.conf; } }
                        server { server_name b.example; location /b { include p.conf; } } }",
            ),
            ("/etc/nginx/p.conf", "proxy_pass http://127.0.0.1:3000;"),
        ]
        .into_iter()
        .collect();
        let found = sites(&files, "/etc/nginx/nginx.conf");
        assert_eq!(found[0].upstreams, vec!["127.0.0.1:3000"]);
        assert_eq!(found[1].upstreams, vec!["127.0.0.1:3000"]);
        assert_eq!(found[1].locations[0].path, "/b");
    }

    #[tokio::test]
    async fn the_probe_reads_the_host_and_reports_sites_and_certificates() {
        let root = fixture("nginx-probe");
        for (path, text) in config() {
            put(&root, path, text);
        }
        put(
            &root,
            "/etc/letsencrypt/live/shop.example/fullchain.pem",
            SHOP,
        );
        let host = Host::at(&root);
        let items = NginxSites.scan(&host).await.unwrap();
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "site:nginx/shop.example/80",
                "site:nginx/_/8080",
                "site:nginx/api.example/80",
                "site:nginx/shop.example/443",
                "site:nginx/_/5432",
                "site:nginx/_/6379",
                "certificate:/etc/letsencrypt/live/shop.example/fullchain.pem",
            ]
        );
        let shop = &items[3];
        assert_eq!(shop.name, "shop.example");
        assert_eq!(shop.attrs["proxy"], "nginx");
        assert_eq!(shop.attrs["tls"], true);
        assert_eq!(
            shop.attrs["certificate"],
            "/etc/letsencrypt/live/shop.example/fullchain.pem"
        );
        assert_eq!(
            shop.linked("secured_by").collect::<Vec<_>>(),
            vec!["certificate:/etc/letsencrypt/live/shop.example/fullchain.pem"]
        );
        assert_eq!(
            shop.attrs["listen"][0],
            serde_json::json!({"port": 443, "tls": true, "default": true})
        );
        assert_eq!(items[0].attrs["redirect"], "https://$host$request_uri");
        assert_eq!(items[4].name, ":5432");
        assert_eq!(items[4].attrs["stream"], true);
        assert!(!serde_json::to_string(&items).unwrap().contains("s3cr3t"));
        assert!(
            NginxSites
                .scan(&Host::at(root.join("empty")))
                .await
                .is_err()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn the_probe_falls_back_to_the_source_build_location() {
        let root = fixture("nginx-local");
        put(
            &root,
            "/usr/local/nginx/conf/nginx.conf",
            "http { include vhosts/*.conf; }",
        );
        put(
            &root,
            "/usr/local/nginx/conf/vhosts/a.conf",
            "server { listen 8081; server_name local.example; }",
        );
        let items = NginxSites.scan(&Host::at(&root)).await.unwrap();
        assert_eq!(items[0].key, "site:nginx/local.example/8081");
        assert_eq!(
            items[0].attrs["file"],
            "/usr/local/nginx/conf/vhosts/a.conf"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_enabled_site_linked_to_an_absolute_path_resolves_inside_the_root() {
        let root = fixture("nginx-links");
        put(
            &root,
            "/etc/nginx/nginx.conf",
            "http { include /etc/nginx/sites-enabled/*; }",
        );
        put(
            &root,
            "/etc/nginx/sites-available/shop",
            "server { listen 80; server_name linked.example; }",
        );
        std::fs::create_dir_all(root.join("etc/nginx/sites-enabled")).unwrap();
        std::os::unix::fs::symlink(
            "/etc/nginx/sites-available/shop",
            root.join("etc/nginx/sites-enabled/shop"),
        )
        .unwrap();
        let items = NginxSites.scan(&Host::at(&root)).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key, "site:nginx/linked.example/80");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
