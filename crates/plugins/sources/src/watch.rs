//! Watch paths (spec 029 / H08 decision 20): which changed files make a push relevant to a
//! binding. Gitignore-style globs: `*` stays within a path segment, `**` crosses them, a pattern
//! without `/` matches at any depth, a leading `/` anchors to the repository root, a trailing `/`
//! names a directory, a pattern that names a directory covers everything under it, and a leading
//! `!` negates. The last pattern that matches a path decides; when the first pattern is a negation
//! everything starts included.
//!
//! Defaults: no patterns means `root_dir/**`; no patterns and no root directory means everything.
//! The entry `auto` (the local packages the root depends on, read by spec H11's detector) adds
//! nothing until that detector exists; a list of only `auto` keeps the default.

use globset::{GlobBuilder, GlobMatcher};

/// The entry that stands for "the root's local dependencies" (spec H11's detector).
pub(crate) const AUTO: &str = "auto";

/// A compiled watch set.
#[derive(Debug, Clone)]
pub(crate) struct WatchSet {
    rules: Vec<Rule>,
}

#[derive(Debug, Clone)]
struct Rule {
    negated: bool,
    glob: GlobMatcher,
}

fn compile(pattern: &str) -> Result<Rule, String> {
    let (negated, rest) = match pattern.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, pattern),
    };
    let rest = rest.trim();
    if rest.is_empty() {
        return Err(format!("`{pattern}` is empty"));
    }
    let anchored = rest.starts_with('/');
    let body = rest.trim_start_matches('/');
    let body = match body.strip_suffix('/') {
        Some(dir) => format!("{dir}/**"),
        None => body.to_owned(),
    };
    if body.split('/').any(|segment| segment == "..") {
        return Err(format!("`{pattern}` leaves the repository"));
    }
    let body = if !anchored && !body.contains('/') {
        format!("**/{body}")
    } else {
        body
    };
    let glob = GlobBuilder::new(&body)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .map_err(|e| format!("`{pattern}`: {e}"))?;
    Ok(Rule {
        negated,
        glob: glob.compile_matcher(),
    })
}

impl WatchSet {
    /// The watch set of a binding.
    ///
    /// # Errors
    /// A pattern that does not compile or leaves the repository (`..`).
    pub(crate) fn new(root_dir: &str, watch_paths: &[String]) -> Result<Self, String> {
        let explicit: Vec<&String> = watch_paths.iter().filter(|p| p.as_str() != AUTO).collect();
        let root = root_dir.trim_matches('/');
        let patterns: Vec<String> = if !explicit.is_empty() {
            explicit.into_iter().cloned().collect()
        } else if !root.is_empty() {
            vec![format!("/{root}/**")]
        } else {
            Vec::new()
        };
        let rules = patterns
            .iter()
            .map(|p| compile(p))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { rules })
    }

    /// A set that watches every path.
    pub(crate) fn everything() -> Self {
        Self { rules: Vec::new() }
    }

    /// Whether every path is watched (no patterns at all).
    pub(crate) fn is_everything(&self) -> bool {
        self.rules.is_empty()
    }

    /// Whether a changed path (from the repository root) is watched.
    pub(crate) fn matches(&self, path: &str) -> bool {
        let Some(first) = self.rules.first() else {
            return true;
        };
        let path = path.trim_start_matches('/');
        let mut included = first.negated;
        for rule in &self.rules {
            if covers(&rule.glob, path) {
                included = !rule.negated;
            }
        }
        included
    }

    /// The watched paths among `files`, in order, without repeats.
    pub(crate) fn matched<'a>(&self, files: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for f in files {
            if self.matches(f) && !out.iter().any(|o| o == f) {
                out.push(f.to_owned());
            }
        }
        out
    }
}

/// Whether `glob` matches `path` or a directory above it (a pattern naming a directory covers its
/// contents, as in gitignore).
fn covers(glob: &GlobMatcher, path: &str) -> bool {
    if glob.is_match(path) {
        return true;
    }
    let mut at = path.len();
    while let Some(i) = path[..at].rfind('/') {
        if glob.is_match(&path[..i]) {
            return true;
        }
        at = i;
    }
    false
}

