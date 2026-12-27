//! A kubeconfig a person hands over, read with suspicion (spec 028 / H07 decision 6).
//!
//! A kubeconfig is a program as much as a credential: it can name a command to run (`exec`), a
//! file to read, a proxy to go through, or tell the client not to check the server's certificate.
//! Ever One runs none of that. [`parse_hardened`] extracts exactly one cluster address, its CA and
//! one static credential (a bearer token, or a client certificate with its key), and refuses
//! everything else with a [`Refusal`] that names the shape, so the person can fix it.
//!
//! Only the chosen context's cluster and user are read; every other entry is ignored and never
//! stored.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_yaml::{BYTES_MAX, Refused, Yaml};

/// Why a kubeconfig is not accepted. One variant per shape, each with the words a person reads.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// Larger than [`BYTES_MAX`] (a real one is a few kilobytes).
    #[error("the kubeconfig is larger than {} KiB", BYTES_MAX / 1024)]
    TooLarge,
    /// Not YAML.
    #[error("the kubeconfig is not YAML: {0}")]
    NotYaml(String),
    /// YAML anchors and aliases are not read (an alias can expand without bound); a real
    /// kubeconfig has none.
    #[error(
        "the kubeconfig uses YAML anchors (`&name`) or aliases (`*name`), which Ever One does not \
         read: write each value out in full"
    )]
    Aliases,
    /// Past another limit every YAML file is read under (it nests too deep or holds too many
    /// nodes), or a key written twice in one mapping.
    #[error("the kubeconfig {0}")]
    PastLimit(Refused),
    /// YAML, but not a kubeconfig.
    #[error("this is not a kubeconfig: {0}")]
    NotAKubeconfig(&'static str),
    /// It holds several contexts and none was chosen.
    #[error("the kubeconfig has {} contexts ({}); choose one", names.len(), names.join(", "))]
    SeveralContexts {
        /// The contexts it holds.
        names: Vec<String>,
    },
    /// The chosen context is not in it.
    #[error("the kubeconfig has no context named `{0}`")]
    UnknownContext(String),
    /// The context names a cluster or a user the file does not define.
    #[error(
        "the context `{context}` names the {what} `{name}`, which the kubeconfig does not define"
    )]
    Dangling {
        /// The context.
        context: String,
        /// `cluster` or `user`.
        what: &'static str,
        /// The missing entry.
        name: String,
    },
    /// The user runs a command to get its credential.
    #[error(
        "the user `{0}` gets its credential from a command (`exec`); Ever One runs no command from a kubeconfig. Use a service-account token"
    )]
    ExecCredential(String),
    /// The user gets its credential from an auth-provider plugin.
    #[error(
        "the user `{0}` uses an `auth-provider`; Ever One runs no plugin from a kubeconfig. Use a service-account token"
    )]
    AuthProvider(String),
    /// A field points at a file on the machine that wrote the kubeconfig.
    #[error(
        "`{field}` points at a file; Ever One reads no file named by a kubeconfig. Embed the value (`{embed}`)"
    )]
    FileReference {
        /// The field.
        field: &'static str,
        /// The field that carries the value itself.
        embed: &'static str,
    },
    /// The cluster is reached through a proxy.
    #[error(
        "the cluster sets `proxy-url`; Ever One does not go through a proxy named by a kubeconfig"
    )]
    ProxyUrl,
    /// The cluster's certificate would not be checked.
    #[error(
        "the cluster sets `insecure-skip-tls-verify`; Ever One always checks the API server's certificate. Add `certificate-authority-data`"
    )]
    InsecureSkipTlsVerify,
    /// The server address is not `https://`.
    #[error("the API server address must start with `https://` (it is `{0}`)")]
    NotHttps(String),
    /// The server address is not a usable URL.
    #[error("the API server address `{0}` has no host")]
    NoHost(String),
    /// The certificate's name (`tls-server-name`) is not a DNS name. It becomes the request's
    /// host, pinned to the checked address only as a name: an address literal, or text with a
    /// port, a path, `?`, `#` or `@`, would send the request somewhere else.
    #[error(
        "the cluster's `tls-server-name` must be a DNS name, as on the API server's certificate (it is `{0}`): not an address, and no port, path, `?`, `#` or `@`"
    )]
    TlsServerName(String),
    /// A user name and password.
    #[error(
        "the user `{0}` signs in with a user name and password, which is not accepted. Use a service-account token"
    )]
    BasicAuth(String),
    /// The user has no credential Ever One can use.
    #[error(
        "the user `{0}` has no token and no client certificate. Add a service-account token (`token`)"
    )]
    NoCredential(String),
    /// A client certificate without its key, or the reverse.
    #[error(
        "the user `{0}` has a client certificate without its key, or a key without its certificate"
    )]
    HalfClientCertificate(String),
    /// An embedded value is not base64, or not PEM once decoded.
    #[error("`{0}` is not base64-encoded PEM")]
    NotPem(&'static str),
}

