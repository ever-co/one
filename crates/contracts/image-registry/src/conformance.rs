//! `image-registry-conformance` (spec 032 / H11 decision 25, A-H11-3): the scenarios every
//! registry provider passes, against `registry-fake` first, then `registry-zot` (a container in
//! CI) and `registry-oci` (a Distribution container), the live tier for the hosted providers.
//!
//! A provider crate implements [`ScriptedRegistry`]: the registry under test plus a way to push
//! test images into it with a grant (the provider's own upload path: the fake's store, the OCI
//! push API for the containers). Then it expands
//! [`image_registry_conformance!`](crate::image_registry_conformance) in its tests, one test per
//! scenario; a factory answering `None` (no container) skips them with a notice (R144).
//!
//! Scenarios answer `Err(why)` instead of panicking, so a failure names the provider and the step.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use time::OffsetDateTime;

use crate::{
    CopySource, Digest, ImageRegistry, Platform, Reference, RegistryError, RegistryGrant,
    RepoScope, ScopeAction, TagQuery,
};

/// What a scenario failed with.
pub type Outcome = Result<(), String>;

/// A test image: its platforms (two or more make an index) and a salt that makes its digest
/// unique.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestImage {
    /// The platforms it holds.
    pub platforms: Vec<Platform>,
    /// Makes the bytes, and so the digest, unique.
    pub salt: String,
}

/// A registry a scenario can push into.
#[async_trait]
pub trait ScriptedRegistry: Send + Sync {
    /// The registry under test.
    fn registry(&self) -> Arc<dyn ImageRegistry>;

    /// Pushes `image` as `repository:tag` with `grant` (refused like any push: a grant without
    /// `push` on `repository` is `Denied`, an expired one `Expired`); its digest.
    async fn push_image(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        tag: &str,
        image: &TestImage,
    ) -> Result<Digest, RegistryError>;

    /// Pushes an artefact of `artifact_type` whose subject is `subject` (a signature); its digest.
    async fn push_referrer(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        subject: &Digest,
        artifact_type: &str,
    ) -> Result<Digest, RegistryError>;
}

/// A name's end no other name has: the time keeps runs apart, the count the names of one run.
fn suffix() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = OffsetDateTime::now_utc().unix_timestamp_nanos();
    let count = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{:010x}{count:x}", nanos.rem_euclid(1 << 40))
}

fn repo(scenario: &str) -> String {
    format!("conformance/{scenario}-{}", suffix())
}

fn fail(registry: &dyn ImageRegistry, step: &str, why: impl std::fmt::Display) -> String {
    format!("[{}] {step}: {why}", registry.endpoint())
}

const TTL: Duration = Duration::from_secs(300);

fn image(salt: &str, platforms: &[&str]) -> Result<TestImage, String> {
    Ok(TestImage {
        platforms: platforms
            .iter()
            .map(|p| p.parse::<Platform>().map_err(|e| e.to_string()))
            .collect::<Result<_, _>>()?,
        salt: salt.to_owned(),
    })
}

