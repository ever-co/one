//! The loop around the core (spec 088), over a real store and with real keys: a document of the control
//! plane is taken, a person reaches an app with a token that the gateway's key set proves, and a copy that
//! starts again signs with the same key. When the store is away, nothing opens. Each test runs on SQLite and on
//! PostgreSQL, as `tests/store.rs` does.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "this is a test; the notice of a skip has to reach whoever runs it"
)]

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ever_one_app_gateway_core::{
    Answered, Bytes, Decision, Entry, Event, FieldValue, Forward, Hash, Head, Millis, Offer, Part,
    Peer, Person, Pin, Profile, Reach, Reply, Session, SessionKind, Settings, StoreOp,
};
use ever_one_app_gateway_server::shell::{Nothing, Outside, Shell};
use ever_one_app_gateway_server::store::Store;
use ever_one_app_gateway_server::vault::Vault;
use ever_one_crypto::es256::{Es256PublicKey, Es256Signer};
use serde_json::{Map, Value, json};

#[macro_use]
mod common;

use common::Db;

const NOW: Millis = 1_797_667_200_000;
const DAY: Millis = 86_400_000;
const HOME: &str = "apps.example.com";
const NOTES: &str = "notes.example.com";
const WIKI: &str = "wiki.example.com";

/// The control plane: its key signs the documents.
struct ControlPlane(Es256Signer);

impl ControlPlane {
    fn new() -> Self {
        Self(Es256Signer::generate().expect("a key").1)
    }

    fn pin(&self) -> Pin {
        let jwk = self.0.public().jwk("");
        let mut key = Map::new();
        for name in ["kty", "crv", "x", "y"] {
            key.insert(name.to_owned(), jwk[name].clone());
        }
        Pin {
            key,
            owner: "cp_one".to_owned(),
        }
    }

    /// The document in two parts, and its head with the signature of this key.
    fn offer(&self, document: &Value) -> (Offer, Offered) {
        let bytes = serde_json::to_vec(document).expect("JSON");
        let (first, second) = bytes.split_at(bytes.len() / 2);
        let parts = [first, second].map(part_of);
        let head = json!({
            "gateway": document["gateway"],
            "kind": "policy",
            "parts": [parts[0].digest, parts[1].digest],
            "protocol": document["protocol"],
            "size": bytes.len(),
            "version": document["version"],
        });
        let head = serde_json::to_vec(&head).expect("JSON");
        let signature = self.0.sign(&head).expect("a signature").to_vec();
        let offer = Offer {
            head: Bytes(head),
            signature: Bytes(signature),
            next_signature: None,
        };
        (offer, Offered(parts.to_vec()))
    }
}

/// The parts of a document that the caller has.
struct Offered(Vec<Part>);

impl Outside for Offered {
    fn body(&mut self, _limit: usize) -> impl Future<Output = Option<Vec<u8>>> + Send {
        std::future::ready(Some(Vec::new()))
    }

    fn parts(&mut self, digests: &[String]) -> impl Future<Output = Vec<Part>> + Send {
        let parts = self.0.iter().filter(|part| digests.contains(&part.digest));
        std::future::ready(parts.cloned().collect())
    }
}

fn part_of(bytes: &[u8]) -> Part {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut text = String::from("sha256:");
    for byte in digest.as_ref() {
        write!(text, "{byte:02x}").expect("a string takes it");
    }
    Part {
        digest: text,
        bytes: Bytes(bytes.to_vec()),
    }
}

/// Two apps; `per_ben` may edit the notes and has nothing at the wiki.
fn document(version: u64) -> Value {
    let app = |id: &str, host: &str, grants: Value| {
        json!({
            "id": id,
            "environment": "production",
            "host": host,
            "route": { "inner": format!("{}.inner.test", id.trim_start_matches("app_")) },
            "access": {
                "default": "invited",
                "publicRoutes": [],
                "roles": ["admin", "editor", "user"],
            },
            "grants": grants,
        })
    };
    json!({
        "protocol": 1,
        "gateway": "gtw_1",
        "version": version,
        "issuedAt": "2026-12-19T08:00:00Z",
        "staleAfter": "P7D",
        "refuseAfter": "P30D",
        "workspace": "wks_1",
        "owner": "cp_one",
        "apps": [
            app("app_notes", NOTES, json!([{ "subject": "per_ben", "role": "editor" }])),
            app("app_wiki", WIKI, json!([])),
        ],
        "people": [
            { "id": "per_ada", "status": "active", "groups": ["admins"] },
            { "id": "per_ben", "status": "active", "groups": ["members"] },
        ],
        "groups": [],
    })
}

