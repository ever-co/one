//! Compose files of the `stack` strategy (spec 032 / H11 decision 12): every service with a build
//! context is built as its own image, every other service is pulled as its `image` names it.
//!
//! A Compose file is read into a tree by [`ever_one_yaml::build_compose`], under the limits every
//! YAML file is read under: what the file's aliases add is bounded in nodes, in bytes of text and
//! in depth, so a small file never grows into a large one, and the tree is built only once the
//! whole file is read within them, each alias where it stands and no anchored node kept twice.
//! Merge keys (`<<`) apply to a service and to its `build` mapping. Paths come back relative to the
//! repository's root; a build context outside it, a remote one, an inline Dockerfile, SSH
//! forwarding, extra hosts and `${…}` interpolation are refused, each with the service it is in. A
//! refusal shows the file's text (a service's name, a key, a build argument's name) as
//! [`ever_one_yaml::shown`] does: cut at 64 characters, each hidden character escaped.

use std::collections::{BTreeMap, HashSet};

use ever_one_yaml::{Aliases, Build, Refused, Scalar, TScalarStyle, Tag};
use serde::Serialize;

/// The most services a Compose file may define.
pub const SERVICES_MAX: usize = 64;
/// The most build arguments one service may pass.
const ARGS_MAX: usize = 100;
/// The longest build argument value.
const ARG_VALUE_MAX: usize = 4096;

/// A service of a Compose file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Service {
    /// Its name (the stack's process of the same name).
    pub name: String,
    /// The image it names, if any (pulled when it has no build).
    pub image: Option<String>,
    /// How it is built, when it has a build context.
    pub build: Option<ServiceBuild>,
}

/// How a service is built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServiceBuild {
    /// The build context, relative to the repository's root (`.` for the root).
    pub context: String,
    /// The Dockerfile, relative to the repository's root.
    pub dockerfile: String,
    /// The stage to build, when one is named.
    pub target: Option<String>,
    /// Build arguments with a value (an argument named without one is left to the Dockerfile's
    /// default).
    pub args: BTreeMap<String, String>,
}

/// Why a Compose file cannot be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StackError {
    /// It is not YAML.
    #[error("the Compose file is not YAML: {0}")]
    Yaml(String),
    /// Its shape is not a Compose file's.
    #[error("the Compose file {0}")]
    Shape(String),
    /// A service cannot be built or pulled.
    #[error("the Compose service `{service}` {why}")]
    Service {
        /// The service.
        service: String,
        /// Why.
        why: String,
    },
}

/// The services of the Compose file `text`, by name. `dir` is the file's directory relative to
/// the repository's root (`""` for the root): build contexts are relative to it.
///
/// # Errors
/// [`StackError`] for a file that is not YAML, is not a Compose file, or has a service that
/// cannot be built or pulled.
pub fn services(text: &str, dir: &str) -> Result<Vec<Service>, StackError> {
    let one = || StackError::Shape("must hold exactly one YAML document".into());
    let doc =
        ever_one_yaml::build_compose(text, Aliases::Bounded, &mut Tree).map_err(|refused| {
            match refused {
                Refused::Syntax(why) => StackError::Yaml(why),
                Refused::Documents => one(),
                other => StackError::Shape(other.to_string()),
            }
        })?;
    let top = match doc {
        None => return Err(one()),
        Some(Node::Map(top)) => top,
        Some(_) => return Err(StackError::Shape("is not a mapping".into())),
    };
    let top = merged(&top).map_err(StackError::Shape)?;
    let Some(Node::Map(entries)) = field(&top, "services") else {
        return Err(StackError::Shape("has no `services` mapping".into()));
    };
    let entries = merged(entries).map_err(StackError::Shape)?;
    if entries.is_empty() {
        return Err(StackError::Shape("defines no service".into()));
    }
    if entries.len() > SERVICES_MAX {
        return Err(StackError::Shape(format!(
            "defines more than {SERVICES_MAX} services"
        )));
    }
    let base = segments(dir).map_err(|why| StackError::Shape(format!("directory {why}")))?;
    let mut out: BTreeMap<String, Service> = BTreeMap::new();
    for (name, value) in entries {
        let service = service(&name, value, &base).map_err(|why| StackError::Service {
            service: ever_one_yaml::shown(&name),
            why,
        })?;
        out.insert(name, service);
    }
    Ok(out.into_values().collect())
}

