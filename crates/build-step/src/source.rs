//! The checkout (decision 14): a Git commit, cloned with the credential H08 minted for it, or an
//! uploaded archive fetched by its presigned URL and checked against its SHA-256.
//!
//! A Git credential never reaches an argument or a file of the checkout: a header is passed to
//! `git` as configuration in its environment, for the clone's host only; an SSH key is a 0600 file
//! in the client's secrets directory, with the host keys it pins.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use ever_one_build_api::{Checkout, GitAuth};
use sha2::{Digest as _, Sha256};

/// The largest upload fetched.
pub const UPLOAD_MAX: u64 = 2 * 1024 * 1024 * 1024;

/// One `git` run: arguments and the variables that run gets.
#[derive(Clone, PartialEq, Eq)]
pub struct GitRun {
    /// The arguments, after `git`.
    pub args: Vec<String>,
    /// The variables (a credential among them).
    pub env: Vec<(String, String)>,
    /// Whether a failure may be passed over: a fetch by commit the server does not serve.
    pub may_fail: bool,
    /// Whether it runs only when the run before it failed: the fetch by branches.
    pub only_if_failed: bool,
}

impl std::fmt::Debug for GitRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.env.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("GitRun")
            .field("args", &self.args)
            .field("env", &names)
            .field("may_fail", &self.may_fail)
            .field("only_if_failed", &self.only_if_failed)
            .finish()
    }
}

/// A file the step writes before it runs `git`: an SSH key or its known hosts.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretFile {
    /// Where.
    pub path: PathBuf,
    /// What.
    pub text: String,
}

impl std::fmt::Debug for SecretFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretFile")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// The `git` runs of a Git checkout into `dir`, and the files they need in `secrets`.
///
/// # Errors
/// A checkout that is not a Git one, or a URL `git` would read as an option.
pub fn git_plan(
    checkout: &Checkout,
    dir: &Path,
    secrets: &Path,
) -> Result<(Vec<GitRun>, Vec<SecretFile>), String> {
    let Checkout::Git {
        url,
        commit,
        depth,
        submodules,
        lfs,
        auth,
    } = checkout
    else {
        return Err("not a Git checkout".into());
    };
    if url.starts_with('-') || !commit.bytes().all(|b| b.is_ascii_hexdigit()) || commit.is_empty() {
        return Err("the checkout's URL or commit is not one `git` can take".into());
    }
    let mut env = vec![
        ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
        ("GIT_LFS_SKIP_SMUDGE".to_owned(), "1".to_owned()),
    ];
    let mut files = Vec::new();
    match auth {
        GitAuth::None => {}
        GitAuth::Header { name, value } => {
            // `http.<url>.extraHeader` applies to the clone's own host only, never a submodule's
            // elsewhere.
            let prefix = url_prefix(url).ok_or("a header credential needs an http(s) URL")?;
            env.extend([
                ("GIT_CONFIG_COUNT".to_owned(), "1".to_owned()),
                (
                    "GIT_CONFIG_KEY_0".to_owned(),
                    format!("http.{prefix}.extraHeader"),
                ),
                (
                    "GIT_CONFIG_VALUE_0".to_owned(),
                    format!("{name}: {}", value.expose()),
                ),
            ]);
        }
        GitAuth::SshKey {
            private,
            known_hosts,
        } => {
            let key = secrets.join("git-key");
            let mut ssh = format!(
                "ssh -i {} -o IdentitiesOnly=yes -o BatchMode=yes",
                key.display()
            );
            let mut text = private.expose().to_owned();
            if !text.ends_with('\n') {
                text.push('\n');
            }
            files.push(SecretFile { path: key, text });
            match known_hosts {
                Some(hosts) => {
                    let path = secrets.join("known_hosts");
                    let _ = write!(
                        ssh,
                        " -o UserKnownHostsFile={} -o StrictHostKeyChecking=yes",
                        path.display()
                    );
                    files.push(SecretFile {
                        path,
                        text: hosts.clone(),
                    });
                }
                None => ssh.push_str(" -o StrictHostKeyChecking=accept-new"),
            }
            env.push(("GIT_SSH_COMMAND".to_owned(), ssh));
        }
    }
    let at = dir.display().to_string();
    let run = |args: &[&str], may_fail: bool| GitRun {
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        env: env.clone(),
        may_fail,
        only_if_failed: false,
    };
    let depth_arg = depth.map(|d| format!("--depth={}", d.max(1)));
    let mut fetch = vec!["-C", &at, "fetch", "--no-tags", "--quiet"];
    if let Some(d) = &depth_arg {
        fetch.push(d);
    }
    fetch.extend(["origin", commit.as_str()]);
    let mut runs = vec![
        run(&["init", "--quiet", &at], false),
        run(&["-C", &at, "remote", "add", "origin", url], false),
        // Most servers serve a commit by its id; the others are fetched by branches.
        run(&fetch, true),
        GitRun {
            only_if_failed: true,
            ..run(
                &[
                    "-C",
                    &at,
                    "fetch",
                    "--no-tags",
                    "--quiet",
                    "origin",
                    "+refs/heads/*:refs/remotes/origin/*",
                ],
                false,
            )
        },
        run(
            &[
                "-C",
                &at,
                "-c",
                "advice.detachedHead=false",
                "checkout",
                "--quiet",
                commit,
            ],
            false,
        ),
    ];
    if *submodules {
        let mut args = vec![
            "-C",
            &at,
            "submodule",
            "update",
            "--init",
            "--recursive",
            "--quiet",
        ];
        if depth.is_some() {
            args.push("--depth=1");
        }
        runs.push(run(&args, false));
    }
    if *lfs {
        runs.push(run(&["-C", &at, "lfs", "install", "--local"], false));
        runs.push(run(&["-C", &at, "lfs", "pull"], false));
    }
    Ok((runs, files))
}

