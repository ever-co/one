//! `ever-one-registry` — the `ever-workspace` registry format, exactly as Ever Zero's local `0 ui`
//! reads and writes it (rules R1, R8, R40).
//!
//! ```text
//! ever-workspace/
//!   ever.yml               team + defaults (deployTarget, visibility, renderer)
//!   team.yml               members: [{handle, role ∈ owner|admin|member|viewer}]
//!   projects/<name>.yml    name · dataRepo{host,owner,repo,ref} · setup · render · deploy
//! ```
//!
//! - [`Node`] parses and emits YAML with key order kept and the `yaml` npm package's style, so a
//!   file `0 ui` wrote and a file Ever One rewrote with the same facts are byte-identical.
//! - [`validate_project`], [`validate_workspace`] and [`validate_team`] apply Zero's strict rules
//!   (unknown keys, secret-looking keys, roles, FQDNs) — what Ever One **writes** must pass them.
//! - [`merge`] is the read-merge write (R8): it changes only the keys a patch names and keeps
//!   every other key — including ones this version does not know — where it was.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod node;

pub use node::{Node, ParseError, scalar};

/// The default registry repository name.
pub const REGISTRY_REPO: &str = "ever-workspace";
/// Workspace settings file.
pub const WORKSPACE_FILE: &str = "ever.yml";
/// Team file.
pub const TEAM_FILE: &str = "team.yml";
/// The base roles `0 ui` understands.
pub const ROLES: [&str; 4] = ["owner", "admin", "member", "viewer"];

/// The registry path of a project entry.
#[must_use]
pub fn project_path(name: &str) -> String {
    format!("projects/{name}.yml")
}

/// A validation problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// Dotted path.
    pub path: String,
    /// What is wrong.
    pub message: String,
}

impl std::fmt::Display for Issue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

fn issue(path: &str, message: impl Into<String>) -> Issue {
    Issue {
        path: path.to_owned(),
        message: message.into(),
    }
}

/// Whether a key looks like it names a secret (Zero's `SECRET_KEY_RE`).
#[must_use]
pub fn secret_like(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k.contains("token")
        || k.contains("secret")
        || k.contains("password")
        || k.contains("passwd")
        || k.contains("credential")
        || matches!(k.as_str(), "apikey" | "api-key" | "api_key" | "api key")
        || k.ends_with("-apikey")
        || k.ends_with("_apikey")
        || k.ends_with("-api-key")
        || k.ends_with("_api_key")
        || k.ends_with("-api_key")
        || k.ends_with("_api-key")
}

fn unknown_keys(node: &Node, allowed: &[&str], path: &str, out: &mut Vec<Issue>) {
    for key in node.keys() {
        if !allowed.contains(&key) {
            out.push(issue(
                &join(path, key),
                format!("unrecognized key \"{key}\" (registry files are strict)"),
            ));
        }
    }
}

