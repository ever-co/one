//! The `sites.caddy` probe: every site block of `/etc/caddy/Caddyfile`.
//!
//! The Caddyfile is read the way Caddy reads it: tokens split on whitespace, `"quoted"` (with
//! `\"`) and `` `backtick` `` strings, `{ }` blocks, `#` comments, `\` line continuations, and
//! placeholders (`{$ENV}`, `{env.X}`) kept as written. A first block without an address is the
//! global options block and is skipped. `(snippet)` blocks are remembered and `import <snippet>`
//! expands them (with `{args[n]}` / `{args.n}` filled in); `import <glob>` reads more files,
//! relative to the importing file, within the same bounds as nginx: at most
//! [`MAX_FILES`](crate::MAX_FILES) files, [`MAX_INCLUDE_DEPTH`](crate::MAX_INCLUDE_DEPTH) deep.
//! A Caddyfile holding a single site may leave out the braces.

use std::collections::BTreeMap;
use std::rc::Rc;

use async_trait::async_trait;
use ever_one_discovery_api::{Host, Item, Probe, Skip};

use crate::files::{Files, authority, clip, matching, parent, with_port};
use crate::site::{Listen, Site, items};
use crate::{MAX_FILES, MAX_INCLUDE_DEPTH, MAX_SITES};

/// Where Caddy's configuration is.
const ENTRY: &str = "/etc/caddy/Caddyfile";

/// How deep blocks nest before the rest of a block is skipped.
const MAX_NESTING: usize = 32;

/// The most lines (directives) one scan walks, imports and snippets counted each time.
const MAX_NODES: usize = 200_000;

/// The most times files or snippets are imported in one scan.
const MAX_EXPANSIONS: usize = 4_000;

/// Reports Caddy's sites (`site` items with `proxy: "caddy"`) and the certificate files they
/// name. Skips when `/etc/caddy/Caddyfile` does not exist.
#[derive(Debug, Clone, Copy, Default)]
pub struct CaddySites;

#[async_trait]
impl Probe for CaddySites {
    fn id(&self) -> &'static str {
        "sites.caddy"
    }

    async fn scan(&self, host: &Host) -> Result<Vec<Item>, Skip> {
        if !host.is_file(ENTRY) {
            return Err(Skip::because("no /etc/caddy/Caddyfile on this host"));
        }
        let found = sites(host, ENTRY);
        Ok(items("caddy", self.id(), &found, host))
    }
}

/// One token of a Caddyfile.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    text: String,
    /// The logical line it starts on (a continued line keeps its number).
    line: usize,
    /// Not quoted: only a bare `{` or `}` opens or closes a block.
    bare: bool,
}

impl Token {
    fn is(&self, text: &str) -> bool {
        self.bare && self.text == text
    }
}

/// Where a `\` at `at` continues the line: the index after the line end, when it does.
fn continuation(chars: &[char], at: usize) -> Option<usize> {
    let mut next = at + 1;
    if chars.get(next) == Some(&'\r') {
        next += 1;
    }
    (chars.get(next) == Some(&'\n')).then_some(next + 1)
}

/// The tokens of a Caddyfile text.
fn tokens(text: &str) -> Vec<Token> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut line = 1;
    let mut at = 0;
    while let Some(&c) = chars.get(at) {
        if c == '\\'
            && let Some(next) = continuation(&chars, at)
        {
            at = next;
            continue;
        }
        match c {
            '\n' => {
                line += 1;
                at += 1;
            }
            c if c.is_whitespace() => at += 1,
            '#' => {
                while chars.get(at).is_some_and(|c| *c != '\n') {
                    at += 1;
                }
            }
            '"' | '`' => {
                let start = line;
                let mut word = String::new();
                at += 1;
                while let Some(&next) = chars.get(at) {
                    at += 1;
                    if c == '"' && next == '\\' && chars.get(at) == Some(&'"') {
                        word.push('"');
                        at += 1;
                    } else if next == c {
                        break;
                    } else {
                        if next == '\n' {
                            line += 1;
                        }
                        word.push(next);
                    }
                }
                out.push(Token {
                    text: word,
                    line: start,
                    bare: false,
                });
            }
            _ => {
                let mut word = String::new();
                while let Some(&next) = chars.get(at) {
                    if next.is_whitespace() || (next == '\\' && continuation(&chars, at).is_some())
                    {
                        break;
                    }
                    word.push(next);
                    at += 1;
                }
                out.push(Token {
                    text: word,
                    line,
                    bare: true,
                });
            }
        }
    }
    out
}