/// An image pushed under a tag resolves, by tag and by digest, to the same digest, media type and
/// platforms; a two-platform image is an index that names both.
///
/// # Errors
/// What the provider got wrong.
pub async fn pushes_and_resolves(host: &dyn ScriptedRegistry) -> Outcome {
    let r = host.registry();
    let repository = repo("resolve");
    let grant = r
        .push_grant(&repository, TTL)
        .await
        .map_err(|e| fail(&*r, "push grant", e))?;
    for (tag, platforms) in [
        ("one", vec!["linux/amd64"]),
        ("two", vec!["linux/amd64", "linux/arm64"]),
    ] {
        let img = image(&format!("{tag}-{}", suffix()), &platforms)?;
        let pushed = host
            .push_image(&grant, &repository, tag, &img)
            .await
            .map_err(|e| fail(&*r, &format!("push {tag}"), e))?;
        let by_tag =
            Reference::by_tag(r.endpoint(), &repository, tag).map_err(|e| e.to_string())?;
        let resolved = r
            .resolve(&grant, &by_tag)
            .await
            .map_err(|e| fail(&*r, &format!("resolve {tag}"), e))?;
        if resolved.digest != pushed {
            return Err(fail(
                &*r,
                &format!("resolve {tag}"),
                format!("{} is not the pushed {pushed}", resolved.digest),
            ));
        }
        let mut want = img.platforms.clone();
        want.sort();
        let mut got = resolved.platforms.clone();
        got.sort();
        if got != want {
            return Err(fail(
                &*r,
                &format!("platforms of {tag}"),
                format!("{got:?}, expected {want:?}"),
            ));
        }
        let is_index =
            resolved.media_type.contains("index") || resolved.media_type.contains("manifest.list");
        if is_index != (platforms.len() > 1) {
            return Err(fail(
                &*r,
                &format!("media type of {tag}"),
                &resolved.media_type,
            ));
        }
        let by_digest = by_tag.pinned(pushed.clone());
        let again = r
            .resolve(&grant, &by_digest)
            .await
            .map_err(|e| fail(&*r, "resolve by digest", e))?;
        if again.digest != pushed || again.media_type != resolved.media_type {
            return Err(fail(
                &*r,
                "resolve by digest",
                "not the same manifest as by tag",
            ));
        }
    }
    Ok(())
}

/// Tags list in lexical order, page by page, each once.
///
/// # Errors
/// What the provider got wrong.
pub async fn lists_tags_in_pages(host: &dyn ScriptedRegistry) -> Outcome {
    let r = host.registry();
    if !r.capabilities().tag_listing {
        let pull = r
            .pull_grant("conformance/none", TTL)
            .await
            .map_err(|e| fail(&*r, "grant", e))?;
        return match r
            .tags(
                &pull,
                "conformance/none",
                &TagQuery {
                    after: None,
                    limit: 10,
                },
            )
            .await
        {
            Err(RegistryError::Unsupported(_)) => Ok(()),
            other => Err(fail(&*r, "tags without tag listing", format!("{other:?}"))),
        };
    }
    let repository = repo("tags");
    let grant = r
        .push_grant(&repository, TTL)
        .await
        .map_err(|e| fail(&*r, "push grant", e))?;
    let names = ["v1", "v10", "v2", "bld-1", "sha-0123456789ab"];
    for (i, tag) in names.iter().enumerate() {
        host.push_image(
            &grant,
            &repository,
            tag,
            &image(&format!("t{i}-{}", suffix()), &["linux/amd64"])?,
        )
        .await
        .map_err(|e| fail(&*r, &format!("push {tag}"), e))?;
    }
    let mut seen = Vec::new();
    let mut query = TagQuery {
        after: None,
        limit: 2,
    };
    for _ in 0..10 {
        let page = r
            .tags(&grant, &repository, &query)
            .await
            .map_err(|e| fail(&*r, "tags", e))?;
        if page.tags.len() > query.limit {
            return Err(fail(
                &*r,
                "tags",
                format!("{} tags in a page of {}", page.tags.len(), query.limit),
            ));
        }
        seen.extend(page.tags);
        match page.next {
            Some(next) => query.after = Some(next),
            None => break,
        }
    }
    let mut want: Vec<String> = names.iter().map(|s| (*s).to_owned()).collect();
    want.sort();
    if seen != want {
        return Err(fail(&*r, "tags", format!("{seen:?}, expected {want:?}")));
    }
    Ok(())
}