fn service(name: &str, value: &Node, base: &[String]) -> Result<Service, String> {
    if !plain_name(name, 63) {
        return Err("has a name a process cannot have".into());
    }
    let Node::Map(entries) = value else {
        return Err("is not a mapping".into());
    };
    let entries = merged(entries)?;
    if field(&entries, "extends").is_some() {
        return Err("uses `extends`, which is not read: write the service out".into());
    }
    let image = match field(&entries, "image") {
        None => None,
        Some(Node::Scalar(s)) if !s.trim().is_empty() && !s.contains(char::is_whitespace) => {
            if interpolates(s) {
                return Err("interpolates its `image` (`${…}`), which is not read".into());
            }
            Some(s.clone())
        }
        Some(_) => return Err("names an `image` that is not one".into()),
    };
    let build = match field(&entries, "build") {
        None => None,
        Some(node) => Some(build(node, base)?),
    };
    if image.is_none() && build.is_none() {
        return Err("names no image and no build".into());
    }
    Ok(Service {
        name: name.to_owned(),
        image,
        build,
    })
}

fn build(node: &Node, base: &[String]) -> Result<ServiceBuild, String> {
    let entries: Vec<(String, &Node)> = match node {
        Node::Scalar(_) => vec![("context".to_owned(), node)],
        Node::Map(entries) => merged(entries)?,
        Node::Null | Node::Seq(_) => {
            return Err("has a `build` that is not a context or a mapping".into());
        }
    };
    for (key, why) in [
        (
            "dockerfile_inline",
            "has an inline Dockerfile: put it in a file of the repository",
        ),
        ("ssh", "asks for SSH forwarding, which builds never get"),
        (
            "extra_hosts",
            "asks for extra hosts, which builds never get",
        ),
        (
            "additional_contexts",
            "names additional build contexts, which are not built",
        ),
        ("privileged", "asks for a privileged build"),
        ("entitlements", "asks for build entitlements"),
    ] {
        if field(&entries, key).is_some() {
            return Err(why.into());
        }
    }
    if let Some(network) = field(&entries, "network")
        && !matches!(network, Node::Scalar(n) if n == "default")
    {
        return Err("asks for a build network other than the default".into());
    }
    let text = |key: &str| -> Result<Option<String>, String> {
        match field(&entries, key) {
            None => Ok(None),
            Some(Node::Scalar(s)) if interpolates(s) => Err(format!(
                "interpolates its build `{key}` (`${{…}}`), which is not read"
            )),
            Some(Node::Scalar(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("has a build `{key}` that is not text")),
        }
    };
    let context = text("context")?.unwrap_or_else(|| ".".into());
    if context.contains("://") || context.starts_with("git@") || context.contains(".git#") {
        return Err("names a remote build context: give a directory of this repository".into());
    }
    let context = join(base, &context).map_err(|why| format!("has a build context {why}"))?;
    let dockerfile = text("dockerfile")?.unwrap_or_else(|| "Dockerfile".into());
    let dockerfile =
        join(&context, &dockerfile).map_err(|why| format!("has a Dockerfile {why}"))?;
    let target = text("target")?;
    if let Some(t) = &target
        && !plain_name(t, 128)
    {
        return Err("names a build `target` that is not a stage name".into());
    }
    Ok(ServiceBuild {
        context: shown(&context),
        dockerfile: shown(&dockerfile),
        target,
        args: args(field(&entries, "args"))?,
    })
}

/// A service's build arguments, as a mapping or as a list of `NAME=value`.
fn args(node: Option<&Node>) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let mut add = |name: &str, value: Option<&str>| -> Result<(), String> {
        let ok = name.len() <= 128
            && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !ok {
            return Err(format!(
                "has a build argument named `{}`, which is not a name",
                ever_one_yaml::shown(name)
            ));
        }
        let Some(value) = value else {
            // Compose would take it from its own environment: the Dockerfile's default stands.
            return Ok(());
        };
        if interpolates(value) {
            return Err(format!(
                "interpolates its build argument `{}` (`${{…}}`): set it in the build block's build_args",
                ever_one_yaml::shown(name)
            ));
        }
        if value.len() > ARG_VALUE_MAX {
            return Err(format!(
                "has a build argument `{}` that is too long",
                ever_one_yaml::shown(name)
            ));
        }
        out.insert(name.to_owned(), value.to_owned());
        Ok(())
    };
    match node {
        None => {}
        Some(Node::Map(entries)) => {
            for (key, value) in entries {
                let Node::Scalar(name) = key else {
                    return Err("has a build argument that is not named".into());
                };
                match value {
                    Node::Scalar(v) => add(name, Some(v))?,
                    Node::Null => add(name, None)?,
                    _ => {
                        return Err(format!(
                            "has a build argument `{}` that is not text",
                            ever_one_yaml::shown(name)
                        ));
                    }
                }
            }
        }
        Some(Node::Seq(items)) => {
            for item in items {
                let Node::Scalar(text) = item else {
                    return Err("has a build argument that is not `NAME=value`".into());
                };
                match text.split_once('=') {
                    Some((name, value)) => add(name, Some(value))?,
                    None => add(text, None)?,
                }
            }
        }
        Some(_) => return Err("has build `args` that are not a mapping or a list".into()),
    }
    if out.len() > ARGS_MAX {
        return Err(format!("passes more than {ARGS_MAX} build arguments"));
    }
    Ok(out)
}