fn secret_keys(node: &Node, path: &str, out: &mut Vec<Issue>) {
    match node {
        Node::Map(entries) => {
            for (key, child) in entries {
                let p = join(path, key);
                if secret_like(key) {
                    out.push(issue(
                        &p,
                        format!("secret-looking key \"{key}\" is not allowed in a workspace file"),
                    ));
                }
                secret_keys(child, &p, out);
            }
        }
        Node::Seq(items) => {
            for (i, item) in items.iter().enumerate() {
                secret_keys(item, &format!("{path}[{i}]"), out);
            }
        }
        _ => {}
    }
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

fn required_str(node: &Node, key: &str, path: &str, out: &mut Vec<Issue>) {
    match node.get(key) {
        Some(Node::Str(s)) if !s.is_empty() => {}
        Some(Node::Str(_)) => out.push(issue(&join(path, key), "must be at least 1 char(s)")),
        _ => out.push(issue(&join(path, key), "expected string")),
    }
}

/// A registry-grade FQDN (Zero's `REGISTRY_FQDN_RE`).
#[must_use]
pub fn is_fqdn(name: &str) -> bool {
    if name.is_empty() || name.len() > 253 || !name.contains('.') {
        return false;
    }
    name.split('.').all(|label| {
        let bytes = label.as_bytes();
        !bytes.is_empty()
            && bytes.len() <= 63
            && bytes[0].is_ascii_alphanumeric()
            && bytes[bytes.len() - 1].is_ascii_alphanumeric()
            && bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    })
}

/// Zero's rules for `projects/<name>.yml`.
#[must_use]
pub fn validate_project(node: &Node) -> Vec<Issue> {
    let mut out = Vec::new();
    if !matches!(node, Node::Map(_)) {
        out.push(issue("", "a project entry must be a YAML mapping"));
        return out;
    }
    unknown_keys(
        node,
        &["name", "dataRepo", "setup", "render", "deploy"],
        "",
        &mut out,
    );
    secret_keys(node, "", &mut out);
    required_str(node, "name", "project", &mut out);
    match node.get("dataRepo") {
        Some(repo @ Node::Map(_)) => {
            unknown_keys(
                repo,
                &["host", "owner", "repo", "ref"],
                "project.dataRepo",
                &mut out,
            );
            required_str(repo, "owner", "project.dataRepo", &mut out);
            required_str(repo, "repo", "project.dataRepo", &mut out);
            if let Some(r) = repo.get("ref")
                && !matches!(r, Node::Str(_))
            {
                out.push(issue("project.dataRepo.ref", "expected string"));
            }
        }
        _ => out.push(issue("project.dataRepo", "expected an object")),
    }
    if let Some(setup) = node.get("setup") {
        if matches!(setup, Node::Map(_)) {
            unknown_keys(setup, &["seededFrom", "notes"], "project.setup", &mut out);
            if let Some(seeded) = setup.get("seededFrom")
                && !matches!(seeded, Node::Str(s) if matches!(s.as_str(), "template" | "prompt" | "import"))
            {
                out.push(issue(
                    "project.setup.seededFrom",
                    "expected \"template\" | \"prompt\" | \"import\"",
                ));
            }
            if let Some(notes) = setup.get("notes")
                && !matches!(notes, Node::Str(_))
            {
                out.push(issue("project.setup.notes", "expected string"));
            }
        } else {
            out.push(issue("project.setup", "expected an object"));
        }
    }
    if let Some(render) = node.get("render") {
        if matches!(render, Node::Map(_)) {
            unknown_keys(render, &["renderer"], "project.render", &mut out);
        } else {
            out.push(issue("project.render", "expected an object"));
        }
    }
    if let Some(deploy) = node.get("deploy") {
        if matches!(deploy, Node::Map(_)) {
            unknown_keys(
                deploy,
                &["target", "domain", "domains"],
                "project.deploy",
                &mut out,
            );
            if let Some(domains) = deploy.get("domains") {
                if let Node::Seq(items) = domains {
                    let mut seen = std::collections::BTreeSet::new();
                    for (i, item) in items.iter().enumerate() {
                        let p = format!("project.deploy.domains[{i}]");
                        match item {
                            Node::Str(raw) => {
                                let name = raw.trim().to_ascii_lowercase();
                                if !is_fqdn(&name) {
                                    out.push(issue(
                                        &p,
                                        format!("\"{raw}\" is not a normalized FQDN"),
                                    ));
                                } else if !seen.insert(name.clone()) {
                                    out.push(issue(&p, format!("duplicate domain \"{name}\"")));
                                }
                            }
                            _ => out.push(issue(&p, "expected string")),
                        }
                    }
                } else {
                    out.push(issue(
                        "project.deploy.domains",
                        "expected an array of domain names",
                    ));
                }
            }
        } else {
            out.push(issue("project.deploy", "expected an object"));
        }
    }
    out
}

/// Zero's rules for `ever.yml`.
#[must_use]
pub fn validate_workspace(node: &Node) -> Vec<Issue> {
    let mut out = Vec::new();
    if !matches!(node, Node::Map(_)) {
        out.push(issue("", "ever.yml must be a YAML mapping"));
        return out;
    }
    unknown_keys(node, &["team", "defaults"], "", &mut out);
    secret_keys(node, "", &mut out);
    required_str(node, "team", "ever.yml", &mut out);
    if let Some(defaults) = node.get("defaults") {
        if matches!(defaults, Node::Map(_)) {
            unknown_keys(
                defaults,
                &["deployTarget", "visibility", "renderer"],
                "ever.yml.defaults",
                &mut out,
            );
            if let Some(v) = defaults.get("visibility")
                && !matches!(v, Node::Str(s) if s == "public" || s == "private")
            {
                out.push(issue(
                    "ever.yml.defaults.visibility",
                    "expected \"public\" | \"private\"",
                ));
            }
        } else {
            out.push(issue("ever.yml.defaults", "expected an object"));
        }
    }
    out
}

/// Zero's rules for `team.yml`.
#[must_use]
pub fn validate_team(node: &Node) -> Vec<Issue> {
    let mut out = Vec::new();
    if !matches!(node, Node::Map(_)) {
        out.push(issue("", "team.yml must be a YAML mapping"));
        return out;
    }
    unknown_keys(node, &["members"], "", &mut out);
    secret_keys(node, "", &mut out);
    match node.get("members") {
        Some(Node::Seq(members)) if !members.is_empty() => {
            for (i, m) in members.iter().enumerate() {
                let p = format!("team.yml.members[{i}]");
                if !matches!(m, Node::Map(_)) {
                    out.push(issue(&p, "expected an object"));
                    continue;
                }
                unknown_keys(m, &["handle", "role"], &p, &mut out);
                required_str(m, "handle", &p, &mut out);
                if !matches!(m.get("role"), Some(Node::Str(r)) if ROLES.contains(&r.as_str())) {
                    out.push(issue(
                        &format!("{p}.role"),
                        format!("expected one of {}", ROLES.join(" | ")),
                    ));
                }
            }
        }
        _ => out.push(issue(
            "team.yml.members",
            "expected a non-empty array of members",
        )),
    }
    out
}

/// Deep-merges `patch` into `base` (R8): maps merge key by key (existing keys keep their
/// position, new keys go last), anything else in the patch replaces, and a `Null` in the patch
/// removes the key. Keys the patch does not name are untouched.
pub fn merge(base: &mut Node, patch: &Node) {
    let Node::Map(patch_entries) = patch else {
        *base = patch.clone();
        return;
    };
    if !matches!(base, Node::Map(_)) {
        *base = Node::map();
    }
    for (key, value) in patch_entries {
        if matches!(value, Node::Null) {
            base.remove(key);
            continue;
        }
        let existing = match base {
            Node::Map(entries) => entries.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        };
        match (existing, value) {
            (Some(slot @ Node::Map(_)), Node::Map(_)) => merge(slot, value),
            (Some(slot), _) => *slot = value.clone(),
            (None, _) => base.set(key, value.clone()),
        }
    }
}

/// A new project entry in Zero's shape.
#[derive(Debug, Clone, Default)]
pub struct NewProject {
    /// Project (and file) name.
    pub name: String,
    /// Host token (`github`).
    pub host: String,
    /// Repo owner.
    pub owner: String,
    /// Repo name.
    pub repo: String,
    /// Branch, when not the default.
    pub git_ref: Option<String>,
    /// `template` | `prompt` | `import`.
    pub seeded_from: Option<String>,
    /// Inferred setup notes (a short README summary on import — never the README itself).
    pub notes: Option<String>,
    /// Renderer token.
    pub renderer: Option<String>,
    /// Deploy target token.
    pub deploy_target: Option<String>,
}

impl NewProject {
    /// The entry as a [`Node`], keys in Zero's order.
    #[must_use]
    pub fn to_node(&self) -> Node {
        let mut repo = vec![
            ("host".to_owned(), Node::str(&self.host)),
            ("owner".to_owned(), Node::str(&self.owner)),
            ("repo".to_owned(), Node::str(&self.repo)),
        ];
        if let Some(r) = &self.git_ref {
            repo.push(("ref".to_owned(), Node::str(r)));
        }
        let mut setup = Vec::new();
        if let Some(s) = &self.seeded_from {
            setup.push(("seededFrom".to_owned(), Node::str(s)));
        }
        if let Some(n) = self.notes.as_ref().filter(|n| !n.is_empty()) {
            setup.push(("notes".to_owned(), Node::str(n)));
        }
        let mut entries = vec![
            ("name".to_owned(), Node::str(&self.name)),
            ("dataRepo".to_owned(), Node::Map(repo)),
            ("setup".to_owned(), Node::Map(setup)),
        ];
        if let Some(r) = &self.renderer {
            entries.push((
                "render".to_owned(),
                Node::Map(vec![("renderer".to_owned(), Node::str(r))]),
            ));
        }
        if let Some(t) = &self.deploy_target {
            entries.push((
                "deploy".to_owned(),
                Node::Map(vec![("target".to_owned(), Node::str(t))]),
            ));
        }
        Node::Map(entries)
    }
}

/// Zero's project-name rule: letters, digits, `.`, `_`, `-`; starts alphanumeric; ≤ 100.
#[must_use]
pub fn valid_project_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 100
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A first `ever.yml` for a new registry.
#[must_use]
pub fn new_workspace(team: &str) -> Node {
    Node::Map(vec![("team".to_owned(), Node::str(team))])
}

/// A `team.yml` from `(handle, role)` pairs (roles outside the base four become `member`).
#[must_use]
pub fn team_file(members: &[(String, String)]) -> Node {
    Node::Map(vec![(
        "members".to_owned(),
        Node::Seq(
            members
                .iter()
                .map(|(handle, role)| {
                    let role = if ROLES.contains(&role.as_str()) {
                        role.as_str()
                    } else {
                        "member"
                    };
                    Node::Map(vec![
                        ("handle".to_owned(), Node::str(handle)),
                        ("role".to_owned(), Node::str(role)),
                    ])
                })
                .collect(),
        ),
    )])
}

/// A short, single-paragraph summary of a README for `setup.notes`: heading markers and emphasis
/// stripped, whitespace collapsed, cut at a word boundary to 280 characters with an ellipsis.
#[must_use]
pub fn summarize_readme(readme: &str) -> String {
    let cleaned: String = readme
        .lines()
        .map(|l| l.trim_start_matches('#').trim())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !matches!(c, '*' | '_' | '`' | '>'))
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 280 {
        return collapsed;
    }
    let cut: String = collapsed.chars().take(280).collect();
    let at = cut.rfind(' ').unwrap_or(cut.len());
    format!("{}…", cut[..at].trim_end())
}

