//! Git's smart-HTTP ref advertisement, parsed in Rust (spec 029 / H08 decision 11: the control
//! plane never shells out to `git`).
//!
//! `GET <repository>/info/refs?service=git-upload-pack` answers a stream of **pkt-lines**: four
//! hex digits of length (counting themselves) and a payload, `0000` being a flush. The first
//! section announces the service; the second lists `<object id> <ref name>`, the first line also
//! carrying the capabilities after a NUL (among them `symref=HEAD:refs/heads/<default>`), and a
//! tag's peeled commit as `<ref>^{}`.
//!
//! Only the advertisement is read: no object is ever fetched here.

use std::collections::BTreeMap;

/// The most refs an advertisement may list before it is refused.
pub(crate) const REFS_MAX: usize = 100_000;

/// What a repository advertises.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Advertised {
    /// The branch `HEAD` points at (`main`), when the server says.
    pub(crate) default_branch: Option<String>,
    /// Branch → commit.
    pub(crate) branches: BTreeMap<String, String>,
    /// Tag → commit (the peeled commit for an annotated tag), in the order advertised.
    pub(crate) tags: Vec<(String, String)>,
}

impl Advertised {
    /// The commit a ref names: `refs/heads/x`, `refs/tags/x`, a bare branch or tag name, or a
    /// commit id some ref points at.
    pub(crate) fn resolve(&self, git_ref: &str) -> Option<String> {
        let tag = |name: &str| {
            self.tags
                .iter()
                .find(|(t, _)| t == name)
                .map(|(_, sha)| sha.clone())
        };
        if let Some(branch) = git_ref.strip_prefix("refs/heads/") {
            return self.branches.get(branch).cloned();
        }
        if let Some(name) = git_ref.strip_prefix("refs/tags/") {
            return tag(name);
        }
        self.branches
            .get(git_ref)
            .cloned()
            .or_else(|| tag(git_ref))
            .or_else(|| {
                // A commit id is known only when a ref points at it: nothing else is listed.
                let known = self.branches.values().any(|sha| sha == git_ref)
                    || self.tags.iter().any(|(_, sha)| sha == git_ref);
                known.then(|| git_ref.to_owned())
            })
    }
}

fn is_object_id(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Splits a pkt-line stream into payloads; `None` marks a flush. An error names what is wrong.
fn packets(mut bytes: &[u8]) -> Result<Vec<Option<&[u8]>>, String> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let Some(head) = bytes.get(..4) else {
            return Err("a packet shorter than its length prefix".into());
        };
        let len = std::str::from_utf8(head)
            .ok()
            .and_then(|h| usize::from_str_radix(h, 16).ok())
            .ok_or("a length prefix that is not four hex digits")?;
        match len {
            0 => {
                out.push(None);
                bytes = &bytes[4..];
            }
            // 0001 (delimiter) and 0002 (response end) belong to protocol v2, which is not asked for.
            1..=3 => return Err("a protocol v2 packet in a v0 advertisement".into()),
            _ => {
                let Some(payload) = bytes.get(4..len) else {
                    return Err("a packet longer than the answer".into());
                };
                out.push(Some(payload));
                bytes = &bytes[len..];
            }
        }
    }
    Ok(out)
}

/// Parses a `git-upload-pack` advertisement.
///
/// # Errors
/// A sentence naming what is not a ref advertisement.
pub(crate) fn parse(bytes: &[u8]) -> Result<Advertised, String> {
    let mut out = Advertised::default();
    let mut peeled: BTreeMap<String, String> = BTreeMap::new();
    let mut tags: Vec<(String, String)> = Vec::new();
    let mut seen = 0_usize;
    for packet in packets(bytes)?.into_iter().flatten() {
        let line = packet.strip_suffix(b"\n").unwrap_or(packet);
        if line.starts_with(b"# service=") {
            if line != b"# service=git-upload-pack" {
                return Err("an advertisement of another service".into());
            }
            continue;
        }
        if line.starts_with(b"version ") {
            continue;
        }
        let (refline, capabilities) = match line.iter().position(|b| *b == 0) {
            Some(nul) => (&line[..nul], Some(&line[nul + 1..])),
            None => (line, None),
        };
        let refline = std::str::from_utf8(refline).map_err(|_| "a ref name that is not UTF-8")?;
        let (sha, name) = refline
            .split_once(' ')
            .ok_or("a line without an object id and a ref name")?;
        if !is_object_id(sha) {
            return Err("a line that does not start with an object id".into());
        }
        if let Some(capabilities) = capabilities.and_then(|c| std::str::from_utf8(c).ok()) {
            out.default_branch = capabilities
                .split(' ')
                .find_map(|c| c.strip_prefix("symref=HEAD:refs/heads/"))
                .map(str::to_owned);
        }
        seen += 1;
        if seen > REFS_MAX {
            return Err(format!("more than {REFS_MAX} refs"));
        }
        let sha = sha.to_ascii_lowercase();
        if let Some(branch) = name.strip_prefix("refs/heads/") {
            out.branches.insert(branch.to_owned(), sha);
        } else if let Some(tag) = name.strip_prefix("refs/tags/") {
            match tag.strip_suffix("^{}") {
                Some(annotated) => {
                    peeled.insert(annotated.to_owned(), sha);
                }
                None => tags.push((tag.to_owned(), sha)),
            }
        }
        // `HEAD`, `capabilities^{}` (an empty repository) and other namespaces are not refs a
        // source can name.
    }
    out.tags = tags
        .into_iter()
        .map(|(name, sha)| {
            let commit = peeled.remove(&name).unwrap_or(sha);
            (name, commit)
        })
        .collect();
    Ok(out)
}