fn settings(control: &ControlPlane) -> Settings {
    Settings {
        gateway: "gtw_1".to_owned(),
        workspace: "wks_1".to_owned(),
        pin: control.pin(),
        home: HOME.to_owned(),
        profile: Profile::Web,
        entry: Entry::default(),
        reach: Reach::Edge,
    }
}

fn vault() -> Vault {
    let line = format!("k1 {}\n", URL_SAFE_NO_PAD.encode([7_u8; 32]));
    Vault::read("gtw_1", &line).expect("a file of keys")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// The hash under which the core looks a session up (S2 section 3).
fn session_hash(value: &str) -> Hash {
    let mut text = Vec::new();
    for part in ["session", "gtw_1", value] {
        text.extend((part.len() as u64).to_be_bytes());
        text.extend(part.as_bytes());
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, &text);
    Hash(digest.as_ref().try_into().expect("32 bytes"))
}

/// A session of `per_ben` at the home and one at the notes, as the way through the home leaves them.
/// Returns the value of the app's cookie.
async fn signed_in(store: &Store) -> String {
    let value = "a-made-up-session-value-of-ben-0123456789".to_owned();
    for (kind, host, value) in [
        (
            SessionKind::Home,
            HOME,
            "a-made-up-home-session-of-ben-9876543210",
        ),
        (SessionKind::App, NOTES, value.as_str()),
    ] {
        put_session(store, kind, host, value).await;
    }
    value
}

async fn put_session(store: &Store, kind: SessionKind, host: &str, value: &str) {
    let session = Session {
        hash: session_hash(value),
        kind,
        sid: "ses_ben".to_owned(),
        host: host.to_owned(),
        person: Person {
            id: "per_ben".to_owned(),
            source: "src_1".to_owned(),
            email: Some("ben@example.com".to_owned()),
            email_verified: true,
            name: Some("BEN".to_owned()),
            picture: None,
            stated_groups: Vec::new(),
        },
        signed_in_at: NOW,
        seen_at: NOW,
        ends_at: NOW + 7 * DAY,
    };
    let put = StoreOp::SessionPut {
        session: Box::new(session),
        replaces: None,
    };
    let answer = store.step(&put, &[]).await;
    assert!(matches!(answer, Answered::Done), "{answer:?}");
}

fn get(host: &str, path: &str, cookie: Option<&str>) -> Event {
    let mut fields = Vec::new();
    if let Some(value) = cookie {
        let cookie = format!("__Host-ever_app={value}");
        fields.push(("Cookie".to_owned(), FieldValue(cookie.into_bytes())));
    }
    Event::Request(Head {
        method: "GET".to_owned(),
        host: host.to_owned(),
        path: path.to_owned(),
        query: None,
        fields,
        peer: Peer::Address("203.0.113.7".to_owned()),
    })
}

fn field(forward: &Forward, name: &str) -> Option<String> {
    let mut found = forward
        .fields
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name));
    found
        .next()
        .and_then(|(_, value)| value.text().map(str::to_owned))
}

fn decoded(text: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(text).expect("base64url")
}

fn code_of(reply: &Reply) -> (u16, String) {
    let body: Value = serde_json::from_str(&reply.body).unwrap_or_default();
    let code = body["error"]["code"].as_str().unwrap_or("a page");
    (reply.status, code.to_owned())
}

