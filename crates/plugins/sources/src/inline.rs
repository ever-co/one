//! Inline sources (spec 029 / H08 decision 28): a Dockerfile built with an empty context or with
//! a few files of its own, or a Compose document, kept in the resource's spec and so versioned
//! with it (H01 generations). Spec H11 builds the Dockerfile; spec H05 imports the Compose
//! document as a stack.
//!
//! The resource model's schema bounds the sizes; [`problems`] adds what a schema cannot say:
//! context paths that stay inside, no file named twice, files only beside a Dockerfile, and a
//! Compose document that is one YAML mapping with services that name an image or a build. The
//! document's shape is read as a stream of events ([`ever_one_yaml`]), under the limits every YAML
//! file is read under: what its aliases add is counted before anything is built, and bounded as
//! every Compose reader bounds it. A document whose shape is right is then read by the Compose
//! reader ([`ever_one_formats::compose::read_yaml`]), which builds it within that bound, its
//! aliases copied, and the check refuses what that reader refuses.

use ever_one_formats::ReadError;
use ever_one_resources_api::schema::Problem;
use ever_one_vcs_api::{InlineFile, InlineSource};
use ever_one_yaml::{Aliases, Event, shown};
use serde_json::Value;

/// What is wrong with an inline source block.
pub(crate) fn problems(block: &Value) -> Vec<Problem> {
    let mut out = Vec::new();
    let dockerfile = block.get("dockerfile").and_then(Value::as_str);
    let files = block
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if dockerfile.is_none() && !files.is_empty() {
        out.push(Problem::new(
            "/source/files",
            "files are an inline Dockerfile's build context",
        ));
    }
    let mut seen: Vec<String> = Vec::new();
    for (i, f) in files.iter().enumerate() {
        let path = f.get("path").and_then(Value::as_str).unwrap_or_default();
        let here = format!("/source/files/{i}/path");
        if let Some(why) = ever_one_vcs_api::overlay::path_problem(path) {
            out.push(Problem::new(here, why));
        } else if seen.iter().any(|s| s == path) {
            out.push(Problem::new(here, "is named by another file"));
        } else if path == "Dockerfile" {
            out.push(Problem::new(
                here,
                "the Dockerfile is the `dockerfile` field",
            ));
        } else {
            seen.push(path.to_owned());
        }
    }
    if let Some(compose) = block.get("compose").and_then(Value::as_str) {
        for why in compose_problems(compose) {
            out.push(Problem::new("/source/compose", why));
        }
    }
    out
}

/// An inline source block as the build sees it.
pub(crate) fn source(resource_id: &str, block: &Value) -> InlineSource {
    let text = |k: &str| block.get(k).and_then(Value::as_str).map(str::to_owned);
    InlineSource {
        resource_id: resource_id.to_owned(),
        dockerfile: text("dockerfile"),
        compose: text("compose"),
        files: block
            .get("files")
            .and_then(Value::as_array)
            .map_or_default(|files| {
                files
                    .iter()
                    .filter_map(|f| {
                        Some(InlineFile {
                            path: f.get("path")?.as_str()?.to_owned(),
                            content: f.get("content")?.as_str()?.to_owned(),
                        })
                    })
                    .collect()
            }),
    }
}

/// A container being read: a mapping (expecting a key or a value) or a sequence.
#[derive(Debug)]
enum Frame {
    Mapping {
        key: Option<String>,
        expect_key: bool,
        /// For a service's mapping: its name and whether it names an image or a build.
        service: Option<(String, bool)>,
    },
    Sequence,
}

/// Reads a Compose document's shape from its events.
#[derive(Debug, Default)]
struct Shape {
    stack: Vec<Frame>,
    top_is_mapping: Option<bool>,
    services: Option<bool>,
    service_count: usize,
    problems: Vec<String>,
}

impl Shape {
    /// The key path of the value about to start (`["services", "web"]`).
    fn path(&self) -> Vec<&str> {
        self.stack
            .iter()
            .filter_map(|f| match f {
                Frame::Mapping { key: Some(k), .. } => Some(k.as_str()),
                _ => None,
            })
            .collect()
    }