/// An unknown tag, digest or repository is `NotFound`, not an error of another kind.
///
/// # Errors
/// What the provider got wrong.
pub async fn unknown_is_not_found(host: &dyn ScriptedRegistry) -> Outcome {
    let r = host.registry();
    let repository = repo("missing");
    let grant = r
        .push_grant(&repository, TTL)
        .await
        .map_err(|e| fail(&*r, "push grant", e))?;
    let missing_repo =
        Reference::by_tag(r.endpoint(), &repository, "v1").map_err(|e| e.to_string())?;
    match r.resolve(&grant, &missing_repo).await {
        Err(RegistryError::NotFound(_)) => {}
        other => {
            return Err(fail(
                &*r,
                "resolve in an empty repository",
                format!("{other:?}"),
            ));
        }
    }
    host.push_image(
        &grant,
        &repository,
        "v1",
        &image(&suffix(), &["linux/amd64"])?,
    )
    .await
    .map_err(|e| fail(&*r, "push", e))?;
    let missing_tag =
        Reference::by_tag(r.endpoint(), &repository, "v2").map_err(|e| e.to_string())?;
    match r.resolve(&grant, &missing_tag).await {
        Err(RegistryError::NotFound(_)) => {}
        other => return Err(fail(&*r, "resolve an unknown tag", format!("{other:?}"))),
    }
    let missing_digest = missing_tag.pinned(Digest::sha256_of(suffix().as_bytes()));
    match r.resolve(&grant, &missing_digest).await {
        Err(RegistryError::NotFound(_)) => Ok(()),
        other => Err(fail(&*r, "resolve an unknown digest", format!("{other:?}"))),
    }
}

/// Where deletes are supported, a deleted digest no longer resolves and its tag goes with it;
/// where they are not, `delete` says `Unsupported` and the image stays.
///
/// # Errors
/// What the provider got wrong.
pub async fn deletes_by_digest(host: &dyn ScriptedRegistry) -> Outcome {
    let r = host.registry();
    let repository = repo("delete");
    let grant = r
        .grant(
            &[RepoScope::new(
                &repository,
                &[ScopeAction::Pull, ScopeAction::Push, ScopeAction::Delete],
            )],
            TTL,
        )
        .await
        .map_err(|e| fail(&*r, "grant", e))?;
    let digest = host
        .push_image(
            &grant,
            &repository,
            "gone",
            &image(&suffix(), &["linux/amd64"])?,
        )
        .await
        .map_err(|e| fail(&*r, "push", e))?;
    let by_tag = Reference::by_tag(r.endpoint(), &repository, "gone").map_err(|e| e.to_string())?;
    let outcome = r.delete(&grant, &repository, &digest).await;
    if !r.capabilities().delete {
        return match outcome {
            Err(RegistryError::Unsupported(_)) => r
                .resolve(&grant, &by_tag)
                .await
                .map(|_| ())
                .map_err(|e| fail(&*r, "resolve after a refused delete", e)),
            other => Err(fail(
                &*r,
                "delete without the capability",
                format!("{other:?}"),
            )),
        };
    }
    outcome.map_err(|e| fail(&*r, "delete", e))?;
    for reference in [by_tag.clone(), by_tag.pinned(digest)] {
        match r.resolve(&grant, &reference).await {
            Err(RegistryError::NotFound(_)) => {}
            other => {
                return Err(fail(
                    &*r,
                    &format!("resolve {reference} after delete"),
                    format!("{other:?}"),
                ));
            }
        }
    }
    Ok(())
}