/// One pkt-line of `payload` (tests and the stand-in server build advertisements with it).
#[cfg(any(test, feature = "standin"))]
#[must_use]
pub(crate) fn packet(payload: &str) -> String {
    format!("{:04x}{payload}", payload.len() + 4)
}

#[cfg(test)]
mod tests {
    use super::{packet, parse};

    const A: &str = "95790bf891e76fee5e1747ab589903a6a1f80f22";
    const B: &str = "da1560886d4f094c3e6c9ef40349f7d38b5d27d7";
    const T: &str = "82b3d5ae55f7080f1e6022629cdb57bfae7cccc7";

    fn advertisement() -> String {
        [
            packet("# service=git-upload-pack\n"),
            "0000".into(),
            packet(&format!(
                "{B} HEAD\0multi_ack thin-pack symref=HEAD:refs/heads/main agent=git/2.47\n"
            )),
            packet(&format!("{A} refs/heads/feature/x\n")),
            packet(&format!("{B} refs/heads/main\n")),
            packet(&format!("{B} refs/pull/7/head\n")),
            packet(&format!("{A} refs/tags/v0.9\n")),
            packet(&format!("{T} refs/tags/v1.0.0\n")),
            packet(&format!("{B} refs/tags/v1.0.0^{{}}\n")),
            "0000".into(),
        ]
        .concat()
    }

    #[test]
    fn an_advertisement_lists_branches_tags_and_the_default_branch() {
        let ad = parse(advertisement().as_bytes()).unwrap();
        assert_eq!(ad.default_branch.as_deref(), Some("main"));
        assert_eq!(ad.branches.len(), 2);
        assert_eq!(ad.branches["feature/x"], A);
        // An annotated tag names its commit, not the tag object.
        assert_eq!(
            ad.tags,
            [
                ("v0.9".to_owned(), A.to_owned()),
                ("v1.0.0".to_owned(), B.to_owned())
            ]
        );
        assert_eq!(ad.resolve("main").as_deref(), Some(B));
        assert_eq!(ad.resolve("refs/heads/feature/x").as_deref(), Some(A));
        assert_eq!(ad.resolve("refs/tags/v1.0.0").as_deref(), Some(B));
        assert_eq!(
            ad.resolve(A).as_deref(),
            Some(A),
            "a commit a ref points at"
        );
        assert_eq!(ad.resolve(T), None, "a tag object is not a commit");
        assert_eq!(ad.resolve("nope"), None);
        assert_eq!(ad.resolve("refs/pull/7/head"), None);
    }

    #[test]
    fn an_empty_repository_advertises_nothing() {
        let empty = [
            packet("# service=git-upload-pack\n"),
            "0000".into(),
            packet(&format!(
                "{} capabilities^{{}}\0agent=git/2.47\n",
                "0".repeat(40)
            )),
            "0000".into(),
        ]
        .concat();
        let ad = parse(empty.as_bytes()).unwrap();
        assert!(ad.branches.is_empty() && ad.tags.is_empty());
        assert_eq!(ad.default_branch, None);
    }

    #[test]
    fn anything_else_is_refused_by_name() {
        for (bad, why) in [
            ("<html>sign in</html>", "length prefix"),
            ("00", "shorter"),
            ("00ffabc", "longer than the answer"),
            ("0001", "v2"),
        ] {
            let got = parse(bad.as_bytes()).unwrap_err();
            assert!(got.contains(why), "{bad}: {got}");
        }
        let other = [packet("# service=git-receive-pack\n"), "0000".into()].concat();
        assert!(
            parse(other.as_bytes())
                .unwrap_err()
                .contains("another service")
        );
        let junk = [packet("not-an-id refs/heads/main\n")].concat();
        assert!(parse(junk.as_bytes()).unwrap_err().contains("object id"));
    }
}
