//! The registry side of a build: the `buildctl` client's credentials for the job's grants, and
//! what was pushed, read back (decision 32): the index's platforms and the SBOM attestation.
//!
//! Reading back speaks the distribution API with the build's own grant: a token grant is sent as
//! a bearer token; a password grant answers the registry's bearer challenge with the token
//! service, or is sent as basic authentication.

use std::collections::BTreeMap;

use base64::Engine as _;
use ever_one_build_api::{BuildJob, SbomSummary};
use ever_one_image_registry_api::reference::{DOCKER_HUB, api_host, on_this_machine};
use ever_one_image_registry_api::{Digest, GrantSecret, Platform, RegistryGrant};
use serde_json::{Value, json};

/// The media types a manifest is asked for in.
const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
/// The annotation `BuildKit` marks an attestation manifest with.
const REFERENCE_TYPE: &str = "vnd.docker.reference.type";
/// The annotation an attestation layer names its predicate with.
const PREDICATE_TYPE: &str = "in-toto.io/predicate-type";
/// SPDX's predicate type (any version).
const SPDX: &str = "https://spdx.dev/Document";
/// The largest manifest or attestation read back.
const READ_MAX: u64 = 64 * 1024 * 1024;

/// The key Docker's `config.json` names Docker Hub by (what `BuildKit` looks it up as).
const DOCKER_HUB_KEY: &str = "https://index.docker.io/v1/";

/// The client's `config.json` (`DOCKER_CONFIG`): each registry the job pushes to or caches in,
/// with its grant (Docker Hub under its legacy key; an anonymous grant has no entry). One grant per
/// registry: a second grant for the same registry is left out, and named.
#[must_use]
pub fn docker_config(job: &BuildJob) -> (Value, Vec<String>) {
    let mut auths = serde_json::Map::new();
    let mut skipped = Vec::new();
    for output in &job.outputs {
        let grant = &output.grant;
        let key = if grant.registry == DOCKER_HUB {
            DOCKER_HUB_KEY
        } else {
            grant.registry.as_str()
        };
        if auths.contains_key(key) {
            skipped.push(output.repository.clone());
            continue;
        }
        if grant.is_anonymous() {
            continue;
        }
        let entry = match &grant.secret {
            GrantSecret::Token(token) => json!({ "registrytoken": token }),
            GrantSecret::Password(password) => json!({
                "auth": base64::engine::general_purpose::STANDARD
                    .encode(format!("{}:{password}", grant.username)),
            }),
        };
        auths.insert(key.to_owned(), entry);
    }
    (json!({ "auths": auths }), skipped)
}

/// What an image index holds.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Pushed {
    /// The platform images, by platform.
    pub platforms: Vec<(Platform, Digest)>,
    /// The first platform's SBOM, when the image has one.
    pub sbom: Option<SbomSummary>,
}

/// A registry read with one grant.
#[derive(Debug, Clone)]
pub struct Reader {
    http: reqwest::Client,
    grant: RegistryGrant,
    base: String,
    bearer: Option<String>,
}

impl Reader {
    /// A reader of `grant`'s registry: over HTTPS, trusting `ca` (a PEM bundle, decision 16)
    /// besides the usual authorities, or plain HTTP for a registry on this machine (`localhost`,
    /// `127.0.0.1`, `[::1]`, judged by the host a URL parser reads: [`on_this_machine`]).
    ///
    /// # Errors
    /// A certificate authority that is not PEM, or an HTTP client that could not be built.
    pub fn new(grant: &RegistryGrant, ca: Option<&str>) -> Result<Self, String> {
        let mut builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(60));
        if let Some(pem) = ca {
            let certificates = reqwest::Certificate::from_pem_bundle(pem.as_bytes())
                .map_err(|e| format!("the registry's certificate authority: {e}"))?;
            if certificates.is_empty() {
                return Err("the registry's certificate authority holds no PEM certificate".into());
            }
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        let http = builder.build().map_err(|e| e.to_string())?;
        let host = grant.registry.as_str();
        let scheme = if on_this_machine(host) {
            "http"
        } else {
            "https"
        };
        Ok(Self {
            http,
            grant: grant.clone(),
            base: format!("{scheme}://{}", api_host(host)),
            bearer: match &grant.secret {
                GrantSecret::Token(token) => Some(token.clone()),
                GrantSecret::Password(_) => None,
            },
        })
    }