#[cfg(test)]
mod tests {
    use super::{
        NewProject, Node, merge, summarize_readme, team_file, valid_project_name, validate_project,
        validate_team, validate_workspace,
    };

    fn lf(s: &str) -> String {
        s.replace("\r\n", "\n")
    }

    const FIXTURES: [(&str, &str); 4] = [
        (
            "ever.yml",
            include_str!("../tests/fixtures/ever-workspace/ever.yml"),
        ),
        (
            "team.yml",
            include_str!("../tests/fixtures/ever-workspace/team.yml"),
        ),
        (
            "projects/acme-careers.yml",
            include_str!("../tests/fixtures/ever-workspace/projects/acme-careers.yml"),
        ),
        (
            "projects/docs-site.yml",
            include_str!("../tests/fixtures/ever-workspace/projects/docs-site.yml"),
        ),
    ];

    /// R1/R40: a `0 ui`-authored registry parses and re-emits byte-for-byte.
    #[test]
    fn zero_fixtures_round_trip_byte_for_byte() {
        for (name, text) in FIXTURES {
            let text = lf(text);
            let node = Node::parse(&text).unwrap();
            assert_eq!(node.to_yaml(), text, "{name} changed on round trip");
        }
    }

    #[test]
    fn zero_fixtures_pass_zero_rules() {
        let get =
            |n: &str| Node::parse(&lf(FIXTURES.iter().find(|(f, _)| *f == n).unwrap().1)).unwrap();
        assert_eq!(
            validate_workspace(&get("ever.yml")),
            [] as [crate::Issue; 0]
        );
        assert_eq!(validate_team(&get("team.yml")), [] as [crate::Issue; 0]);
        assert_eq!(
            validate_project(&get("projects/acme-careers.yml")),
            [] as [crate::Issue; 0]
        );
        assert_eq!(
            validate_project(&get("projects/docs-site.yml")),
            [] as [crate::Issue; 0]
        );
    }