/// Whether a tag name matches a binding's tag glob (`v*`, `release-?.*`): `*` and `?` within the
/// name, everything else literal.
pub(crate) fn tag_matches(glob: &str, tag: &str) -> bool {
    GlobBuilder::new(glob)
        .literal_separator(false)
        .backslash_escape(true)
        .build()
        .is_ok_and(|g| g.compile_matcher().is_match(tag))
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    use super::{WatchSet, tag_matches};

    fn set(root: &str, patterns: &[&str]) -> WatchSet {
        WatchSet::new(
            root,
            &patterns.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>(),
        )
        .unwrap()
    }

    #[test]
    fn the_scenario_monorepo_changes_only_its_app() {
        let web = set("apps/web", &["apps/web/**", "packages/ui/**"]);
        let api = set("apps/api", &[]);
        assert!(api.matches("apps/api/src/main.rs"));
        assert!(
            !web.matches("apps/api/src/main.rs"),
            "web is not touched by api"
        );
        assert!(web.matches("packages/ui/button.tsx"));
        assert!(!api.matches("packages/ui/button.tsx"));
        assert!(
            !api.matches("apps/apiary/x"),
            "a sibling with the same prefix is not inside"
        );
    }

    #[test]
    fn gitignore_rules_hold() {
        let s = set("", &["*.md"]);
        assert!(
            s.matches("README.md") && s.matches("docs/a/b.md"),
            "no slash: any depth"
        );
        assert!(!s.matches("src/main.rs"));
        let s = set("", &["/docs"]);
        assert!(
            s.matches("docs/guide/x.txt"),
            "a directory covers its contents"
        );
        assert!(!s.matches("site/docs/x.txt"), "a leading slash anchors");
        let s = set("", &["src/", "!src/**/*.snap"]);
        assert!(s.matches("src/a.rs"));
        assert!(!s.matches("src/tests/a.snap"), "a later negation wins");
        let s = set("", &["!docs/**"]);
        assert!(
            s.matches("src/a.rs"),
            "a first negation starts from everything"
        );
        assert!(!s.matches("docs/a.md"));
        let s = set("", &["src/*.rs"]);
        assert!(
            s.matches("src/a.rs") && !s.matches("src/deep/a.rs"),
            "* stays in a segment"
        );
        assert!(set("", &[]).is_everything() && set("", &[]).matches("anything/at/all"));
        assert!(
            set("", &["auto"]).is_everything(),
            "`auto` alone keeps the default"
        );
        assert!(WatchSet::new("", &["../x".into()]).is_err());
        assert!(WatchSet::new("", &["a[".into()]).is_err());
    }

    #[test]
    fn tags_match_their_glob() {
        assert!(tag_matches("v*", "v1.2.0"));
        assert!(!tag_matches("v*", "release-1"));
        assert!(tag_matches("release-?", "release-1"));
        assert!(!tag_matches("v1.*", "v10"));
    }

    const SEGMENTS: [&str; 8] = ["apps", "web", "api", "src", "lib", "docs", "ui", "packages"];
    const LEAVES: [&str; 6] = ["main.rs", "index.ts", "README.md", "a.json", "b.snap", "x"];

    fn random_path(rng: &mut StdRng) -> String {
        let depth = rng.random_range(0..4);
        let mut parts: Vec<&str> = (0..depth)
            .map(|_| SEGMENTS[rng.random_range(0..SEGMENTS.len())])
            .collect();
        parts.push(LEAVES[rng.random_range(0..LEAVES.len())]);
        parts.join("/")
    }

    /// A-H08-4: over random trees, a `dir/**` pattern matches exactly the paths under `dir`; a
    /// negation of the same pattern after it matches none of them; positive patterns only ever add
    /// matches; the default for a root directory is that directory.
    #[test]
    fn watch_paths_hold_over_random_trees() {
        let mut rng = StdRng::seed_from_u64(0x0029_0008);
        for _ in 0..300 {
            let files: Vec<String> = (0..rng.random_range(1..40))
                .map(|_| random_path(&mut rng))
                .collect();
            let dir_depth = rng.random_range(1..3);
            let dir: Vec<&str> = (0..dir_depth)
                .map(|_| SEGMENTS[rng.random_range(0..SEGMENTS.len())])
                .collect();
            let dir = dir.join("/");
            let under = |f: &str| f.starts_with(&format!("{dir}/"));
            let pattern = format!("{dir}/**");

            let positive = set("", &[&pattern]);
            let default = set(&dir, &[]);
            let negated = set("", &[&pattern, &format!("!{pattern}")]);
            for f in &files {
                assert_eq!(positive.matches(f), under(f), "{pattern} vs {f}");
                assert_eq!(default.matches(f), under(f), "root {dir} vs {f}");
                assert!(!negated.matches(f), "negated {pattern} still matches {f}");
            }

            let extra = format!("**/{}", LEAVES[rng.random_range(0..LEAVES.len())]);
            let wider = set("", &[&pattern, &extra]);
            for f in &files {
                assert!(
                    !positive.matches(f) || wider.matches(f),
                    "adding {extra} lost {f}"
                );
            }
            let matched = positive.matched(files.iter().map(String::as_str));
            assert!(matched.iter().all(|m| under(m)));
            let mut unique = matched.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), matched.len());
        }
    }
}