/// Where referrers are supported, an artefact pushed with a subject is listed among the
/// subject's referrers (signatures, decision 31), and nothing else is.
///
/// # Errors
/// What the provider got wrong.
pub async fn lists_referrers(host: &dyn ScriptedRegistry) -> Outcome {
    let r = host.registry();
    let repository = repo("referrers");
    let grant = r
        .push_grant(&repository, TTL)
        .await
        .map_err(|e| fail(&*r, "push grant", e))?;
    let subject = host
        .push_image(
            &grant,
            &repository,
            "signed",
            &image(&suffix(), &["linux/amd64"])?,
        )
        .await
        .map_err(|e| fail(&*r, "push", e))?;
    if !r.capabilities().referrers {
        return match r.referrers(&grant, &repository, &subject).await {
            Err(RegistryError::Unsupported(_)) => Ok(()),
            other => Err(fail(
                &*r,
                "referrers without the capability",
                format!("{other:?}"),
            )),
        };
    }
    let before = r
        .referrers(&grant, &repository, &subject)
        .await
        .map_err(|e| fail(&*r, "referrers", e))?;
    if !before.is_empty() {
        return Err(fail(&*r, "referrers of a new image", format!("{before:?}")));
    }
    let kind = "application/vnd.dev.cosign.simplesigning.v1+json";
    let sig = host
        .push_referrer(&grant, &repository, &subject, kind)
        .await
        .map_err(|e| fail(&*r, "push referrer", e))?;
    let after = r
        .referrers(&grant, &repository, &subject)
        .await
        .map_err(|e| fail(&*r, "referrers", e))?;
    if after.len() != 1 || after[0].digest != sig || after[0].artifact_type != kind {
        return Err(fail(
            &*r,
            "referrers",
            format!("{after:?}, expected the signature {sig}"),
        ));
    }
    Ok(())
}

/// Where artifacts are supported, a signature artifact pushed beside an image reads back byte for
/// byte, resolves by its fallback tag, and is the image's referrer where referrers are supported;
/// a pull grant cannot push one (decision 31).
///
/// # Errors
/// What the provider got wrong.
pub async fn stores_artifacts(host: &dyn ScriptedRegistry) -> Outcome {
    use crate::artifact::signature;
    let r = host.registry();
    let repository = repo("artifacts");
    let grant = r
        .push_grant(&repository, TTL)
        .await
        .map_err(|e| fail(&*r, "push grant", e))?;
    let subject = host
        .push_image(
            &grant,
            &repository,
            "signed",
            &image(&suffix(), &["linux/amd64"])?,
        )
        .await
        .map_err(|e| fail(&*r, "push", e))?;
    let name = format!("{}/{repository}", r.endpoint());
    let artifact = signature::artifact(
        &subject,
        vec![signature::layer(
            signature::payload(&name, &subject),
            "c2ln",
        )],
    );
    let tag = signature::tag(&subject);
    let digest = match r
        .push_artifact(&grant, &repository, &artifact, Some(&tag))
        .await
    {
        Ok(digest) => digest,
        Err(RegistryError::Unsupported(_)) => return Ok(()),
        Err(e) => return Err(fail(&*r, "push artifact", e)),
    };
    let back = r
        .fetch_artifact(&grant, &repository, &digest)
        .await
        .map_err(|e| fail(&*r, "fetch artifact", e))?;
    if back != artifact {
        return Err(fail(
            &*r,
            "fetch artifact",
            format!("{back:?} != {artifact:?}"),
        ));
    }
    let by_tag = Reference::by_tag(r.endpoint(), &repository, &tag).map_err(|e| e.to_string())?;
    let resolved = r
        .resolve(&grant, &by_tag)
        .await
        .map_err(|e| fail(&*r, "resolve the signature tag", e))?;
    if resolved.digest != digest {
        return Err(fail(&*r, "resolve the signature tag", resolved.digest));
    }
    if r.capabilities().referrers {
        let referrers = r
            .referrers(&grant, &repository, &subject)
            .await
            .map_err(|e| fail(&*r, "referrers", e))?;
        if !referrers
            .iter()
            .any(|x| x.digest == digest && x.artifact_type == signature::ARTIFACT_TYPE)
        {
            return Err(fail(&*r, "referrers", format!("{referrers:?}")));
        }
    }
    match r.fetch_artifact(&grant, &repository, &subject).await {
        Err(RegistryError::NotFound(_)) => {}
        other => {
            return Err(fail(
                &*r,
                "fetch an image as an artifact",
                format!("{other:?}"),
            ));
        }
    }
    let pull = r
        .pull_grant(&repository, TTL)
        .await
        .map_err(|e| fail(&*r, "pull grant", e))?;
    match r.push_artifact(&pull, &repository, &artifact, None).await {
        Err(RegistryError::Denied(_)) => Ok(()),
        other => Err(fail(
            &*r,
            "push an artifact with a pull grant",
            format!("{other:?}"),
        )),
    }
}