    /// The entry Ever One writes equals the fixture `0 ui` wrote for the same facts.
    #[test]
    fn new_entries_match_zero_bytes() {
        let docs = NewProject {
            name: "docs-site".into(),
            host: "github".into(),
            owner: "acme".into(),
            repo: "docs".into(),
            seeded_from: Some("template".into()),
            deploy_target: Some("cloudflare".into()),
            ..NewProject::default()
        };
        assert_eq!(docs.to_node().to_yaml(), lf(FIXTURES[3].1));
        assert_eq!(validate_project(&docs.to_node()), [] as [crate::Issue; 0]);
    }

    /// R8: an out-of-band key survives a read-merge write, in place.
    #[test]
    fn read_merge_keeps_unknown_keys_and_order() {
        let mut node = Node::parse(
            "name: x\nteach:init: keep me\ndeploy:\n  target: vercel\n  domain: a.example\n",
        )
        .unwrap();
        let patch = Node::parse("deploy:\n  target: ever\n").unwrap();
        merge(&mut node, &patch);
        assert_eq!(
            node.to_yaml(),
            "name: x\nteach:init: keep me\ndeploy:\n  target: ever\n  domain: a.example\n"
        );
        let removal = Node::Map(vec![(
            "deploy".into(),
            Node::Map(vec![("domain".into(), Node::Null)]),
        )]);
        merge(&mut node, &removal);
        assert_eq!(node.get("deploy").unwrap().get("domain"), None);
    }

