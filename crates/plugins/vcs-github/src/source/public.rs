//! Explicit anonymous access to public GitHub repositories. This provider
//! owns only a read client. It cannot reach accounts, OAuth or the token store.

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_vcs_api::{
    Credential, RefInfo, RepoRef, SourceCx, SourceRepo, TreeEntry, VcsProvider,
};

use super::{Api, Reader};

pub(crate) struct Public(Reader);

impl Public {
    pub(crate) fn new(http: reqwest::Client) -> Self {
        Self(Reader {
            token: String::new(),
            installation: false,
            api: Api {
                http,
                base: "https://api.github.com".to_owned(),
            },
        })
    }

    fn reader(&self, cx: &SourceCx, repo: &RepoRef) -> Result<&Reader, OneError> {
        if repo.host != "github"
            || !matches!(cx.credential, Credential::None)
            || cx.app.is_some()
            || cx.repo_credential.is_some()
            || cx.base_url.is_some()
            || cx.internal_url.is_some()
            || cx.host_key.is_some()
        {
            return Err(OneError::forbidden(
                "This GitHub reader accepts only public repositories on github.com without credentials",
            ));
        }
        Ok(&self.0)
    }
}

#[async_trait]
impl VcsProvider for Public {
    fn id(&self) -> &'static str {
        "github"
    }
    fn label(&self) -> &'static str {
        "GitHub (public reads)"
    }

    async fn repo_info(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Option<SourceRepo>, OneError> {
        self.reader(cx, repo)?.api.source_repo("", repo).await
    }

    async fn source_branches(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Vec<RefInfo>, OneError> {
        self.reader(cx, repo)?.branches(repo).await
    }

    async fn resolve_ref(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        self.reader(cx, repo)?.resolve(repo, git_ref).await
    }

    async fn list_tree(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<TreeEntry>, OneError> {
        self.reader(cx, repo)?
            .tree(repo, git_ref, path, limit)
            .await
    }

    async fn read_blob(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        self.reader(cx, repo)?
            .blob(repo, git_ref, path, max_bytes)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_one_core::{AccountId, WorkspaceId};
    #[test]
    fn public_reads_are_explicit_and_never_combine_with_connection_settings() {
        let config = crate::settings(&serde_json::json!({"public_read":true})).unwrap();
        assert!(config.public_read && config.client_id.is_none() && config.app_id.is_none());
        for key in [
            "api_base",
            "web_base",
            "client_id",
            "client_secret",
            "app_id",
            "private_key",
            "app_slug",
            "webhook_secret",
        ] {
            assert!(
                crate::settings(&serde_json::json!({"public_read":true,(key):"unused"})).is_err()
            );
        }
    }

    #[tokio::test]
    async fn accepts_only_anonymous_reads_and_exposes_no_account_or_write_operations() {
        let p = Public::new(reqwest::Client::new());
        let repo = RepoRef {
            host: "github".into(),
            owner: "acme".into(),
            repo: "paper".into(),
        };
        let mut cx = SourceCx::new(WorkspaceId::new(), "con_none", Credential::None);
        assert!(p.reader(&cx, &repo).unwrap().token.is_empty());
        assert!(p.user_token(AccountId::new()).await.unwrap().is_none());
        assert!(p.verify_link(AccountId::new(), &cx).await.is_err());
        assert!(p.create_branch(&cx, &repo, "change", "main").await.is_err());
        cx.base_url = Some("https://elsewhere.invalid".into());
        assert!(p.reader(&cx, &repo).is_err());
        cx.base_url = None;
        cx.repo_credential = Some(Credential::Installation { id: "test".into() });
        assert!(p.reader(&cx, &repo).is_err());
        cx.credential = cx.repo_credential.take().unwrap();
        assert!(p.reader(&cx, &repo).is_err());
        assert!(matches!(
            p.repo_info(&cx, &repo).await,
            Err(OneError::Forbidden(_))
        ));
    }
}
