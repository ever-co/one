//! Production's image pins: the digest each image of an app runs in production.
//!
//! Dev and stage follow a tag (`:dev`, `:stage`), and the Argo CD Image Updater writes each new
//! build's digest. Production never moves by itself: a release is one reviewed commit that changes
//! a digest, so production's render has no Image Updater annotation and refuses an image without a
//! digest.
//!
//! The deployment repository holds the pins, not the manifest (a release must not need a commit in
//! the app's repository). [`Pins::read`] finds them in the app's folder as Argo CD applies them, the
//! first that names an image winning:
//!
//! 1. `.argocd-source-<namespace>.yaml`, then `.argocd-source.yaml`: Argo CD's overrides (the file
//!    the Image Updater wrote before production was pinned, or one edited by hand since). The
//!    render never writes them.
//! 2. `kustomization.yaml`'s `images`.
//! 3. The `image` of the Deployments.
//!
//! A pinned reference is kept as it is written, tag included (`<repository>:prod@sha256:…` and
//! `<repository>@sha256:…` are two pod templates), so a render never rolls a pod by rewording it.

use std::collections::BTreeMap;

use ever_one_yaml::Yaml;
use serde_json::Value;

use super::manifest::{AppManifest, Env};

/// Argo CD's override file for every Application that reads the folder.
const OVERRIDES: &str = ".argocd-source.yaml";

/// The digest of the committed examples (`examples/apps/rendered`): no real image has it.
pub const EXAMPLE_DIGEST: &str =
    "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Why a digest given for dev or stage is refused.
pub const PROD_ONLY: &str = "digests are for prod: dev and stage follow their tag";

/// One image's pin.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pin {
    /// The whole reference: `<repository>[:<tag>]@sha256:…`.
    reference: String,
    /// The Argo CD override file that says so, which wins over anything the render writes.
    overridden_by: Option<String>,
}

/// The images pinned by digest, by repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pins {
    pinned: BTreeMap<String, Pin>,
    /// Repositories the Deployments pin at different digests, with what they say.
    split: BTreeMap<String, String>,
}

/// A file of an app's folder that can hold a pin (what [`Pins::read`] reads).
#[must_use]
pub fn is_pin_file(name: &str) -> bool {
    let between = |prefix: &str, suffix: &str| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| rest.strip_suffix(suffix).is_some())
    };
    name == "kustomization.yaml"
        || name == OVERRIDES
        || between(".argocd-source-", ".yaml")
        || between("deploy-", ".json")
}

/// `sha256:` and 64 lower-case hexadecimal digits.
fn is_digest(text: &str) -> bool {
    text.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// `<repository>[:<tag>][@<digest>]` → the repository and the digest, when it is a valid one.
fn parts(reference: &str) -> (&str, Option<&str>) {
    let (name, digest) = match reference.split_once('@') {
        Some((name, digest)) => (name, Some(digest).filter(|d| is_digest(d))),
        None => (reference, None),
    };
    // A colon after the last slash starts the tag; one before it is a registry's port.
    let path = name.rfind('/').map_or(0, |slash| slash + 1);
    let end = name[path..]
        .find(':')
        .map_or(name.len(), |colon| path + colon);
    (&name[..end], digest)
}

/// The text at `key` of a YAML mapping.
fn text<'a>(entry: &'a Yaml, key: &str) -> Option<&'a str> {
    entry[key].as_str()
}

/// The `kustomize.images` of an Argo CD override file: image replaced → its reference now.
fn overrides(file: &str, body: &str) -> Result<Option<Vec<(String, String)>>, String> {
    let doc = ever_one_yaml::load(body).map_err(|e| format!("{file} {e}"))?;
    let Some(doc) = doc else {
        return Ok(None);
    };
    let Some(images) = doc["kustomize"]["images"].as_vec() else {
        return Ok(None);
    };
    images
        .iter()
        .map(|entry| {
            let entry = entry
                .as_str()
                .ok_or_else(|| format!("{file}: an entry of kustomize.images is not text"))?;
            Ok(match entry.split_once('=') {
                Some((name, now)) => (name.to_owned(), now.to_owned()),
                None => (parts(entry).0.to_owned(), entry.to_owned()),
            })
        })
        .collect::<Result<_, String>>()
        .map(Some)
}