/// A gateway after its first minute, with the first document taken.
async fn started(store: &Store, control: &ControlPlane) -> Shell {
    let shell = Shell::new(settings(control), store.clone(), vault());
    let rest = shell.event(Event::Timer, NOW, &mut Nothing).await;
    assert!(matches!(rest, Ok(Decision::Rest)), "{rest:?}");
    let (offer, mut parts) = control.offer(&document(1));
    let taken = shell.event(Event::Policy(offer), NOW, &mut parts).await;
    assert!(
        matches!(taken, Ok(Decision::PolicyTaken { version: 1, .. })),
        "{taken:?}"
    );
    shell
}

/// What the app is sent: the token of the person, which a key of the key set proves. Returns the key's id
/// and the token.
async fn reaches_the_app(shell: &Shell, cookie: &str, now: Millis) -> (String, String) {
    let decision = shell
        .event(get(NOTES, "/", Some(cookie)), now, &mut Nothing)
        .await;
    let Ok(Decision::Forward(forward)) = decision else {
        panic!("{decision:?}")
    };
    let token = field(&forward, "X-Ever-Identity").expect("a token");
    let [head, claims, signature] = token.split('.').collect::<Vec<_>>()[..] else {
        panic!("{token}")
    };
    let header: Value = serde_json::from_slice(&decoded(head)).expect("JSON");
    let said: Value = serde_json::from_slice(&decoded(claims)).expect("JSON");
    assert_eq!(said["sub"], "per_ben");
    assert_eq!(header["alg"], "ES256");

    let set = shell
        .event(
            get(HOME, "/.well-known/ever-apps/jwks.json", None),
            now,
            &mut Nothing,
        )
        .await;
    let Ok(Decision::Answer(reply)) = set else {
        panic!("{set:?}")
    };
    let set: Value = serde_json::from_str(&reply.body).expect("JSON");
    let keys = set["keys"].as_array().expect("keys");
    let key = keys.iter().find(|key| key["kid"] == header["kid"]);
    let key = Es256PublicKey::from_jwk(key.expect("the key of the token")).expect("a key");
    let text = format!("{head}.{claims}");
    assert!(key.verifies(text.as_bytes(), &decoded(signature)));
    let kid = header["kid"].as_str().expect("a kid").to_owned();
    (kid, token)
}

both!(
    a_token_is_proven_by_the_key_set_and_after_a_new_start,
    a_store_that_is_away_opens_nothing,
    a_document_of_another_key_is_refused,
    two_copies_make_one_key,
);

async fn a_token_is_proven_by_the_key_set_and_after_a_new_start(db: Db) {
    let control = ControlPlane::new();
    let shell = started(&db.store, &control).await;
    let cookie = signed_in(&db.store).await;
    let (kid, token) = reaches_the_app(&shell, &cookie, NOW + 1_000).await;

    // Another copy of the program, after a new start: only the store and the sealing keys are left.
    drop(shell);
    db.store.close().await;
    let store = db.again().await;
    let again = Shell::new(settings(&control), store.clone(), vault());
    let rest = again.event(Event::Timer, NOW + 2_000, &mut Nothing).await;
    assert!(matches!(rest, Ok(Decision::Rest)), "{rest:?}");
    let (same, _) = reaches_the_app(&again, &cookie, NOW + 3_000).await;
    assert_eq!(same, kid, "the key of before signs");
    store.close().await;

    // A-H67-37, the shell's part: neither the value of the cookie nor the token is written anywhere.
    let all = db.everything().await;
    assert!(contains(&all, b"ses_ben"), "the dump has the rows");
    assert!(!contains(&all, cookie.as_bytes()), "the cookie's value");
    for piece in token.split('.') {
        assert!(!contains(&all, piece.as_bytes()), "a piece of the token");
    }
    db.done().await;
}

async fn a_store_that_is_away_opens_nothing(db: Db) {
    let control = ControlPlane::new();
    let shell = started(&db.store, &control).await;
    let cookie = signed_in(&db.store).await;
    reaches_the_app(&shell, &cookie, NOW + 1_000).await;

    // A-H67-38, the shell's part: the policy is still known here, the store is not. A session read from the
    // store is believed for 30 seconds (decision 16); after that nothing opens.
    db.store.close().await;
    shut_after_30_seconds(&shell, &cookie).await;
    let rest = shell.event(Event::Timer, NOW + 60_000, &mut Nothing).await;
    assert!(matches!(rest, Ok(Decision::Rest)), "{rest:?}");
    db.done().await;
}