/// The one static credential a hardened kubeconfig carries. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    /// A bearer token (a service account's).
    Token(String),
    /// A client certificate and its private key, both PEM.
    ClientCertificate {
        /// The certificate (PEM).
        certificate_pem: String,
        /// The private key (PEM).
        key_pem: String,
    },
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Token(_) => "Credential::Token(…)",
            Self::ClientCertificate { .. } => "Credential::ClientCertificate(…)",
        })
    }
}

/// What a hardened kubeconfig gives: where the cluster is and how to sign in. Nothing else of the
/// file survives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    /// The context that was read.
    pub context: String,
    /// The API server's address (`https://host[:port][/path]`, no trailing `/`).
    pub server: String,
    /// The API server's host, as the address names it.
    pub host: String,
    /// The API server's port (443 when the address names none).
    pub port: u16,
    /// The cluster's CA (PEM); `None` when its certificate is signed by a public CA.
    pub ca_pem: Option<String>,
    /// The name to check the certificate against, when it is not the host.
    pub tls_server_name: Option<String>,
    /// The credential.
    pub credential: Credential,
    /// The context's default namespace.
    pub namespace: Option<String>,
}

/// Reads `text` as a kubeconfig and extracts the access of `context` (the file's only context
/// when `None`).
///
/// # Errors
/// The first [`Refusal`] found: the checks run in the order a person would fix them (the file,
/// the context, the cluster, the user).
pub fn parse_hardened(text: &str, context: Option<&str>) -> Result<Access, Refusal> {
    let one_document = Refusal::NotAKubeconfig("it must hold exactly one document");
    let doc = ever_one_yaml::load(text)
        .map_err(|refused| match refused {
            Refused::Syntax(why) => Refusal::NotYaml(why),
            Refused::TooLarge => Refusal::TooLarge,
            Refused::Anchors => Refusal::Aliases,
            Refused::Documents => one_document.clone(),
            other => Refusal::PastLimit(other),
        })?
        .ok_or(one_document)?;
    if doc.as_hash().is_none() {
        return Err(Refusal::NotAKubeconfig("its top level is not a mapping"));
    }
    if doc["kind"].as_str().is_some_and(|kind| kind != "Config") {
        return Err(Refusal::NotAKubeconfig("its `kind` is not `Config`"));
    }
    let contexts = named(&doc, "contexts")?;
    if contexts.is_empty() {
        return Err(Refusal::NotAKubeconfig("it defines no context"));
    }
    let chosen = match context {
        Some(name) => name.to_owned(),
        None if contexts.len() == 1 => contexts[0].0.clone(),
        None => {
            return Err(Refusal::SeveralContexts {
                names: contexts.iter().map(|(name, _)| name.clone()).collect(),
            });
        }
    };
    let entry = contexts
        .iter()
        .find(|(name, _)| *name == chosen)
        .map(|(_, entry)| &entry["context"])
        .ok_or_else(|| Refusal::UnknownContext(chosen.clone()))?;
    let cluster_name = text_of(&entry["cluster"]).unwrap_or_default();
    let user_name = text_of(&entry["user"]).unwrap_or_default();
    let dangling = |what: &'static str, name: &str| Refusal::Dangling {
        context: chosen.clone(),
        what,
        name: name.to_owned(),
    };
    let clusters = named(&doc, "clusters")?;
    let cluster = clusters
        .iter()
        .find(|(name, _)| *name == cluster_name)
        .map(|(_, entry)| &entry["cluster"])
        .ok_or_else(|| dangling("cluster", &cluster_name))?;
    let users = named(&doc, "users")?;
    let user = users
        .iter()
        .find(|(name, _)| *name == user_name)
        .map(|(_, entry)| &entry["user"])
        .ok_or_else(|| dangling("user", &user_name))?;

    let (server, host, port) = read_server(cluster)?;
    if present(&cluster["proxy-url"]) {
        return Err(Refusal::ProxyUrl);
    }
    if cluster["insecure-skip-tls-verify"].as_bool() == Some(true)
        || text_of(&cluster["insecure-skip-tls-verify"]).is_some_and(|v| v == "true")
    {
        return Err(Refusal::InsecureSkipTlsVerify);
    }
    if present(&cluster["certificate-authority"]) {
        return Err(Refusal::FileReference {
            field: "certificate-authority",
            embed: "certificate-authority-data",
        });
    }
    let ca_pem = embedded_pem(cluster, "certificate-authority-data")?;

    let credential = read_credential(user, &user_name)?;
    Ok(Access {
        context: chosen,
        server,
        host,
        port,
        ca_pem,
        tls_server_name: read_tls_server_name(cluster)?,
        credential,
        namespace: text_of(&entry["namespace"]),
    })
}

