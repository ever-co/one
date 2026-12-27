//! A stand-in Git server over smart HTTP (tests only; feature `standin` lets the server's
//! end-to-end suite start one): `GET <repository>/info/refs?service=git-upload-pack` answers the
//! ref advertisement of a repository of the conformance kit's in-memory host, as `git
//! http-backend` words it. A private repository asks for the stand-in's user and password; a
//! dumb-HTTP answer and a redirect can be asked for, to prove they are refused.
//!
//! No object is ever served: the provider reads advertisements only.

use std::collections::BTreeMap;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_vcs_api::conformance::model::{MemRepo, MemoryHost};

use crate::pktline::packet;

/// The user a private repository accepts.
pub const USER: &str = "git";
/// Its password.
pub const PASSWORD: &str = "s3cret-standin";

/// The advertisement of `repo`, as `git-upload-pack --advertise-refs` behind smart HTTP.
#[must_use]
pub fn advertisement(repo: &MemRepo) -> Vec<u8> {
    let mut out = packet("# service=git-upload-pack\n");
    out.push_str("0000");
    out.push_str(&refs_of(repo));
    out.into_bytes()
}

/// The advertisement of `repo` as `git-upload-pack` writes it on an SSH channel (no service
/// section).
#[must_use]
pub fn ssh_advertisement(repo: &MemRepo) -> Vec<u8> {
    refs_of(repo).into_bytes()
}

fn refs_of(repo: &MemRepo) -> String {
    let mut out = String::new();
    let head = repo.branches.get(&repo.default_branch).cloned();
    let capabilities = format!(
        "multi_ack thin-pack side-band-64k ofs-delta symref=HEAD:refs/heads/{} agent=git/standin",
        repo.default_branch
    );
    let mut first = Some(capabilities);
    let mut line = |sha: &str, name: &str, out: &mut String| {
        let payload = match first.take() {
            Some(capabilities) => format!("{sha} {name}\0{capabilities}\n"),
            None => format!("{sha} {name}\n"),
        };
        out.push_str(&packet(&payload));
    };
    if let Some(head) = &head {
        line(head, "HEAD", &mut out);
    }
    for (branch, sha) in &repo.branches {
        line(sha, &format!("refs/heads/{branch}"), &mut out);
    }
    let mut tags: BTreeMap<&str, &str> = BTreeMap::new();
    for (tag, sha) in &repo.tags {
        tags.insert(tag, sha);
    }
    for (tag, sha) in tags {
        line(sha, &format!("refs/tags/{tag}"), &mut out);
    }
    out.push_str("0000");
    out
}

fn authorized(headers: &HeaderMap) -> bool {
    let expected = STANDARD.encode(format!("{USER}:{PASSWORD}"));
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .is_some_and(|given| given == expected)
}

async fn info_refs(
    State(host): State<MemoryHost>,
    Path(path): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(repo_path) = path.strip_suffix("/info/refs") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Two special repositories prove what the provider refuses.
    if repo_path.ends_with("moved/elsewhere") {
        return (
            StatusCode::FOUND,
            [(header::LOCATION, "http://169.254.169.254/latest/meta-data")],
        )
            .into_response();
    }
    if repo_path.ends_with("dumb/server") {
        return (
            [(header::CONTENT_TYPE, "text/plain")],
            "95790bf891e76fee5e1747ab589903a6a1f80f22\trefs/heads/main\n",
        )
            .into_response();
    }
    if query.get("service").map(String::as_str) != Some("git-upload-pack") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(repo) = repo_path
        .rsplit_once('/')
        .and_then(|(owner, name)| host.repo(owner, name))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if repo.private && !authorized(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"git\"")],
        )
            .into_response();
    }
    (
        [(
            header::CONTENT_TYPE,
            "application/x-git-upload-pack-advertisement",
        )],
        advertisement(&repo),
    )
        .into_response()
}

/// The stand-in's routes.
pub fn router(host: MemoryHost) -> Router {
    Router::new()
        .route("/{*path}", get(info_refs))
        .with_state(host)
}