    #[test]
    fn strict_rules_refuse_content_and_secrets() {
        let bad = Node::parse(
            "name: x\ndataRepo:\n  owner: o\n  repo: r\ncontent: hello\ndeploy:\n  apiKey: nope\n  domains:\n    - Not A Domain\n",
        )
        .unwrap();
        let issues = validate_project(&bad);
        let text = issues
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("content"), "{text}");
        assert!(text.contains("apiKey"), "{text}");
        assert!(text.contains("FQDN"), "{text}");
    }

    #[test]
    fn team_files_use_base_roles_only() {
        let team = team_file(&[
            ("ana".into(), "owner".into()),
            ("bo".into(), "auditor".into()),
        ]);
        assert_eq!(validate_team(&team), [] as [crate::Issue; 0]);
        assert_eq!(
            team.to_yaml(),
            "members:\n  - handle: ana\n    role: owner\n  - handle: bo\n    role: member\n"
        );
    }

    #[test]
    fn names_and_readme_summaries() {
        assert!(valid_project_name("acme-careers"));
        assert!(!valid_project_name("../etc"));
        assert!(!valid_project_name("-x"));
        let long = format!("# Title\n\n**Bold** {}", "word ".repeat(100));
        let s = summarize_readme(&long);
        assert!(s.starts_with("Title Bold word"));
        assert!(s.ends_with('…'));
        assert!(s.chars().count() <= 281);
    }
}