/// Whether Compose would interpolate `text` (`${NAME}`, `$NAME`; `$$` is a plain `$`).
fn interpolates(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            match bytes.get(i + 1) {
                Some(b'$') => {
                    i += 2;
                    continue;
                }
                Some(c) if *c == b'{' || c.is_ascii_alphabetic() || *c == b'_' => return true,
                _ => {}
            }
        }
        i += 1;
    }
    false
}

/// A name of letters, digits, `_`, `.` and `-` that starts with a letter or a digit.
fn plain_name(name: &str, max: usize) -> bool {
    !name.is_empty()
        && name.len() <= max
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// The segments of a directory relative to the repository's root.
fn segments(dir: &str) -> Result<Vec<String>, String> {
    join(&[], dir)
}

/// `path` resolved against `base` (both inside the repository), as segments.
fn join(base: &[String], path: &str) -> Result<Vec<String>, String> {
    if path.starts_with('/') || path.starts_with('\\') || path.get(1..2) == Some(":") {
        return Err("outside the repository (an absolute path)".into());
    }
    if path.contains('\\') || path.chars().any(char::is_control) {
        return Err("that is not a plain path".into());
    }
    let mut out = base.to_vec();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.pop().is_none() {
                    return Err("outside the repository".into());
                }
            }
            other => out.push(other.to_owned()),
        }
    }
    Ok(out)
}

fn shown(segments: &[String]) -> String {
    if segments.is_empty() {
        ".".into()
    } else {
        segments.join("/")
    }
}

