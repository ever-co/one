# Image registries

Where a workspace's images go. This page describes what the build contains today: a workspace's
list of registries, their credentials, the connection test, external registries, image signatures,
retention, mirroring, the built-in registry and its token server, and the permissions. Spec 032
still adds the rest of its registry work.

## A workspace's registries

A registry is a host that stores container images (`ghcr.io`, `registry.example.com:5000`). A
workspace can have any number of them. Each one has:

| Field | What it is |
|---|---|
| `name` | Unique in the workspace, whatever the case. |
| `provider` | The kind of registry support that talks to it. `registry.list` names the kinds this installation has. |
| `flavour` | Which registry it is: `generic`, `dockerhub`, `ghcr`, `gitlab`, `quay`, `harbor`, `ecr`, `gar`, `acr`. Adding a registry checks that its provider serves the flavour. |
| `endpoint` | The host, with an optional port. A scheme and a trailing slash are dropped; `index.docker.io` becomes `docker.io`. |
| `namespace` | An optional repository prefix images go under (`acme`). |
| `credential` | A user name and a password, token or secret key. |
| `ca_bundle` | Optional PEM certificates to trust for this registry. |
| `default_push` | Builds push here unless a resource says otherwise. A workspace has at most one: setting it on one registry clears it on the others. |
| `allow_delete` | Retention may delete images One pushed here. Off by default. |

The secret half of a credential is sealed with the installation's key ring when it is saved and is
never shown again, on any surface: a registry shows only `username` and `has_credential`.
`ever-one reseal` re-seals it with the newest key like every other sealed value.

When the installation has a registry of its own (see "The built-in registry"), it is listed in
every workspace with `builtin: true`. A workspace can use it but cannot change or remove it.

## In the console

Team settings → **Image registries** (`/settings/image-registries`, `registry:read`) lists the
workspace's registries, the default push registry first, with each one's kind, repository prefix
and whose credential it holds (never the credential). With `registry:manage`, **Add registry** takes
the name, kind, host, optional repository prefix, username and password or token (sent once, never
shown again) and the two switches; **Test** runs `registry.test` and says what failed; **Remove**
deletes a workspace registry (One's own cannot be tested or removed there). **Tags** reads one page
of a repository's tags (the first 100).

## Actions and routes

Each action is a route under `/v1/registry`, an assistant tool and an MCP tool.

| Action | Route | Permission |
|---|---|---|
| `registry.list` | `GET /registries` | `registry:read` |
| `registry.get` | `GET /registries/{registry}` | `registry:read` |
| `registry.create` | `POST /registries` | `registry:manage` |
| `registry.update` | `PATCH /registries/{registry}` | `registry:manage` |
| `registry.delete` | `DELETE /registries/{registry}` | `registry:manage` |
| `registry.test` | `POST /registries/{registry}/test` | `registry:manage` |
| `registry.tags` | `GET /registries/{registry}/tags?repository=&after=&limit=` | `registry:read` |
| `registry.keys` | `GET /keys/{workspace}` | `registry:read` |

`registry.update` changes only the fields it is given; `null` clears an optional one, and
`"credential": null` removes the credential. `registry.delete` removes the registry from the
workspace; images already in it stay there.

`registry.tags` lists a repository's tags in lexical order with a pull grant valid for one minute:
`limit` tags (100 by default, at most 1000) after the tag `after`. Pass the page's `next` as `after`
for the next page. A registry that cannot list tags answers that it does not.

From a terminal (`ONE_URL`, `ONE_API_KEY`):
- `ever-one registry add --name … --flavour … --endpoint … [--username … --password-stdin]`: the
  password comes from the standard input, never an argument.
- `ever-one registry list [--json]`.
- `ever-one registry login`: the local Docker's `docker login` to the built-in registry, with the
  API key on its standard input.
- `ever-one registry tags <registry> <repository> [--after …] [--limit …]`.

`registry.test` opens the credential, asks the registry for a grant valid for one minute and lists a
probe repository under the namespace. Nothing is written. It answers `ok: true` with what the
registry supports, or `ok: false` with a `reason`: `provider` (no support for that kind),
`credential_refused`, `unreachable` or `failed`, and the registry's own message.

## External registries

The `oci` provider (`registry-oci`) talks to a workspace's own registry over the OCI distribution
API, with the registry's own credential.

- **Flavours and their credentials:**
  - `generic`, `dockerhub`, `ghcr`, `gitlab`, `quay`, `harbor`: a user name and a password or
    access token (a robot account, a deploy token, a personal access token).
  - `ecr`: an AWS access key, its id as the user name and its secret as the password. The
    endpoint is `<account>.dkr.ecr.<region>.amazonaws.com` (or `.amazonaws.com.cn`).
  - `gar`: a Google service account's key file as the password, with the user name `_json_key`
    (or `_json_key_base64` and the file in base64).
  - `acr`: a service principal's application id and secret (or a registry token's name and
    password).