    /// What `digest` in `repository` holds: its platform images and the first one's SBOM.
    ///
    /// # Errors
    /// The registry's answer, in words.
    pub async fn pushed(&mut self, repository: &str, digest: &Digest) -> Result<Pushed, String> {
        let index = self.manifest(repository, &digest.to_string()).await?;
        let Some(manifests) = index.get("manifests").and_then(Value::as_array) else {
            // A single image without attestations.
            return Ok(Pushed::default());
        };
        let mut pushed = Pushed::default();
        let mut attestations: BTreeMap<String, String> = BTreeMap::new();
        for m in manifests {
            let Some(child) = m.get("digest").and_then(Value::as_str) else {
                continue;
            };
            let annotations = m.get("annotations");
            let reference = annotations.and_then(|a| a.get(REFERENCE_TYPE));
            if reference.and_then(Value::as_str) == Some("attestation-manifest") {
                if let Some(subject) = annotations
                    .and_then(|a| a.get("vnd.docker.reference.digest"))
                    .and_then(Value::as_str)
                {
                    attestations.insert(subject.to_owned(), child.to_owned());
                }
                continue;
            }
            let platform = m.get("platform").and_then(|p| {
                let os = p.get("os")?.as_str()?;
                let arch = p.get("architecture")?.as_str()?;
                let variant = p.get("variant").and_then(Value::as_str);
                let text =
                    variant.map_or_else(|| format!("{os}/{arch}"), |v| format!("{os}/{arch}/{v}"));
                text.parse::<Platform>().ok()
            });
            if let (Some(platform), Ok(child)) = (platform, child.parse::<Digest>()) {
                pushed.platforms.push((platform, child));
            }
        }
        let first = pushed.platforms.first().map(|(_, d)| d.to_string());
        if let Some(attestation) = first.and_then(|d| attestations.get(&d).cloned()) {
            pushed.sbom = self.sbom(repository, &attestation).await?;
        }
        Ok(pushed)
    }

    /// The SBOM summary of an attestation manifest, when it holds an SPDX document.
    async fn sbom(
        &mut self,
        repository: &str,
        attestation: &str,
    ) -> Result<Option<SbomSummary>, String> {
        let manifest = self.manifest(repository, attestation).await?;
        let layers = manifest
            .get("layers")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        for layer in layers {
            let predicate = layer
                .get("annotations")
                .and_then(|a| a.get(PREDICATE_TYPE))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !predicate.starts_with(SPDX) {
                continue;
            }
            let Some(blob) = layer.get("digest").and_then(Value::as_str) else {
                continue;
            };
            let statement = self
                .get(&format!("/v2/{repository}/blobs/{blob}"), "*/*", repository)
                .await?;
            let statement: Value = serde_json::from_slice(&statement)
                .map_err(|e| format!("the SBOM attestation is not JSON: {e}"))?;
            let document = statement.get("predicate").unwrap_or(&statement);
            return Ok(SbomSummary::of_spdx(document));
        }
        Ok(None)
    }

    async fn manifest(&mut self, repository: &str, reference: &str) -> Result<Value, String> {
        let body = self
            .get(
                &format!("/v2/{repository}/manifests/{reference}"),
                ACCEPT,
                repository,
            )
            .await?;
        serde_json::from_slice(&body).map_err(|e| format!("the manifest is not JSON: {e}"))
    }

