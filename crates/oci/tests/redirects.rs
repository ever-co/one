//! A blob's redirect is followed by hand, each hop checked, without the registry's credential once
//! it leaves the registry; an anonymous grant sends no credential at all.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in tests are the point"
)]

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ever_one_image_registry_api::{Digest, GrantSecret, RegistryError, RegistryGrant, RepoScope};
use ever_one_oci::{Client, UrlCheck};
use time::{Duration, OffsetDateTime};

const BLOB: &[u8] = b"the blob's bytes";

/// What the servers saw: each request's path and whether it carried an `Authorization` header.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<(String, bool)>>>);

impl Seen {
    fn record(&self, path: &str, headers: &HeaderMap) {
        self.0
            .lock()
            .unwrap()
            .push((path.to_owned(), headers.contains_key(header::AUTHORIZATION)));
    }

    fn all(&self) -> Vec<(String, bool)> {
        self.0.lock().unwrap().clone()
    }
}

#[derive(Clone)]
struct Registry {
    seen: Seen,
    storage: String,
}

/// The registry: `a/b`'s blob redirects to the storage server, once through itself (`/hop`).
fn blob(r: &Registry, name: &str, digest: &str, headers: &HeaderMap) -> Response {
    r.seen
        .record(&format!("/v2/{name}/blobs/{digest}"), headers);
    let to = if name == "a/b" {
        "/hop".to_owned()
    } else {
        format!("{}/blob?sig=signed", r.storage)
    };
    (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, to)]).into_response()
}

async fn hop(State(r): State<Registry>, headers: HeaderMap) -> Response {
    r.seen.record("/hop", &headers);
    (
        StatusCode::TEMPORARY_REDIRECT,
        [(header::LOCATION, format!("{}/blob?sig=signed", r.storage))],
    )
        .into_response()
}

async fn storage(State(seen): State<Seen>, headers: HeaderMap) -> Response {
    seen.record("/blob", &headers);
    BLOB.into_response()
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("127.0.0.1:{}", address.port())
}

fn password() -> RegistryGrant {
    RegistryGrant {
        registry: "registry.test".into(),
        username: "one".into(),
        secret: GrantSecret::Password("pw".into()),
        scopes: vec![RepoScope::pull("a/b"), RepoScope::pull("c/d")],
        expires_at: OffsetDateTime::now_utc() + Duration::minutes(5),
    }
}

#[tokio::test]
async fn a_redirected_blob_is_read_without_the_credential_where_the_check_admits() {
    let seen = Seen::default();
    let storage_host = serve(
        Router::new()
            .route("/blob", get(storage))
            .with_state(seen.clone()),
    )
    .await;
    let registry_host = serve(
        Router::new()
            .route("/v2/{*rest}", get(split))
            .route("/hop", get(hop))
            .with_state(Registry {
                seen: seen.clone(),
                storage: format!("http://{storage_host}"),
            }),
    )
    .await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let digest = Digest::sha256_of(BLOB);
    let admitted = storage_host.clone();
    let client = Client::new(http.clone(), &registry_host).with_check(UrlCheck::new(move |url| {
        if url.contains(&admitted) {
            Ok(())
        } else {
            Err("not admitted".into())
        }
    }));
    let grant = password();
    let mut session = client.session(Some(&grant)).unwrap();
    assert_eq!(session.blob("a/b", &digest, 1024).await.unwrap(), BLOB);
    assert!(
        session.has_blob("a/b", &digest).await.unwrap(),
        "a redirect means it is there"
    );
    let seen_now = seen.all();
    assert_eq!(
        seen_now[..3],
        [
            (format!("/v2/a/b/blobs/{digest}"), true),
            ("/hop".to_owned(), true),
            ("/blob".to_owned(), false),
        ],
        "the registry gets the credential, the storage service never does"
    );

    let refusing = Client::new(http.clone(), &registry_host)
        .with_check(UrlCheck::new(|_| Err("private address".into())));
    let mut session = refusing.session(Some(&grant)).unwrap();
    let refused = session.blob("c/d", &digest, 1024).await.unwrap_err();
    assert!(
        matches!(&refused, RegistryError::Denied(why) if why.contains("private address")),
        "{refused:?}"
    );

    let anonymous = RegistryGrant::anonymous(
        "registry.test",
        vec![RepoScope::pull("c/d")],
        OffsetDateTime::now_utc() + Duration::minutes(5),
    );
    let before = seen.all().len();
    let mut session = client.session(Some(&anonymous)).unwrap();
    assert_eq!(session.blob("c/d", &digest, 1024).await.unwrap(), BLOB);
    assert_eq!(
        seen.all().len(),
        before + 2,
        "the registry, then the storage service"
    );

    let before = seen.all().len();
    let mut session = client.session(Some(&grant)).unwrap();
    assert!(matches!(
        session.blob("e/f", &digest, 1024).await,
        Err(RegistryError::Denied(why)) if why.contains("repository:e/f:pull")
    ));
    assert_eq!(
        seen.all().len(),
        before,
        "nothing is sent beyond the grant's scopes"
    );
    assert!(
        seen.all()[before..].iter().all(|(_, auth)| !auth),
        "an anonymous grant sends no credential: {:?}",
        seen.all()
    );
}

/// `/v2/<name>/blobs/<digest>`, the name having slashes.
async fn split(state: State<Registry>, Path(rest): Path<String>, headers: HeaderMap) -> Response {
    let Some((name, digest)) = rest.rsplit_once("/blobs/") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    blob(&state.0, name, digest, &headers)
}