/// `https://host/` of an `http(s)` URL.
fn url_prefix(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let host = rest.split('/').next()?;
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    (!host.is_empty()).then(|| format!("{scheme}://{host}/"))
}

/// Keep the local store's credential out of request URIs and redirects. A signed object
/// store URL uses its original query string instead.
fn upload_request(raw: &str) -> Result<reqwest::RequestBuilder, String> {
    let bad = || "invalid upload URL".to_owned();
    let mut url = reqwest::Url::parse(raw).map_err(|_| bad())?;
    let host = url.host_str().ok_or_else(bad)?;
    let local = host == "localhost"
        || host.ends_with(".localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !(url.scheme() == "https" || (url.scheme() == "http" && local))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(bad());
    }
    let mut client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_mins(15));
    if local {
        client = client.no_proxy();
    }
    let http = client.build().map_err(|e| e.to_string())?;
    let Some(fragment) = url.fragment() else {
        return Ok(http.get(url));
    };
    let token = fragment
        .strip_prefix("one-upload=")
        .filter(|s| !s.is_empty() && s.len() <= 4096 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(bad)?;
    if !url.path().ends_with("/v1/sources/checkout") || url.query().is_some() {
        return Err(bad());
    }
    let mut header = reqwest::header::HeaderValue::from_str(token).map_err(|_| bad())?;
    header.set_sensitive(true);
    url.set_fragment(None);
    Ok(http.get(url).header("x-one-upload", header))
}

/// Downloads an upload to `archive` and checks its SHA-256.
///
/// # Errors
/// The download or the check, in words (never the URL: it is a credential).
pub async fn download(url: &str, sha256: &str, archive: &Path) -> Result<u64, String> {
    use tokio::io::AsyncWriteExt as _;
    let mut response = upload_request(url)?
        .send()
        .await
        .map_err(|e| format!("the upload could not be fetched: {}", e.without_url()))?;
    if !response.status().is_success() {
        return Err(format!(
            "the upload could not be fetched: {}",
            response.status()
        ));
    }
    let mut file = tokio::fs::File::create(archive)
        .await
        .map_err(|e| format!("the upload could not be written: {e}"))?;
    let mut hash = Sha256::new();
    let mut size = 0_u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("the upload could not be fetched: {}", e.without_url()))?
    {
        size += chunk.len() as u64;
        if size > UPLOAD_MAX {
            return Err(format!("the upload is larger than {UPLOAD_MAX} bytes"));
        }
        hash.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("the upload could not be written: {e}"))?;
    }
    file.flush()
        .await
        .map_err(|e| format!("the upload could not be written: {e}"))?;
    let got = hex::encode(hash.finalize());
    if !got.eq_ignore_ascii_case(sha256) {
        return Err(format!(
            "the upload's SHA-256 is {got}, not the {sha256} it was uploaded with"
        ));
    }
    Ok(size)
}

