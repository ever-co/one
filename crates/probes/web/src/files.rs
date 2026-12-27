//! Reading configuration trees: the [`Files`] seam the parsers read through, host paths, and the
//! `*`/`?` globs of `include` and `import` patterns.

use ever_one_discovery_api::Host;

use crate::MAX_TEXT;

/// What a configuration reader needs from a host: a file's text and a directory's names. The
/// probes pass a [`Host`]; the parsers' tests pass a map of paths to texts.
pub(crate) trait Files {
    /// The text of the file `path`; `None` when it is not a readable file.
    fn read(&self, path: &str) -> Option<String>;

    /// The names in the directory `dir`, sorted; empty when it is not a readable directory.
    fn list(&self, dir: &str) -> Vec<String>;
}

impl Files for Host {
    fn read(&self, path: &str) -> Option<String> {
        Self::read(self, path)
    }

    fn list(&self, dir: &str) -> Vec<String> {
        Self::list(self, dir)
    }
}

#[cfg(test)]
impl Files for std::collections::BTreeMap<&str, &str> {
    fn read(&self, path: &str) -> Option<String> {
        self.get(path).map(|text| (*text).to_owned())
    }

    fn list(&self, dir: &str) -> Vec<String> {
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        let mut names: Vec<String> = self
            .keys()
            .filter_map(|path| path.strip_prefix(prefix.as_str()))
            .map(|rest| rest.split('/').next().unwrap_or(rest).to_owned())
            .collect();
        names.sort();
        names.dedup();
        names
    }
}

/// The directory part of a host path: `/etc/nginx` for `/etc/nginx/nginx.conf`, `/` for `/x`.
pub(crate) fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(at) => &path[..at],
        None => "",
    }
}

/// The last segment of a host path.
pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `path` made absolute against the directory `base`, with `.`, `..` and repeated slashes folded.
pub(crate) fn absolute(base: &str, path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{}/{path}", base.trim_end_matches('/'))
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// The files an include pattern names, made absolute against `base`. `*` and `?` match in the
/// last segment only (`/etc/nginx/sites-enabled/*`, `conf.d/*.conf`); the matches come sorted.
/// A pattern without a wildcard names itself, whether or not the file exists.
pub(crate) fn matching(files: &impl Files, base: &str, pattern: &str) -> Vec<String> {
    let path = absolute(base, pattern);
    let dir = parent(&path).to_owned();
    let last = file_name(&path);
    if !last.contains(['*', '?']) {
        return vec![path];
    }
    files
        .list(&dir)
        .into_iter()
        .filter(|name| glob(last, name))
        .map(|name| absolute(&dir, &name))
        .collect()
}

/// Whether `name` matches the shell pattern `pattern` (`*` any run, `?` one character). As in a
/// shell, a wildcard does not match a leading dot.
pub(crate) fn glob(pattern: &str, name: &str) -> bool {
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((at, from)) => {
                    p = at + 1;
                    n = from + 1;
                    star = Some((at, from + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// `text` cut to [`MAX_TEXT`] characters.
pub(crate) fn clip(text: &str) -> String {
    text.chars().take(MAX_TEXT).collect()
}

/// Whether `authority` (`host:port`, `[v6]:port`, `host`) names a port.
pub(crate) fn has_port(authority: &str) -> bool {
    if authority.starts_with('[') {
        authority.contains("]:")
    } else {
        authority.contains(':')
    }
}

/// `authority` with `port` appended when it names none.
pub(crate) fn with_port(authority: &str, port: Option<u16>) -> String {
    match port {
        Some(port) if !authority.is_empty() && !has_port(authority) => {
            format!("{authority}:{port}")
        }
        _ => authority.to_owned(),
    }
}

/// The port a URL scheme implies.
pub(crate) fn scheme_port(scheme: &str) -> Option<u16> {
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "ws" | "h2c" | "grpc" => Some(80),
        "https" | "wss" | "h2" | "grpcs" => Some(443),
        "ajp" => Some(8009),
        _ => None,
    }
}

/// The authority of `rest` (what follows `scheme://`): up to the first `/`, `?` or `#`, without
/// a user-info part.
pub(crate) fn authority(rest: &str) -> &str {
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{absolute, authority, glob, matching, parent, with_port};

    #[test]
    fn paths_are_folded_and_split() {
        assert_eq!(
            absolute("/etc/nginx", "conf.d/a.conf"),
            "/etc/nginx/conf.d/a.conf"
        );
        assert_eq!(absolute("/etc/nginx/", "/etc/x/../y//z"), "/etc/y/z");
        assert_eq!(absolute("/etc/nginx", "./a"), "/etc/nginx/a");
        assert_eq!(parent("/etc/nginx/nginx.conf"), "/etc/nginx");
        assert_eq!(parent("/x"), "/");
    }

    #[test]
    fn globs_match_like_a_shell() {
        assert!(glob("*.conf", "default.conf"));
        assert!(!glob("*.conf", "default.conf.bak"));
        assert!(glob("*", "shop"));
        assert!(!glob("*", ".hidden"), "a wildcard skips dot files");
        assert!(glob("site-?.conf", "site-a.conf"));
        assert!(!glob("site-?.conf", "site-ab.conf"));
        assert!(glob("a*b*c", "aXXbYYc"));
        assert!(!glob("a*b*c", "aXXbYY"));
    }

    #[test]
    fn a_pattern_lists_its_directory_in_order() {
        let files: BTreeMap<&str, &str> = [
            ("/etc/nginx/conf.d/b.conf", ""),
            ("/etc/nginx/conf.d/a.conf", ""),
            ("/etc/nginx/conf.d/a.conf.off", ""),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            matching(&files, "/etc/nginx", "conf.d/*.conf"),
            vec!["/etc/nginx/conf.d/a.conf", "/etc/nginx/conf.d/b.conf"]
        );
        assert_eq!(
            matching(&files, "/etc/nginx", "/etc/nginx/mime.types"),
            vec!["/etc/nginx/mime.types"]
        );
    }

    #[test]
    fn authorities_lose_user_info_and_gain_ports() {
        assert_eq!(authority("u:p@db:5432/x"), "db:5432");
        assert_eq!(authority("app?x=1"), "app");
        assert_eq!(with_port("app", Some(80)), "app:80");
        assert_eq!(with_port("[::1]", Some(443)), "[::1]:443");
        assert_eq!(with_port("[::1]:8080", Some(443)), "[::1]:8080");
        assert_eq!(with_port("php", None), "php");
    }
}