    /// A value (scalar, alias or container) starts in the current frame.
    fn value(&mut self, container: Option<bool>) {
        let depth = self.stack.len();
        let path: Vec<String> = self.path().iter().map(|s| (*s).to_owned()).collect();
        if depth == 0 {
            self.top_is_mapping = Some(container == Some(true));
        } else if depth == 1 && path.first().map(String::as_str) == Some("services") {
            self.services = Some(container == Some(true));
        } else if depth == 2 && path.first().map(String::as_str) == Some("services") {
            self.service_count += 1;
            // A scalar or a list here is not a service. An alias, or a tagged scalar or list,
            // does not come here: it is left to the reader ([`Shape::left_to_reader`]).
            if container == Some(false) {
                self.problems.push(format!(
                    "the service `{}` is not a mapping",
                    shown(path.get(1).map_or("", String::as_str))
                ));
            }
        }
        if let Some(Frame::Mapping { expect_key, .. }) = self.stack.last_mut() {
            *expect_key = true;
        }
    }

    /// Whether the value about to start is at a service's place (`services.<name>`).
    fn at_service(&self) -> bool {
        self.stack.len() == 2 && self.path().first() == Some(&"services")
    }

    /// A value at a service's place that the shape pass does not read into: an alias, which
    /// stands for a mapping defined elsewhere, or a tagged scalar or list (`!reset null`). It is
    /// counted as a service and left to the Compose reader, which leaves a reset one out and
    /// refuses any other that is not a mapping.
    fn left_to_reader(&mut self) {
        self.service_count += 1;
        if let Some(Frame::Mapping { expect_key, .. }) = self.stack.last_mut() {
            *expect_key = true;
        }
    }

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Scalar(text, _, _, tag) => {
                let is_key = matches!(
                    self.stack.last(),
                    Some(Frame::Mapping {
                        expect_key: true,
                        ..
                    })
                );
                if is_key {
                    if let Some(Frame::Mapping {
                        key,
                        expect_key,
                        service,
                    }) = self.stack.last_mut()
                    {
                        if let Some((_, named)) = service
                            && matches!(text.as_str(), "image" | "build" | "<<" | "extends")
                        {
                            *named = true;
                        }
                        *key = Some(text);
                        *expect_key = false;
                    }
                } else if tag.is_some() && self.at_service() {
                    self.left_to_reader();
                } else {
                    self.value(Some(false));
                }
            }
            Event::Alias(_) => {
                let is_key = matches!(
                    self.stack.last(),
                    Some(Frame::Mapping {
                        expect_key: true,
                        ..
                    })
                );
                if is_key {
                    if let Some(Frame::Mapping {
                        key, expect_key, ..
                    }) = self.stack.last_mut()
                    {
                        *key = Some("*".to_owned());
                        *expect_key = false;
                    }
                } else if self.at_service() {
                    self.left_to_reader();
                } else {
                    self.value(None);
                }
            }
            Event::MappingStart(..) => {
                let depth = self.stack.len();
                let path: Vec<String> = self.path().iter().map(|s| (*s).to_owned()).collect();
                let service = (depth == 2 && path.first().map(String::as_str) == Some("services"))
                    .then(|| (path.get(1).cloned().unwrap_or_default(), false));
                self.value(Some(true));
                self.stack.push(Frame::Mapping {
                    key: None,
                    expect_key: true,
                    service,
                });
            }
            Event::SequenceStart(_, tag) => {
                if tag.is_some() && self.at_service() {
                    self.left_to_reader();
                } else {
                    self.value(Some(false));
                }
                self.stack.push(Frame::Sequence);
            }
            Event::MappingEnd => {
                if let Some(Frame::Mapping {
                    service: Some((name, false)),
                    ..
                }) = self.stack.pop()
                {
                    self.problems.push(format!(
                        "the service `{}` names no image or build",
                        shown(&name)
                    ));
                }
            }
            Event::SequenceEnd => {
                self.stack.pop();
            }
            Event::StreamStart
            | Event::StreamEnd
            | Event::DocumentStart
            | Event::DocumentEnd
            | Event::Nothing => {}
        }
    }
}