/// The `{name, …}` entries of a top-level list.
fn named<'a>(doc: &'a Yaml, key: &'static str) -> Result<Vec<(String, &'a Yaml)>, Refusal> {
    let Some(list) = doc[key].as_vec() else {
        return if present(&doc[key]) {
            Err(Refusal::NotAKubeconfig("a top-level list is not a list"))
        } else {
            Ok(Vec::new())
        };
    };
    Ok(list
        .iter()
        .filter_map(|entry| text_of(&entry["name"]).map(|name| (name, entry)))
        .collect())
}

fn present(value: &Yaml) -> bool {
    !matches!(value, Yaml::BadValue | Yaml::Null)
}

/// A scalar as text (a token may be all digits, which YAML reads as a number).
fn text_of(value: &Yaml) -> Option<String> {
    match value {
        Yaml::String(s) => Some(s.clone()),
        Yaml::Integer(i) => Some(i.to_string()),
        Yaml::Real(r) => Some(r.clone()),
        Yaml::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
    .filter(|s| !s.is_empty())
}

/// The cluster's address, normalised, with its host and port.
fn read_server(cluster: &Yaml) -> Result<(String, String, u16), Refusal> {
    let raw = text_of(&cluster["server"]).unwrap_or_default();
    let Some(rest) = raw.strip_prefix("https://") else {
        return Err(Refusal::NotHttps(raw));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    // No credentials in the address, and a host that is a name or an address literal.
    if authority.is_empty() || authority.contains('@') {
        return Err(Refusal::NoHost(raw));
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let Some((host, after)) = v6.split_once(']') else {
            return Err(Refusal::NoHost(raw));
        };
        (host.to_owned(), after.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host.to_owned(), Some(port)),
            None => (authority.to_owned(), None),
        }
    };
    let port = match port {
        None => 443,
        Some(port) => port.parse().map_err(|_| Refusal::NoHost(raw.clone()))?,
    };
    let host_ok = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
    if !host_ok {
        return Err(Refusal::NoHost(raw));
    }
    Ok((raw.trim_end_matches('/').to_owned(), host, port))
}

/// Whether `name` is a clean DNS name: a URL with it as its host has exactly that host, as a name,
/// but for case (a URL's host is in lowercase). An address literal, a port, a path, `?`, `#`, `@`
/// or anything else a URL parser would change is not.
#[must_use]
pub fn is_dns_name(name: &str) -> bool {
    reqwest::Url::parse(&format!("https://{name}/"))
        .is_ok_and(|url| url.domain() == Some(name.to_ascii_lowercase().as_str()))
}

/// The cluster's `tls-server-name`, when it names one: only a clean DNS name ([`is_dns_name`]),
/// kept in lowercase, as the request's URL will spell it.
fn read_tls_server_name(cluster: &Yaml) -> Result<Option<String>, Refusal> {
    match text_of(&cluster["tls-server-name"]) {
        Some(name) if !is_dns_name(&name) => Err(Refusal::TlsServerName(name)),
        name => Ok(name.map(|name| name.to_ascii_lowercase())),
    }
}

/// The user's one static credential.
fn read_credential(user: &Yaml, name: &str) -> Result<Credential, Refusal> {
    if present(&user["exec"]) {
        return Err(Refusal::ExecCredential(name.to_owned()));
    }
    if present(&user["auth-provider"]) {
        return Err(Refusal::AuthProvider(name.to_owned()));
    }
    for (field, embed) in [
        ("tokenFile", "token"),
        ("client-certificate", "client-certificate-data"),
        ("client-key", "client-key-data"),
    ] {
        if present(&user[field]) {
            return Err(Refusal::FileReference { field, embed });
        }
    }
    if present(&user["username"]) || present(&user["password"]) {
        return Err(Refusal::BasicAuth(name.to_owned()));
    }
    let certificate = embedded_pem(user, "client-certificate-data")?;
    let key = embedded_pem(user, "client-key-data")?;
    match (text_of(&user["token"]), certificate, key) {
        (Some(token), _, _) => Ok(Credential::Token(token.trim().to_owned())),
        (None, Some(certificate_pem), Some(key_pem)) => Ok(Credential::ClientCertificate {
            certificate_pem,
            key_pem,
        }),
        (None, None, None) => Err(Refusal::NoCredential(name.to_owned())),
        (None, _, _) => Err(Refusal::HalfClientCertificate(name.to_owned())),
    }
}

/// A `*-data` field: base64 of PEM. `None` when the field is absent.
fn embedded_pem(entry: &Yaml, field: &'static str) -> Result<Option<String>, Refusal> {
    let Some(encoded) = text_of(&entry[field]) else {
        return Ok(None);
    };
    let compact: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = STANDARD
        .decode(compact)
        .map_err(|_| Refusal::NotPem(field))?;
    let pem = String::from_utf8(bytes).map_err(|_| Refusal::NotPem(field))?;
    if !pem.contains("-----BEGIN ") {
        return Err(Refusal::NotPem(field));
    }
    Ok(Some(pem))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::{Access, BYTES_MAX, Credential, Refusal, parse_hardened};

    const PEM: &str = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
    const KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----\n";

    fn b64(text: &str) -> String {
        STANDARD.encode(text)
    }

    /// A kubeconfig with one context; `cluster` and `user` are the YAML of those two blocks.
    fn config(cluster: &str, user: &str) -> String {
        format!(
            "apiVersion: v1\nkind: Config\ncurrent-context: main\n\
             contexts:\n- name: main\n  context:\n    cluster: c\n    user: u\n    namespace: shop\n\
             clusters:\n- name: c\n  cluster:\n{cluster}\
             users:\n- name: u\n  user:\n{user}"
        )
    }

    fn clean_cluster() -> String {
        format!(
            "    server: https://k.example.com:6443\n    certificate-authority-data: {}\n",
            b64(PEM)
        )
    }

    fn clean() -> String {
        config(&clean_cluster(), "    token: sa-token-123\n")
    }

    fn refusal(text: &str) -> Refusal {
        parse_hardened(text, None).unwrap_err()
    }

    /// A-H07-5, the control: a clean kubeconfig is accepted, and only what is needed survives.
    #[test]
    fn a_clean_kubeconfig_is_accepted() {
        let access = parse_hardened(&clean(), None).unwrap();
        assert_eq!(
            access,
            Access {
                context: "main".into(),
                server: "https://k.example.com:6443".into(),
                host: "k.example.com".into(),
                port: 6443,
                ca_pem: Some(PEM.into()),
                tls_server_name: None,
                credential: Credential::Token("sa-token-123".into()),
                namespace: Some("shop".into()),
            }
        );
        assert!(
            !format!("{access:?}").contains("sa-token-123"),
            "the credential is never printed"
        );
    }

    #[test]
    fn a_client_certificate_with_its_key_is_accepted() {
        let user = format!(
            "    client-certificate-data: {}\n    client-key-data: {}\n",
            b64(PEM),
            b64(KEY)
        );
        let access = parse_hardened(&config(&clean_cluster(), &user), None).unwrap();
        assert_eq!(
            access.credential,
            Credential::ClientCertificate {
                certificate_pem: PEM.into(),
                key_pem: KEY.into()
            }
        );
        // Half of the pair is refused.
        let half = format!("    client-certificate-data: {}\n", b64(PEM));
        assert_eq!(
            refusal(&config(&clean_cluster(), &half)),
            Refusal::HalfClientCertificate("u".into())
        );
    }

    /// A-H07-5: each shape of decision 6, refused with its own reason.
    #[test]
    fn each_dangerous_shape_is_refused_with_its_reason() {
        let cluster = clean_cluster();
        let exec =
            "    exec:\n      apiVersion: client.authentication.k8s.io/v1\n      command: aws\n";
        assert_eq!(
            refusal(&config(&cluster, exec)),
            Refusal::ExecCredential("u".into())
        );
        // An exec user is refused even when it also carries a token.
        let both = format!("    token: t\n{exec}");
        assert_eq!(
            refusal(&config(&cluster, &both)),
            Refusal::ExecCredential("u".into())
        );
        let provider = "    auth-provider:\n      name: oidc\n";
        assert_eq!(
            refusal(&config(&cluster, provider)),
            Refusal::AuthProvider("u".into())
        );
        for (yaml, field) in [
            ("    tokenFile: /var/run/token\n", "tokenFile"),
            (
                "    client-certificate: /home/me/c.crt\n",
                "client-certificate",
            ),
            ("    client-key: /home/me/c.key\n", "client-key"),
        ] {
            assert!(
                matches!(refusal(&config(&cluster, yaml)), Refusal::FileReference { field: f, .. } if f == field),
                "{field}"
            );
        }
        let token = "    token: t\n";
        let ca_file = "    server: https://k.example.com\n    certificate-authority: /etc/ca.crt\n";
        assert!(matches!(
            refusal(&config(ca_file, token)),
            Refusal::FileReference {
                field: "certificate-authority",
                ..
            }
        ));
        let proxy = format!("{cluster}    proxy-url: http://proxy.internal:3128\n");
        assert_eq!(refusal(&config(&proxy, token)), Refusal::ProxyUrl);
        let insecure = "    server: https://k.example.com\n    insecure-skip-tls-verify: true\n";
        assert_eq!(
            refusal(&config(insecure, token)),
            Refusal::InsecureSkipTlsVerify
        );
        let http = "    server: http://k.example.com:8080\n";
        assert_eq!(
            refusal(&config(http, token)),
            Refusal::NotHttps("http://k.example.com:8080".into())
        );
        let basic = "    username: admin\n    password: hunter2\n";
        assert_eq!(
            refusal(&config(&cluster, basic)),
            Refusal::BasicAuth("u".into())
        );
        assert_eq!(
            refusal(&config(&cluster, "    {}\n")),
            Refusal::NoCredential("u".into())
        );
    }

    #[test]
    fn every_refusal_says_what_to_do_in_words() {
        let message = Refusal::ExecCredential("u".into()).to_string();
        assert!(message.contains("exec") && message.contains("service-account token"));
        let message = Refusal::InsecureSkipTlsVerify.to_string();
        assert!(message.contains("certificate-authority-data"));
        let message = Refusal::SeveralContexts {
            names: vec!["a".into(), "b".into()],
        }
        .to_string();
        assert_eq!(message, "the kubeconfig has 2 contexts (a, b); choose one");
    }

    #[test]
    fn several_contexts_need_a_choice() {
        let two = format!(
            "{}contexts:\n- name: main\n  context: {{cluster: c, user: u}}\n- name: other\n  context: {{cluster: c, user: u}}\n",
            clean().replace("contexts:\n- name: main\n  context:\n    cluster: c\n    user: u\n    namespace: shop\n", "")
        );
        assert_eq!(
            refusal(&two),
            Refusal::SeveralContexts {
                names: vec!["main".into(), "other".into()]
            },
            "the current-context is not a choice the person made here"
        );
        assert_eq!(
            parse_hardened(&two, Some("other")).unwrap().context,
            "other"
        );
        assert_eq!(
            parse_hardened(&two, Some("nope")).unwrap_err(),
            Refusal::UnknownContext("nope".into())
        );
    }

    #[test]
    fn a_context_must_name_entries_that_exist() {
        let text = clean().replace("cluster: c\n", "cluster: elsewhere\n");
        assert_eq!(
            refusal(&text),
            Refusal::Dangling {
                context: "main".into(),
                what: "cluster",
                name: "elsewhere".into()
            }
        );
    }

    /// The certificate's name becomes the request's host, pinned to the checked address only as a
    /// name, so only a clean DNS name is accepted. Refused: address literals (they would be dialled
    /// as they are), and text with `/`, `?`, `#` or `@` or a port (each parses to another host, or
    /// to none, which the pin does not cover). Controls: a clean name is kept, one in capitals is
    /// kept in lowercase, and an empty one is none.
    #[test]
    fn a_tls_server_name_must_be_a_clean_dns_name() {
        let at = |name: &str| {
            parse_hardened(
                &config(
                    &format!("{}    tls-server-name: \"{name}\"\n", clean_cluster()),
                    "    token: t\n",
                ),
                None,
            )
        };
        for bad in [
            "10.0.0.5",
            "169.254.169.254",
            "::1",
            "[fd00:ec2::254]",
            "evil.example/",
            "evil.example/x",
            "evil.example?x",
            "evil.example#x",
            "x@10.0.0.5",
            "api.internal:443",
        ] {
            assert_eq!(
                at(bad),
                Err(Refusal::TlsServerName(bad.to_owned())),
                "{bad:?}"
            );
        }
        for good in ["api.internal", "API.Internal"] {
            assert_eq!(
                at(good).unwrap().tls_server_name.as_deref(),
                Some("api.internal"),
                "{good:?}"
            );
        }
        // An empty one is no name at all: the server's own host is used, pinned.
        assert_eq!(at("").unwrap().tls_server_name, None);
        assert!(
            Refusal::TlsServerName("10.0.0.5".into())
                .to_string()
                .contains("DNS name")
        );
    }

    #[test]
    fn server_addresses_are_read_strictly() {
        let token = "    token: t\n";
        let at =
            |server: &str| parse_hardened(&config(&format!("    server: {server}\n"), token), None);
        let plain = at("https://k.example.com/").unwrap();
        assert_eq!(
            (plain.server.as_str(), plain.host.as_str(), plain.port),
            ("https://k.example.com", "k.example.com", 443)
        );
        assert_eq!(
            plain.ca_pem, None,
            "a publicly signed API server needs no CA"
        );
        let v6 = at("\"https://[2001:db8::1]:6443\"").unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("2001:db8::1", 6443));
        for bad in [
            "https://",
            "https://user:pass@k.example.com",
            "https://k.example.com:port",
            "\"https://k example.com\"",
        ] {
            assert!(matches!(at(bad), Err(Refusal::NoHost(_))), "{bad}");
        }
    }

    #[test]
    fn what_is_not_a_kubeconfig_is_refused_before_anything_is_read() {
        assert!(matches!(refusal(": : :\n- x"), Refusal::NotYaml(_)));
        assert!(matches!(refusal("- a\n- b\n"), Refusal::NotAKubeconfig(_)));
        assert!(matches!(
            refusal("kind: Deployment\ncontexts: []\n"),
            Refusal::NotAKubeconfig(_)
        ));
        assert!(matches!(
            refusal("kind: Config\n"),
            Refusal::NotAKubeconfig(_)
        ));
        assert_eq!(refusal(&"a".repeat(BYTES_MAX + 1)), Refusal::TooLarge);
        // An alias is refused unexpanded.
        let bomb = "a: &a [x, x]\nb: &b [*a, *a]\nc: [*b, *b]\n";
        assert_eq!(refusal(bomb), Refusal::Aliases);
        let bad_ca = "    server: https://k.example.com\n    certificate-authority-data: '!!!'\n";
        assert_eq!(
            refusal(&config(bad_ca, "    token: t\n")),
            Refusal::NotPem("certificate-authority-data")
        );
    }

    /// A kubeconfig nested 24,000 levels deep (48 KB and 24,001 nodes, under the byte and node
    /// limits) is refused by the pass before it is loaded, on a 2 MiB stack (a tokio worker's,
    /// where a cluster is attached): it is never read by a loader that recurses once per level and
    /// overflows the stack, which aborts the server. A file nested 100 levels still reads.
    #[test]
    fn a_deeply_nested_kubeconfig_is_refused_without_recursing() {
        let on_a_small_stack = |text: String| {
            std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || parse_hardened(&text, None).map(|access| access.context))
                .unwrap()
                .join()
                .unwrap()
        };
        let got = on_a_small_stack(format!("{}x", "- ".repeat(24_000)));
        assert!(
            matches!(&got, Err(refusal) if refusal.to_string().contains("deeper than 128")),
            "{got:?}"
        );
        let within = format!("{}x-deep:\n  {}x\n", clean(), "- ".repeat(100));
        assert_eq!(on_a_small_stack(within), Ok("main".to_owned()));
    }

    /// A kubeconfig nested past 128 levels, too few to overflow a stack, is refused too, with the
    /// limit's own words: a real one nests a few levels. 300 flow levels stop the YAML scanner
    /// before the pass sees level 129, and read the same, not "not YAML".
    #[test]
    fn a_kubeconfig_nested_past_the_limit_is_refused() {
        for levels in [200, 300] {
            let deep = format!(
                "{}x-deep: {}x{}\n",
                clean(),
                "[".repeat(levels),
                "]".repeat(levels)
            );
            let got = parse_hardened(&deep, None).map(|access| access.context);
            assert_eq!(
                got.map_err(|refusal| refusal.to_string()),
                Err(
                    "the kubeconfig nests deeper than 128 levels, the most Ever One reads in a \
                     YAML file: nest its values less deeply"
                        .to_owned()
                ),
                "{levels} levels"
            );
        }
    }

    /// An anchor alone is refused as an alias is: nothing is built for a node the file names, so
    /// the refusal's words, "anchors or aliases", are true.
    #[test]
    fn an_anchor_alone_is_refused() {
        let anchored = clean().replace("clusters:\n", "clusters: &clusters\n");
        assert_ne!(anchored, clean());
        let got = parse_hardened(&anchored, None).map(|access| access.context);
        assert_eq!(got, Err(Refusal::Aliases));
        assert_eq!(
            Refusal::Aliases.to_string(),
            "the kubeconfig uses YAML anchors (`&name`) or aliases (`*name`), which Ever One \
             does not read: write each value out in full"
        );
    }

    /// A key written twice is named in plain words, never in Rust's debug form.
    #[test]
    fn a_key_written_twice_is_named() {
        let twice = config(
            &format!("{}    server: https://other.example.com\n", clean_cluster()),
            "    token: t\n",
        );
        let got = parse_hardened(&twice, None).map(|access| access.context);
        assert_eq!(
            got.map_err(|refusal| refusal.to_string()),
            Err("the kubeconfig names `server` twice in one mapping: keep one of them".to_owned())
        );
    }

    #[test]
    fn a_numeric_token_is_still_a_token() {
        let access = parse_hardened(&config(&clean_cluster(), "    token: 12345\n"), None).unwrap();
        assert_eq!(access.credential, Credential::Token("12345".into()));
    }
}