/// Starts a stand-in on a loopback port; its base URL and its repositories.
///
/// # Errors
/// When no loopback port can be bound.
pub async fn serve() -> std::io::Result<(String, MemoryHost)> {
    let host = MemoryHost::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let app = router(host.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((base, host))
}

#[cfg(test)]
mod host {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::WorkspaceId;
    use ever_one_vcs_api::conformance::ScriptedHost;
    use ever_one_vcs_api::conformance::model::MemoryHost;
    use ever_one_vcs_api::{Credential, RepoRef, SourceCx, VcsProvider};

    use super::{PASSWORD, USER};

    /// The real provider in front of a running stand-in: a `vcs-conformance` host.
    pub(crate) struct GitHost {
        pub(crate) repos: MemoryHost,
        pub(crate) git: crate::Git,
        pub(crate) base: String,
        pub(crate) credential: Credential,
        workspace: WorkspaceId,
    }

    impl GitHost {
        pub(crate) async fn start() -> Self {
            let (base, repos) = super::serve().await.expect("a loopback port");
            Self {
                // A loopback installation: `http` to this machine is allowed, as in development.
                git: crate::Git::new(true, false).expect("a client"),
                repos,
                base,
                credential: Credential::Basic {
                    user: USER.into(),
                    password: PASSWORD.into(),
                },
                workspace: WorkspaceId::new(),
            }
        }

        pub(crate) fn with(mut self, credential: Credential) -> Self {
            self.credential = credential;
            self
        }
    }

    #[async_trait]
    impl ScriptedHost for GitHost {
        fn provider(&self) -> Arc<dyn VcsProvider> {
            Arc::new(self.git.clone())
        }

        fn cx(&self) -> SourceCx {
            let mut cx = SourceCx::new(self.workspace, "con_standin", self.credential.clone());
            cx.base_url = Some(self.base.clone());
            cx
        }

        async fn create_repo(&self, name: &str, files: &[(&str, &str)]) -> Result<RepoRef, String> {
            let repo = self.repos.create("team", &format!("{name}.git"), files);
            Ok(RepoRef {
                host: "git".into(),
                owner: repo.owner,
                repo: repo.name,
            })
        }

        async fn commit(
            &self,
            repo: &RepoRef,
            branch: &str,
            changes: &[(&str, Option<&str>)],
            message: &str,
        ) -> Result<String, String> {
            self.repos
                .commit(&repo.owner, &repo.repo, branch, changes, message)
                .ok_or_else(|| "no such repository".to_owned())
        }

        async fn tag(&self, repo: &RepoRef, name: &str, sha: &str) -> Result<(), String> {
            if self.repos.tag(&repo.owner, &repo.repo, name, sha) {
                Ok(())
            } else {
                Err("no such commit".to_owned())
            }
        }
    }
}

// A-H08-2 (`vcs-git`): the scenarios Git's own protocol can answer (refs and clone credentials;
// files, commits and diffs are not known to the control plane on this host).
#[cfg(test)]
ever_one_vcs_api::vcs_conformance_refs!(async { Some(host::GitHost::start().await) });

#[cfg(test)]
mod tests {
    use ever_one_core::OneError;
    use ever_one_vcs_api::conformance::ScriptedHost as _;
    use ever_one_vcs_api::{CloneAuth, Credential, RepoRef, SourceCx, VcsProvider as _};

    use super::host::GitHost;

    fn repo(owner: &str, name: &str) -> RepoRef {
        RepoRef {
            host: "git".into(),
            owner: owner.into(),
            repo: name.into(),
        }
    }

    /// A-H08-16: a public repository given by its address lists its branches without a
    /// credential; a private one without a credential is refused naming the fix (the same
    /// repository with its credential is the control).
    #[tokio::test]
    async fn public_repositories_need_no_credential_and_private_ones_say_what_they_need() {
        let host = GitHost::start().await;
        let open = host.create_repo("open", &[("a.txt", "a")]).await.unwrap();
        let closed = host.create_repo("closed", &[("b.txt", "b")]).await.unwrap();
        host.repos
            .update(&open.owner, &open.repo, |r| r.private = false);
        let with_key = host.cx();
        let anonymous = SourceCx {
            credential: Credential::None,
            ..host.cx()
        };
        let info = host
            .git
            .repo_info(&anonymous, &open)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.default_branch, "main");
        assert!(!info.private && info.external_id.is_none());
        assert_eq!(
            host.git
                .source_branches(&anonymous, &open)
                .await
                .unwrap()
                .len(),
            1
        );
        let lease = host
            .git
            .clone_credential(&anonymous, &open, time::Duration::minutes(5))
            .await
            .unwrap();
        assert_eq!(lease.auth, CloneAuth::None);
        assert_eq!(lease.url, format!("{}/team/open.git", host.base));

        let refused = host.git.repo_info(&anonymous, &closed).await.unwrap_err();
        assert!(
            matches!(&refused, OneError::Forbidden(why) if why.contains("needs-credential")),
            "{refused}"
        );
        // The control: the same repository with its credential.
        assert!(
            host.git
                .repo_info(&with_key, &closed)
                .await
                .unwrap()
                .is_some()
        );
        let wrong = SourceCx {
            credential: Credential::Basic {
                user: "git".into(),
                password: "wrong".into(),
            },
            ..host.cx()
        };
        let refused = host.git.repo_info(&wrong, &closed).await.unwrap_err();
        assert!(
            matches!(&refused, OneError::Forbidden(why) if !why.contains("needs-credential")),
            "{refused}"
        );
        // A repository the server does not have is absent, not an error.
        assert!(
            host.git
                .repo_info(&with_key, &repo("team", "nope.git"))
                .await
                .unwrap()
                .is_none()
        );
        // Nothing of the secret is printed.
        let leased = host
            .git
            .clone_credential(&with_key, &closed, time::Duration::hours(2))
            .await
            .unwrap();
        assert!(!leased.narrowed);
        assert!(!format!("{leased:?}").contains("s3cret"));
    }

    /// A-H08-8: on a hosted installation an address that is, or resolves to, a private, loopback
    /// or link-local address is refused, and so is a redirect; with private addresses allowed
    /// (`ONE_SOURCES_ALLOW_PRIVATE=1`) the same address works (the control).
    #[tokio::test]
    async fn private_addresses_and_redirects_are_refused_unless_allowed() {
        let host = GitHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        // The stand-in answers on 127.0.0.1 over http: a hosted installation refuses both.
        let hosted = crate::Git::new(false, false).unwrap();
        for base in [
            host.base.clone(),
            "https://127.0.0.1".to_owned(),
            "https://10.1.2.3".to_owned(),
            "https://169.254.169.254".to_owned(),
            "https://[::1]".to_owned(),
            "https://[fd00::1]".to_owned(),
            "ftp://git.example.com".to_owned(),
            "https://user:pw@git.example.com".to_owned(),
        ] {
            let cx = SourceCx {
                base_url: Some(base.clone()),
                ..host.cx()
            };
            let refused = hosted.repo_info(&cx, &shop).await.unwrap_err();
            assert!(
                matches!(&refused, OneError::Invalid(why) if why.starts_with("network-refused")),
                "{base}: {refused}"
            );
        }
        // A name that resolves to a loopback address is refused when it is resolved.
        let named = SourceCx {
            base_url: Some("https://localhost".into()),
            ..host.cx()
        };
        assert!(hosted.repo_info(&named, &shop).await.is_err());
        // The control: the same address on an installation that allows it.
        assert!(
            host.git
                .repo_info(&host.cx(), &shop)
                .await
                .unwrap()
                .is_some()
        );
        // A redirect is never followed (here to the metadata address), and a server that does
        // not speak the smart protocol is not a repository.
        let moved = host
            .git
            .repo_info(&host.cx(), &repo("moved", "elsewhere"))
            .await
            .unwrap_err();
        assert!(
            matches!(&moved, OneError::Invalid(why) if why.contains("redirect")),
            "{moved}"
        );
        let dumb = host
            .git
            .repo_info(&host.cx(), &repo("dumb", "server"))
            .await
            .unwrap_err();
        assert!(
            matches!(&dumb, OneError::Invalid(why) if why.starts_with("not-a-git-repository")),
            "{dumb}"
        );
        // An SSH server needs an SSH key, and a connection without a server is refused too.
        let ssh = SourceCx {
            base_url: Some("ssh://git@git.example.com:2222".into()),
            ..host.cx()
        };
        assert!(matches!(
            host.git.repo_info(&ssh, &shop).await.unwrap_err(),
            OneError::Invalid(why) if why.contains("ssh_key")
        ));
        let nowhere = SourceCx {
            base_url: None,
            ..host.cx()
        };
        assert!(host.git.repo_info(&nowhere, &shop).await.is_err());
    }

    /// Tags come highest first, and a tag binding's newest match is the first that matches.
    #[tokio::test]
    async fn tags_list_highest_first() {
        let host = GitHost::start().await.with(Credential::Basic {
            user: super::USER.into(),
            password: super::PASSWORD.into(),
        });
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let first = host
            .git
            .resolve_ref(&host.cx(), &shop, "main")
            .await
            .unwrap()
            .unwrap();
        for tag in ["v1.9.0", "v1.10.0", "v1.2.0"] {
            host.tag(&shop, tag, &first).await.unwrap();
        }
        let names: Vec<String> = host
            .git
            .tags(&host.cx(), &shop, 1)
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, ["v1.10.0", "v1.9.0", "v1.2.0"]);
        assert!(
            host.git
                .tags(&host.cx(), &shop, 2)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