/// One line of a Caddyfile (a directive, an address list, a matcher) and its block.
#[derive(Debug, Clone)]
struct Node {
    args: Vec<String>,
    block: Option<Vec<Node>>,
    /// The file it was read from.
    file: Rc<str>,
}

/// The lines of one Caddyfile text read from `file`.
fn parse(text: &str, file: &Rc<str>) -> Vec<Node> {
    let tokens = tokens(text);
    let mut at = 0;
    nodes(&tokens, &mut at, file, 0)
}

fn nodes(tokens: &[Token], at: &mut usize, file: &Rc<str>, depth: usize) -> Vec<Node> {
    let mut out = Vec::new();
    while let Some(first) = tokens.get(*at) {
        if first.is("}") {
            *at += 1;
            if depth == 0 {
                continue;
            }
            return out;
        }
        let line = first.line;
        let mut args = Vec::new();
        let mut block = None;
        while let Some(token) = tokens.get(*at) {
            if token.line != line || token.is("}") {
                break;
            }
            *at += 1;
            if token.is("{") {
                block = Some(if depth < MAX_NESTING {
                    nodes(tokens, at, file, depth + 1)
                } else {
                    skip(tokens, at);
                    Vec::new()
                });
                break;
            }
            args.push(token.text.clone());
        }
        out.push(Node {
            args,
            block,
            file: Rc::clone(file),
        });
    }
    out
}

/// Skips the rest of a block whose `{` was just read.
fn skip(tokens: &[Token], at: &mut usize) {
    let mut open = 1_usize;
    while let Some(token) = tokens.get(*at) {
        *at += 1;
        if token.is("{") {
            open += 1;
        } else if token.is("}") {
            open -= 1;
            if open == 0 {
                return;
            }
        }
    }
}

/// `nodes` with `{args[n]}` and `{args.n}` replaced by the import's arguments.
fn substitute(nodes: &[Node], args: &[String]) -> Vec<Node> {
    nodes
        .iter()
        .map(|node| Node {
            args: node
                .args
                .iter()
                .map(|word| {
                    let mut word = word.clone();
                    if word.contains("{args") {
                        for (n, value) in args.iter().enumerate() {
                            word = word
                                .replace(&format!("{{args[{n}]}}"), value)
                                .replace(&format!("{{args.{n}}}"), value);
                        }
                    }
                    word
                })
                .collect(),
            block: node.block.as_ref().map(|block| substitute(block, args)),
            file: Rc::clone(&node.file),
        })
        .collect()
}

/// Whether a word is a request matcher: `*`, a path, or a named matcher.
fn is_matcher(word: &str) -> bool {
    word == "*" || word.starts_with('/') || word.starts_with('@')
}

/// Reads a Caddyfile with its imports and snippets.
struct Reader<'a, F: Files> {
    files: &'a F,
    parsed: BTreeMap<String, Option<Rc<Vec<Node>>>>,
    snippets: BTreeMap<String, Vec<Node>>,
    expansions: usize,
    nodes: usize,
}

/// What one site block says, while it is being walked.
struct Walk {
    site: Site,
    proxied: bool,
    served: bool,
    redirect: Option<String>,
    bind: Option<String>,
}