/// A copy into another repository keeps the digest and answers it; the source must be pinned.
///
/// # Errors
/// What the provider got wrong.
pub async fn copies_keep_the_digest(host: &dyn ScriptedRegistry) -> Outcome {
    let r = host.registry();
    let from = repo("copy-from");
    let to = repo("copy-to");
    let from_grant = r
        .push_grant(&from, TTL)
        .await
        .map_err(|e| fail(&*r, "grant", e))?;
    let digest = host
        .push_image(
            &from_grant,
            &from,
            "src",
            &image(&suffix(), &["linux/amd64", "linux/arm64"])?,
        )
        .await
        .map_err(|e| fail(&*r, "push", e))?;
    let to_grant = r
        .push_grant(&to, TTL)
        .await
        .map_err(|e| fail(&*r, "grant", e))?;
    let by_tag = Reference::by_tag(r.endpoint(), &from, "src").map_err(|e| e.to_string())?;
    let unpinned = CopySource {
        reference: by_tag.clone(),
        grant: Some(from_grant.clone()),
    };
    match r.copy(&unpinned, &to_grant, &to, &["mirror".into()]).await {
        Err(RegistryError::Invalid(_)) => {}
        other => {
            return Err(fail(
                &*r,
                "copy of an unpinned source",
                format!("{other:?}"),
            ));
        }
    }
    let source = CopySource {
        reference: by_tag.pinned(digest.clone()),
        grant: Some(from_grant),
    };
    let copied = r
        .copy(&source, &to_grant, &to, &["mirror".into()])
        .await
        .map_err(|e| fail(&*r, "copy", e))?;
    if copied != digest {
        return Err(fail(
            &*r,
            "copy",
            format!("{copied} is not the source's {digest}"),
        ));
    }
    let there = Reference::by_tag(r.endpoint(), &to, "mirror").map_err(|e| e.to_string())?;
    let resolved = r
        .resolve(&to_grant, &there)
        .await
        .map_err(|e| fail(&*r, "resolve the copy", e))?;
    if resolved.digest != digest || resolved.platforms.len() != 2 {
        return Err(fail(&*r, "resolve the copy", format!("{resolved:?}")));
    }
    Ok(())
}

/// A grant reaches only its scopes (A-H11-11): a pull grant cannot push, a grant for one
/// repository can neither read nor write another; the control (its own repository) works.
///
/// # Errors
/// What the provider got wrong.
pub async fn grants_stay_in_scope(host: &dyn ScriptedRegistry) -> Outcome {
    let r = host.registry();
    let own = repo("own");
    let other = repo("other");
    let own_push = r
        .push_grant(&own, TTL)
        .await
        .map_err(|e| fail(&*r, "grant", e))?;
    let other_push = r
        .push_grant(&other, TTL)
        .await
        .map_err(|e| fail(&*r, "grant", e))?;
    host.push_image(&own_push, &own, "v1", &image(&suffix(), &["linux/amd64"])?)
        .await
        .map_err(|e| fail(&*r, "push into its own repository (control)", e))?;
    host.push_image(
        &other_push,
        &other,
        "v1",
        &image(&suffix(), &["linux/amd64"])?,
    )
    .await
    .map_err(|e| fail(&*r, "push into the other repository (control)", e))?;
    match host
        .push_image(
            &own_push,
            &other,
            "v2",
            &image(&suffix(), &["linux/amd64"])?,
        )
        .await
    {
        Err(RegistryError::Denied(_)) => {}
        other_outcome => {
            return Err(fail(
                &*r,
                "push into another repository",
                format!("{other_outcome:?}"),
            ));
        }
    }
    let other_ref = Reference::by_tag(r.endpoint(), &other, "v1").map_err(|e| e.to_string())?;
    match r.resolve(&own_push, &other_ref).await {
        Err(RegistryError::Denied(_)) => {}
        other_outcome => {
            return Err(fail(
                &*r,
                "pull from another repository",
                format!("{other_outcome:?}"),
            ));
        }
    }
    let pull = r
        .pull_grant(&own, TTL)
        .await
        .map_err(|e| fail(&*r, "pull grant", e))?;
    match host
        .push_image(&pull, &own, "v3", &image(&suffix(), &["linux/amd64"])?)
        .await
    {
        Err(RegistryError::Denied(_)) => {}
        other_outcome => {
            return Err(fail(
                &*r,
                "push with a pull grant",
                format!("{other_outcome:?}"),
            ));
        }
    }
    let own_ref = Reference::by_tag(r.endpoint(), &own, "v1").map_err(|e| e.to_string())?;
    r.resolve(&pull, &own_ref)
        .await
        .map(|_| ())
        .map_err(|e| fail(&*r, "pull with a pull grant (control)", e))
}