/// Unpacks an upload (`.tar.zst`, as the `sources` plugin keeps it) into `dir`: entries stay
/// inside it, permissions and extended attributes are not kept.
///
/// # Errors
/// An archive that cannot be read, in words.
pub fn unpack(archive: &Path, dir: &Path) -> Result<(), String> {
    let file = std::fs::File::open(archive).map_err(|e| format!("the upload: {e}"))?;
    let decoder = ruzstd::decoding::StreamingDecoder::new(std::io::BufReader::new(file))
        .map_err(|e| format!("the upload is not Zstandard: {e}"))?;
    let mut tar = tar::Archive::new(decoder);
    tar.set_preserve_permissions(false);
    tar.set_unpack_xattrs(false);
    tar.set_overwrite(true);
    std::fs::create_dir_all(dir).map_err(|e| format!("the checkout: {e}"))?;
    for entry in tar
        .entries()
        .map_err(|e| format!("the upload is not a tar archive: {e}"))?
    {
        let mut entry = entry.map_err(|e| format!("the upload: {e}"))?;
        // `unpack_in` refuses a path that leaves `dir`.
        entry
            .unpack_in(dir)
            .map_err(|e| format!("the upload: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ever_one_build_api::{Checkout, GitAuth, Sensitive};

    use super::{git_plan, unpack, url_prefix};

    fn git(auth: GitAuth, submodules: bool, lfs: bool) -> Checkout {
        Checkout::Git {
            url: "https://git.example.com/acme/shop.git".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            depth: Some(1),
            submodules,
            lfs,
            auth,
        }
    }

    #[test]
    fn a_commit_is_fetched_shallow_and_checked_out() {
        let (runs, files) = git_plan(
            &git(GitAuth::None, false, false),
            Path::new("/work/src"),
            Path::new("/run/ever/secrets"),
        )
        .unwrap();
        let lines: Vec<String> = runs.iter().map(|r| r.args.join(" ")).collect();
        assert_eq!(
            lines,
            vec![
                "init --quiet /work/src",
                "-C /work/src remote add origin https://git.example.com/acme/shop.git",
                "-C /work/src fetch --no-tags --quiet --depth=1 origin 0123456789abcdef0123456789abcdef01234567",
                "-C /work/src fetch --no-tags --quiet origin +refs/heads/*:refs/remotes/origin/*",
                "-C /work/src -c advice.detachedHead=false checkout --quiet 0123456789abcdef0123456789abcdef01234567",
            ]
        );
        assert!(runs[2].may_fail);
        assert!(runs[3].only_if_failed);
        assert_eq!(
            runs.iter()
                .filter(|r| r.only_if_failed || r.may_fail)
                .count(),
            2
        );
        assert!(files.is_empty());
        assert!(
            runs[0]
                .env
                .contains(&("GIT_TERMINAL_PROMPT".into(), "0".into()))
        );
    }

    #[test]
    fn a_header_goes_to_the_clone_host_only_and_never_to_an_argument() {
        let (runs, _) = git_plan(
            &git(
                GitAuth::Header {
                    name: "Authorization".into(),
                    value: Sensitive::new("Basic c2VjcmV0"),
                },
                true,
                true,
            ),
            Path::new("/work/src"),
            Path::new("/run/ever/secrets"),
        )
        .unwrap();
        for run in &runs {
            assert!(!run.args.join(" ").contains("c2VjcmV0"));
            assert!(run.env.contains(&(
                "GIT_CONFIG_KEY_0".into(),
                "http.https://git.example.com/.extraHeader".into()
            )));
            assert!(!format!("{run:?}").contains("c2VjcmV0"));
        }
        let lines: Vec<String> = runs.iter().map(|r| r.args.join(" ")).collect();
        assert!(lines.contains(
            &"-C /work/src submodule update --init --recursive --quiet --depth=1".into()
        ));
        assert!(lines.contains(&"-C /work/src lfs pull".into()));
    }

    #[test]
    fn an_ssh_key_is_a_file_with_its_pinned_hosts() {
        let (runs, files) = git_plan(
            &Checkout::Git {
                url: "git@git.example.com:acme/shop.git".into(),
                commit: "0123456789abcdef0123456789abcdef01234567".into(),
                depth: None,
                submodules: false,
                lfs: false,
                auth: GitAuth::SshKey {
                    private: Sensitive::new("-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----"),
                    known_hosts: Some("git.example.com ssh-ed25519 AAAA".into()),
                },
            },
            Path::new("/work/src"),
            Path::new("/run/ever/secrets"),
        )
        .unwrap();
        assert_eq!(files.len(), 2);
        assert!(
            files[0]
                .text
                .ends_with("-----END OPENSSH PRIVATE KEY-----\n")
        );
        assert!(!format!("{files:?}").contains("BEGIN"));
        let ssh = runs[0]
            .env
            .iter()
            .find(|(k, _)| k == "GIT_SSH_COMMAND")
            .unwrap()
            .1
            .clone();
        assert!(ssh.contains("StrictHostKeyChecking=yes"), "{ssh}");
        assert!(!runs[2].args.iter().any(|a| a.starts_with("--depth")));
    }

    #[test]
    fn what_git_would_misread_is_refused() {
        for checkout in [
            Checkout::Git {
                url: "--upload-pack=touch /tmp/x".into(),
                commit: "0123456789abcdef".into(),
                depth: None,
                submodules: false,
                lfs: false,
                auth: GitAuth::None,
            },
            Checkout::Git {
                url: "https://git.example.com/a.git".into(),
                commit: "main; rm -rf /".into(),
                depth: None,
                submodules: false,
                lfs: false,
                auth: GitAuth::None,
            },
        ] {
            assert!(git_plan(&checkout, Path::new("/w"), Path::new("/s")).is_err());
        }
        assert_eq!(
            url_prefix("https://user@git.example.com:8443/a.git").as_deref(),
            Some("https://git.example.com:8443/")
        );
        assert_eq!(url_prefix("git@git.example.com:a.git"), None);
    }

    #[test]
    fn local_lease_is_only_sent_as_a_sensitive_header() {
        let request =
            super::upload_request("http://127.0.0.1:8080/v1/sources/checkout#one-upload=ab01")
                .unwrap()
                .build()
                .unwrap();
        assert_eq!(
            request.url().as_str(),
            "http://127.0.0.1:8080/v1/sources/checkout"
        );
        assert_eq!(request.headers()["x-one-upload"], "ab01");
        assert!(request.headers()["x-one-upload"].is_sensitive());
        let signed = "https://bucket.example.test/uploads/archive?signature=fixture";
        let request = super::upload_request(signed).unwrap().build().unwrap();
        assert_eq!(request.url().as_str(), signed);
        assert!(request.headers().get("x-one-upload").is_none());
        for url in [
            "http://offsite.example/v1/sources/checkout#one-upload=ab01",
            "https://user@one.example/v1/sources/checkout#one-upload=ab01",
            "https://one.example/other#one-upload=ab01",
            "https://one.example/v1/sources/checkout#one-upload=invalid",
            "file:///tmp/upload",
        ] {
            assert!(super::upload_request(url).is_err());
        }
    }

    #[tokio::test]
    async fn a_local_download_checks_digest_and_refuses_redirects() {
        use axum::{Router, http::HeaderMap, response::Redirect, routing::get};
        use sha2::{Digest as _, Sha256};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/v1/sources/checkout",
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers["x-one-upload"], "abcd");
                    assert!(headers.get("authorization").is_none());
                    "archive"
                }),
            )
            .route(
                "/redirect/v1/sources/checkout",
                get(|| async { Redirect::temporary("/v1/sources/checkout") }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let file =
            std::env::temp_dir().join(format!("one-upload-{}", ever_one_core::WorkspaceId::new()));
        let path = "/v1/sources/checkout#one-upload=abcd";
        let hash = hex::encode(Sha256::digest("archive"));
        let url = format!("{base}{path}");
        assert_eq!(super::download(&url, &hash, &file).await.unwrap(), 7);
        assert_eq!(std::fs::read(&file).unwrap(), b"archive");
        assert!(super::download(&url, "bad", &file).await.is_err());
        let redirected = format!("{base}/redirect{path}");
        let failure = super::download(&redirected, &hash, &file)
            .await
            .unwrap_err();
        assert!(failure.contains("307") && !failure.contains("abcd"));
        server.abort();
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn an_upload_unpacks_inside_its_folder() {
        let tmp = std::env::temp_dir().join(format!("ever-build-step-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut tar = tar::Builder::new(Vec::new());
        for (path, text) in [("Dockerfile", "FROM scratch\n"), ("src/app.txt", "hello\n")] {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, path, text.as_bytes()).unwrap();
        }
        let tar = tar.into_inner().unwrap();
        let mut zst = Vec::new();
        ruzstd::encoding::compress(
            &tar[..],
            &mut zst,
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let archive = tmp.join("upload.tar.zst");
        std::fs::write(&archive, zst).unwrap();
        let dir = tmp.join("src");
        unpack(&archive, &dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("src/app.txt")).unwrap(),
            "hello\n"
        );
        std::fs::write(&archive, b"not an archive").unwrap();
        assert!(unpack(&archive, &tmp.join("other")).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