/// Read at `NOW + 1_000`, the session still counts 29 seconds later; one second after that the store would be
/// asked, and the answer is that it is away.
async fn shut_after_30_seconds(shell: &Shell, cookie: &str) {
    let ask = || get(NOTES, "/", Some(cookie));
    let kept = shell.event(ask(), NOW + 30_000, &mut Nothing).await;
    assert!(matches!(kept, Ok(Decision::Forward(_))), "{kept:?}");
    let began = Instant::now();
    let decision = shell.event(ask(), NOW + 31_000, &mut Nothing).await;
    let took = began.elapsed();
    let Ok(Decision::Answer(reply)) = decision else {
        panic!("{decision:?}")
    };
    assert_eq!(code_of(&reply), (503, "gateway_unavailable".to_owned()));
    let retry = reply
        .fields
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Retry-After"));
    assert_eq!(retry.and_then(|(_, value)| value.text()), Some("5"));
    assert!(took < Duration::from_millis(6_500), "{took:?}");
}

async fn a_document_of_another_key_is_refused(db: Db) {
    let control = ControlPlane::new();
    let shell = Shell::new(settings(&control), db.store.clone(), vault());
    let rest = shell.event(Event::Timer, NOW, &mut Nothing).await;
    assert!(matches!(rest, Ok(Decision::Rest)), "{rest:?}");
    let (offer, mut parts) = ControlPlane::new().offer(&document(1));
    let refused = shell.event(Event::Policy(offer), NOW, &mut parts).await;
    assert!(
        matches!(refused, Ok(Decision::PolicyRefused { .. })),
        "{refused:?}"
    );
    // Nobody is let in without a document.
    let cookie = signed_in(&db.store).await;
    let decision = shell
        .event(get(NOTES, "/", Some(&cookie)), NOW, &mut Nothing)
        .await;
    assert!(
        !matches!(decision, Ok(Decision::Forward(_))),
        "{decision:?}"
    );
    db.done().await;
}

async fn two_copies_make_one_key(db: Db) {
    let control = ControlPlane::new();
    let one = Shell::new(settings(&control), db.store.clone(), vault());
    let two = Shell::new(settings(&control), db.store.clone(), vault());
    let (mut nothing, mut neither) = (Nothing, Nothing);
    let (first, second) = tokio::join!(
        one.event(Event::Timer, NOW, &mut nothing),
        two.event(Event::Timer, NOW, &mut neither),
    );
    assert!(matches!(first, Ok(Decision::Rest)), "{first:?}");
    assert!(matches!(second, Ok(Decision::Rest)), "{second:?}");
    for copy in [&one, &two] {
        let rest = copy.event(Event::Timer, NOW + 60_000, &mut Nothing).await;
        assert!(matches!(rest, Ok(Decision::Rest)), "{rest:?}");
    }
    let Answered::Keys(table) = db.store.step(&StoreOp::KeysGet, &[]).await else {
        panic!("no keys")
    };
    assert_eq!(table.keys.len(), 1, "{:?}", table.keys);
    db.done().await;
}

/// A-H67-38 with a store that does not answer: PostgreSQL, whose tables are held by another connection. A
/// session that is not known here waits at most for the limit of a step, and then nothing opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_store_shuts_within_the_limit() {
    let Some(db) = Db::postgres().await else {
        return;
    };
    let control = ControlPlane::new();
    let shell = started(&db.store, &control).await;
    let cookie = signed_in(&db.store).await;
    reaches_the_app(&shell, &cookie, NOW + 1_000).await;
    let held = db.hold().await;
    shut_after_30_seconds(&shell, &cookie).await;
    held.release().await;
    // The store is back, and so is the person.
    reaches_the_app(&shell, &cookie, NOW + 32_000).await;
    db.done().await;
}