impl<F: Files> Reader<'_, F> {
    fn load(&mut self, path: &str) -> Option<Rc<Vec<Node>>> {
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

    /// What `import <target> <args…>` in `file` brings in: a snippet, or the files the glob
    /// names, each labelled for loop detection.
    fn imports(
        &mut self,
        file: &str,
        target: &str,
        args: &[String],
        chain: &[String],
    ) -> Vec<(String, Vec<Node>)> {
        if chain.len() > MAX_INCLUDE_DEPTH {
            return Vec::new();
        }
        if let Some(snippet) = self.snippets.get(target) {
            let label = format!("({target})");
            if chain.contains(&label) || self.expansions >= MAX_EXPANSIONS {
                return Vec::new();
            }
            self.expansions += 1;
            return vec![(label, substitute(snippet, args))];
        }
        let mut out = Vec::new();
        for path in matching(self.files, parent(file), target) {
            if chain.contains(&path) || self.expansions >= MAX_EXPANSIONS {
                continue;
            }
            self.expansions += 1;
            if let Some(nodes) = self.load(&path) {
                out.push((path, substitute(&nodes, args)));
            }
        }
        out
    }

    /// The top level with its imports expanded and its snippets taken out.
    fn flatten(&mut self, nodes: &[Node], chain: &mut Vec<String>, out: &mut Vec<Node>) {
        for node in nodes {
            if self.nodes >= MAX_NODES {
                return;
            }
            self.nodes += 1;
            match (node.args.as_slice(), &node.block) {
                ([import, target, args @ ..], None) if import == "import" => {
                    for (label, nodes) in self.imports(&node.file, target, args, chain) {
                        chain.push(label);
                        self.flatten(&nodes, chain, out);
                        chain.pop();
                    }
                }
                ([name], Some(block))
                    if name.len() > 2 && name.starts_with('(') && name.ends_with(')') =>
                {
                    self.snippets
                        .insert(name[1..name.len() - 1].to_owned(), block.clone());
                }
                _ => out.push(node.clone()),
            }
        }
    }

    /// The site with the addresses `addresses` and the directives `directives`.
    fn site(&mut self, addresses: &[String], directives: &[Node], file: &str) -> Site {
        let mut walk = Walk {
            site: Site::in_file(file),
            proxied: false,
            served: false,
            redirect: None,
            bind: None,
        };
        for text in addresses
            .iter()
            .flat_map(|word| word.split(','))
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            let (name, listen) = address(text);
            if let Some(name) = name {
                walk.site.add_name(name);
            }
            walk.site.add_listen(listen);
        }
        self.walk(directives, None, &mut walk, &mut vec![file.to_owned()]);
        if !walk.proxied
            && !walk.served
            && let Some(target) = &walk.redirect
        {
            walk.site.set_redirect(target);
        }
        if let Some(bind) = &walk.bind {
            for listen in &mut walk.site.listen {
                listen.address = Some(clip(bind));
            }
        }
        walk.site.finish();
        walk.site
    }

    /// The directives of a site, or of a `handle`/`handle_path`/`route` inside it, whose
    /// requests match `path`.
    fn walk(
        &mut self,
        nodes: &[Node],
        path: Option<&str>,
        walk: &mut Walk,
        chain: &mut Vec<String>,
    ) {
        for node in nodes {
            if self.nodes >= MAX_NODES {
                return;
            }
            self.nodes += 1;
            let Some((name, args)) = node.args.split_first() else {
                continue;
            };
            match name.as_str() {
                "import" => {
                    let Some((target, rest)) = args.split_first() else {
                        continue;
                    };
                    for (label, nodes) in self.imports(&node.file, target, rest, chain) {
                        chain.push(label);
                        self.walk(&nodes, path, walk, chain);
                        chain.pop();
                    }
                }
                "handle" | "handle_path" | "route" => {
                    if let Some(block) = &node.block {
                        let inner = args
                            .first()
                            .map(String::as_str)
                            .filter(|word| is_matcher(word))
                            .or(path);
                        self.walk(block, inner, walk, chain);
                    }
                }
                "reverse_proxy" => proxy(args, node.block.as_deref(), path, walk, true),
                "php_fastcgi" => proxy(args, node.block.as_deref(), path, walk, false),
                "root" => {
                    let root = match args {
                        [matcher, root, ..] if is_matcher(matcher) => Some(root),
                        [root, ..] => Some(root),
                        [] => None,
                    };
                    if let Some(root) = root {
                        walk.site.set_root(root);
                    }
                }
                "file_server" => walk.served = true,
                "redir" => {
                    if walk.redirect.is_none() {
                        walk.redirect = redirect(args);
                    }
                }
                "tls" => match args {
                    [internal, ..] if internal == "internal" => walk.site.tls_internal = true,
                    // `tls <cert> <key>`: the key file is never read.
                    [certificate, _key, ..] => walk.site.add_certificate(certificate),
                    _ => {}
                },
                "bind" => walk.bind = args.first().cloned(),
                _ => {}
            }
        }
    }
}