/// The `images` of a `kustomization.yaml`: image replaced → its reference now. An entry that sets
/// neither a tag nor a digest pins nothing.
fn kustomize_images(file: &str, body: &str) -> Result<Vec<(String, String)>, String> {
    let doc = ever_one_yaml::load(body).map_err(|e| format!("{file} {e}"))?;
    let Some(images) = doc.as_ref().and_then(|d| d["images"].as_vec()) else {
        return Ok(Vec::new());
    };
    Ok(images
        .iter()
        .filter_map(|entry| {
            let name = text(entry, "name")?;
            let mut now = text(entry, "newName").unwrap_or(name).to_owned();
            let (tag, digest) = (text(entry, "newTag"), text(entry, "digest"));
            if tag.is_none() && digest.is_none() {
                return None;
            }
            if let Some(tag) = tag {
                now.push(':');
                now.push_str(tag);
            }
            if let Some(digest) = digest {
                now.push('@');
                now.push_str(digest);
            }
            Some((name.to_owned(), now))
        })
        .collect())
}

/// The images of a Deployment's containers.
fn container_images(body: &str) -> Vec<String> {
    let Ok(deployment) = serde_json::from_str::<Value>(body) else {
        // The render writes the whole file again: one it cannot read pins nothing.
        return Vec::new();
    };
    deployment["spec"]["template"]["spec"]["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|container| container["image"].as_str().map(str::to_owned))
        .collect()
}

impl Pins {
    /// The pins of the committed examples: every image of `app` at [`EXAMPLE_DIGEST`].
    #[must_use]
    pub fn example(app: &AppManifest) -> Self {
        let pinned = app
            .images
            .values()
            .map(|repository| (repository.clone(), Pin::at(repository, EXAMPLE_DIGEST)))
            .collect();
        Self {
            pinned,
            split: BTreeMap::new(),
        }
    }

    /// The digests production runs now, from `folder`: the files of `apps/<id>-prod/` in the
    /// deployment repository, name → contents (those [`is_pin_file`] names are enough). An image no
    /// file pins is left out, and [`Pins::images`] refuses it.
    ///
    /// # Errors
    /// An override the render would write around: an Argo CD override file that sets an image to a
    /// moving tag or to another repository. A file that is not the YAML it should be.
    pub fn read(app: &AppManifest, folder: &BTreeMap<String, String>) -> Result<Self, String> {
        let ns = app.namespace(Env::Prod);
        let mut pins = Self::default();
        // Argo CD merges the two override files, the Application's own over the folder's: a list
        // in the first replaces the second's.
        let mut overriding = None;
        for name in [format!(".argocd-source-{ns}.yaml"), OVERRIDES.to_owned()] {
            if let Some(body) = folder.get(&name) {
                let file = format!("apps/{ns}/{name}");
                if let Some(images) = overrides(&file, body)? {
                    overriding = Some((file, images));
                    break;
                }
            }
        }
        let kustomization = format!("apps/{ns}/kustomization.yaml");
        let replaced = folder
            .get("kustomization.yaml")
            .map(|body| kustomize_images(&kustomization, body))
            .transpose()?
            .unwrap_or_default();

        for (role, repository) in &app.images {
            let named = |images: &[(String, String)]| {
                images
                    .iter()
                    .find(|(name, _)| name == repository)
                    .map(|(_, now)| now.clone())
            };
            if let Some((file, images)) = &overriding
                && let Some(reference) = named(images)
            {
                if !matches!(parts(&reference), (name, Some(_)) if name == repository) {
                    return Err(format!(
                        "{file}: sets image `{role}` to `{reference}`, over whatever the render \
                         writes; pin `{repository}` by digest there, or delete the entry"
                    ));
                }
                pins.pinned.insert(
                    repository.clone(),
                    Pin {
                        reference,
                        overridden_by: Some(file.clone()),
                    },
                );
                continue;
            }
            let found = if let Some(reference) = named(&replaced) {
                vec![(kustomization.clone(), reference)]
            } else {
                app.processes
                    .iter()
                    .filter(|process| process.image == *role)
                    .filter_map(|process| {
                        let name = format!("deploy-{}.json", process.name);
                        let image = container_images(folder.get(&name)?)
                            .into_iter()
                            .find(|image| parts(image).0 == repository)?;
                        Some((format!("apps/{ns}/{name}"), image))
                    })
                    .collect()
            };
            pins.found(repository, &found);
        }
        Ok(pins)
    }

    /// Records what the files say of `repository`: one digest pins it, two are a person's to settle.
    fn found(&mut self, repository: &str, found: &[(String, String)]) {
        let pinned: Vec<&(String, String)> = found
            .iter()
            .filter(|(_, image)| matches!(parts(image), (name, Some(_)) if name == repository))
            .collect();
        let Some((_, reference)) = pinned.first() else {
            return;
        };
        if pinned
            .iter()
            .all(|(_, image)| parts(image).1 == parts(reference).1)
        {
            self.pinned.insert(
                repository.to_owned(),
                Pin {
                    reference: reference.clone(),
                    overridden_by: None,
                },
            );
        } else {
            let said: Vec<String> = pinned
                .iter()
                .map(|(file, image)| format!("{file} has {}", parts(image).1.unwrap_or_default()))
                .collect();
            self.split.insert(repository.to_owned(), said.join(", "));
        }
    }

    /// These pins with the digests a person gives, each `<role>=sha256:<64 hexadecimal digits>`.
    /// The digest an image already has changes nothing, not even its tag.
    ///
    /// # Errors
    /// A role the manifest does not have, one given twice, two digests for one repository, text
    /// that is not a digest, or a digest an Argo CD override file would hide.
    pub fn with<S: AsRef<str>>(mut self, app: &AppManifest, given: &[S]) -> Result<Self, String> {
        let mut seen: Vec<(&str, &str, &str)> = Vec::new();
        for one in given {
            let one = one.as_ref().trim();
            let (role, digest) = one
                .split_once('=')
                .filter(|(_, digest)| is_digest(digest))
                .ok_or_else(|| {
                    format!("`{one}` is not <image role>=sha256:<64 hexadecimal digits>")
                })?;
            let repository = app.images.get(role).ok_or_else(|| {
                let roles: Vec<String> = app.images.keys().map(|r| format!("`{r}`")).collect();
                format!(
                    "no image role `{role}`: the manifest has {}",
                    roles.join(", ")
                )
            })?;
            for (other, same, theirs) in &seen {
                if *other == role {
                    return Err(format!("image role `{role}` is given two digests"));
                }
                // A pin is the repository's: two roles of one repository run one digest.
                if *same == repository.as_str() && *theirs != digest {
                    return Err(format!(
                        "image roles `{other}` and `{role}` are both `{repository}`: give them one \
                         digest"
                    ));
                }
            }
            seen.push((role, repository.as_str(), digest));
            self.split.remove(repository);
            if let Some(pin) = self.pinned.get(repository) {
                if parts(&pin.reference).1 == Some(digest) {
                    continue;
                }
                if let Some(file) = &pin.overridden_by {
                    return Err(format!(
                        "{file} pins image `{role}` at another digest, and Argo CD applies that \
                         file over the Deployments: change the digest there and render again \
                         without giving it, or delete the file first"
                    ));
                }
            }
            self.pinned
                .insert(repository.clone(), Pin::at(repository, digest));
        }
        Ok(self)
    }

    /// The image each role of `app` runs in `env`: the environment's tag in dev and stage, the
    /// pinned reference in production.
    ///
    /// # Errors
    /// Production, with an image these pins do not hold: each one, by role.
    pub fn images<'a>(
        &self,
        app: &'a AppManifest,
        env: Env,
    ) -> Result<BTreeMap<&'a str, String>, String> {
        let mut images = BTreeMap::new();
        let mut missing = Vec::new();
        for (role, repository) in &app.images {
            if env != Env::Prod {
                images.insert(role.as_str(), format!("{repository}:{env}"));
            } else if let Some(pin) = self.pinned.get(repository) {
                images.insert(role.as_str(), pin.reference.clone());
            } else {
                let why = self
                    .split
                    .get(repository)
                    .map(|said| format!(": {said}"))
                    .unwrap_or_default();
                missing.push(format!("`{role}` ({repository}{why})"));
            }
        }
        if missing.is_empty() {
            return Ok(images);
        }
        Err(format!(
            "production images are pinned by digest, and {ns} has none for {list}. Give each one \
             once (`ever-one apps render … --digest <role>=sha256:<digest>`); later renders keep \
             what apps/{ns}/ holds",
            ns = app.namespace(env),
            list = missing.join(", "),
        ))
    }
}