    /// A GET with the grant, answering one bearer challenge.
    async fn get(&mut self, path: &str, accept: &str, repository: &str) -> Result<Vec<u8>, String> {
        let url = format!("{}{path}", self.base);
        for attempt in 0..2 {
            let mut request = self.http.get(&url).header("Accept", accept);
            request = match (&self.bearer, &self.grant.secret) {
                (Some(token), _) => request.bearer_auth(token),
                (None, GrantSecret::Password(password)) if !self.grant.is_anonymous() => {
                    request.basic_auth(&self.grant.username, Some(password))
                }
                (None, _) => request,
            };
            let response = request
                .send()
                .await
                .map_err(|e| e.without_url().to_string())?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                let challenge = response
                    .headers()
                    .get("www-authenticate")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                if let Some(token) = self.token(&challenge, repository).await? {
                    self.bearer = Some(token);
                    continue;
                }
            }
            if !status.is_success() {
                return Err(format!("the registry answered {status} for {path}"));
            }
            if response.content_length().is_some_and(|n| n > READ_MAX) {
                return Err(format!("{path} is larger than {READ_MAX} bytes"));
            }
            let body = response
                .bytes()
                .await
                .map_err(|e| e.without_url().to_string())?;
            return Ok(body.to_vec());
        }
        Err(format!("the registry refused the grant for {path}"))
    }

    /// The token a `Bearer realm=…,service=…` challenge hands for pulling `repository`.
    async fn token(&self, challenge: &str, repository: &str) -> Result<Option<String>, String> {
        let Some(params) = challenge.strip_prefix("Bearer ") else {
            return Ok(None);
        };
        let fields = challenge_fields(params);
        let Some(realm) = fields.get("realm") else {
            return Ok(None);
        };
        let mut query = vec![("scope", format!("repository:{repository}:pull"))];
        if let Some(service) = fields.get("service") {
            query.push(("service", service.clone()));
        }
        let mut request = self.http.get(realm).query(&query);
        if let GrantSecret::Password(password) = &self.grant.secret
            && !self.grant.is_anonymous()
        {
            request = request.basic_auth(&self.grant.username, Some(password));
        }
        let response = request
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "the registry's token service answered {}",
                response.status()
            ));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|e| format!("the registry's token: {}", e.without_url()))?;
        Ok(body
            .get("token")
            .or_else(|| body.get("access_token"))
            .and_then(Value::as_str)
            .map(str::to_owned))
    }
}