/// The sites of the Caddyfile at `entry`, in file order. At most
/// [`MAX_SITES`](crate::MAX_SITES).
pub(crate) fn sites(files: &impl Files, entry: &str) -> Vec<Site> {
    let mut reader = Reader {
        files,
        parsed: BTreeMap::new(),
        snippets: BTreeMap::new(),
        expansions: 0,
        nodes: 0,
    };
    let Some(top) = reader.load(entry) else {
        return Vec::new();
    };
    let mut flat = Vec::new();
    reader.flatten(&top, &mut vec![entry.to_owned()], &mut flat);
    let mut rest: &[Node] = &flat;
    if let Some((first, after)) = rest.split_first()
        && first.args.is_empty()
        && first.block.is_some()
    {
        // The global options block.
        rest = after;
    }
    let mut out = Vec::new();
    match rest.split_first() {
        // A single site without braces: its address line, then its directives.
        Some((first, directives)) if first.block.is_none() && !first.args.is_empty() => {
            out.push(reader.site(&first.args, directives, &first.file));
        }
        _ => {
            for node in rest {
                if out.len() >= MAX_SITES {
                    break;
                }
                if let Some(block) = &node.block
                    && !node.args.is_empty()
                {
                    out.push(reader.site(&node.args, block, &node.file));
                }
            }
        }
    }
    out
}

/// `reverse_proxy [matcher] <upstreams…> [{ to <upstreams…> }]` or
/// `php_fastcgi [matcher] <upstream>`.
fn proxy(args: &[String], block: Option<&[Node]>, path: Option<&str>, walk: &mut Walk, http: bool) {
    let (matcher, targets) = match args.split_first() {
        Some((first, rest)) if is_matcher(first) => (Some(first.as_str()), rest),
        _ => (None, args),
    };
    let mut targets: Vec<&str> = targets.iter().map(String::as_str).collect();
    for node in block.unwrap_or_default() {
        if let Some((to, more)) = node.args.split_first()
            && to == "to"
        {
            targets.extend(more.iter().map(String::as_str));
        }
    }
    if targets.is_empty() {
        return;
    }
    walk.proxied = true;
    walk.site
        .add_location(matcher.or(path).unwrap_or("/"), &targets.join(" "));
    for target in targets {
        walk.site.add_upstream(&upstream(target, http));
    }
}

/// An upstream as Caddy writes it, normalised: `http://`, `https://` and `h2c://` stripped,
/// `unix//path` as `unix:/path`, `:8080` as `localhost:8080`, the scheme's port added for
/// `reverse_proxy` (`http`). Placeholders are kept as written.
fn upstream(target: &str, http: bool) -> String {
    if target.contains('{') {
        return target.to_owned();
    }
    if let Some(path) = target.strip_prefix("unix/") {
        return format!("unix:{path}");
    }
    let (scheme, rest) = target
        .split_once("://")
        .map_or((None, target), |(scheme, rest)| (Some(scheme), rest));
    let host = authority(rest);
    let host = if host.starts_with(':') {
        format!("localhost{host}")
    } else {
        host.to_owned()
    };
    if !http {
        return host;
    }
    with_port(&host, Some(if scheme == Some("https") { 443 } else { 80 }))
}