/// Short-lived grants expire: once past `expires_at`, the registry refuses them. Registries whose
/// grants are standing passwords (no `token_auth`) skip this.
///
/// # Errors
/// What the provider got wrong.
pub async fn grants_expire(host: &dyn ScriptedRegistry) -> Outcome {
    let r = host.registry();
    if !r.capabilities().token_auth {
        return Ok(());
    }
    let repository = repo("expiry");
    let long = r
        .push_grant(&repository, TTL)
        .await
        .map_err(|e| fail(&*r, "grant", e))?;
    host.push_image(
        &long,
        &repository,
        "v1",
        &image(&suffix(), &["linux/amd64"])?,
    )
    .await
    .map_err(|e| fail(&*r, "push", e))?;
    let short = r
        .pull_grant(&repository, Duration::from_secs(1))
        .await
        .map_err(|e| fail(&*r, "short grant", e))?;
    if short.expires_at > OffsetDateTime::now_utc() + time::Duration::seconds(2) {
        return Err(fail(
            &*r,
            "short grant",
            format!("lives until {}, longer than asked", short.expires_at),
        ));
    }
    let reference =
        Reference::by_tag(r.endpoint(), &repository, "v1").map_err(|e| e.to_string())?;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    match r.resolve(&short, &reference).await {
        Err(RegistryError::Expired | RegistryError::Denied(_)) => Ok(()),
        other => Err(fail(
            &*r,
            "resolve with an expired grant",
            format!("{other:?}"),
        )),
    }
}

/// Generates one `#[tokio::test]` per scenario, in a module `image_registry_conformance`.
///
/// `$factory` is an `async` expression answering `Option<impl ScriptedRegistry>`; `None` skips
/// (no container, no credentials) with a notice on stderr.
#[macro_export]
macro_rules! image_registry_conformance {
    ($factory:expr) => {
        mod image_registry_conformance {
            #[allow(unused_imports, reason = "the factory may name the parent's items")]
            use super::*;

            macro_rules! scenario {
                ($name:ident) => {
                    #[tokio::test]
                    async fn $name() {
                        let Some(host) = $factory.await else {
                            ::std::eprintln!(concat!(
                                "image-registry-conformance: no registry; skipping ",
                                stringify!($name)
                            ));
                            return;
                        };
                        if let Err(why) = $crate::conformance::$name(&host).await {
                            panic!("{why}");
                        }
                    }
                };
            }

            scenario!(pushes_and_resolves);
            scenario!(lists_tags_in_pages);
            scenario!(unknown_is_not_found);
            scenario!(deletes_by_digest);
            scenario!(lists_referrers);
            scenario!(stores_artifacts);
            scenario!(copies_keep_the_digest);
            scenario!(grants_stay_in_scope);
            scenario!(grants_expire);
        }
    };
}