- **Grants:** for the first six flavours, the credential itself, opened just in time for the
  scopes asked. A registry without a credential gets anonymous grants: public images only. The
  cloud flavours need their credential, and each grant is minted from it, never the credential
  itself:
  - `ecr`: `GetAuthorizationToken` in the registry's region, signed with the access key. The
    grant is the user `AWS` and a registry password.
  - `gar`: an access token from Google for the service account (a signed assertion sent only to
    `oauth2.googleapis.com`; the key file's `token_uri` is ignored). The grant is the user
    `oauth2accesstoken` and the token.
  - `acr`: a token from the registry's own token service (`https://<registry>/oauth2/token`) for
    exactly the grant's repositories.

  A minted grant ends when its credential does, if that is sooner than asked. One never uses a
  grant beyond its scopes, so a builder given a push grant for one repository cannot push
  elsewhere through One even where the registry would accept the password. What the cloud
  mints is still as wide as its credential:
  - **ECR:** a registry password is good for every repository of the account for 12 hours.
  - **Google:** an access token carries the service account's whole access for an hour.

  So give these credentials registry permissions only: an IAM user or role with only the ECR
  actions it needs, and a service account with only Artifact Registry roles.
- **What each flavour can do:** every flavour lists tags. Deleting works where the registry's API
  allows it (not on `dockerhub`, `ghcr` or `ecr`, which delete through their own APIs), and only
  when the row's `allow_delete` is on. Signatures always go under the fallback tag: no flavour is
  relied on for the referrers API.
- **Where One reaches it:** `https://<endpoint>`. Docker Hub (`docker.io`) is reached at
  `registry-1.docker.io`. Only a registry on the installation's own machine (`localhost`,
  `127.0.0.1`, `[::1]`) is reached over plain HTTP. The row's `ca_bundle` is trusted besides the
  usual authorities.
- **Public addresses only:** the registry, its token service and the places it redirects a blob to
  must resolve to public addresses. Each redirect hop is checked, and the credential is not sent
  along once a redirect leaves the registry. The operator of an on-premises installation whose
  registries are on its own network sets `{"registry-oci":{"allow_private":true}}`; One then logs a
  warning at boot.

## The token server

`GET /v1/registry/token` answers the built-in registry's sign-in, the distribution token protocol
that `docker login`, `docker pull` and `docker push` speak. It is a route, not an action.

- **Who signs in:** a personal API key, sent as the password of a `Basic` credential (the user name
  is ignored) or as a `Bearer` credential. The key is checked as on any other route: a paused key,
  a key used from outside its networks and a key over its rate limit are refused the same way. A
  browser session does not count, and `Basic` is accepted on this route only. Without a key the
  answer is 401 with `WWW-Authenticate: Basic`.
- **What it asks:** `service` (required) names the registry and becomes the token's audience.
  `scope` asks for repositories, `repository:<name>:<actions>`, repeated or space-separated, at
  most 16. `*` asks for every action.
- **What it grants:** only repositories of the key's workspace, one level under its prefix
  (`[<namespace>/]<workspace id>/<resource>`, the names builds push to). An owner or admin
  (`registry:push`) gets pull and push; a member (`registry:read`) gets pull. Delete is
  never granted. Anything else asked is left out of the token rather than refused, as the protocol
  expects.
- **The token:** RS256, signed with the installation's token key, its id (`kid`, the RFC 7638
  thumbprint of the public key) in the header;
  claims `iss` (`ever-one`), `sub` (the account), `aud`, `iat`, `nbf`, `exp`, `jti` and `access`.
  It is valid 5 minutes; `iat` and `nbf` are set 30 seconds back for clock skew. The answer is
  `{token, access_token, expires_in, issued_at}`.
- **The key:** the `registry` plugin's `token_key` setting, else `ONE_REGISTRY_TOKEN_KEY`: an RSA
  private key as PEM (PKCS#1 or PKCS#8; `\n` escapes are read as line breaks). A key that cannot be
  read stops the server at boot. Without one the route answers 503.

## The built-in registry

The installation's own registry is zot, a CNCF registry (Apache-2.0) with OCI 1.1 referrers,
deduplication, garbage collection and S3 storage. One configures it, and the token server above is
its sign-in.

- **Its row:** when the installation names its registry's host (the `registry` plugin's
  `builtin_host`, else `ONE_REGISTRY_HOST`), every boot keeps the row `reg_builtin`: no workspace,
  provider and flavour `builtin`, that host as its endpoint. Every workspace sees it; none can change
  it. Builds push there when the workspace has no default push registry of its own.
- **How One reaches it:** the `registry-zot` plugin's `url` (`http://zot:5000` inside the
  installation), else `https://<its host>`. Its HTTP client reaches only that host. Copies from
  other registries into it (mirroring) use a client that reaches only public addresses, and follow
  a blob's redirects (at most three) with every hop checked the same way.