impl Pin {
    /// `repository` at `digest`, written as production's tag and the digest (what a Kustomize
    /// override of `:prod` gives).
    fn at(repository: &str, digest: &str) -> Self {
        Self {
            reference: format!("{repository}:{}@{digest}", Env::Prod),
            overridden_by: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use serde_json::json;

    use super::super::manifest::{AppManifest, Env};
    use super::{EXAMPLE_DIGEST, Pins, is_digest, is_pin_file, parts};

    const SERVER: &str = "ghcr.io/ever-co/shop-server";

    fn digest(c: char) -> String {
        format!("sha256:{}", c.to_string().repeat(64))
    }

    fn acme_shop() -> AppManifest {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/apps/acme-shop.app.json");
        serde_json::from_str(&std::fs::read_to_string(path).expect("the Acme Shop manifest"))
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Acme Shop with a second process, `worker`, on the same image.
    fn with_worker() -> AppManifest {
        let mut app = acme_shop();
        let mut worker = app.processes[0].clone();
        worker.name = "worker".to_owned();
        app.processes.push(worker);
        app
    }

    fn deploy(image: &str) -> String {
        json!({ "spec": { "template": { "spec": { "containers": [
            { "name": "sidecar", "image": "ghcr.io/ever-co/other:v1" },
            { "name": "server", "image": image },
        ] } } } })
        .to_string()
    }

    fn source(image: &str) -> String {
        format!(
            "# pinned by hand\nkustomize:\n  images:\n  - ghcr.io/ever-co/other:v1\n  - {image}\n"
        )
    }

    fn folder(files: &[(&str, String)]) -> BTreeMap<String, String> {
        files
            .iter()
            .map(|(name, text)| ((*name).to_owned(), text.clone()))
            .collect()
    }

    fn server(pins: &Pins, app: &AppManifest) -> String {
        pins.images(app, Env::Prod)
            .unwrap_or_else(|e| panic!("{e}"))
            .remove("server")
            .expect("the role")
    }

    #[test]
    fn a_reference_splits_into_its_repository_and_digest() {
        let d = digest('a');
        for (reference, want) in [
            (format!("{SERVER}:prod@{d}"), (SERVER, Some(d.as_str()))),
            (format!("{SERVER}@{d}"), (SERVER, Some(d.as_str()))),
            (format!("{SERVER}:prod"), (SERVER, None)),
            (SERVER.to_owned(), (SERVER, None)),
            (format!("{SERVER}:prod@sha256:abc"), (SERVER, None)),
            (
                format!("registry.test:5000/a/b@{d}"),
                ("registry.test:5000/a/b", Some(d.as_str())),
            ),
            (
                "registry.test:5000/a/b:v1".to_owned(),
                ("registry.test:5000/a/b", None),
            ),
        ] {
            assert_eq!(parts(&reference), want, "{reference}");
        }
        assert!(is_digest(EXAMPLE_DIGEST));
        assert!(!is_digest(&digest('a').to_uppercase()));
        assert!(!is_digest(&digest('g')));
        assert!(!is_digest(&"a".repeat(64)), "no algorithm");
    }

    #[test]
    fn the_files_that_can_hold_a_pin() {
        for name in [
            ".argocd-source-acme-shop-prod.yaml",
            ".argocd-source.yaml",
            "kustomization.yaml",
            "deploy-server.json",
        ] {
            assert!(is_pin_file(name), "{name}");
        }
        for name in [
            "README.md",
            "svc-server.json",
            ".argocd-sources.yaml",
            "deploy-server.yaml",
            "externalsecret-acme-shop-env.json",
        ] {
            assert!(!is_pin_file(name), "{name}");
        }
    }

    /// Each way a production folder of the fleet pins an image today is read, and kept as written.
    #[test]
    fn a_pin_is_kept_exactly_as_the_folder_writes_it() {
        let app = acme_shop();
        let (a, b, c) = (digest('a'), digest('b'), digest('c'));
        let tagged = format!("{SERVER}:prod@{a}");
        let bare = format!("{SERVER}@{a}");
        for reference in [&tagged, &bare] {
            for files in [
                folder(&[("deploy-server.json", deploy(reference))]),
                // What the Image Updater wrote, over a Deployment at the moving tag.
                folder(&[
                    (".argocd-source-acme-shop-prod.yaml", source(reference)),
                    ("deploy-server.json", deploy(&format!("{SERVER}:prod"))),
                ]),
                folder(&[
                    (".argocd-source.yaml", source(reference)),
                    ("deploy-server.json", deploy(&format!("{SERVER}@{b}"))),
                ]),
                // The override wins over the kustomization, and that over the Deployment.
                folder(&[
                    (".argocd-source-acme-shop-prod.yaml", source(reference)),
                    (".argocd-source.yaml", source(&format!("{SERVER}@{c}"))),
                    (
                        "kustomization.yaml",
                        format!("images:\n  - name: {SERVER}\n    digest: {b}\n"),
                    ),
                    ("deploy-server.json", deploy(&format!("{SERVER}@{c}"))),
                ]),
                // `<name>=<reference>`, Argo CD's long form.
                folder(&[(
                    ".argocd-source-acme-shop-prod.yaml",
                    source(&format!("{SERVER}={reference}")),
                )]),
            ] {
                let pins = Pins::read(&app, &files).unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(&server(&pins, &app), reference, "{files:?}");
            }
        }
        let files = folder(&[
            (
                "kustomization.yaml",
                format!(
                    "images:\n  - name: {SERVER}\n    newTag: prod\n    digest: {a}\n  - name: other\n"
                ),
            ),
            ("deploy-server.json", deploy(&format!("{SERVER}:prod"))),
        ]);
        let pins = Pins::read(&app, &files).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(server(&pins, &app), tagged);
    }

    #[test]
    fn production_without_a_digest_is_refused_by_role() {
        let app = acme_shop();
        for files in [
            folder(&[]),
            folder(&[("deploy-server.json", deploy(&format!("{SERVER}:prod")))]),
            folder(&[("deploy-server.json", deploy(&format!("{SERVER}:latest")))]),
            folder(&[(
                "deploy-server.json",
                deploy(&format!("{SERVER}:prod@sha256:abc")),
            )]),
            folder(&[("deploy-server.json", "<<<<<<< HEAD".to_owned())]),
            // Another image's digest is not this one's.
            folder(&[(
                "deploy-server.json",
                deploy(&format!("{SERVER}-next@{}", digest('a'))),
            )]),
        ] {
            let pins = Pins::read(&app, &files).unwrap_or_else(|e| panic!("{e}"));
            let refused = pins.images(&app, Env::Prod).expect_err("no digest");
            for part in ["acme-shop-prod", "`server`", SERVER, "--digest"] {
                assert!(refused.contains(part), "{part}: {refused}");
            }
            // Dev and stage need none.
            for env in [Env::Dev, Env::Stage] {
                assert_eq!(
                    pins.images(&app, env).expect("a tag")["server"],
                    format!("{SERVER}:{env}")
                );
            }
        }
    }

    /// An override Argo CD applies over the render cannot be written around, so it is refused.
    #[test]
    fn an_override_that_unpins_is_refused_naming_its_file() {
        let app = acme_shop();
        let pinned = deploy(&format!("{SERVER}@{}", digest('a')));
        for now in [
            format!("{SERVER}:prod"),
            format!("{SERVER}=ghcr.io/ever-co/shop-next@{}", digest('b')),
        ] {
            let files = folder(&[
                (".argocd-source-acme-shop-prod.yaml", source(&now)),
                ("deploy-server.json", pinned.clone()),
            ]);
            let refused = Pins::read(&app, &files).expect_err("an override without a digest");
            assert!(
                refused.starts_with("apps/acme-shop-prod/.argocd-source-acme-shop-prod.yaml: "),
                "{refused}"
            );
        }
        let files = folder(&[(
            ".argocd-source-acme-shop-prod.yaml",
            "kustomize: [\n".to_owned(),
        )]);
        assert!(Pins::read(&app, &files).is_err(), "not YAML");
        // An override file that says nothing of images overrides none.
        let files = folder(&[
            (
                ".argocd-source-acme-shop-prod.yaml",
                "kustomize:\n  namePrefix: x-\n".to_owned(),
            ),
            ("deploy-server.json", pinned),
        ]);
        let pins = Pins::read(&app, &files).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(server(&pins, &app), format!("{SERVER}@{}", digest('a')));
    }

    #[test]
    fn a_given_digest_is_a_release_and_the_same_one_is_none() {
        let app = acme_shop();
        let (a, b) = (digest('a'), digest('b'));
        let bare = format!("{SERVER}@{a}");
        let pins = Pins::read(&app, &folder(&[("deploy-server.json", deploy(&bare))]))
            .unwrap_or_else(|e| panic!("{e}"));
        let same = pins.clone().with(&app, &[format!("server={a}")]);
        assert_eq!(server(&same.expect("the same digest"), &app), bare);
        let next = pins.clone().with(&app, &[format!("server={b}")]);
        assert_eq!(
            server(&next.expect("a release"), &app),
            format!("{SERVER}:prod@{b}")
        );
        for (given, why) in [
            (vec!["server".to_owned()], "is not <image role>="),
            (vec!["server=prod".to_owned()], "is not <image role>="),
            (vec![format!("web={a}")], "no image role `web`"),
            (
                vec![format!("server={a}"), format!("server={b}")],
                "two digests",
            ),
        ] {
            let refused = pins.clone().with(&app, &given).expect_err(why);
            assert!(refused.contains(why), "{why}: {refused}");
        }
        // Two roles of one repository run one digest.
        let mut app = app;
        app.images.insert("jobs".to_owned(), SERVER.to_owned());
        let one = Pins::default().with(&app, &[format!("server={a}"), format!("jobs={a}")]);
        assert_eq!(
            server(&one.expect("one digest"), &app),
            format!("{SERVER}:prod@{a}")
        );
        let two = Pins::default().with(&app, &[format!("server={a}"), format!("jobs={b}")]);
        let refused = two.expect_err("two digests of one repository");
        assert!(refused.contains("`server` and `jobs`"), "{refused}");
    }

    /// Argo CD applies the override file over the Deployments: a digest given beside it would
    /// never run.
    #[test]
    fn a_digest_the_override_file_would_hide_is_refused() {
        let app = acme_shop();
        let (a, b) = (digest('a'), digest('b'));
        let files = folder(&[(
            ".argocd-source-acme-shop-prod.yaml",
            source(&format!("{SERVER}:prod@{a}")),
        )]);
        let pins = Pins::read(&app, &files).unwrap_or_else(|e| panic!("{e}"));
        let refused = pins
            .clone()
            .with(&app, &[format!("server={b}")])
            .expect_err("hidden");
        assert!(
            refused.contains(".argocd-source-acme-shop-prod.yaml"),
            "{refused}"
        );
        let same = pins.with(&app, &[format!("server={a}")]);
        assert_eq!(
            server(&same.expect("the digest it has"), &app),
            format!("{SERVER}:prod@{a}")
        );
    }

    /// Two processes on one image at two digests: a half-done release, which a person settles.
    #[test]
    fn deployments_that_disagree_pin_nothing_until_a_digest_is_given() {
        let app = with_worker();
        let (a, b) = (digest('a'), digest('b'));
        let files = folder(&[
            ("deploy-server.json", deploy(&format!("{SERVER}@{a}"))),
            ("deploy-worker.json", deploy(&format!("{SERVER}@{b}"))),
        ]);
        let pins = Pins::read(&app, &files).unwrap_or_else(|e| panic!("{e}"));
        let refused = pins.images(&app, Env::Prod).expect_err("two digests");
        for part in ["deploy-server.json", "deploy-worker.json", &a, &b] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
        let settled = pins.with(&app, &[format!("server={b}")]);
        assert_eq!(
            server(&settled.expect("settled"), &app),
            format!("{SERVER}:prod@{b}")
        );
        // A process new to the manifest takes the digest its image already has.
        let files = folder(&[("deploy-server.json", deploy(&format!("{SERVER}@{a}")))]);
        let pins = Pins::read(&app, &files).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(server(&pins, &app), format!("{SERVER}@{a}"));
    }
}