/// `realm="…",service="…",scope="…"` as a map.
fn challenge_fields(params: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    let mut rest = params.trim();
    while let Some((key, after)) = rest.split_once('=') {
        let key = key
            .trim()
            .trim_start_matches(',')
            .trim()
            .to_ascii_lowercase();
        let (value, next) = if let Some(quoted) = after.strip_prefix('"') {
            match quoted.split_once('"') {
                Some((value, next)) => (value.to_owned(), next),
                None => (quoted.to_owned(), ""),
            }
        } else {
            match after.split_once(',') {
                Some((value, next)) => (value.trim().to_owned(), next),
                None => (after.trim().to_owned(), ""),
            }
        };
        fields.insert(key, value);
        rest = next.trim_start_matches(',').trim();
    }
    fields
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use base64::Engine as _;
    use ever_one_image_registry_api::{Digest, GrantSecret, Platform, RegistryGrant, RepoScope};
    use serde_json::{Value, json};
    use time::{Duration, OffsetDateTime};

    use super::{Reader, challenge_fields, docker_config};
    use crate::test_job::job;

    const INDEX: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const AMD: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
    const ARM: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";
    const ATT: &str = "sha256:4444444444444444444444444444444444444444444444444444444444444444";
    const SBOM: &str = "sha256:5555555555555555555555555555555555555555555555555555555555555555";
    const PROV: &str = "sha256:6666666666666666666666666666666666666666666666666666666666666666";

    #[test]
    fn the_client_config_has_one_entry_per_registry() {
        let mut job = job();
        let mut second = job.outputs[0].clone();
        second.repository = "acme/shop/worker".into();
        job.outputs.push(second);
        let mut other = job.outputs[0].clone();
        other.repository = "acme/mirror/web".into();
        other.grant.registry = "mirror.example.com".into();
        other.grant.secret = GrantSecret::Password("pw".into());
        other.grant.username = "robot".into();
        job.outputs.push(other);
        let (config, skipped) = docker_config(&job);
        assert_eq!(
            config["auths"]["registry.example.com"],
            json!({ "registrytoken": "push-secret" })
        );
        assert_eq!(
            config["auths"]["mirror.example.com"]["auth"],
            base64::engine::general_purpose::STANDARD.encode("robot:pw")
        );
        assert_eq!(skipped, vec!["acme/shop/worker".to_owned()]);

        let mut hub = job.outputs[0].clone();
        hub.repository = "acme/web".into();
        hub.grant.registry = "docker.io".into();
        hub.grant.secret = GrantSecret::Password("hub-token".into());
        hub.grant.username = "acme".into();
        let mut anonymous = job.outputs[0].clone();
        anonymous.grant =
            RegistryGrant::anonymous("public.example.com", Vec::new(), anonymous.grant.expires_at);
        job.outputs = vec![hub, anonymous];
        let (config, skipped) = docker_config(&job);
        assert_eq!(
            config["auths"],
            json!({ "https://index.docker.io/v1/": {
                "auth": base64::engine::general_purpose::STANDARD.encode("acme:hub-token")
            } }),
            "Docker Hub under its legacy key; nothing for an anonymous grant"
        );
        assert_eq!(skipped, [] as [String; 0]);
        let reader = Reader::new(&job.outputs[0].grant, None).unwrap();
        assert_eq!(reader.base, "https://registry-1.docker.io");
    }

    #[test]
    fn a_grant_is_read_over_plain_http_only_when_its_parsed_host_is_this_machine() {
        let grant = |registry: &str| RegistryGrant {
            registry: registry.into(),
            username: "bld".into(),
            secret: GrantSecret::Token("t".into()),
            scopes: vec![RepoScope::push("acme/web")],
            expires_at: OffsetDateTime::now_utc() + Duration::minutes(5),
        };
        // A user name in front of a local host: the token would go to the host after the `@`.
        for registry in [
            "localhost:80@evil.example.com",
            "127.0.0.1:5000@evil.example.com",
            "[::1]:5000@evil.example.com",
            "localhost.evil.example.com:5000",
        ] {
            let reader = Reader::new(&grant(registry), None).unwrap();
            assert_eq!(reader.base, format!("https://{registry}"), "{registry}");
        }
        let reader = Reader::new(&grant("127.0.0.1:5000"), None).unwrap();
        assert_eq!(reader.base, "http://127.0.0.1:5000");
    }

    #[test]
    fn a_challenge_is_read_with_quotes_and_commas() {
        let f = challenge_fields(
            r#"realm="https://auth.example.com/token",service="registry.example.com",scope="repository:a/b:pull,push""#,
        );
        assert_eq!(f["realm"], "https://auth.example.com/token");
        assert_eq!(f["service"], "registry.example.com");
        assert_eq!(f["scope"], "repository:a/b:pull,push");
    }

    #[derive(Clone)]
    struct Registry {
        base: String,
        tokens: Arc<AtomicUsize>,
    }

    fn json_response(media: &str, body: &Value) -> Response {
        ([(header::CONTENT_TYPE, media.to_owned())], body.to_string()).into_response()
    }

    async fn manifest(
        State(r): State<Registry>,
        Path((ns, repo, reference)): Path<(String, String, String)>,
        headers: HeaderMap,
    ) -> Response {
        if headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            != Some("Bearer pull-token")
        {
            return (
                StatusCode::UNAUTHORIZED,
                [(
                    header::WWW_AUTHENTICATE,
                    format!(
                        "Bearer realm=\"{}/token\",service=\"test-registry\"",
                        r.base
                    ),
                )],
            )
                .into_response();
        }
        assert_eq!(format!("{ns}/{repo}"), "acme/web");
        match reference.as_str() {
            INDEX => json_response(
                "application/vnd.oci.image.index.v1+json",
                &json!({
                    "schemaVersion": 2,
                    "mediaType": "application/vnd.oci.image.index.v1+json",
                    "manifests": [
                        { "digest": AMD, "size": 1, "mediaType": "application/vnd.oci.image.manifest.v1+json", "platform": { "os": "linux", "architecture": "amd64" } },
                        { "digest": ARM, "size": 1, "mediaType": "application/vnd.oci.image.manifest.v1+json", "platform": { "os": "linux", "architecture": "arm64" } },
                        { "digest": ATT, "size": 1, "mediaType": "application/vnd.oci.image.manifest.v1+json", "platform": { "os": "unknown", "architecture": "unknown" },
                          "annotations": { "vnd.docker.reference.type": "attestation-manifest", "vnd.docker.reference.digest": AMD } }
                    ]
                }),
            ),
            ATT => json_response(
                "application/vnd.oci.image.manifest.v1+json",
                &json!({
                    "schemaVersion": 2,
                    "layers": [
                        { "digest": PROV, "size": 1, "mediaType": "application/vnd.in-toto+json", "annotations": { "in-toto.io/predicate-type": "https://slsa.dev/provenance/v0.2" } },
                        { "digest": SBOM, "size": 1, "mediaType": "application/vnd.in-toto+json", "annotations": { "in-toto.io/predicate-type": "https://spdx.dev/Document" } }
                    ]
                }),
            ),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn blob(Path((_, _, digest)): Path<(String, String, String)>) -> Response {
        if digest != SBOM {
            return StatusCode::NOT_FOUND.into_response();
        }
        json_response(
            "application/vnd.in-toto+json",
            &json!({
                "_type": "https://in-toto.io/Statement/v0.1",
                "predicateType": "https://spdx.dev/Document",
                "predicate": {
                    "spdxVersion": "SPDX-2.3",
                    "packages": [
                        { "name": "express", "licenseDeclared": "MIT" },
                        { "name": "lodash", "licenseConcluded": "MIT" },
                        { "name": "mystery" }
                    ]
                }
            }),
        )
    }

    async fn token(State(r): State<Registry>, headers: HeaderMap) -> Response {
        r.tokens.fetch_add(1, Ordering::SeqCst);
        let basic = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("bld:pw")
        );
        if headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            != Some(&basic)
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        json_response("application/json", &json!({ "token": "pull-token" }))
    }

    #[tokio::test]
    async fn what_was_pushed_is_read_back_with_the_grant() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Registry {
            base: format!("http://{addr}"),
            tokens: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/v2/{ns}/{repo}/manifests/{reference}", get(manifest))
            .route("/v2/{ns}/{repo}/blobs/{digest}", get(blob))
            .route("/token", get(token))
            .with_state(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let grant = RegistryGrant {
            registry: addr.to_string(),
            username: "bld".into(),
            secret: GrantSecret::Password("pw".into()),
            scopes: vec![RepoScope::push("acme/web")],
            expires_at: OffsetDateTime::now_utc() + Duration::minutes(5),
        };
        let mut reader = Reader::new(&grant, None).unwrap();
        assert!(Reader::new(&grant, Some("not a certificate")).is_err());
        let pushed = reader
            .pushed("acme/web", &INDEX.parse::<Digest>().unwrap())
            .await
            .unwrap();
        assert_eq!(
            pushed.platforms,
            vec![
                (Platform::linux("amd64"), AMD.parse().unwrap()),
                (Platform::linux("arm64"), ARM.parse().unwrap()),
            ]
        );
        let sbom = pushed.sbom.unwrap();
        assert_eq!(sbom.packages, 3);
        assert_eq!(sbom.licences["MIT"], 2);
        assert_eq!(sbom.licences["unknown"], 1);
        // One token, reused for every read after the challenge.
        assert_eq!(state.tokens.load(Ordering::SeqCst), 1);
        // A grant the token service refuses is an error, not an empty answer.
        let mut wrong = grant.clone();
        wrong.secret = GrantSecret::Password("nope".into());
        let err = Reader::new(&wrong, None)
            .unwrap()
            .pushed("acme/web", &INDEX.parse::<Digest>().unwrap())
            .await
            .unwrap_err();
        assert!(err.contains("token service"), "{err}");
    }
}