/// What is wrong with a Compose document's shape. A document whose shape is right is then read
/// by the Compose reader that deploys it (`crates/formats`), so what that reader refuses is
/// refused here too, before the document is saved: an alias inside the value
/// its own anchor names, a key written twice in one mapping, a core tag on a value that is not of
/// its type, an integer past 64 bits. That reader builds from the same bounded pass, so the
/// document cannot grow while it is read. Each service it read must name an image or a build, and
/// one must be left, as the stack build needs: the shape pass sees no further
/// than the keys written at a service's place, and leaves an alias or a tagged scalar or list
/// there (`!reset null`) to the reader, which leaves a reset service out and refuses any other
/// that is not a mapping. A service that uses `extends`, which the reader notes
/// and does not apply, is refused in the stack build's words; the shape pass
/// counts `extends` as naming an image so that it reaches those words. A service's name is shown
/// as [`shown`] shows the file's text.
pub(crate) fn compose_problems(text: &str) -> Vec<String> {
    let mut shape = Shape::default();
    let read = ever_one_yaml::events(text, Aliases::Bounded, |ev, _| {
        shape.on_event(ev);
        Ok(())
    });
    if let Err(refused) = read {
        return vec![refused.to_string()];
    }
    let mut out = shape.problems;
    if shape.top_is_mapping != Some(true) {
        out.push("is not a mapping".to_owned());
    } else if shape.services != Some(true) {
        out.push("has no `services` mapping".to_owned());
    } else if shape.service_count == 0 {
        out.push("defines no service".to_owned());
    }
    if out.is_empty() {
        match ever_one_formats::compose::read_yaml(text) {
            Err(ReadError::Syntax(why)) => out.push(
                why.strip_prefix("the file ")
                    .map_or_else(|| why.clone(), str::to_owned),
            ),
            Err(shape @ ReadError::Shape { .. }) => out.push(shape.to_string()),
            Ok(compose) if compose.services.is_empty() => out.push("defines no service".to_owned()),
            Ok(compose) => out.extend(compose.services.iter().filter_map(|service| {
                let name = shown(&service.name);
                // The reader notes `extends` and does not apply it; the stack build refuses it.
                let extends = format!("services.{}.extends", service.name);
                if compose.findings.iter().any(|f| f.path == extends) {
                    Some(format!(
                        "the service `{name}` uses `extends`, which is not read: write the \
                         service out"
                    ))
                } else if service.image.is_none() && service.build.is_none() {
                    Some(format!("the service `{name}` names no image or build"))
                } else {
                    None
                }
            })),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{compose_problems, problems, source};

    #[test]
    fn compose_documents_need_services_that_name_an_image_or_a_build() {
        let ok = "x-common: &common\n  restart: always\nservices:\n  web:\n    build: .\n    ports: [\"8080:80\"]\n  cache:\n    image: valkey/valkey:8\n    <<: *common\n  worker:\n    <<: *common\n    image: app\n";
        assert!(
            compose_problems(ok).is_empty(),
            "{:?}",
            compose_problems(ok)
        );
        for (doc, why) in [
            ("services: {}\n", "defines no service"),
            ("version: '3'\n", "has no `services` mapping"),
            ("services: [web]\n", "has no `services` mapping"),
            ("- a\n- b\n", "is not a mapping"),
            (
                "services:\n  web:\n    ports: [80]\n",
                "names no image or build",
            ),
            ("services:\n  web: nginx\n", "is not a mapping"),
            ("services:\n  web: {image: x\n", "is not YAML"),
            (
                "services:\n  a: {image: x}\n---\nservices:\n  b: {image: y}\n",
                "more than one",
            ),
        ] {
            let got = compose_problems(doc);
            assert!(got.iter().any(|p| p.contains(why)), "{doc:?}: {got:?}");
        }
    }

    /// A document whose tags spell out past 4 MiB is refused before
    /// anything is built. Within an inline document's 65,536 characters, a `%TAG` prefix of
    /// 60,000 bytes on 100 nodes is 6 MB of tags, which the check held whole before, per request.
    #[test]
    fn a_document_whose_tags_spell_out_past_the_text_limit_is_refused() {
        let doc = format!(
            "%TAG !e! tag:{}:\n---\nx-tags: [{}]\nservices:\n  web:\n    image: x\n",
            "a".repeat(60_000),
            vec!["!e!a x"; 100].join(", ")
        );
        assert!(doc.len() < 65_536, "{}", doc.len());
        let got = compose_problems(&doc);
        assert!(
            got.len() == 1 && got[0].contains("more than 4 MiB of text once its tags"),
            "{got:?}"
        );
    }

    /// Each service the Compose reader read names an
    /// image or a build, and there is one, as the stack build needs. The shape pass counts an
    /// alias, a merge or a tagged value at a service's place as a service that names an image;
    /// the stack refused these at build time.
    #[test]
    fn a_service_the_reader_reads_without_an_image_or_a_build_is_refused() {
        for (doc, why) in [
            (
                "x-a: &a {ports: [80]}\nservices:\n  web: *a\n",
                "the service `web` names no image or build",
            ),
            (
                "x-a: &a {ports: [80]}\nservices:\n  web: {<<: *a}\n",
                "the service `web` names no image or build",
            ),
            (
                "services:\n  web: {image: !reset x}\n",
                "the service `web` names no image or build",
            ),
            (
                "services:\n  web: !reset {image: x}\n",
                "defines no service",
            ),
        ] {
            assert_eq!(compose_problems(doc), vec![why.to_owned()], "{doc}");
        }
    }

    /// The Compose reader leaves out a service reset with a scalar or a list
    /// (`!reset null`, `!reset []`) as it leaves out one reset with a mapping, so the shape pass
    /// leaves a tagged value at a service's place to that reader, as it leaves an alias. An
    /// untagged scalar there is still refused by the shape pass, and a tagged one the reader keeps
    /// is refused by the reader.
    #[test]
    fn a_service_reset_with_a_scalar_or_a_list_is_left_to_the_reader() {
        let cases: [(&str, &[&str]); 7] = [
            ("services:\n  old: !reset null\n", &["defines no service"]),
            ("services:\n  old: !reset null\n  web: {image: x}\n", &[]),
            ("services:\n  old: !reset []\n  web: {image: x}\n", &[]),
            (
                "services:\n  old: !reset {image: x}\n",
                &["defines no service"],
            ),
            (
                "services:\n  web: !override x\n",
                &["services.web: a service is a map"],
            ),
            (
                "services:\n  web: !override [x]\n",
                &["services.web: a service is a map"],
            ),
            (
                "services:\n  web: x\n",
                &["the service `web` is not a mapping"],
            ),
        ];
        let got: Vec<(&str, Vec<String>)> = cases
            .iter()
            .map(|(doc, _)| (*doc, compose_problems(doc)))
            .collect();
        let want: Vec<(&str, Vec<String>)> = cases
            .iter()
            .map(|(doc, why)| (*doc, why.iter().map(|w| (*w).to_owned()).collect()))
            .collect();
        assert_eq!(got, want);
    }

    /// The Compose reader does not apply `extends` (it notes it), and the stack
    /// build refuses a service that uses it. The check says so in the stack's words, in each of
    /// its forms and with an image beside it, rather than "names no image or build".
    #[test]
    fn a_service_that_uses_extends_is_refused_in_the_stacks_words() {
        let words = "the service `web` uses `extends`, which is not read: write the service out";
        let docs = [
            "services:\n  base: {image: x}\n  web: {extends: base}\n",
            "services:\n  base: {image: x}\n  web: {extends: {service: base}}\n",
            "services:\n  web: {extends: {file: other.yml, service: web}}\n",
            "services:\n  base: {image: x}\n  web: {image: x, extends: base}\n",
        ];
        let got: Vec<(&str, Vec<String>)> = docs
            .iter()
            .map(|doc| (*doc, compose_problems(doc)))
            .collect();
        let want: Vec<(&str, Vec<String>)> = docs
            .iter()
            .map(|doc| (*doc, vec![words.to_owned()]))
            .collect();
        assert_eq!(got, want);
    }

    /// A service name in a refusal is shown as `ever-one-yaml` shows the file's
    /// text: control characters escaped, at most 64 characters, then `…`. The shape pass's two
    /// refusals, the check after the read, and the Compose reader's own.
    #[test]
    fn a_service_name_in_a_refusal_is_escaped_and_cut() {
        let cases = [
            (
                "services:\n  \"a\\eb\": x\n".to_owned(),
                "the service `a\\u{1b}b` is not a mapping".to_owned(),
            ),
            (
                "services:\n  \"a\\eb\": {ports: [80]}\n".to_owned(),
                "the service `a\\u{1b}b` names no image or build".to_owned(),
            ),
            (
                "services:\n  \"a\\eb\": {image: !reset x}\n".to_owned(),
                "the service `a\\u{1b}b` names no image or build".to_owned(),
            ),
            (
                "services:\n  \"a\\eb\": {extends: b}\n".to_owned(),
                "the service `a\\u{1b}b` uses `extends`, which is not read: write the service out"
                    .to_owned(),
            ),
            (
                "services:\n  \"a\\eb\": !override x\n".to_owned(),
                "services.a\\u{1b}b: a service is a map".to_owned(),
            ),
            (
                format!("services:\n  {}: {{image: !reset x}}\n", "s".repeat(100)),
                format!("the service `{}…` names no image or build", "s".repeat(64)),
            ),
        ];
        let got: Vec<(&str, Vec<String>)> = cases
            .iter()
            .map(|(doc, _)| (doc.as_str(), compose_problems(doc)))
            .collect();
        let want: Vec<(&str, Vec<String>)> = cases
            .iter()
            .map(|(doc, why)| (doc.as_str(), vec![why.clone()]))
            .collect();
        assert_eq!(got, want);
    }

    /// The Compose reader's own errors reach the check in words.
    #[test]
    fn the_readers_own_errors_reach_the_check_in_words() {
        assert_eq!(
            compose_problems("services:\n  web:\n    image: x\n    labels: {~: a}\n"),
            vec![
                "has a key that is not text (null, a list or a mapping): write each key as text"
                    .to_owned()
            ]
        );
        assert_eq!(
            compose_problems("services:\n  web:\n    <<: 1\n    image: x\n"),
            vec![
                "merges (`<<`) something that is not a mapping: merge a mapping, or a list of \
                 mappings"
                    .to_owned()
            ]
        );
    }

    /// Nine levels of ten aliases each would be a billion nodes if expanded. The aliases are
    /// counted, never copied, and what they would add is past the limit every Compose reader
    /// shares. So the document is refused here, as it is when it is built or deployed.
    #[test]
    fn a_document_of_aliases_is_refused_not_expanded() {
        use std::fmt::Write as _;
        let mut doc = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
        for i in 1..9 {
            let p = i - 1;
            let _ = writeln!(
                doc,
                "a{i}: &a{i} [*a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}]"
            );
        }
        doc.push_str("services:\n  web:\n    image: x\n    x-bomb: *a8\n");
        assert_eq!(
            compose_problems(&doc),
            [
                "has aliases that would add more than 100000 nodes once copied, the most any file's \
              aliases may add: repeat fewer or smaller values through aliases"
            ]
        );
    }

    /// The check refuses what the stack's Compose reader
    /// refuses when it is deployed, so such a document is never saved to fail later: an alias
    /// inside the value its own anchor names, a key written twice in one mapping, a core tag on a
    /// value that is not of its type, and an integer past 64 bits. Each was saved before.
    #[test]
    fn the_check_refuses_what_the_compose_reader_refuses() {
        for (doc, why) in [
            (
                "x-a: &a [*a]\nservices:\n  web: {image: x}\n",
                "an alias inside the value its anchor names",
            ),
            (
                "services:\n  web: {image: x}\n  web: {image: y}\n",
                "names `web` twice in one mapping",
            ),
            (
                "services:\n  web: {image: x, image: y}\n",
                "names `image` twice in one mapping",
            ),
            (
                "services:\n  web: {image: x, x-port: !!int x}\n",
                "tags a value as an integer",
            ),
            (
                "services:\n  web: {image: x, x-big: 123456789012345678901234567890}\n",
                "larger than Ever One reads",
            ),
        ] {
            let got = compose_problems(doc);
            assert!(got.len() == 1 && got[0].contains(why), "{doc:?}: {got:?}");
        }
    }

    /// 42 services, each merging one shared 120-variable `environment`: the
    /// merges add 10,206 nodes to a document that writes 499. The build reads it, so the check
    /// made when the resource is created accepts it too.
    #[test]
    fn a_stack_merging_a_shared_environment_into_each_service_has_no_problem() {
        let vars: Vec<String> = (1..=120).map(|i| format!("V{i}: a")).collect();
        let each = (1..=42)
            .map(|i| format!("  s{i}:\n    <<: *env\n    image: x\n"))
            .collect::<Vec<_>>()
            .concat();
        let doc = format!(
            "x-env: &env\n  environment: {{{}}}\nservices:\n{each}",
            vars.join(", ")
        );
        assert_eq!(compose_problems(&doc), Vec::<String>::new());
    }

    /// A document nested 30,000 levels deep (60 KB, under the schema's 65,536 characters) is a
    /// problem, on a 2 MiB stack (a tokio worker's, where the resource check runs): it is never
    /// read by a loader that recurses once per level and overflows the stack, which aborts the
    /// server. A document nested 100 levels still reads.
    #[test]
    fn a_deeply_nested_document_is_refused_without_recursing() {
        let on_a_small_stack = |text: String| {
            std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || compose_problems(&text))
                .unwrap()
                .join()
                .unwrap()
        };
        let got = on_a_small_stack(format!("{}x", "- ".repeat(30_000)));
        assert!(got.iter().any(|p| p.contains("deeper than 128")), "{got:?}");
        let within = format!(
            "x-deep:\n  {}x\nservices:\n  web:\n    image: x\n",
            "- ".repeat(100)
        );
        assert_eq!(on_a_small_stack(within), Vec::<String>::new());
    }

    #[test]
    fn inline_contexts_stay_inside_and_name_each_file_once() {
        let ok = json!({ "kind": "inline", "dockerfile": "FROM scratch\nCOPY a.txt /\n",
                         "files": [{ "path": "a.txt", "content": "x" }, { "path": "conf/b", "content": "y" }] });
        assert_eq!(
            problems(&ok),
            Vec::<ever_one_resources_api::schema::Problem>::new()
        );
        let got = source("res_1", &ok);
        assert_eq!(got.files.len(), 2);
        assert_eq!(
            got.dockerfile.as_deref(),
            Some("FROM scratch\nCOPY a.txt /\n")
        );
        let bad = json!({ "kind": "inline", "dockerfile": "FROM x\n",
                          "files": [{ "path": "../a", "content": "" }, { "path": "b", "content": "" },
                                    { "path": "b", "content": "" }, { "path": "Dockerfile", "content": "" }] });
        let pointers: Vec<String> = problems(&bad).into_iter().map(|p| p.pointer).collect();
        assert_eq!(
            pointers,
            [
                "/source/files/0/path",
                "/source/files/2/path",
                "/source/files/3/path"
            ]
        );
        let compose_files = json!({ "kind": "inline", "compose": "services:\n  a: {image: x}\n",
                                    "files": [{ "path": "a", "content": "" }] });
        assert_eq!(problems(&compose_files)[0].pointer, "/source/files");
        let bad_compose = json!({ "kind": "inline", "compose": "services: {}\n" });
        assert_eq!(problems(&bad_compose)[0].pointer, "/source/compose");
    }
}