- **Grants** for builders, agents and copies are tokens signed with the token key, as people's
  are, minted inside One: exactly the repositories and actions asked, the registry's host as their
  audience, living as long as asked up to an hour (a build pushes with its grant when it ends;
  people's tokens from the token server stay at 5 minutes). Without a token key the built-in
  registry gives no grants.
- **zot's configuration** comes from `registry-zot`'s `zot_config` and `certificate`:
  - `config.json`: storage on the filesystem or in an S3 bucket (its credentials from zot's
    environment, `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`, never from the file);
    deduplication; garbage collection of what nothing references after an hour;
    `http.auth.bearer` naming the token server's URL as `realm`, the registry's host as
    `service` and the certificate's path as `cert`.
  - The certificate: self-signed by the token key, so its public key is the key's. zot checks
    every token against it.

  The installation's deployment writes both files; the compose bundle for self-hosted
  installations comes with spec 056 (H35).
- **What it can do:** delete, referrers, token authentication and tag listing. It sends no
  webhooks.

## Signatures

Every image a build pushes is signed before the build is recorded. Each workspace has one current
ECDSA P-256 signing key, made the first time one of its builds is signed; its private half is
sealed with the installation's key ring (`ever-one reseal` covers it) and never leaves the control
plane.

- **Format:** the signature is cosign-compatible ("simple signing"): a small JSON payload naming
  the image's digest, signed (SHA-256, ASN.1 DER, base64), stored as an OCI artifact
  (`application/vnd.dev.cosign.artifact.sig.v1+json`) whose layer is the payload and whose
  `dev.cosignproject.cosign/signature` annotation is the signature.
- **Where:** as a referrer of the image where the registry has the referrers API, otherwise under
  the tag `sha256-<hex>.sig` beside it (signatures already under that tag are kept).
- **Read back:** after pushing it, the build reads the signature back from the registry and
  verifies it with the workspace's key; only then is the build recorded, with `signature_ref` (the
  signature artifact, `<host>/<repository>@sha256:…`). The digest is also recorded as one One
  pushed. An image already signed by the current key is not signed again, and a build that reuses
  another keeps its signature.
- **Published keys:** `registry.keys` answers the workspace's public keys as PEM, retired ones
  included (`kid`, `algorithm: ecdsa-p256-sha256`, `public_key_pem`, `created_at`, `retired_at`).
  The PEM is what `cosign verify --key` takes. It is empty until the workspace's first signed
  build, and another workspace's keys are not found.
- **Verification:** an image (pinned by digest) is signed when a signature beside it names its
  digest and verifies with one of the workspace's keys. A policy that requires signatures refuses
  anything else by name, with the three ways to pass: build it with One, add its signer to the
  trusted signers, or install it from the catalogue. Deployments ask this through the image
  verifier.

## Retention

Every image One pushes is recorded with its registry, repository, digest, build and signature. The
daily job `registry.gc` deletes, workspace by workspace, the images that nothing keeps any more.
Kept are:

- every image a release names that the release store keeps (the last 50 releases of each resource
  and every release a resource runs);
- the 10 newest images of each repository (the last builds of its resource);
- anything pushed in the last 7 days.

The rest is deleted from the built-in registry, and from a workspace's own registry only where
`allow_delete` is on; only in repositories One created, never in one someone else made. An image's
signature is deleted with it. A deleted image is marked, so a later build of the same inputs builds
again instead of reusing it. Without the release store (an installation without the `resources`
plugin), nothing is deleted.

## Mirroring

An image a resource runs from another registry can be mirrored: copied, by digest, into the
resource's repository in the registry its builds push to, tagged `mirror-<12 hex digits of the
digest>` and recorded like an image One pushed, so retention keeps it while a release names it and
upstream deletions and rate limits stop mattering. The source is read with the workspace's
credential for its host when it has a registry there, else anonymously. A source not pinned by
digest is refused. Mirroring is offered to the rest of the platform (the release store) through
the registry's push-target slot; an image source has no `mirror` setting yet, so nothing asks for
it on its own.

## Permissions

| Permission | Who has it by default | What it allows |
|---|---|---|
| `registry:read` | viewers and up | list and show registries; pull from the built-in registry with a personal API key |
| `registry:push` | admins and owners | push to the built-in registry with a personal API key (the token server grants push) |
| `registry:manage` | admins and owners | add, change, test and remove registries |

## Events

Changes go to the realtime topic `registry:<workspace>`, written in the same transaction as the
change, with an audit row: `registry.created`, `registry.updated` (also for the registry that loses
`default_push` to another), `registry.deleted`. An event carries the id, name, provider, flavour,
endpoint and `default_push`, never a credential.

## Providers

A provider plugin teaches One to talk to one kind of registry, behind the image-registry contract
(push and pull grants scoped to repositories and limited to one hour, resolving a tag to a digest,
listing tags, copying an image between registries by digest, and optionally deleting, listing
referrers, and storing artifacts such as signatures and reading them back). This build ships three
providers:

- `builtin` (`registry-zot`): the built-in registry, described above.
- `oci` (`registry-oci`): a workspace's own registries, described above.
- `fake`, an in-memory registry for tests, which registers only with
  `{"registry-fake":{"enabled":true}}` or `ONE_REGISTRY_FAKE=1`.