/// The value of `key` among merged entries.
fn field<'a>(entries: &'a [(String, &'a Node)], key: &str) -> Option<&'a Node> {
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| *v)
}

/// A mapping's entries by text key, with its merge keys (`<<`) applied: its own keys first, then
/// each merged mapping's keys it does not have (an earlier merged mapping wins).
///
/// The keys already taken are kept in a set beside the entries, so a mapping of `n` keys that
/// merges `m` more costs `n + m` lookups, never `n × m` comparisons.
fn merged(entries: &[(Node, Node)]) -> Result<Vec<(String, &Node)>, String> {
    let mut out: Vec<(String, &Node)> = Vec::new();
    let mut taken: HashSet<String> = HashSet::new();
    let mut merges: Vec<&Node> = Vec::new();
    for (key, value) in entries {
        let Node::Scalar(key) = key else {
            return Err("has a key that is not text".into());
        };
        if key == "<<" {
            match value {
                Node::Seq(items) => merges.extend(items.iter()),
                other => merges.push(other),
            }
        } else if !taken.insert(key.clone()) {
            return Err(format!("names `{}` twice", ever_one_yaml::shown(key)));
        } else {
            out.push((key.clone(), value));
        }
    }
    for merge in merges {
        let Node::Map(more) = merge else {
            return Err("merges (`<<`) something that is not a mapping".into());
        };
        for (key, value) in merged(more)? {
            if taken.insert(key.clone()) {
                out.push((key, value));
            }
        }
    }
    Ok(out)
}

/// A YAML node.
#[derive(Debug)]
enum Node {
    Null,
    /// A scalar that is not null, as its text is written.
    Scalar(String),
    Seq(Vec<Node>),
    Map(Vec<(Node, Node)>),
}

/// Builds the tree ([`ever_one_yaml::build_compose`]): an alias is built where it stands, so the
/// tree is what the pass counted, and nothing else is kept. A scalar's tag reads as the Compose
/// reader reads it ([`ever_one_yaml::typed`]): `!!str null` is the text `null`, and a core tag on a
/// value that is not of its type is refused. Compose's own tags (`!override`, `!reset`) are read
/// before the tree sees a node, as the Compose reader reads them, and no other local tag reaches
/// it. The two readers agree on a scalar's type, not on its text: the tree keeps a number as
/// written, where the Compose reader writes it back (`!!int 0x10` is `0x10` here and `16` there),
/// which no image or build context depends on.
struct Tree;

impl Build for Tree {
    type Node = Node;
    type Error = Refused;

    fn scalar(
        &mut self,
        text: &str,
        style: TScalarStyle,
        tag: Option<&Tag>,
    ) -> Result<Node, Refused> {
        let (scalar, _) = ever_one_yaml::typed(text, style, tag)?;
        Ok(if matches!(scalar, Scalar::Null) {
            Node::Null
        } else {
            Node::Scalar(text.to_owned())
        })
    }

    fn sequence(&mut self, items: Vec<Node>, _: Option<&Tag>) -> Result<Node, Refused> {
        Ok(Node::Seq(items))
    }

    fn mapping(&mut self, entries: Vec<(Node, Node)>, _: Option<&Tag>) -> Result<Node, Refused> {
        Ok(Node::Map(entries))
    }
}

#[cfg(test)]
mod tests {
    use super::{Node, Service, ServiceBuild, StackError, Tree, services};

    fn built(name: &str, context: &str, dockerfile: &str) -> Service {
        Service {
            name: name.into(),
            image: None,
            build: Some(ServiceBuild {
                context: context.into(),
                dockerfile: dockerfile.into(),
                target: None,
                args: std::collections::BTreeMap::new(),
            }),
        }
    }

    /// Spec 032 scenario 6: two build contexts and an image.
    #[test]
    fn services_build_from_their_contexts_or_pull_their_images() {
        let text = "services:\n  web:\n    build: ./web\n    ports: ['8080:8080']\n  worker:\n    build:\n      context: worker\n      dockerfile: docker/Dockerfile.prod\n      target: runtime\n      args:\n        MODE: queue\n        FROM_ENV:\n  cache:\n    image: valkey/valkey:8\n";
        let got = services(text, "").unwrap();
        let mut worker = built("worker", "worker", "worker/docker/Dockerfile.prod");
        if let Some(b) = worker.build.as_mut() {
            b.target = Some("runtime".into());
            b.args.insert("MODE".into(), "queue".into());
        }
        assert_eq!(
            got,
            [
                Service {
                    name: "cache".into(),
                    image: Some("valkey/valkey:8".into()),
                    build: None,
                },
                built("web", "web", "web/Dockerfile"),
                worker,
            ]
        );
        // Under a directory, `..` stays inside the repository; args as a list.
        let text =
            "services:\n  api:\n    build:\n      context: ../shared\n      args: ['A=1', 'B']\n";
        let got = services(text, "apps/shop").unwrap();
        let b = got[0].build.as_ref().unwrap();
        assert_eq!(
            (b.context.as_str(), b.dockerfile.as_str()),
            ("apps/shared", "apps/shared/Dockerfile")
        );
        assert_eq!(b.args.len(), 1);
        assert_eq!(
            services("services:\n  a:\n    build: .\n", "").unwrap()[0],
            built("a", ".", "Dockerfile")
        );
    }

    #[test]
    fn anchors_and_merge_keys_apply() {
        let text = "x-base: &base\n  build:\n    context: app\n    args: {TIER: base}\nservices:\n  one:\n    <<: *base\n  two:\n    <<: *base\n    build:\n      <<: {context: app}\n      target: two\n";
        let got = services(text, "").unwrap();
        assert_eq!(got[0].build.as_ref().unwrap().args["TIER"], "base");
        let two = got[1].build.as_ref().unwrap();
        assert_eq!(
            (two.context.as_str(), two.target.as_deref()),
            ("app", Some("two"))
        );
        assert!(two.args.is_empty());
    }

    #[test]
    fn what_cannot_be_built_is_refused_with_its_service() {
        let refused = |text: &str, wanted: &str| {
            let e = services(text, "").unwrap_err().to_string();
            assert!(e.contains(wanted), "{text:?}: {e}");
        };
        refused(
            "services:\n  a:\n    build: ../up\n",
            "`a` has a build context outside the repository",
        );
        refused("services:\n  a:\n    build: /srv/app\n", "absolute path");
        refused(
            "services:\n  a:\n    build: https://github.com/a/b.git\n",
            "remote build context",
        );
        refused(
            "services:\n  a:\n    build:\n      context: .\n      dockerfile_inline: FROM x\n",
            "inline Dockerfile",
        );
        refused(
            "services:\n  a:\n    build:\n      context: .\n      ssh: [default]\n",
            "SSH forwarding",
        );
        refused(
            "services:\n  a:\n    build:\n      context: .\n      network: host\n",
            "build network",
        );
        refused("services:\n  a:\n    build: ${DIR}\n", "interpolates");
        refused(
            "services:\n  a:\n    build:\n      context: .\n      args: {V: $TAG}\n",
            "build_args",
        );
        refused(
            "services:\n  a:\n    ports: ['80']\n",
            "names no image and no build",
        );
        refused(
            "services:\n  a:\n    extends: {file: b.yml, service: b}\n",
            "extends",
        );
        refused(
            "services:\n  a b:\n    image: x\n",
            "a name a process cannot have",
        );
        refused("services: {}\n", "defines no service");
        refused("version: '3'\n", "no `services` mapping");
        refused("- a\n", "not a mapping");
        refused(
            "services:\n  a: {image: x}\n---\nservices:\n  b: {image: y}\n",
            "exactly one YAML document",
        );
        refused("services: [\n", "not YAML");
        // `$$` is a plain dollar sign.
        assert!(
            services(
                "services:\n  a:\n    build: {context: ., args: {P: a$$b}}\n",
                ""
            )
            .is_ok()
        );
    }

    #[test]
    fn aliases_never_grow_a_file_past_its_limit() {
        // Ten aliases of the line before on each line: 10^8 nodes once copied.
        let mut lines = vec!["a0: &a0 [x, x, x, x, x, x, x, x, x, x]".to_owned()];
        for i in 1..9 {
            let prev = i - 1;
            let items = vec![format!("*a{prev}"); 10].join(", ");
            lines.push(format!("a{i}: &a{i} [{items}]"));
        }
        lines.push("services:\n  a: {image: x}\n".to_owned());
        let text = lines.join("\n");
        let e = services(&text, "").unwrap_err();
        assert!(
            matches!(&e, StackError::Shape(why) if why.contains("the most any file's aliases may add")),
            "{e:?}"
        );
    }

    /// An alias copies the text of what its anchor holds, not just its nodes: here, 100 aliases of
    /// ten aliases of a 64 KiB scalar. The file is 66 KB and holds about 1,100 nodes once copied,
    /// far under the node limit, but the copies would take 64 MiB of text. What a file's aliases
    /// add is bounded in bytes of text as well as in nodes, so the file is refused.
    #[test]
    fn aliases_of_a_long_scalar_never_grow_a_file_past_its_byte_limit() {
        let text = format!(
            "x-a: &a {}\nx-b: &b [{}]\nx-c: [{}]\nservices:\n  a: {{image: x}}\n",
            "x".repeat(64 * 1024),
            ["*a"; 10].join(", "),
            ["*b"; 100].join(", "),
        );
        let got = services(&text, "").map(|s| s.len());
        assert!(
            matches!(&got, Err(e) if e.to_string().contains("bytes of text")),
            "{got:?}"
        );
    }

    /// A Compose file nested 50,000 levels deep (100 KB, under the build's 256 KiB) is refused, on
    /// a 2 MiB stack (a tokio worker's, where the build reads it): it is never read by a loader
    /// that recurses once per level and overflows the stack, which aborts the process. A file
    /// nested 100 levels still reads.
    #[test]
    fn a_deeply_nested_file_is_refused_without_recursing() {
        let on_a_small_stack = |text: String| {
            std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || services(&text, "").map(|s| s.len()))
                .unwrap()
                .join()
                .unwrap()
        };
        let got = on_a_small_stack(format!("{}x", "- ".repeat(50_000)));
        assert!(
            matches!(&got, Err(e) if e.to_string().contains("deeper than 128")),
            "{got:?}"
        );
        let within = format!(
            "x-deep:\n  {}x\nservices:\n  a:\n    image: x\n",
            "- ".repeat(100)
        );
        assert_eq!(on_a_small_stack(within), Ok(1));
    }

    /// The nodes and the bytes of scalar text the reader holds once it has read `text`. On the
    /// test commit (develop's loader, fed during the pass): its tree, and the copy it keeps of
    /// each anchored node. Since the fix: the tree `build` returns, all the reader keeps.
    fn held(text: &str) -> (u64, u64) {
        let root =
            ever_one_yaml::build_compose(text, ever_one_yaml::Aliases::Bounded, &mut Tree).unwrap();
        let mut held = (0, 0);
        let mut todo: Vec<&Node> = root.iter().collect();
        while let Some(node) = todo.pop() {
            held.0 += 1;
            match node {
                Node::Null => {}
                Node::Scalar(text) => held.1 += u64::try_from(text.len()).unwrap(),
                Node::Seq(items) => todo.extend(items),
                Node::Map(entries) => todo.extend(entries.iter().flat_map(|(k, v)| [k, v])),
            }
        }
        held
    }

    /// What the reader holds is what the pass counted, and no more: each alias is built where it
    /// stands once the pass has read the whole file, and nothing else is kept. Here 20 anchors nest
    /// around 128 aliases of a 1 KiB scalar: the file writes 158 nodes and 1,047 bytes of text, and
    /// its aliases add 128 scalars of 1 KiB, within the ratio. A reader that keeps a copy of each
    /// anchored node holds the 128 copies again at each level: about 2,900 nodes and 2.7 MB.
    #[test]
    fn nested_anchors_hold_no_more_than_the_pass_counted() {
        let file = |scalar: usize, levels: usize, aliases: usize| {
            let open = (1..=levels)
                .map(|i| format!("&b{i} ["))
                .collect::<Vec<_>>()
                .concat();
            format!(
                "x-a: &a {}\nx-b: {open}{}{}\nservices:\n  web: {{image: x}}\n",
                "x".repeat(scalar),
                vec!["*a"; aliases].join(", "),
                "]".repeat(levels)
            )
        };
        let small = file(1024, 20, 128);
        assert_eq!(services(&small, "").map(|s| s.len()), Ok(1));
        assert_eq!(held(&small), (158, 23 + 1024 + 128 * 1024));
        // The review's file within the rule: 126 anchors around 9 aliases of a 200 KiB scalar
        // (about 225 MiB for a reader that keeps a copy of each anchored node). It writes 145
        // nodes; its aliases add 9 copies of the scalar.
        let within = file(200 << 10, 126, 9);
        assert_eq!(services(&within, "").map(|s| s.len()), Ok(1));
        assert_eq!(held(&within), (145, 23 + 10 * (200 << 10)));
        // And past it: 128 aliases of a 128 KiB scalar add 16 MiB, refused by the ratio before
        // anything is built (about 2 GiB for a reader fed during the pass).
        let past = file(128 << 10, 126, 128);
        let got = services(&past, "").map(|s| s.len());
        assert!(
            matches!(&got, Err(e) if e.to_string().contains("times what the file writes")),
            "{got:?}"
        );
    }

    /// The stack reads a scalar's tag as the Compose reader reads it (`crates/formats`, which
    /// deploys the same file): `!!str` keeps the text, `null` included, another core tag keeps text
    /// of its own type, and one on text that is not of its type is refused. Each image is read by
    /// both, and both take the same image or both refuse it.
    #[test]
    fn a_tagged_image_reads_as_the_compose_reader_reads_it() {
        let file = |image: &str| format!("services:\n  web:\n    image: {image}\n");
        for (image, taken) in [
            ("example.com/web:1", true),
            ("!!str null", true),
            ("!!str ~", true),
            ("!!str true", true),
            ("!!str example.com/web:1", true),
            ("!!int 8080", true),
            ("!!binary aGVsbG8=", true),
            ("!!int x", false),
            ("!!float x", false),
            ("!!bool yes", false),
            ("!!null x", false),
        ] {
            let ours = services(&file(image), "").map(|s| s[0].image.clone());
            let theirs = ever_one_formats::compose::read_yaml(&file(image))
                .map(|c| c.services[0].image.clone());
            assert_eq!(ours.is_ok(), taken, "{image}: the stack read {ours:?}");
            assert_eq!(theirs.is_ok(), taken, "{image}: Compose read {theirs:?}");
            if let (Ok(ours), Ok(theirs)) = (&ours, &theirs) {
                assert_eq!(ours, theirs, "{image}");
            }
        }
    }

    /// Compose's own tags read as Compose reads them in one file, in the stack and in the Compose
    /// reader alike. `!override` is the value itself, so `build: !override {context: app}` builds
    /// `app`; read as a one-key mapping, it would build `.`, without a word. `!reset` is no value,
    /// as if the key were absent.
    #[test]
    fn compose_tags_read_as_compose_reads_them_in_one_file() {
        let web = |service: &str| format!("services:\n  web:\n{service}");
        for (text, image, context) in [
            (
                web("    build: !override {context: app}\n"),
                None,
                Some("app"),
            ),
            (web("    build: !override app\n"), None, Some("app")),
            (
                web("    build: {context: !override app}\n"),
                None,
                Some("app"),
            ),
            (
                "services:\n  web: !override {build: app}\n".to_owned(),
                None,
                Some("app"),
            ),
            (
                web("    image: !override example.com/web:1\n"),
                Some("example.com/web:1"),
                None,
            ),
            (
                web("    image: x\n    build: !reset {context: app}\n"),
                Some("x"),
                None,
            ),
            (web("    image: x\n    build: !reset\n"), Some("x"), None),
            (
                web("    image: !reset y\n    build: app\n"),
                None,
                Some("app"),
            ),
        ] {
            let want = (image.map(str::to_owned), context.map(str::to_owned));
            let ours = services(&text, "").map(|s| {
                let build = s[0].build.as_ref().map(|b| b.context.clone());
                (s[0].image.clone(), build)
            });
            let theirs = ever_one_formats::compose::read_yaml(&text).map(|c| {
                let build = c.services[0].build.as_ref().map(|b| b.context.clone());
                (c.services[0].image.clone(), build)
            });
            assert_eq!(ours, Ok(want.clone()), "{text}: the stack");
            assert_eq!(theirs, Ok(want), "{text}: Compose");
        }
        // A service whose only build is reset names no build: the stack's own refusal holds.
        let text = "services:\n  web:\n    build: !reset {context: app}\n";
        assert_eq!(
            services(text, ""),
            Err(StackError::Service {
                service: "web".into(),
                why: "names no image and no build".into()
            })
        );
        let theirs = ever_one_formats::compose::read_yaml(text)
            .map(|c| (c.services[0].image.clone(), c.services[0].build.is_some()));
        assert_eq!(theirs, Ok((None, false)));
    }

    /// Any other local tag is refused, naming it; so are a merge (`<<`) of a tagged value
    /// (`serde_norway`'s merge refuses it), a reset list item, a tagged key and a reset file. Both
    /// readers refuse each, in the same words.
    #[test]
    fn other_local_tags_and_tagged_merges_are_refused_by_both_readers() {
        for (text, why) in [
            (
                "services:\n  web:\n    build: !custom app\n",
                "uses the tag `!custom`, which Compose does not define",
            ),
            (
                "services:\n  web:\n    image: x\n    <<: !override {build: app}\n",
                "merges (`<<`) a value tagged `!override`",
            ),
            (
                "services:\n  web:\n    image: x\n    <<: [!override {build: app}]\n",
                "merges (`<<`) a value tagged `!override`",
            ),
            (
                "x-a: &a !reset {build: app}\nservices:\n  web:\n    image: x\n    <<: *a\n",
                "merges (`<<`) a value tagged `!reset`",
            ),
            (
                "services:\n  web:\n    image: x\n    ports: [!reset 80]\n",
                "resets (`!reset`) an item of a list",
            ),
            (
                "services:\n  !override web:\n    image: x\n",
                "tags a key with `!override`",
            ),
            ("!reset\n", "resets (`!reset`) the whole file"),
        ] {
            let ours = services(text, "").map(|s| s.len());
            let theirs = ever_one_formats::compose::read_yaml(text).map(|c| c.services.len());
            assert!(
                matches!(&ours, Err(e) if e.to_string().contains(why)),
                "{text}: the stack read {ours:?}"
            );
            assert!(
                matches!(&theirs, Err(e) if e.to_string().contains(why)),
                "{text}: Compose read {theirs:?}"
            );
        }
    }

    /// A file whose tags spell out past 4 MiB is refused before anything is built. A `%TAG` prefix
    /// of 64 KiB on 100 nodes of an `x-` field is 6.5 MB of tags, which a build that keeps them
    /// whole would hold (about 2 GB for a 256 KiB file).
    #[test]
    fn a_file_whose_tags_spell_out_past_the_text_limit_is_refused() {
        let text = format!(
            "%TAG !e! tag:{}:\n---\nx-tags: [{}]\nservices:\n  web:\n    image: x\n",
            "a".repeat(64 << 10),
            vec!["!e!a x"; 100].join(", ")
        );
        let got = services(&text, "").map(|s| s.len());
        assert!(
            matches!(&got, Err(e) if e.to_string().contains("more than 4 MiB of text once its tags")),
            "{got:?}"
        );
    }

    /// A reset key is refused where something else would give it back, by both readers in the same
    /// words. Beside a merge (`<<`) that brings `build`, a `build: !reset` would do nothing: both
    /// readers would build the merged `app`. Beside its own twin, the key written twice would read.
    #[test]
    fn a_reset_key_beside_a_merge_or_its_twin_is_refused_by_both_readers() {
        for (text, why) in [
            (
                "x-base: &base {build: app, restart: always}\nservices:\n  web:\n    <<: *base\n    \
                 image: example.com/web:1\n    build: !reset\n",
                "resets (`!reset`) `build` in a mapping that merges (`<<`)",
            ),
            (
                "services:\n  web:\n    image: x\n    build: !reset x\n    build: app\n",
                "names `build` twice in one mapping",
            ),
            (
                "services:\n  web:\n    image: x\n    build: app\n    build: !reset\n",
                "names `build` twice in one mapping",
            ),
        ] {
            let ours = services(text, "").map(|s| s.len());
            let theirs = ever_one_formats::compose::read_yaml(text).map(|c| c.services.len());
            assert!(
                matches!(&ours, Err(e) if e.to_string().contains(why)),
                "{text}: the stack read {ours:?}"
            );
            assert!(
                matches!(&theirs, Err(e) if e.to_string().contains(why)),
                "{text}: Compose read {theirs:?}"
            );
        }
    }

    /// A service that merges a large anchor twice, within every limit, is read in about the time
    /// its tree takes to build. Here the anchor has 20,000 keys (40,000 nodes, 240 KB of text) and
    /// the service merges it twice (80,000 nodes added). A merge that compares each key with every
    /// key taken before it makes about a billion comparisons: many times the build's time, however
    /// loaded the machine is. Both are timed in the same moment, so the bound is a ratio; and the
    /// fastest of a few runs counts, so one that stood still for a while does not.
    #[test]
    fn merging_a_large_anchor_takes_about_as_long_as_building_it() {
        use std::fmt::Write as _;
        use std::time::{Duration, Instant};
        let mut text = String::from("x-big: &big\n");
        for i in 0..20_000 {
            writeln!(text, "  k{i}: v").unwrap();
        }
        text.push_str("services:\n  web:\n    image: example.com/web:1\n    <<: [*big, *big]\n");
        assert!(
            text.len() < 256 << 10,
            "within the size limit: {}",
            text.len()
        );
        let fastest = |run: &dyn Fn()| {
            (0..3)
                .map(|_| {
                    let started = Instant::now();
                    run();
                    started.elapsed()
                })
                .min()
                .unwrap()
        };
        // The file's 40,011 nodes, and each alias's copy of the anchor: 2 × 40,001.
        let built = fastest(&|| assert_eq!(held(&text).0, 40_011 + 2 * 40_001));
        let took = fastest(&|| assert_eq!(services(&text, "").map(|s| s.len()), Ok(1)));
        assert!(
            took < built * 5 + Duration::from_millis(200),
            "the services took {took:?}, the tree alone {built:?}"
        );
    }

    /// 42 services, each merging one shared 120-variable `environment`: the merges add 10,206 nodes
    /// to a file that writes 499. A smaller file's aliases may add 50,000 nodes, copies included,
    /// so it reads here.
    #[test]
    fn a_stack_merging_a_shared_environment_into_each_service_reads() {
        let vars: Vec<String> = (1..=120).map(|i| format!("V{i}: a")).collect();
        let each = (1..=42)
            .map(|i| format!("  s{i}:\n    <<: *env\n    image: x\n"))
            .collect::<Vec<_>>()
            .concat();
        let text = format!(
            "x-env: &env\n  environment: {{{}}}\nservices:\n{each}",
            vars.join(", ")
        );
        assert_eq!(services(&text, "").map(|s| s.len()), Ok(42));
    }

    /// A refusal shows the file's text as `ever-one-yaml` shows it (`ever_one_yaml::shown`): at
    /// most 64 characters then `…`, each control, bidi or zero-width character escaped, for a
    /// service's name, a key written twice and a build argument's name.
    #[test]
    fn refusals_show_the_files_text_as_ever_one_yaml_shows_it() {
        let refused = |text: &str| services(text, "").unwrap_err().to_string();
        // A name of 65 characters: 64 shown, then `…`.
        let long = "a".repeat(65);
        let e = refused(&format!("services:\n  {long}:\n    image: x\n"));
        assert!(e.contains(&format!("`{}…`", "a".repeat(64))), "{e}");
        assert!(!e.contains(&long), "{e}");
        // ESC and U+202E in a service's name, written as YAML escapes.
        let e = refused("services:\n  \"a\\e[31m\\u202Eb\":\n    image: x\n");
        assert!(e.contains(r"`a\u{1b}[31m\u{202e}b`"), "{e}");
        assert!(!e.contains(['\u{1b}', '\u{202e}']), "{e}");
        // A key written twice, with U+2066 and a zero-width space in it.
        let e = refused(
            "services:\n  a:\n    image: x\n    \"k\\u2066\\u200Bk\": 1\n    \"k\\u2066\\u200Bk\": 2\n",
        );
        assert!(e.contains(r"k\u{2066}\u{200b}k"), "{e}");
        assert!(!e.contains(['\u{2066}', '\u{200b}']), "{e}");
        // A build argument's name with a line separator.
        let e = refused(
            "services:\n  a:\n    build:\n      context: .\n      args:\n        \"A\\u2028B\": x\n",
        );
        assert!(e.contains(r"`A\u{2028}B`"), "{e}");
        assert!(!e.contains('\u{2028}'), "{e}");
        // One that is not text, and one too long to be a name: both cut and escaped.
        let e = refused(&format!(
            "services:\n  a:\n    build:\n      context: .\n      args:\n        \"{}\\u202E\": [x]\n",
            "B".repeat(70)
        ));
        assert!(e.contains(&format!("`{}…`", "B".repeat(64))), "{e}");
    }
}