/// The target of `redir [matcher] <to> [code]`.
fn redirect(args: &[String]) -> Option<String> {
    let is_code = |word: &str| {
        word.bytes().all(|b| b.is_ascii_digit())
            || matches!(word, "permanent" | "temporary" | "html")
    };
    match args {
        [first, second, ..] if is_matcher(first) && !is_code(second) => Some(second.clone()),
        [first, ..] => Some(first.clone()),
        [] => None,
    }
}

/// A site address: its name, and how it listens. `http://` or an explicit port 80 means plain
/// HTTP on that port; any other host is served with TLS (443 unless a port is given); a bare
/// `:port` listens on that port, with TLS only on 443.
fn address(text: &str) -> (Option<&str>, Listen) {
    let (scheme, rest) = text
        .split_once("://")
        .map_or((None, text), |(scheme, rest)| (Some(scheme), rest));
    let host_port = rest.split('/').next().unwrap_or(rest);
    let (host, port) = if let Some(port) = host_port.strip_prefix(':') {
        ("", Some(port))
    } else if host_port.starts_with('[') {
        match host_port.split_once("]:") {
            Some((host, port)) => (&host_port[..=host.len()], Some(port)),
            None => (host_port, None),
        }
    } else {
        match host_port.rsplit_once(':') {
            Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                (host, Some(port))
            }
            _ => (host_port, None),
        }
    };
    let port: Option<u16> = port.map(|port| port.parse().unwrap_or(0));
    let (port, tls) = match (scheme.map(str::to_ascii_lowercase).as_deref(), port) {
        (Some("http"), port) => (port.unwrap_or(80), false),
        (Some(_), port) => (port.unwrap_or(443), true),
        (None, Some(port)) if host.is_empty() => (port, port == 443),
        (None, Some(port)) => (port, port != 80),
        (None, None) => (443, true),
    };
    ((!host.is_empty()).then_some(host), Listen::port(port, tls))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::rc::Rc;

    use ever_one_discovery_api::{Host, Probe};

    use super::{CaddySites, address, parse, sites, tokens};
    use crate::certificates::tests::{API, fixture, put};
    use crate::site::{Listen, Location};

    fn location(path: &str, to: &str) -> Location {
        Location {
            path: path.into(),
            to: to.into(),
        }
    }

    #[test]
    fn the_tokenizer_knows_quotes_backticks_comments_and_continuations() {
        let text = "a \"b \\\"c\\\" d\" `e \"f\"` # comment {\nx {$HOST} \\\n  y\r\nz";
        let found: Vec<(String, usize, bool)> = tokens(text)
            .into_iter()
            .map(|t| (t.text, t.line, t.bare))
            .collect();
        assert_eq!(
            found,
            vec![
                ("a".into(), 1, true),
                ("b \"c\" d".into(), 1, false),
                ("e \"f\"".into(), 1, false),
                ("x".into(), 2, true),
                ("{$HOST}".into(), 2, true),
                ("y".into(), 2, true),
                ("z".into(), 3, true),
            ]
        );
    }

    #[test]
    fn the_parser_groups_lines_and_blocks() {
        let file: Rc<str> = Rc::from("/Caddyfile");
        let parsed = parse(
            "{\n  email a@b\n}\nexample.com {\n  handle /x {\n    respond 1\n  }\n}\n}",
            &file,
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].args, [] as [String; 0]);
        assert_eq!(
            parsed[0].block.as_ref().unwrap()[0].args,
            vec!["email", "a@b"]
        );
        let site = parsed[1].block.as_ref().unwrap();
        assert_eq!(site[0].args, vec!["handle", "/x"]);
        assert_eq!(
            site[0].block.as_ref().unwrap()[0].args,
            vec!["respond", "1"]
        );
    }

    #[test]
    fn addresses_name_the_site_and_its_listeners() {
        let cases = [
            ("example.com", Some("example.com"), 443, true),
            ("https://a.com", Some("a.com"), 443, true),
            ("http://b.com", Some("b.com"), 80, false),
            ("http://b.com:8080", Some("b.com"), 8080, false),
            ("a.com:8443", Some("a.com"), 8443, true),
            ("a.com:80", Some("a.com"), 80, false),
            (":8080", None, 8080, false),
            (":443", None, 443, true),
            ("*.example.com", Some("*.example.com"), 443, true),
            ("example.com/api/*", Some("example.com"), 443, true),
            (
                "{$DOMAIN:localhost}",
                Some("{$DOMAIN:localhost}"),
                443,
                true,
            ),
            ("[::1]:8443", Some("[::1]"), 8443, true),
        ];
        for (text, name, port, tls) in cases {
            assert_eq!(address(text), (name, Listen::port(port, tls)), "{text}");
        }
    }

    /// A Caddyfile with global options, snippets, imports and several kinds of sites.
    fn config() -> BTreeMap<&'static str, &'static str> {
        [
            (
                "/etc/caddy/Caddyfile",
                r#"# Global options: not a site.
{
	email ops@shop.example
	admin off
}

(proxy_headers) {
	header_up X-Real-IP "{remote_host}"
}

(app) {
	reverse_proxy {args[0]} {
		import proxy_headers
	}
}

shop.example, www.shop.example {
	root * /srv/shop/public
	encode gzip
	handle_path /api/* {
		reverse_proxy 10.0.0.11:3000 10.0.0.12:3000 http://admin:s3cr3t@10.0.0.13:3000 {
			lb_policy round_robin
			to 10.0.0.14:3000
		}
	}
	handle {
		php_fastcgi unix//run/php/php8.3-fpm.sock
		file_server
	}
	tls /etc/caddy/certs/shop.pem /etc/caddy/certs/shop.key
}

http://old.example :8080 {
	redir https://shop.example{uri} permanent
}

internal.example {
	tls internal
	bind 10.0.0.2
	import app localhost:9000
	reverse_proxy /ws/* h2c://127.0.0.1:9001 \
		https://backend.internal
}

import sites/*.caddy
"#,
            ),
            (
                "/etc/caddy/sites/api.caddy",
                "api.example {\n\treverse_proxy @websockets :4000\n\treverse_proxy {$API_UPSTREAM}\n}\n",
            ),
            ("/etc/caddy/sites/notes.txt", "notes.example {\n}\n"),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn sites_come_in_order_without_the_global_block_or_snippets() {
        let found = sites(&config(), "/etc/caddy/Caddyfile");
        let names: Vec<Vec<String>> = found.iter().map(|s| s.names.clone()).collect();
        assert_eq!(
            names,
            vec![
                vec!["shop.example".to_owned(), "www.shop.example".to_owned()],
                vec!["old.example".to_owned()],
                vec!["internal.example".to_owned()],
                vec!["api.example".to_owned()],
            ]
        );
        assert_eq!(found[3].file, "/etc/caddy/sites/api.caddy");
        assert_eq!(found[0].file, "/etc/caddy/Caddyfile");
    }

    #[test]
    fn handles_proxies_fastcgi_and_root_are_read() {
        let found = sites(&config(), "/etc/caddy/Caddyfile");
        let shop = &found[0];
        assert_eq!(shop.listen, vec![Listen::port(443, true)]);
        assert_eq!(shop.root.as_deref(), Some("/srv/shop/public"));
        assert_eq!(
            shop.upstreams,
            vec![
                "10.0.0.11:3000",
                "10.0.0.12:3000",
                "10.0.0.13:3000",
                "10.0.0.14:3000",
                "unix:/run/php/php8.3-fpm.sock",
            ]
        );
        assert_eq!(
            shop.locations,
            vec![
                location(
                    "/api/*",
                    "10.0.0.11:3000 10.0.0.12:3000 http://***@10.0.0.13:3000 10.0.0.14:3000"
                ),
                location("/", "unix//run/php/php8.3-fpm.sock"),
            ]
        );
        assert_eq!(shop.certificates, vec!["/etc/caddy/certs/shop.pem"]);
        assert_eq!(shop.redirect, None);
        let text = format!("{shop:?}");
        assert!(
            !text.contains("s3cr3t") && !text.contains("shop.key"),
            "{text}"
        );
        assert!(text.contains("10.0.0.13:3000"), "control: {text}");
    }

    #[test]
    fn a_redirect_only_site_and_plain_listeners() {
        let found = sites(&config(), "/etc/caddy/Caddyfile");
        let old = &found[1];
        assert_eq!(
            old.listen,
            vec![Listen::port(80, false), Listen::port(8080, false)]
        );
        assert_eq!(old.redirect.as_deref(), Some("https://shop.example{uri}"));
        assert!(!old.uses_tls());
    }

    #[test]
    fn snippets_with_arguments_tls_internal_bind_and_continuations() {
        let found = sites(&config(), "/etc/caddy/Caddyfile");
        let internal = &found[2];
        assert!(internal.tls_internal);
        assert_eq!(
            internal.upstreams,
            vec!["localhost:9000", "127.0.0.1:9001", "backend.internal:443"]
        );
        assert_eq!(
            internal.locations,
            vec![
                location("/", "localhost:9000"),
                location("/ws/*", "h2c://127.0.0.1:9001 https://backend.internal"),
            ]
        );
        assert_eq!(internal.listen[0].address.as_deref(), Some("10.0.0.2"));
        let api = &found[3];
        assert_eq!(api.upstreams, vec!["localhost:4000", "{$API_UPSTREAM}"]);
        assert_eq!(api.locations[0], location("@websockets", ":4000"));
    }

    #[test]
    fn a_single_site_may_leave_out_its_braces() {
        let files: BTreeMap<&str, &str> = [(
            "/etc/caddy/Caddyfile",
            "{\n\tauto_https off\n}\n\nhttp://blog.example\n\nroot * /srv/blog\nfile_server\nreverse_proxy /admin/* 127.0.0.1:2368\n",
        )]
        .into_iter()
        .collect();
        let found = sites(&files, "/etc/caddy/Caddyfile");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].names, vec!["blog.example"]);
        assert_eq!(found[0].listen, vec![Listen::port(80, false)]);
        assert_eq!(found[0].root.as_deref(), Some("/srv/blog"));
        assert_eq!(found[0].upstreams, vec!["127.0.0.1:2368"]);
    }

    #[test]
    fn an_import_loop_ends() {
        let files: BTreeMap<&str, &str> = [
            ("/etc/caddy/Caddyfile", "import a.caddy\n"),
            ("/etc/caddy/a.caddy", "import b.caddy\na.example {\n}\n"),
            (
                "/etc/caddy/b.caddy",
                "import a.caddy\n(s) {\n\timport s\n}\nb.example {\n\timport s\n}\n",
            ),
        ]
        .into_iter()
        .collect();
        let names: Vec<String> = sites(&files, "/etc/caddy/Caddyfile")
            .into_iter()
            .flat_map(|s| s.names)
            .collect();
        assert_eq!(names, vec!["b.example", "a.example"]);
    }

    #[tokio::test]
    async fn the_probe_reads_the_host_and_reports_sites_and_certificates() {
        let root = fixture("caddy-probe");
        for (path, text) in config() {
            put(&root, path, text);
        }
        put(&root, "/etc/caddy/certs/shop.pem", API);
        put(
            &root,
            "/etc/caddy/certs/shop.key",
            "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
        );
        let host = Host::at(&root);
        let items = CaddySites.scan(&host).await.unwrap();
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "site:caddy/shop.example/443",
                "site:caddy/old.example/80,8080",
                "site:caddy/internal.example/443",
                "site:caddy/api.example/443",
                "certificate:/etc/caddy/certs/shop.pem",
            ]
        );
        assert_eq!(items[0].attrs["proxy"], "caddy");
        assert_eq!(
            items[0].linked("secured_by").collect::<Vec<_>>(),
            vec!["certificate:/etc/caddy/certs/shop.pem"]
        );
        assert_eq!(items[2].attrs["tls_internal"], true);
        assert_eq!(items[2].attrs["listen"][0]["address"], "10.0.0.2");
        assert_eq!(items[4].name, "api.example");
        assert!(
            CaddySites
                .scan(&Host::at(root.join("empty")))
                .await
                .is_err()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
